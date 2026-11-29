// Zero-dependency native Windows WinHTTP streaming client for OpenAI-compatible translation APIs.
// Features:
// - Native Schannel TLS 1.2/1.3 & Windows proxy auto-detection
// - Automatic direct bypass (`WINHTTP_ACCESS_TYPE_NO_PROXY`) for localhost / LAN / 198.18.x TUN endpoints
// - Real-time SSE streaming (`/chat/completions`) with automatic non-stream JSON fallback
// - Instant cancellation via `AtomicBool`, in-memory LRU cache, `/models` discovery, and connection test

use crate::translator::config::{
    build_chat_completions_url, build_models_url, build_system_prompt,
    is_local_or_private_endpoint, parse_http_url, resolve_translation_target,
};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const CACHE_CAP: usize = 128;

/// Thread-safe LRU cache avoiding redundant API calls when hovering the same paragraph twice.
pub struct TranslationCache {
    inner: Mutex<VecDeque<(String, String)>>,
}

impl Default for TranslationCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(VecDeque::with_capacity(CACHE_CAP)),
        }
    }
}

impl TranslationCache {
    fn make_key(endpoint: &str, model: &str, target_lang: &str, text: &str) -> String {
        format!(
            "{}\0{}\0{}\0{}",
            endpoint.to_ascii_lowercase(),
            model,
            target_lang,
            text
        )
    }

    pub fn get(&self, endpoint: &str, model: &str, target_lang: &str, text: &str) -> Option<String> {
        let key = Self::make_key(endpoint, model, target_lang, text);
        let mut q = self.inner.lock();
        if let Some(pos) = q.iter().position(|(k, _)| *k == key) {
            let entry = q.remove(pos).unwrap();
            let val = entry.1.clone();
            q.push_back(entry);
            return Some(val);
        }
        None
    }

    pub fn put(&self, endpoint: &str, model: &str, target_lang: &str, text: &str, result: String) {
        let key = Self::make_key(endpoint, model, target_lang, text);
        let mut q = self.inner.lock();
        if let Some(pos) = q.iter().position(|(k, _)| *k == key) {
            q.remove(pos);
        }
        q.push_back((key, result));
        while q.len() > CACHE_CAP {
            q.pop_front();
        }
    }
}

pub struct TranslateParams {
    pub text: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub target_language: String,
    pub timeout_ms: i32,
    pub stream: bool,
}

/// Stream a translation via WinHTTP. Calls `on_chunk` for each live token delta and returns the full text.
pub fn translate_streaming<F>(
    params: &TranslateParams,
    cancel: &Arc<AtomicBool>,
    mut on_chunk: F,
) -> Result<String, String>
where
    F: FnMut(&str),
{
    let cleaned = params.text.trim();
    if cleaned.is_empty() {
        return Err("没有可翻译的文本内容".to_string());
    }
    let endpoint = build_chat_completions_url(&params.base_url);
    let is_local = is_local_or_private_endpoint(&params.base_url);
    if params.api_key.trim().is_empty() && !is_local {
        return Err("尚未配置大模型 API Key，请点击「设置」填写后重试。".to_string());
    }
    let model = params.model.trim();
    if model.is_empty() {
        return Err("请先在设置中填写或选择模型名称。".to_string());
    }

    let (effective_target, _) = resolve_translation_target(&params.target_language, cleaned);
    let body = serde_json::json!({
        "model": model,
        "temperature": 0.2,
        "stream": params.stream,
        "messages": [
            { "role": "system", "content": build_system_prompt(&effective_target) },
            { "role": "user", "content": cleaned }
        ]
    });
    let body_bytes = body.to_string().into_bytes();

    let mut sse_buf = String::new();
    let mut raw_buf = Vec::<u8>::new();
    let mut accumulated = String::new();
    let mut saw_sse_data = false;

    let status = winhttp_request(
        "POST",
        &endpoint,
        &params.api_key,
        Some(&body_bytes),
        is_local,
        params.timeout_ms,
        cancel,
        |chunk_bytes| {
            if !params.stream {
                raw_buf.extend_from_slice(chunk_bytes);
                return;
            }
            // Accumulate raw bytes too in case server replies with plain JSON instead of SSE
            if !saw_sse_data && raw_buf.len() < 256 * 1024 {
                raw_buf.extend_from_slice(chunk_bytes);
            }
            let text = String::from_utf8_lossy(chunk_bytes);
            sse_buf.push_str(&text);
            while let Some(nl) = sse_buf.find('\n') {
                let line = sse_buf[..nl].trim().to_string();
                sse_buf.drain(..=nl);
                if let Some(payload) = line.strip_prefix("data:") {
                    saw_sse_data = true;
                    let data = payload.trim();
                    if data.is_empty() || data == "[DONE]" {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(data) {
                        if let Some(delta) = extract_stream_delta(&v) {
                            if !delta.is_empty() {
                                accumulated.push_str(&delta);
                                on_chunk(&delta);
                            }
                        }
                    }
                }
            }
        },
    )?;

    if cancel.load(Ordering::Relaxed) {
        return Ok(accumulated);
    }

    if status >= 400 {
        let body_str = String::from_utf8_lossy(&raw_buf);
        return Err(format_http_error(status, &body_str));
    }

    // Handle trailing SSE line without trailing newline
    if params.stream && !sse_buf.trim().is_empty() {
        if let Some(payload) = sse_buf.trim().strip_prefix("data:") {
            saw_sse_data = true;
            let data = payload.trim();
            if !data.is_empty() && data != "[DONE]" {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(data) {
                    if let Some(delta) = extract_stream_delta(&v) {
                        if !delta.is_empty() {
                            accumulated.push_str(&delta);
                            on_chunk(&delta);
                        }
                    }
                }
            }
        }
    }

    // Non-streaming or fallback JSON response
    if !saw_sse_data && !raw_buf.is_empty() {
        let body_str = String::from_utf8_lossy(&raw_buf);
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body_str) {
            if let Some(content) = extract_non_stream_content(&v) {
                if !content.is_empty() {
                    accumulated = content;
                    on_chunk(&accumulated);
                }
            }
        }
    }

    let final_text = accumulated.trim().to_string();
    if final_text.is_empty() {
        return Err("接口返回了空译文，请检查模型配置后重试。".to_string());
    }
    Ok(final_text)
}

/// Fetch available models from OpenAI-compatible `GET /models`.
pub fn fetch_models(base_url: &str, api_key: &str) -> Result<Vec<String>, String> {
    let endpoint = build_models_url(base_url);
    let is_local = is_local_or_private_endpoint(base_url);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut raw = Vec::new();
    let status = winhttp_request(
        "GET",
        &endpoint,
        api_key,
        None,
        is_local,
        10_000,
        &cancel,
        |b| raw.extend_from_slice(b),
    )?;
    let body_str = String::from_utf8_lossy(&raw);
    if status >= 400 {
        return Err(format_http_error(status, &body_str));
    }
    let val: serde_json::Value = serde_json::from_str(&body_str)
        .map_err(|_| "接口返回了非 JSON 数据，请手动填写模型名称。".to_string())?;
    Ok(extract_model_ids(&val))
}

/// Send a minimal `"Hello world."` request to verify endpoint, API key, and model.
pub fn test_connection(base_url: &str, api_key: &str, model: &str) -> Result<String, String> {
    let cancel = Arc::new(AtomicBool::new(false));
    let params = TranslateParams {
        text: "Hello world.".to_string(),
        base_url: base_url.to_string(),
        api_key: api_key.to_string(),
        model: model.to_string(),
        target_language: "简体中文".to_string(),
        timeout_ms: 15_000,
        stream: false,
    };
    translate_streaming(&params, &cancel, |_| {})
}

fn extract_stream_delta(v: &serde_json::Value) -> Option<String> {
    let choices = v.get("choices")?.as_array()?;
    let first = choices.first()?;
    if let Some(delta) = first.get("delta") {
        if let Some(s) = delta.get("content").and_then(|c| c.as_str()) {
            return Some(s.to_string());
        }
    }
    None
}

fn extract_non_stream_content(v: &serde_json::Value) -> Option<String> {
    let choices = v.get("choices")?.as_array()?;
    let first = choices.first()?;
    let msg = first.get("message")?;
    if let Some(s) = msg.get("content").and_then(|c| c.as_str()) {
        return Some(s.to_string());
    }
    if let Some(arr) = msg.get("content").and_then(|c| c.as_array()) {
        let mut out = String::new();
        for part in arr {
            if let Some(t) = part.get("text").and_then(|x| x.as_str()) {
                out.push_str(t);
            }
        }
        if !out.is_empty() {
            return Some(out);
        }
    }
    None
}

fn extract_model_ids(v: &serde_json::Value) -> Vec<String> {
    let items: &[serde_json::Value] = if let Some(arr) = v.get("data").and_then(|x| x.as_array()) {
        arr
    } else if let Some(arr) = v.get("models").and_then(|x| x.as_array()) {
        arr
    } else if let Some(arr) = v.as_array() {
        arr
    } else {
        return Vec::new();
    };

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let id = if let Some(s) = item.as_str() {
            s.trim()
        } else if let Some(obj) = item.as_object() {
            obj.get("id")
                .or_else(|| obj.get("name"))
                .or_else(|| obj.get("model"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
        } else {
            ""
        };
        if !id.is_empty() && seen.insert(id.to_string()) {
            out.push(id.to_string());
        }
    }
    out
}

fn format_http_error(status: u32, body: &str) -> String {
    let mut detail = String::new();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(err) = v.get("error") {
            if let Some(m) = err.get("message").and_then(|x| x.as_str()) {
                detail = m.to_string();
            } else if let Some(c) = err.get("code").and_then(|x| x.as_str()) {
                detail = c.to_string();
            } else if let Some(s) = err.as_str() {
                detail = s.to_string();
            }
        }
    } else {
        detail = body.trim().chars().take(160).collect();
    }

    let prefix = match status {
        401 => "API Key 无效或未授权".to_string(),
        403 => "无权访问该模型或接口".to_string(),
        404 => "接口路径或模型名称不存在".to_string(),
        429 => "请求频率超限或额度不足".to_string(),
        _ => format!("接口返回错误 HTTP {status}"),
    };
    if detail.is_empty() {
        prefix
    } else {
        format!("{prefix}：{detail}")
    }
}

#[cfg(target_os = "windows")]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(target_os = "windows")]
struct WinHttpHandle(*mut std::ffi::c_void);

#[cfg(target_os = "windows")]
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0);
            }
        }
    }
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn winhttp_request<F>(
    method: &str,
    url: &str,
    api_key: &str,
    body: Option<&[u8]>,
    bypass_proxy: bool,
    timeout_ms: i32,
    cancel: &Arc<AtomicBool>,
    mut on_bytes: F,
) -> Result<u32, String>
where
    F: FnMut(&[u8]),
{
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::{
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE,
        WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders,
        WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData,
        WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
    };

    let (is_https, host, port, path) =
        parse_http_url(url).ok_or_else(|| format!("无效的接口地址：{url}"))?;

    let ua = to_wide("PeekView-Translator/1.0");
    let access_type = if bypass_proxy {
        WINHTTP_ACCESS_TYPE_NO_PROXY
    } else {
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
    };

    unsafe {
        let h_session = WinHttpOpen(
            ua.as_ptr(),
            access_type,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if h_session.is_null() {
            return Err(format!("初始化网络会话失败 (错误码 {})", GetLastError()));
        }
        let _session = WinHttpHandle(h_session);

        let connect_to = timeout_ms.min(8_000).max(2_000);
        WinHttpSetTimeouts(h_session, connect_to, connect_to, connect_to, timeout_ms);

        let host_w = to_wide(&host);
        let h_connect = WinHttpConnect(h_session, host_w.as_ptr(), port, 0);
        if h_connect.is_null() {
            return Err(format!("无法连接到 {host}:{port} (错误码 {})", GetLastError()));
        }
        let _connect = WinHttpHandle(h_connect);

        let method_w = to_wide(method);
        let path_w = to_wide(&path);
        let flags = if is_https { WINHTTP_FLAG_SECURE } else { 0 };
        let h_req = WinHttpOpenRequest(
            h_connect,
            method_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            flags,
        );
        if h_req.is_null() {
            return Err(format!("创建网络请求失败 (错误码 {})", GetLastError()));
        }
        let _req = WinHttpHandle(h_req);

        let mut headers = String::from("Accept: text/event-stream, application/json\r\n");
        if body.is_some() {
            headers.push_str("Content-Type: application/json\r\n");
        }
        if !api_key.trim().is_empty() {
            headers.push_str(&format!("Authorization: Bearer {}\r\n", api_key.trim()));
        }
        let headers_w = to_wide(&headers);
        WinHttpAddRequestHeaders(
            h_req,
            headers_w.as_ptr(),
            (headers_w.len().saturating_sub(1)) as u32,
            0x2000_0000, // WINHTTP_ADDREQ_FLAG_ADD
        );

        let (body_ptr, body_len) = match body {
            Some(b) => (b.as_ptr() as *const std::ffi::c_void, b.len() as u32),
            None => (std::ptr::null(), 0),
        };

        if cancel.load(Ordering::Relaxed) {
            return Ok(0);
        }

        let sent = WinHttpSendRequest(
            h_req,
            std::ptr::null(),
            0,
            body_ptr,
            body_len,
            body_len,
            0,
        );
        if sent == 0 {
            let err = GetLastError();
            return Err(format!("无法连接到 {host}:{port}，请检查 Base URL 或网络 (错误码 {err})"));
        }

        if WinHttpReceiveResponse(h_req, std::ptr::null_mut()) == 0 {
            let err = GetLastError();
            return Err(format!("等待翻译接口响应超时或中断 (错误码 {err})"));
        }

        let mut status_code: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            h_req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status_code as *mut u32 as *mut std::ffi::c_void,
            &mut status_len,
            std::ptr::null_mut(),
        );

        let mut buf = [0u8; 4096];
        loop {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let mut read_len: u32 = 0;
            let ok = WinHttpReadData(
                h_req,
                buf.as_mut_ptr() as *mut std::ffi::c_void,
                buf.len() as u32,
                &mut read_len,
            );
            if ok == 0 || read_len == 0 {
                break;
            }
            on_bytes(&buf[..read_len as usize]);
        }

        Ok(status_code)
    }
}

#[cfg(not(target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
fn winhttp_request<F>(
    _method: &str,
    _url: &str,
    _api_key: &str,
    _body: Option<&[u8]>,
    _bypass_proxy: bool,
    _timeout_ms: i32,
    _cancel: &Arc<AtomicBool>,
    _on_bytes: F,
) -> Result<u32, String>
where
    F: FnMut(&[u8]),
{
    Err("WinHTTP client is only supported on Windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translator::{config::TranslatorConfig, cred};

    #[test]
    fn winhttp_local_models_and_streaming_smoke() {
        let cfg = TranslatorConfig::load();
        let url = cfg.normalized_base_url();
        if !is_local_or_private_endpoint(&url) {
            return;
        }
        let key = cred::resolve_api_key_for_url(&url, &cfg.base_url);
        if let Ok(models) = fetch_models(&url, &key) {
            assert!(!models.is_empty(), "Expected local models from {url}");
            let model = if !cfg.model.trim().is_empty() {
                cfg.model.clone()
            } else {
                models[0].clone()
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let mut chunks = 0usize;
            let params = TranslateParams {
                text: "Spatial transcriptomics reveals cellular heterogeneity.".to_string(),
                base_url: url,
                api_key: key,
                model,
                target_language: "简体中文".to_string(),
                timeout_ms: 20_000,
                stream: true,
            };
            let res = translate_streaming(&params, &cancel, |c| {
                if !c.is_empty() {
                    chunks += 1;
                }
            })
            .expect("WinHTTP streaming translation should succeed");
            assert!(!res.trim().is_empty() && chunks > 0);

            // Also verify Chinese -> English auto bidirectional translation!
            let mut zh_chunks = 0usize;
            let params_zh = TranslateParams {
                text: "摘要：本研究提出了一种面向大规模单细胞转录组与空间组学数据的联合建模方法。".to_string(),
                base_url: params.base_url,
                api_key: params.api_key,
                model: params.model,
                target_language: "auto".to_string(),
                timeout_ms: 20_000,
                stream: true,
            };
            let res_en = translate_streaming(&params_zh, &cancel, |c| {
                if !c.is_empty() {
                    zh_chunks += 1;
                }
            })
            .expect("WinHTTP ZH->EN streaming translation should succeed");
            assert!(!res_en.trim().is_empty() && zh_chunks > 0);
            assert!(
                res_en.chars().filter(|c| c.is_ascii_alphabetic()).count() > 20,
                "Expected academic English translation, got: {res_en}"
            );
        }
    }
}
