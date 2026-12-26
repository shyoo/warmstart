//! OS credential sealing and atomic `remotes.json` persistence.
//!
//! Mirrors `src/main/remotes.ts` and `sealer` in `src/main/index.ts`:
//! - Windows: Win32 DPAPI (`CryptProtectData` / `CryptUnprotectData` with `CRYPTPROTECT_UI_FORBIDDEN`).
//! - macOS: Keychain Services adapter (`/usr/bin/security` generic-password master key check).
//! - Linux: Secret Service adapter (`secret-tool` + `DBUS_SESSION_BUS_ADDRESS`). Fails closed and
//!   refuses `basic_text` / plaintext fallback whenever no real keyring daemon is available.
//! - Atomic `remotes.json` writes via sibling temp file + `sync_all` + `rename` (`0o600` on Unix).

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::LOCAL_TARGET;

static ATOMIC_SEQ: AtomicU64 = AtomicU64::new(1);

/// Return `true` for obfuscation or plaintext storage backends that MUST be refused fail-closed.
pub fn is_weak_backend(backend: &str) -> bool {
    matches!(
        backend.trim().to_ascii_lowercase().as_str(),
        "" | "basic_text" | "plaintext" | "none"
    )
}

/// OS credential sealing abstraction (testable without an unlocked desktop keyring).
pub trait CredentialSealer: Send + Sync + fmt::Debug {
    fn available(&self) -> bool;
    fn backend_name(&self) -> &'static str;
    fn seal(&self, plaintext: &str) -> Result<String, String>;
    fn open(&self, sealed_b64: &str) -> Result<String, String>;
}

/// Always-unavailable sealer used when no OS encryption backend exists or in fail-closed tests.
#[derive(Debug, Clone, Copy)]
pub struct UnavailableSealer {
    backend: &'static str,
}

impl UnavailableSealer {
    pub const fn new(backend: &'static str) -> Self {
        Self { backend }
    }
}

impl CredentialSealer for UnavailableSealer {
    fn available(&self) -> bool {
        false
    }

    fn backend_name(&self) -> &'static str {
        self.backend
    }

    fn seal(&self, _plaintext: &str) -> Result<String, String> {
        Err(format!(
            "OS credential encryption unavailable (backend '{}'); refusing to store token in plain text.",
            self.backend
        ))
    }

    fn open(&self, _sealed_b64: &str) -> Result<String, String> {
        Err(format!(
            "OS credential encryption unavailable (backend '{}'); cannot unlock stored token.",
            self.backend
        ))
    }
}

/// Platform credential sealer (DPAPI on Windows, Keychain on macOS, Secret Service on Linux).
#[derive(Debug, Default)]
pub struct OsCredentialSealer;

impl OsCredentialSealer {
    pub fn new() -> Self {
        Self
    }
}

// ---------------------------------------------------------------------------- Windows DPAPI

#[cfg(target_os = "windows")]
mod win_dpapi {
    use std::ffi::c_void;
    use std::ptr;

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;

        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    pub fn protect(plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let len = u32::try_from(plaintext.len())
            .map_err(|_| "credential exceeds DPAPI length limit".to_string())?;
        let input = DataBlob {
            cb_data: len,
            pb_data: plaintext.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        // SAFETY: `input` stays valid for the synchronous call; `output.pb_data` is freed via LocalFree.
        let ok = unsafe {
            CryptProtectData(
                &input,
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err("Windows DPAPI CryptProtectData failed".to_string());
        }
        let slice = unsafe { std::slice::from_raw_parts(output.pb_data, output.cb_data as usize) };
        let result = slice.to_vec();
        unsafe {
            let _ = LocalFree(output.pb_data as *mut c_void);
        }
        Ok(result)
    }

    pub fn unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        let len = u32::try_from(ciphertext.len())
            .map_err(|_| "sealed credential exceeds DPAPI length limit".to_string())?;
        let input = DataBlob {
            cb_data: len,
            pb_data: ciphertext.as_ptr() as *mut u8,
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        // SAFETY: `input` stays valid for the synchronous call; `output.pb_data` is freed via LocalFree.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err("Windows DPAPI CryptUnprotectData failed".to_string());
        }
        let slice = unsafe { std::slice::from_raw_parts(output.pb_data, output.cb_data as usize) };
        let result = slice.to_vec();
        unsafe {
            let _ = LocalFree(output.pb_data as *mut c_void);
        }
        Ok(result)
    }
}

#[cfg(target_os = "windows")]
impl CredentialSealer for OsCredentialSealer {
    fn available(&self) -> bool {
        true
    }

    fn backend_name(&self) -> &'static str {
        "dpapi"
    }

    fn seal(&self, plaintext: &str) -> Result<String, String> {
        let protected = win_dpapi::protect(plaintext.as_bytes())?;
        Ok(BASE64.encode(protected))
    }

    fn open(&self, sealed_b64: &str) -> Result<String, String> {
        let ciphertext = BASE64
            .decode(sealed_b64.trim())
            .map_err(|_| "sealed credential is not valid base64".to_string())?;
        let plain = win_dpapi::unprotect(&ciphertext)?;
        String::from_utf8(plain)
            .map_err(|_| "unlocked credential is not valid UTF-8".to_string())
    }
}

// ---------------------------------------------------------------------------- macOS Keychain

#[cfg(target_os = "macos")]
impl OsCredentialSealer {
    const SERVICE: &'static str = "io.github.shyoo.warmstart.remote";

    fn keychain_available() -> bool {
        std::process::Command::new("/usr/bin/security")
            .args(["default-keychain"])
            .output()
            .is_ok_and(|o| o.status.success())
    }
}

#[cfg(target_os = "macos")]
impl CredentialSealer for OsCredentialSealer {
    fn available(&self) -> bool {
        Self::keychain_available()
    }

    fn backend_name(&self) -> &'static str {
        if Self::keychain_available() {
            "keychain"
        } else {
            "none"
        }
    }

    fn seal(&self, plaintext: &str) -> Result<String, String> {
        if !self.available() {
            return Err("macOS Keychain is unavailable; refusing plaintext storage.".to_string());
        }
        let account = uuid::Uuid::new_v4().to_string();
        let status = std::process::Command::new("/usr/bin/security")
            .args([
                "add-generic-password",
                "-U",
                "-s",
                Self::SERVICE,
                "-a",
                &account,
                "-w",
                plaintext,
            ])
            .status()
            .map_err(|e| format!("failed to invoke macOS security tool: {e}"))?;
        if !status.success() {
            return Err("macOS Keychain refused to store credential".to_string());
        }
        Ok(BASE64.encode(account.as_bytes()))
    }

    fn open(&self, sealed_b64: &str) -> Result<String, String> {
        if !self.available() {
            return Err("macOS Keychain is unavailable; cannot unlock credential.".to_string());
        }
        let account_bytes = BASE64
            .decode(sealed_b64.trim())
            .map_err(|_| "sealed credential handle is invalid base64".to_string())?;
        let account = String::from_utf8(account_bytes)
            .map_err(|_| "sealed credential handle is invalid UTF-8".to_string())?;
        let output = std::process::Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                Self::SERVICE,
                "-a",
                &account,
                "-w",
            ])
            .output()
            .map_err(|e| format!("failed to invoke macOS security tool: {e}"))?;
        if !output.status.success() {
            return Err("macOS Keychain could not unlock credential".to_string());
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end_matches('\n')
            .to_string())
    }
}

// ---------------------------------------------------------------------------- Linux Secret Service

#[cfg(all(unix, not(target_os = "macos")))]
impl OsCredentialSealer {
    fn secret_service_available() -> bool {
        let has_dbus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
            .is_some_and(|v| !v.is_empty());
        if !has_dbus {
            return false;
        }
        std::process::Command::new("secret-tool")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
impl CredentialSealer for OsCredentialSealer {
    fn available(&self) -> bool {
        // Fail closed: never claim availability when falling back to basic_text / no Secret Service.
        Self::secret_service_available()
    }

    fn backend_name(&self) -> &'static str {
        if Self::secret_service_available() {
            "secret_service"
        } else {
            "basic_text"
        }
    }

    fn seal(&self, plaintext: &str) -> Result<String, String> {
        if !self.available() {
            return Err(
                "Linux Secret Service is unavailable (refusing basic_text plaintext fallback)."
                    .to_string(),
            );
        }
        let handle = uuid::Uuid::new_v4().to_string();
        let mut child = std::process::Command::new("secret-tool")
            .args([
                "store",
                "--label=Warmstart remote credential",
                "service",
                "io.github.shyoo.warmstart.remote",
                "account",
                &handle,
            ])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to launch secret-tool: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(plaintext.as_bytes())
                .map_err(|e| format!("failed to pass credential to secret-tool: {e}"))?;
        }
        let status = child
            .wait()
            .map_err(|e| format!("secret-tool failed: {e}"))?;
        if !status.success() {
            return Err("Linux Secret Service refused to store credential".to_string());
        }
        Ok(BASE64.encode(handle.as_bytes()))
    }

    fn open(&self, sealed_b64: &str) -> Result<String, String> {
        if !self.available() {
            return Err(
                "Linux Secret Service is unavailable; cannot unlock credential.".to_string(),
            );
        }
        let handle_bytes = BASE64
            .decode(sealed_b64.trim())
            .map_err(|_| "sealed credential handle is invalid base64".to_string())?;
        let handle = String::from_utf8(handle_bytes)
            .map_err(|_| "sealed credential handle is invalid UTF-8".to_string())?;
        let output = std::process::Command::new("secret-tool")
            .args([
                "lookup",
                "service",
                "io.github.shyoo.warmstart.remote",
                "account",
                &handle,
            ])
            .output()
            .map_err(|e| format!("failed to invoke secret-tool: {e}"))?;
        if !output.status.success() {
            return Err("Linux Secret Service could not unlock credential".to_string());
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }
}

// ---------------------------------------------------------------------------- remotes.json

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StoredRemote {
    pub id: String,
    pub label: String,
    /// `https://host.tailnet.ts.net:port`, origin only.
    pub origin: String,
    pub device_id: String,
    /// OS-sealed device token, base64 encoded.
    pub sealed_token: String,
    pub paired_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemotesFile {
    pub selected: String,
    pub remotes: Vec<StoredRemote>,
}

impl Default for RemotesFile {
    fn default() -> Self {
        Self {
            selected: LOCAL_TARGET.to_string(),
            remotes: Vec::new(),
        }
    }
}

pub fn remotes_path(data_dir: &Path) -> PathBuf {
    data_dir.join("remotes.json")
}

/// Parse `remotes.json` defensively field-by-field:
/// - Rejects any entry missing `id`, `sealedToken`, or non-`https://` `origin`.
/// - Resets `selected` to `LOCAL_TARGET` if it names no surviving remote.
pub fn parse_remotes(text: Option<&str>) -> RemotesFile {
    let Some(raw) = text else {
        return RemotesFile::default();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return RemotesFile::default();
    };
    let Some(obj) = val.as_object() else {
        return RemotesFile::default();
    };
    let remotes: Vec<StoredRemote> = obj
        .get("remotes")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let r: StoredRemote = serde_json::from_value(item.clone()).ok()?;
                    if r.id.is_empty()
                        || !r.origin.starts_with("https://")
                        || r.sealed_token.is_empty()
                    {
                        return None;
                    }
                    Some(r)
                })
                .collect()
        })
        .unwrap_or_default();

    let selected = obj
        .get("selected")
        .and_then(|v| v.as_str())
        .filter(|sel| remotes.iter().any(|r| r.id == *sel))
        .unwrap_or(LOCAL_TARGET)
        .to_string();

    RemotesFile { selected, remotes }
}

pub fn read_remotes(data_dir: &Path) -> RemotesFile {
    let path = remotes_path(data_dir);
    let raw = std::fs::read_to_string(path).ok();
    parse_remotes(raw.as_deref())
}

/// Atomically persist `remotes.json` via same-directory temp file + `sync_all` + `rename`.
pub fn write_remotes_atomic(data_dir: &Path, file: &RemotesFile) -> Result<PathBuf, String> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| format!("failed to create data dir for remotes.json: {e}"))?;

    let mut encoded = serde_json::to_string_pretty(file)
        .map_err(|e| format!("failed to serialize remotes.json: {e}"))?;
    encoded.push('\n');

    let final_path = remotes_path(data_dir);
    let seq = ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = data_dir.join(format!("remotes.json.tmp.{}.{}", std::process::id(), seq));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(encoded.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to write temp remotes.json: {err}"));
    }

    if let Err(err) = std::fs::rename(&tmp_path, &final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to rename remotes.json into place: {err}"));
    }

    Ok(final_path)
}

/// Default display label for a remote: first DNS label of its hostname.
pub fn default_remote_label(origin: &str) -> String {
    Url::parse(origin)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .and_then(|h| h.split('.').next().map(str::to_string))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| origin.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_backend_detection_fails_closed() {
        assert!(is_weak_backend("basic_text"));
        assert!(is_weak_backend("BASIC_TEXT"));
        assert!(is_weak_backend("plaintext"));
        assert!(is_weak_backend("none"));
        assert!(is_weak_backend(""));
        assert!(!is_weak_backend("dpapi"));
        assert!(!is_weak_backend("keychain"));
        assert!(!is_weak_backend("secret_service"));
    }

    #[test]
    fn unavailable_sealer_refuses_plaintext_storage() {
        let sealer = UnavailableSealer::new("basic_text");
        assert!(!sealer.available());
        let err = sealer.seal("secret-token").unwrap_err();
        assert!(err.contains("basic_text"));
        assert!(!err.contains("secret-token"));
        assert!(sealer.open("anything").is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn dpapi_sealer_roundtrips_and_changes_ciphertext() {
        let sealer = OsCredentialSealer::new();
        assert!(sealer.available());
        assert_eq!(sealer.backend_name(), "dpapi");

        let plain = "warmstart-remote-device-token-abcdef0123456789";
        let sealed = sealer.seal(plain).expect("dpapi seal");
        assert!(!sealed.contains(plain));
        assert_ne!(sealed, plain);
        let opened = sealer.open(&sealed).expect("dpapi open");
        assert_eq!(opened, plain);

        assert!(sealer.open("not-valid-base64!!!").is_err());
    }

    #[test]
    fn parse_remotes_filters_http_and_invalid_entries() {
        let raw = r#"{
          "selected": "r-http",
          "remotes": [
            {
              "id": "r-ok",
              "label": "Office",
              "origin": "https://office.tail.ts.net:8787",
              "deviceId": "dev-1",
              "sealedToken": "c2VhbGVk",
              "pairedAt": 1700000000000
            },
            {
              "id": "r-http",
              "label": "Insecure",
              "origin": "http://insecure.local:8787",
              "deviceId": "dev-2",
              "sealedToken": "c2VhbGVk",
              "pairedAt": 1700000000000
            }
          ]
        }"#;
        let parsed = parse_remotes(Some(raw));
        assert_eq!(parsed.remotes.len(), 1);
        assert_eq!(parsed.remotes[0].id, "r-ok");
        assert_eq!(parsed.selected, LOCAL_TARGET);
        assert_eq!(
            default_remote_label("https://office.tail.ts.net:8787"),
            "office"
        );
    }

    #[test]
    fn write_remotes_atomic_roundtrips_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-tauri-remotes-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let file = RemotesFile {
            selected: "r1".to_string(),
            remotes: vec![StoredRemote {
                id: "r1".to_string(),
                label: "Desk".to_string(),
                origin: "https://desk.tail.ts.net:8787".to_string(),
                device_id: "d1".to_string(),
                sealed_token: "AAAA".to_string(),
                paired_at: 42,
            }],
        };
        let path = write_remotes_atomic(&dir, &file).expect("write remotes");
        assert_eq!(path, remotes_path(&dir));
        assert_eq!(read_remotes(&dir), file);

        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["remotes.json".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
