// Performance telemetry, high-resolution cross-process Windows QPC timers,
// real-time 120 FPS frame-interval tracking, and memory usage queries.

use serde::Serialize;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Read the system-wide monotonic Windows QueryPerformanceCounter ticks.
/// Safe to compare across separate processes (used to measure exact hot-open IPC latency).
pub fn qpc_now() -> i64 {
    let mut counter: i64 = 0;
    unsafe {
        windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut counter);
    }
    counter
}

/// Read the Windows QueryPerformanceFrequency (ticks per second).
pub fn qpc_freq() -> i64 {
    static FREQ: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut freq: i64 = 1;
        unsafe {
            windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut freq);
        }
        freq.max(1)
    })
}

/// Elapsed milliseconds between two QPC tick counts.
pub fn qpc_elapsed_ms(start_qpc: i64, end_qpc: i64) -> f64 {
    let delta = (end_qpc - start_qpc).max(0) as f64;
    delta * 1000.0 / (qpc_freq() as f64)
}

/// Query current process memory usage (working set MB, private commit MB) via Win32.
pub fn query_memory_mb() -> (f64, f64) {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb)
    };
    if ok != 0 {
        let working_mb = counters.WorkingSetSize as f64 / (1024.0 * 1024.0);
        let private_mb = counters.PagefileUsage as f64 / (1024.0 * 1024.0);
        (working_mb, private_mb)
    } else {
        (0.0, 0.0)
    }
}

/// Optional CLI benchmark configuration (disabled during normal interactive use).
#[derive(Clone, Debug, Default)]
pub struct BenchConfig {
    pub out_json: Option<PathBuf>,
    pub auto_exit_after_readable: bool,
    pub exit_after_hot_open: bool,
    pub stress_scroll_frames: u32,
}

/// Startup and hot-open timing measurements.
#[derive(Clone, Debug, Serialize)]
pub struct TimingMetrics {
    pub cold_window_appear_ms: Option<f64>,
    pub cold_first_readable_ms: Option<f64>,
    pub last_hot_open_ipc_ms: Option<f64>,
    pub last_hot_open_readable_ms: Option<f64>,
}

impl Default for TimingMetrics {
    fn default() -> Self {
        Self {
            cold_window_appear_ms: None,
            cold_first_readable_ms: None,
            last_hot_open_ipc_ms: None,
            last_hot_open_readable_ms: None,
        }
    }
}

/// Serializable benchmark report written when `--bench-out` is passed.
#[derive(Clone, Debug, Serialize)]
pub struct BenchReport {
    pub file: Option<String>,
    pub timing: TimingMetrics,
    pub active_frame_count: usize,
    pub frame_ms_min: f64,
    pub frame_ms_median: f64,
    pub frame_ms_p95: f64,
    pub frame_ms_p99: f64,
    pub working_set_mb: f64,
    pub private_commit_mb: f64,
}

/// Real-time FPS and frame-interval tracker with idle awareness.
/// Target interactive cadence is 120 FPS (8.33 ms); stationary windows enter Idle (0 FPS).
pub struct PerfTracker {
    pub process_start_qpc: i64,
    pub active_open_qpc: Option<i64>,
    pub active_open_is_hot: bool,
    pub timing: TimingMetrics,

    last_frame_instant: Option<Instant>,
    recent_frame_times_ms: VecDeque<f64>,
    recent_frame_stamps: VecDeque<Instant>,
    smoothed_dt_ms: f64,
    last_active_instant: Option<Instant>,

    // Cached memory reading refreshed every 500 ms so status HUD never stalls rendering.
    last_mem_poll: Instant,
    pub working_set_mb: f64,
    pub private_commit_mb: f64,
    pub show_details: bool,
}

impl PerfTracker {
    pub fn new(process_start_qpc: i64) -> Self {
        Self {
            process_start_qpc,
            active_open_qpc: Some(process_start_qpc),
            active_open_is_hot: false,
            timing: TimingMetrics::default(),
            last_frame_instant: None,
            recent_frame_times_ms: VecDeque::with_capacity(256),
            recent_frame_stamps: VecDeque::with_capacity(256),
            smoothed_dt_ms: 0.0,
            last_active_instant: None,
            last_mem_poll: Instant::now() - Duration::from_secs(1),
            working_set_mb: 0.0,
            private_commit_mb: 0.0,
            show_details: false,
        }
    }

    /// Record the exact moment a new file open begins (either cold or via hot IPC).
    pub fn begin_open(&mut self, origin_qpc: i64, is_hot: bool) {
        self.active_open_qpc = Some(origin_qpc);
        self.active_open_is_hot = is_hot;
        if is_hot {
            let now = qpc_now();
            self.timing.last_hot_open_ipc_ms = Some(qpc_elapsed_ms(origin_qpc, now));
            self.timing.last_hot_open_readable_ms = None;
        }
    }

    /// Called once on the very first painted UI frame to record cold window-appear latency.
    pub fn mark_window_appeared(&mut self) {
        if self.timing.cold_window_appear_ms.is_none() {
            let ms = qpc_elapsed_ms(self.process_start_qpc, qpc_now());
            self.timing.cold_window_appear_ms = Some(ms);
        }
    }

    /// Called when first-screen readable content for the currently opened file is painted.
    pub fn mark_first_readable(&mut self) {
        if let Some(origin) = self.active_open_qpc.take() {
            let ms = qpc_elapsed_ms(origin, qpc_now());
            if self.active_open_is_hot {
                self.timing.last_hot_open_readable_ms = Some(ms);
            } else if self.timing.cold_first_readable_ms.is_none() {
                self.timing.cold_first_readable_ms = Some(ms);
            }
        }
    }

    /// Call once per rendered frame. Returns `(dt_seconds, is_active_motion)`.
    pub fn on_frame(&mut self, animating_or_interacting: bool) -> f32 {
        let now = Instant::now();
        let dt = match self.last_frame_instant {
            Some(prev) => now.saturating_duration_since(prev),
            None => Duration::from_secs_f64(1.0 / 120.0),
        };
        self.last_frame_instant = Some(now);

        let dt_ms = dt.as_secs_f64() * 1000.0;
        // Count real presented frame intervals (>= 1.5 ms, < 200 ms) so sub-ms spurious wakes
        // never inflate instantaneous FPS to bogus 400+ FPS readings.
        if dt_ms >= 1.5 && dt_ms < 200.0 {
            if self.recent_frame_times_ms.len() >= 240 {
                self.recent_frame_times_ms.pop_front();
            }
            self.recent_frame_times_ms.push_back(dt_ms);
            if self.smoothed_dt_ms <= 0.1 {
                self.smoothed_dt_ms = dt_ms;
            } else {
                self.smoothed_dt_ms = self.smoothed_dt_ms * 0.85 + dt_ms * 0.15;
            }
        }

        // Track 1-second sliding window of presented frames for consistent real FPS display.
        self.recent_frame_stamps.push_back(now);
        while let Some(&front) = self.recent_frame_stamps.front() {
            if now.saturating_duration_since(front) > Duration::from_secs(1) {
                self.recent_frame_stamps.pop_front();
            } else {
                break;
            }
        }

        if animating_or_interacting || dt_ms < 100.0 {
            self.last_active_instant = Some(now);
        }

        if now.saturating_duration_since(self.last_mem_poll) >= Duration::from_millis(500) {
            let (ws, priv_mb) = query_memory_mb();
            self.working_set_mb = ws;
            self.private_commit_mb = priv_mb;
            self.last_mem_poll = now;
        }

        (dt.as_secs_f32()).clamp(0.0005, 0.05)
    }

    pub fn note_active(&mut self) {
        self.last_active_instant = Some(Instant::now());
    }

    pub fn reset_frame_samples(&mut self) {
        self.recent_frame_times_ms.clear();
    }

    /// True if the window is currently quiescent (on-demand idle state).
    pub fn is_idle(&self) -> bool {
        match self.last_active_instant {
            Some(t) => t.elapsed() > Duration::from_millis(350),
            None => true,
        }
    }

    /// Consistent smoothed frame interval (ms) matching `live_fps()` 1-to-1.
    pub fn live_frame_ms(&self) -> f64 {
        if self.is_idle() {
            0.0
        } else {
            self.smoothed_dt_ms
        }
    }

    /// Current live FPS (derived consistently from `smoothed_dt_ms`; 0 when idle).
    pub fn live_fps(&self) -> f64 {
        if self.is_idle() {
            0.0
        } else if self.smoothed_dt_ms >= 1.5 {
            1000.0 / self.smoothed_dt_ms
        } else {
            self.recent_frame_stamps.len() as f64
        }
    }

    /// Return `(min, median, p95, p99)` in milliseconds across recorded active frames.
    pub fn frame_percentiles_ms(&self) -> (f64, f64, f64, f64) {
        if self.recent_frame_times_ms.is_empty() {
            return (0.0, 0.0, 0.0, 0.0);
        }
        let mut sorted: Vec<f64> = self.recent_frame_times_ms.iter().copied().collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = sorted.len();
        let pct = |p: f64| -> f64 {
            let idx = ((n as f64 - 1.0) * p).round() as usize;
            sorted[idx.min(n - 1)]
        };
        (sorted[0], pct(0.50), pct(0.95), pct(0.99))
    }

    pub fn build_report(&self, file: Option<String>) -> BenchReport {
        let (ws, priv_mb) = query_memory_mb();
        let (min, med, p95, p99) = self.frame_percentiles_ms();
        BenchReport {
            file,
            timing: self.timing.clone(),
            active_frame_count: self.recent_frame_times_ms.len(),
            frame_ms_min: min,
            frame_ms_median: med,
            frame_ms_p95: p95,
            frame_ms_p99: p99,
            working_set_mb: ws,
            private_commit_mb: priv_mb,
        }
    }
}
