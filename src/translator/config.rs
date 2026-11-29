// Completely independent built-in translator configuration for PeekView.
// Persisted atomically at `%APPDATA%\PeekView\translator.json` (never contains API keys;
// API keys are stored separately in PeekView's own Windows Credential Manager entries).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

pub const MAX_API_PROFILES: usize = 20;
pub const MAX_PROFILE_MODELS: usize = 60;
pub const MAX_RECENT_MODELS: usize = 12;

pub const TARGET_LANG_AUTO: &str = "auto";
pub const TARGET_LANG_ZH: &str = "简体中文";
pub const TARGET_LANG_EN: &str = "English";
pub const CURRENT_CONFIG_VERSION: u32 = 2;

pub fn normalize_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// Pure-Rust SHA-256 producing a deterministic 12-char hex profile ID for each Base URL.
pub fn make_profile_id(base_url: &str) -> String {
    let key = normalize_base_url(base_url).to_ascii_lowercase();
    let digest = sha256(key.as_bytes());
    let mut out = String::with_capacity(12);
    for &b in &digest[..6] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

/// Returns true for localhost, LAN, or TUN/benchmark virtual subnets (e.g. LM Studio 198.18.0.1:1234,
/// Ollama 127.0.0.1:11434) that should bypass system HTTP proxies and allow an empty API key.
pub fn is_local_or_private_endpoint(url: &str) -> bool {
    let Some((_, host, _, _)) = parse_http_url(url) else {
        return false;
    };
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }
    if h == "localhost"
        || h.ends_with(".local")
        || h.ends_with(".lan")
        || h.ends_with(".internal")
        || h.ends_with(".localhost")
    {
        return true;
    }
    let ip_str = h.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = ip_str.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18.0.0/15 TUN/benchmark
                    || (o[0] == 100 && (o[1] & 0xC0) == 64) // 100.64.0.0/10 CGNAT/Tailscale
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || ((v6.segments()[0] & 0xfe00) == 0xfc00) // fc00::/7 ULA
                    || ((v6.segments()[0] & 0xffc0) == 0xfe80) // fe80::/10 link-local
            }
        };
    }
    false
}

/// Lightweight HTTP/HTTPS URL parser returning `(is_https, host, port, path_and_query)`.
pub fn parse_http_url(raw: &str) -> Option<(bool, String, u16, String)> {
    let s = raw.trim();
    let (is_https, rest) = if let Some(r) = s.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = s.strip_prefix("http://") {
        (false, r)
    } else {
        return None;
    };

    let (authority, path_part) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    // Strip optional userinfo if ever present
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }

    let default_port = if is_https { 443 } else { 80 };
    let (host, port) = if host_port.starts_with('[') {
        if let Some(end_b) = host_port.find(']') {
            let h = &host_port[1..end_b];
            let p = host_port[end_b + 1..]
                .strip_prefix(':')
                .and_then(|ps| ps.parse::<u16>().ok())
                .unwrap_or(default_port);
            (h.to_string(), p)
        } else {
            return None;
        }
    } else if let Some(colon) = host_port.rfind(':') {
        let h = &host_port[..colon];
        let p = host_port[colon + 1..]
            .parse::<u16>()
            .unwrap_or(default_port);
        (h.to_string(), p)
    } else {
        (host_port.to_string(), default_port)
    };

    if host.is_empty() {
        return None;
    }
    Some((is_https, host, port, path_part.to_string()))
}

pub fn build_chat_completions_url(base_url: &str) -> String {
    let url = normalize_base_url(base_url);
    if url.is_empty() {
        return "https://api.openai.com/v1/chat/completions".to_string();
    }
    if url.ends_with("/chat/completions") {
        return url;
    }
    format!("{url}/chat/completions")
}

pub fn build_models_url(base_url: &str) -> String {
    let mut url = normalize_base_url(base_url);
    if url.is_empty() {
        return "https://api.openai.com/v1/models".to_string();
    }
    if let Some(stripped) = url.strip_suffix("/chat/completions") {
        url = stripped.to_string();
    } else if url.ends_with("/models") {
        return url;
    }
    format!("{url}/models")
}

pub fn short_host_label(url: &str) -> String {
    if let Some((is_https, host, port, _)) = parse_http_url(url) {
        let default_port = if is_https { 443 } else { 80 };
        if port == default_port {
            host
        } else {
            format!("{host}:{port}")
        }
    } else {
        normalize_base_url(url)
    }
}

/// Returns true when the source text is predominantly Chinese (Hanzi).
/// Each Hanzi carries ~2.5x the lexical weight of a single ASCII letter, so Chinese academic
/// paragraphs containing English symbols/acronyms (e.g. `scRNA-seq`, `TP53`, `p < 0.05`) are
/// accurately detected as Chinese and auto-translated into academic English.
pub fn is_chinese_dominant(text: &str) -> bool {
    let mut cjk = 0usize;
    let mut latin = 0usize;
    for c in text.chars() {
        if matches!(
            c,
            '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{F900}'..='\u{FAFF}'
        ) {
            cjk += 1;
        } else if c.is_ascii_alphabetic() {
            latin += 1;
        }
    }
    if cjk == 0 {
        return false;
    }
    if latin == 0 {
        return true;
    }
    (cjk as f32 * 2.5) >= (latin as f32)
}

pub fn is_auto_target(target_language: &str) -> bool {
    let t = target_language.trim().to_ascii_lowercase();
    t.is_empty()
        || t == "auto"
        || t == "自动"
        || t == "自动中英"
        || t == "自动 中↔英"
        || t == "自动 (中↔英)"
        || t == "中英互译"
}

pub fn is_english_target(target_language: &str) -> bool {
    let t = target_language.trim().to_ascii_lowercase();
    matches!(
        t.as_str(),
        "english" | "en" | "en-us" | "en-gb" | "英文" | "英语"
    )
}

pub fn is_chinese_target(target_language: &str) -> bool {
    let t = target_language.trim().to_ascii_lowercase();
    matches!(
        t.as_str(),
        "简体中文" | "中文" | "zh" | "zh-cn" | "zh-hans" | "chinese" | "simplified chinese"
    )
}

pub fn has_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c,
            '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{F900}'..='\u{FAFF}'
        )
    })
}

pub fn has_latin(text: &str) -> bool {
    text.chars().any(|c| c.is_ascii_alphabetic())
}

/// Resolve the concrete `(effective_target_language, compact_direction_badge)` for a given
/// configured target (`"auto"`, `"简体中文"`, `"English"`, or custom language) and source text.
pub fn resolve_translation_target(configured: &str, source_text: &str) -> (String, String) {
    if is_auto_target(configured) {
        if is_chinese_dominant(source_text) {
            (TARGET_LANG_EN.to_string(), "中→英".to_string())
        } else {
            (TARGET_LANG_ZH.to_string(), "英→中".to_string())
        }
    } else if is_english_target(configured) {
        let badge = if has_cjk(source_text) {
            "中→英"
        } else {
            "→英"
        };
        (TARGET_LANG_EN.to_string(), badge.to_string())
    } else if is_chinese_target(configured) {
        let badge = if has_latin(source_text) {
            "英→中"
        } else {
            "→中"
        };
        (TARGET_LANG_ZH.to_string(), badge.to_string())
    } else {
        let custom = configured.trim().to_string();
        let short: String = custom.chars().take(4).collect();
        (custom, format!("→{short}"))
    }
}

pub fn build_system_prompt(target_language: &str) -> String {
    let lang = target_language.trim();
    if is_english_target(lang) {
        return "You are an expert academic translator specializing in natural sciences, medicine, and engineering. \
            Translate the user's text accurately and naturally into idiomatic academic English.\n\
            Requirements:\n\
            1. Preserve the exact meaning, scholarly precision, and paragraph structure (keep corresponding paragraph breaks when multiple paragraphs are provided).\n\
            2. Keep gene/protein symbols, acronyms, metrics, and mathematical expressions intact (e.g., scRNA-seq, PD-1, CD8+ T, p < 0.05) and render domain terminology in standard English academic usage.\n\
            3. Output ONLY the English translation without any preamble, explanation, or extra commentary."
            .to_string();
    }
    let lang = if lang.is_empty() || is_auto_target(lang) {
        TARGET_LANG_ZH
    } else {
        lang
    };
    format!(
        "你是一名精通自然科学与工程领域的学术论文翻译助手。请将用户提供的文本准确、自然地翻译为{lang}。\n\
        要求：\n\
        1. 忠实保留原意、学术严谨性与段落结构（若原文有多段，译文保持对应的段落换行）。\n\
        2. 保留基因名、蛋白名、缩写、指标、数学公式与关键专业术语（如 scRNA-seq、PD-1、CD8+ T、p < 0.05）；\
        必要时可在专业术语中文译名后用括号保留英文原词。\n\
        3. 直接输出译文，不要添加“译文如下”“好的”等寒暄或额外说明。"
    )
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ApiProfile {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct RecentModel {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TranslatorConfig {
    /// Schema version: v1 defaulted `target_language` to `"简体中文"`; v2 defaults to `"auto"` (中↔英).
    #[serde(default)]
    pub config_version: u32,
    pub base_url: String,
    pub model: String,
    pub target_language: String,
    pub timeout_seconds: f64,
    pub stream: bool,
    pub api_profiles: Vec<ApiProfile>,
    pub recent_models: Vec<RecentModel>,

    pub hotkey_mode: String, // "ctrl_tap" | "combo"
    pub custom_hotkey: String,
    pub ctrl_tap_max_ms: u64,

    pub enable_hover_paragraph: bool,
    pub highlight_paragraph: bool,

    // Preserve any forward-compatible extra fields untouched across config updates.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for TranslatorConfig {
    fn default() -> Self {
        Self {
            config_version: CURRENT_CONFIG_VERSION,
            base_url: "https://api.openai.com/v1".to_string(),
            model: "gpt-4o-mini".to_string(),
            target_language: TARGET_LANG_AUTO.to_string(),
            timeout_seconds: 30.0,
            stream: true,
            api_profiles: Vec::new(),
            recent_models: Vec::new(),
            hotkey_mode: "ctrl_tap".to_string(),
            custom_hotkey: "Ctrl+Alt+T".to_string(),
            ctrl_tap_max_ms: 420,
            enable_hover_paragraph: true,
            highlight_paragraph: true,
            extra: BTreeMap::new(),
        }
    }
}

impl TranslatorConfig {
    /// Independent config file owned exclusively by PeekView: `%APPDATA%\PeekView\translator.json`.
    pub fn config_path() -> PathBuf {
        if let Ok(appdata) = std::env::var("APPDATA") {
            PathBuf::from(appdata).join("PeekView").join("translator.json")
        } else {
            PathBuf::from("peekview_translator.json")
        }
    }

    pub fn load() -> Self {
        Self::load_from(&Self::config_path())
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let has_version = serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| v.get("config_version").and_then(|x| x.as_u64()))
            .is_some();
        let mut cfg: Self = serde_json::from_str(&raw).unwrap_or_default();
        if !has_version {
            cfg.config_version = 1;
        }
        cfg.sanitize();
        cfg
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&Self::config_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("序列化翻译配置失败: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(|e| format!("写入翻译配置失败: {e}"))?;
        if std::fs::rename(&tmp, path).is_err() {
            std::fs::copy(&tmp, path).map_err(|e| format!("替换翻译配置失败: {e}"))?;
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(())
    }

    pub fn normalized_base_url(&self) -> String {
        let u = normalize_base_url(&self.base_url);
        if u.is_empty() {
            "https://api.openai.com/v1".to_string()
        } else {
            u
        }
    }

    pub fn sanitize(&mut self) {
        if self.config_version < CURRENT_CONFIG_VERSION {
            if is_chinese_target(&self.target_language) {
                self.target_language = TARGET_LANG_AUTO.to_string();
            }
            self.config_version = CURRENT_CONFIG_VERSION;
        }
        if self.hotkey_mode != "ctrl_tap" && self.hotkey_mode != "combo" {
            self.hotkey_mode = "ctrl_tap".to_string();
        }
        self.ctrl_tap_max_ms = self.ctrl_tap_max_ms.clamp(150, 1000);
        self.timeout_seconds = self.timeout_seconds.clamp(5.0, 180.0);
        if self.target_language.trim().is_empty() || is_auto_target(&self.target_language) {
            self.target_language = TARGET_LANG_AUTO.to_string();
        }

        let mut cleaned_profiles = Vec::new();
        let mut seen_ids = HashSet::new();
        for mut prof in std::mem::take(&mut self.api_profiles) {
            prof.base_url = normalize_base_url(&prof.base_url);
            if prof.base_url.is_empty() {
                continue;
            }
            if prof.id.trim().is_empty() {
                prof.id = make_profile_id(&prof.base_url);
            }
            if !seen_ids.insert(prof.id.clone()) {
                continue;
            }
            prof.model = prof.model.trim().to_string();
            let mut seen_m = HashSet::new();
            let mut models = Vec::new();
            for m in prof.models {
                let t = m.trim().to_string();
                if !t.is_empty() && seen_m.insert(t.clone()) {
                    models.push(t);
                }
            }
            if !prof.model.is_empty() && !seen_m.contains(&prof.model) {
                models.insert(0, prof.model.clone());
            }
            models.truncate(MAX_PROFILE_MODELS);
            prof.models = models;
            cleaned_profiles.push(prof);
            if cleaned_profiles.len() >= MAX_API_PROFILES {
                break;
            }
        }
        self.api_profiles = cleaned_profiles;

        let mut cleaned_recent = Vec::new();
        let mut seen_rec = HashSet::new();
        for item in std::mem::take(&mut self.recent_models) {
            let u = normalize_base_url(&item.base_url);
            let m = item.model.trim().to_string();
            if u.is_empty() || m.is_empty() {
                continue;
            }
            if seen_rec.insert((u.to_ascii_lowercase(), m.clone())) {
                cleaned_recent.push(RecentModel {
                    base_url: u,
                    model: m,
                });
                if cleaned_recent.len() >= MAX_RECENT_MODELS {
                    break;
                }
            }
        }
        self.recent_models = cleaned_recent;
    }

    pub fn upsert_profile(&mut self, base_url: &str, model: &str, models: Vec<String>) -> String {
        let norm = normalize_base_url(base_url);
        let pid = make_profile_id(&norm);
        let clean_model = model.trim().to_string();

        let existing_models = self
            .api_profiles
            .iter()
            .find(|p| p.id == pid)
            .map(|p| p.models.clone())
            .unwrap_or_default();

        let mut merged = Vec::new();
        let mut seen = HashSet::new();
        if !clean_model.is_empty() && seen.insert(clean_model.clone()) {
            merged.push(clean_model.clone());
        }
        for m in models.into_iter().chain(existing_models.into_iter()) {
            let t = m.trim().to_string();
            if !t.is_empty() && seen.insert(t.clone()) {
                merged.push(t);
            }
            if merged.len() >= MAX_PROFILE_MODELS {
                break;
            }
        }

        self.api_profiles.retain(|p| p.id != pid);
        self.api_profiles.insert(
            0,
            ApiProfile {
                id: pid.clone(),
                base_url: norm,
                model: clean_model,
                models: merged,
            },
        );
        self.api_profiles.truncate(MAX_API_PROFILES);
        pid
    }

    pub fn remove_profile(&mut self, profile_id: &str) {
        self.api_profiles.retain(|p| p.id != profile_id);
        self.recent_models
            .retain(|r| make_profile_id(&r.base_url) != profile_id);
    }

    pub fn record_recent_model(&mut self, base_url: &str, model: &str) {
        let u = normalize_base_url(base_url);
        let m = model.trim().to_string();
        if u.is_empty() || m.is_empty() {
            return;
        }
        self.recent_models
            .retain(|r| !(r.base_url.eq_ignore_ascii_case(&u) && r.model == m));
        self.recent_models.insert(
            0,
            RecentModel {
                base_url: u,
                model: m,
            },
        );
        self.recent_models.truncate(MAX_RECENT_MODELS);
    }

    /// Returns deduplicated quick-switch candidates: recent models first, then active & saved profiles.
    pub fn quick_model_candidates(&self) -> Vec<RecentModel> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut push_item = |u: &str, m: &str| {
            let nu = normalize_base_url(u);
            let nm = m.trim();
            if nu.is_empty() || nm.is_empty() {
                return;
            }
            if seen.insert((nu.to_ascii_lowercase(), nm.to_string())) {
                out.push(RecentModel {
                    base_url: nu,
                    model: nm.to_string(),
                });
            }
        };
        for r in &self.recent_models {
            push_item(&r.base_url, &r.model);
        }
        push_item(&self.base_url, &self.model);
        for p in &self.api_profiles {
            push_item(&p.base_url, &p.model);
            for m in p.models.iter().take(6) {
                push_item(&p.base_url, m);
            }
        }
        out
    }
}

/// Minimal pure-Rust FIPS 180-4 SHA-256 (zero external crate needed).
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_id_is_deterministic_and_slash_normalized() {
        assert_eq!(make_profile_id("http://127.0.0.1:3425/v1"), "fe8827a6b469");
        assert_eq!(make_profile_id("http://198.18.0.1:1234/v1"), "7ac747416b26");
        assert_eq!(make_profile_id("http://127.0.0.1:3425/v1/"), "fe8827a6b469");
    }

    #[test]
    fn local_and_tun_endpoint_detection() {
        assert!(is_local_or_private_endpoint("http://127.0.0.1:3425/v1"));
        assert!(is_local_or_private_endpoint("http://198.18.0.1:1234/v1"));
        assert!(is_local_or_private_endpoint("http://localhost:11434/v1"));
        assert!(!is_local_or_private_endpoint("https://api.openai.com/v1"));
        assert!(!is_local_or_private_endpoint("https://api.deepseek.com/v1"));
    }

    #[test]
    fn bidirectional_auto_target_detection() {
        // Pure English abstract -> Simplified Chinese
        let (t, b) = resolve_translation_target(
            "auto",
            "Spatial transcriptomics combined with single-cell RNA sequencing (scRNA-seq) reveals cellular heterogeneity.",
        );
        assert_eq!(t, TARGET_LANG_ZH);
        assert_eq!(b, "英→中");

        // Pure Chinese abstract -> Academic English
        let (t, b) = resolve_translation_target(
            "auto",
            "摘要：本研究提出了一种面向大规模单细胞转录组与空间组学数据的联合建模方法。",
        );
        assert_eq!(t, TARGET_LANG_EN);
        assert_eq!(b, "中→英");

        // Chinese thesis paragraph with embedded English gene symbols & metrics -> Academic English
        let (t, b) = resolve_translation_target(
            "auto",
            "我们对肿瘤微环境中的 CD8+ T 细胞与巨噬细胞进行了 scRNA-seq 分析，发现 TP53 与 IFNG 显著上调 (p < 1e-12, log2FC = 2.48)。",
        );
        assert_eq!(t, TARGET_LANG_EN);
        assert_eq!(b, "中→英");

        // English paragraph with short Chinese citation -> Simplified Chinese
        let (t, b) = resolve_translation_target(
            "auto",
            "Longitudinal validation across independent clinical cohorts confirms reproducible pathway enrichment (张三等, 2024).",
        );
        assert_eq!(t, TARGET_LANG_ZH);
        assert_eq!(b, "英→中");

        // Explicit overrides
        let (t, b) = resolve_translation_target("English", "摘要：测试内容");
        assert_eq!(t, TARGET_LANG_EN);
        assert_eq!(b, "中→英");

        let (t, b) = resolve_translation_target("简体中文", "Abstract: test content");
        assert_eq!(t, TARGET_LANG_ZH);
        assert_eq!(b, "英→中");

        let (t, b) = resolve_translation_target("日本語", "Hello world");
        assert_eq!(t, "日本語");
        assert_eq!(b, "→日本語");

        // English prompt actually asks for academic English
        assert!(build_system_prompt("English").contains("idiomatic academic English"));
        assert!(build_system_prompt("简体中文").contains("简体中文"));
    }

    #[test]
    fn legacy_v1_target_language_migrates_to_auto_while_explicit_v2_is_preserved() {
        let dir = std::env::temp_dir().join(format!(
            "peekview_translator_cfg_mig_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);

        // Legacy v1 file (no config_version, old default "简体中文") -> auto
        let p1 = dir.join("v1.json");
        std::fs::write(
            &p1,
            r#"{"base_url":"http://127.0.0.1:3425/v1","model":"auto/deepseek-flash","target_language":"简体中文"}"#,
        )
        .unwrap();
        let c1 = TranslatorConfig::load_from(&p1);
        assert_eq!(c1.config_version, CURRENT_CONFIG_VERSION);
        assert_eq!(c1.target_language, TARGET_LANG_AUTO);

        // Explicit v2 file where user intentionally locked "简体中文" -> preserved!
        let p2 = dir.join("v2.json");
        std::fs::write(
            &p2,
            r#"{"config_version":2,"base_url":"http://127.0.0.1:3425/v1","model":"auto/deepseek-flash","target_language":"简体中文"}"#,
        )
        .unwrap();
        let c2 = TranslatorConfig::load_from(&p2);
        assert_eq!(c2.config_version, CURRENT_CONFIG_VERSION);
        assert_eq!(c2.target_language, TARGET_LANG_ZH);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
