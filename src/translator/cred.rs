// Independent Windows Credential Manager bindings (`advapi32.dll` via `windows-sys`)
// storing PeekView's translator API keys securely under `PeekView:translator_api_key:*`.
// Completely decoupled from external tools.

use crate::translator::config::make_profile_id;

pub const DEFAULT_TARGET_NAME: &str = "PeekView:translator_api_key";
const DEFAULT_USERNAME: &str = "peekview-translator";

pub fn profile_credential_target(profile_id: &str) -> String {
    format!("{DEFAULT_TARGET_NAME}:profile:{profile_id}")
}

/// Resolve the API key for a given Base URL: checks per-profile Windows Credential first,
/// then falls back to PeekView's default translator credential if active profile matches.
pub fn resolve_api_key_for_url(base_url: &str, active_base_url: &str) -> String {
    let pid = make_profile_id(base_url);
    let per_profile = load_api_key(&profile_credential_target(&pid));
    if !per_profile.is_empty() {
        return per_profile;
    }
    if make_profile_id(active_base_url) == pid {
        return load_api_key(DEFAULT_TARGET_NAME);
    }
    String::new()
}

pub fn save_profile_api_key(base_url: &str, api_key: &str, also_default: bool) -> Result<(), String> {
    let pid = make_profile_id(base_url);
    save_api_key(api_key, &profile_credential_target(&pid))?;
    if also_default {
        save_api_key(api_key, DEFAULT_TARGET_NAME)?;
    }
    Ok(())
}

pub fn delete_profile_api_key(profile_id: &str) {
    let _ = delete_api_key(&profile_credential_target(profile_id));
}

#[cfg(target_os = "windows")]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(target_os = "windows")]
pub fn load_api_key(target_name: &str) -> String {
    use windows_sys::Win32::Security::Credentials::{
        CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW,
    };

    let wide = to_wide(target_name);
    let mut pcred: *mut CREDENTIALW = std::ptr::null_mut();
    unsafe {
        let ok = CredReadW(wide.as_ptr(), CRED_TYPE_GENERIC, 0, &mut pcred);
        if ok == 0 || pcred.is_null() {
            return String::new();
        }
        let cred = &*pcred;
        let len = cred.CredentialBlobSize as usize;
        let result = if len > 0 && !cred.CredentialBlob.is_null() {
            let bytes = std::slice::from_raw_parts(cred.CredentialBlob, len);
            if len % 2 == 0 {
                let u16s: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16(&u16s)
                    .unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned())
            } else {
                String::from_utf8_lossy(bytes).into_owned()
            }
        } else {
            String::new()
        };
        CredFree(pcred as *const _);
        result.trim_end_matches('\0').trim().to_string()
    }
}

#[cfg(target_os = "windows")]
pub fn save_api_key(api_key: &str, target_name: &str) -> Result<(), String> {
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredWriteW,
    };

    let cleaned = api_key.trim();
    if cleaned.is_empty() {
        return delete_api_key(target_name);
    }

    let mut target_w = to_wide(target_name);
    let mut comment_w = to_wide("API Key for PeekView Built-in Translator");
    let mut user_w = to_wide(DEFAULT_USERNAME);
    let mut blob: Vec<u8> = cleaned
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();

    let cred = CREDENTIALW {
        Flags: 0,
        Type: CRED_TYPE_GENERIC,
        TargetName: target_w.as_mut_ptr(),
        Comment: comment_w.as_mut_ptr(),
        LastWritten: unsafe { std::mem::zeroed() },
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: std::ptr::null_mut(),
        TargetAlias: std::ptr::null_mut(),
        UserName: user_w.as_mut_ptr(),
    };

    unsafe {
        if CredWriteW(&cred, 0) == 0 {
            let err = windows_sys::Win32::Foundation::GetLastError();
            return Err(format!("写入 Windows 凭据管理器失败 (错误码 {err})"));
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn delete_api_key(target_name: &str) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CredDeleteW};

    let wide = to_wide(target_name);
    unsafe {
        if CredDeleteW(wide.as_ptr(), CRED_TYPE_GENERIC, 0) == 0 {
            let err = GetLastError();
            if err != ERROR_NOT_FOUND {
                return Err(format!("删除 Windows 凭据失败 (错误码 {err})"));
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub fn load_api_key(_target_name: &str) -> String {
    String::new()
}

#[cfg(not(target_os = "windows"))]
pub fn save_api_key(_api_key: &str, _target_name: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub fn delete_api_key(_target_name: &str) -> Result<(), String> {
    Ok(())
}
