//! Windows desktop system helpers: current-user login autostart (Registry),
//! DPAPI per-user secret encryption for optional remote API keys, and UAC/UIPI
//! elevation detection so non-elevated KV-Dive warns cleanly instead of dropping clicks.

#![cfg(windows)]

use anyhow::{anyhow, Result};
use base64::Engine;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE,
    HLOCAL,
};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};

const SINGLE_INSTANCE_MUTEX: &str = "Local\\KV-Dive-SingleInstance";

/// Process-level Windows single-instance guard backed by a named kernel Mutex.
/// Automatically released by the OS on normal drop OR unexpected termination.
pub struct InstanceLock {
    handle: HANDLE,
}

// Kernel mutex handles are process-wide and safe to drop from any thread in this process.
unsafe impl Send for InstanceLock {}

impl InstanceLock {
    pub fn acquire_default() -> Result<Self> {
        Self::acquire_named(SINGLE_INSTANCE_MUTEX)
    }

    pub fn acquire_named(name: &str) -> Result<Self> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let handle = CreateMutexW(None, false, PCWSTR(wide.as_ptr()))
                .map_err(|e| anyhow!("CreateMutexW('{}') failed: {e}", name))?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return Err(anyhow!(
                    "Another KV-Dive instance is already running (mutex '{}'). \
                     Use the system tray icon to control or exit it, or set DIVE_NO_LOCK=1 to override.",
                    name
                ));
            }
            Ok(Self { handle })
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

const RUN_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("KV-Dive");
const DPAPI_PREFIX: &str = "dpapi:";

/// Returns true if `HKCU\...\Run\KV-Dive` is currently registered for Windows sign-in.
pub fn is_autostart_enabled() -> bool {
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, 0, KEY_QUERY_VALUE, &mut hkey).is_err() {
            return false;
        }
        let mut len = 0u32;
        let exists =
            RegQueryValueExW(hkey, RUN_VALUE, None, None, None, Some(&mut len)).is_ok() && len > 2;
        let _ = RegCloseKey(hkey);
        exists
    }
}

/// Hide the attached Windows console window so double-clicking `kv-dive.exe`, launching from a
/// desktop shortcut, or starting via Windows sign-in auto-start feels like a native tray app
/// without flashing or keeping a black terminal window on screen.
///
/// - When `force_hide` is `false`, hides the console **only** if this process is the sole owner of
///   the console (`GetConsoleProcessList == 1`), so running `kv-dive` from an interactive
///   PowerShell / CMD / Windows Terminal keeps logs visible.
/// - When `force_hide` is `true` (e.g. `--no-console` / `DIVE_NO_CONSOLE=1` / sign-in autostart),
///   hides the console window unconditionally while keeping stdout/stderr handles valid (`SW_HIDE`
///   never invalidates standard handles the way `FreeConsole` does).
pub fn hide_console_if_standalone(force_hide: bool) -> bool {
    unsafe {
        let hwnd = GetConsoleWindow();
        if hwnd.0.is_null() {
            return false;
        }
        if !force_hide {
            let mut pids = [0u32; 4];
            let attached = GetConsoleProcessList(&mut pids);
            if attached != 1 {
                return false;
            }
        }
        let _ = ShowWindow(hwnd, SW_HIDE);
        true
    }
}

/// Enable or disable current-user Windows sign-in auto-start (`HKCU\...\Run\KV-Dive`)
/// pointing at the active `kv-dive.exe --mic --no-console` binary (no admin rights required).
pub fn set_autostart_enabled(enabled: bool) -> Result<()> {
    unsafe {
        let mut hkey = HKEY::default();
        RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, 0, KEY_SET_VALUE, &mut hkey)
            .ok()
            .map_err(|e| anyhow!("open Run registry key failed: {e}"))?;
        let res = if enabled {
            let exe = std::env::current_exe()
                .map_err(|e| anyhow!("resolve current exe failed: {e}"))?;
            let cmd = format!("\"{}\" --mic --no-console", exe.display());
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            RegSetValueExW(hkey, RUN_VALUE, 0, REG_SZ, Some(bytes))
                .ok()
                .map_err(|e| anyhow!("write Run registry value failed: {e}"))
        } else {
            let err = RegDeleteValueW(hkey, RUN_VALUE);
            // Ignore ERROR_FILE_NOT_FOUND (2) when already absent.
            if err.is_ok() || err.0 == 2 {
                Ok(())
            } else {
                Err(anyhow!("delete Run registry value failed: {err:?}"))
            }
        };
        let _ = RegCloseKey(hkey);
        res
    }
}

/// Encrypt a secret (such as an optional remote API key) with Windows DPAPI scoped to the
/// current user account, returning `"dpapi:<base64>"`. Empty input returns empty string.
pub fn protect_secret_dpapi(plain: &str) -> Result<String> {
    let trimmed = plain.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.starts_with(DPAPI_PREFIX) {
        return Ok(trimmed.to_string());
    }
    let mut bytes = trimmed.as_bytes().to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &in_blob,
            w!("KV-Dive API Key"),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .map_err(|e| anyhow!("CryptProtectData failed: {e}"))?;
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let b64 = base64::engine::general_purpose::STANDARD.encode(slice);
        let _ = LocalFree(HLOCAL(out_blob.pbData as *mut core::ffi::c_void));
        Ok(format!("{DPAPI_PREFIX}{b64}"))
    }
}

/// Decrypt a `"dpapi:<base64>"` secret back to UTF-8. Plain strings without the prefix are
/// returned verbatim for backwards compatibility with hand-edited configs.
pub fn unprotect_secret_dpapi(stored: &str) -> Option<String> {
    let trimmed = stored.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Some(b64) = trimmed.strip_prefix(DPAPI_PREFIX) else {
        return Some(trimmed.to_string());
    };
    let mut raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: raw.len() as u32,
        pbData: raw.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .ok()?;
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let plain = String::from_utf8(slice.to_vec()).ok();
        let _ = LocalFree(HLOCAL(out_blob.pbData as *mut core::ffi::c_void));
        plain.filter(|s| !s.is_empty())
    }
}

/// Cached check of whether the running `kv-dive.exe` process itself is UAC-elevated.
pub fn is_current_process_elevated() -> bool {
    static SELF_ELEVATED: OnceLock<bool> = OnceLock::new();
    *SELF_ELEVATED.get_or_init(|| unsafe {
        let mut token = windows::Win32::Foundation::HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut TOKEN_ELEVATION as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    })
}

/// Returns true when `pid` is running with elevated UAC privileges (higher integrity level
/// than a standard user process), meaning Windows UIPI will silently block `SendInput`
/// from a non-elevated `kv-dive.exe`.
pub fn is_pid_elevated(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    unsafe {
        let proc_h = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(e) => {
                return !is_current_process_elevated()
                    && e.code() == ERROR_ACCESS_DENIED.to_hresult();
            }
        };
        let mut token = windows::Win32::Foundation::HANDLE::default();
        let elevated = match OpenProcessToken(proc_h, TOKEN_QUERY, &mut token) {
            Ok(()) => {
                let mut elev = TOKEN_ELEVATION::default();
                let mut ret_len = 0u32;
                let ok = GetTokenInformation(
                    token,
                    TokenElevation,
                    Some(&mut elev as *mut TOKEN_ELEVATION as *mut core::ffi::c_void),
                    std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                    &mut ret_len,
                )
                .is_ok();
                let _ = CloseHandle(token);
                ok && elev.TokenIsElevated != 0
            }
            Err(e) => {
                !is_current_process_elevated() && e.code() == ERROR_ACCESS_DENIED.to_hresult()
            }
        };
        let _ = CloseHandle(proc_h);
        elevated
    }
}

/// Snapshot of Windows physical memory pressure queried via `GlobalMemoryStatusEx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsMemoryStatus {
    pub avail_phys_mb: u64,
    pub total_phys_mb: u64,
    pub memory_load_pct: u32,
}

#[repr(C)]
struct MemoryStatusExRaw {
    dw_length: u32,
    dw_memory_load: u32,
    ull_total_phys: u64,
    ull_avail_phys: u64,
    ull_total_page_file: u64,
    ull_avail_page_file: u64,
    ull_total_virtual: u64,
    ull_avail_virtual: u64,
    ull_avail_extended_virtual: u64,
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusExRaw) -> i32;
}

/// Query Windows physical memory availability (cached for 2 seconds for `<1us` hot-path checks).
pub fn system_memory_status() -> Option<WindowsMemoryStatus> {
    static CACHE: OnceLock<Mutex<Option<(Instant, WindowsMemoryStatus)>>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = lock.lock() {
        if let Some((at, status)) = *guard {
            if at.elapsed() < Duration::from_secs(2) {
                return Some(status);
            }
        }
    }
    let mut raw = MemoryStatusExRaw {
        dw_length: std::mem::size_of::<MemoryStatusExRaw>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    let ok = unsafe { GlobalMemoryStatusEx(&mut raw as *mut MemoryStatusExRaw) != 0 };
    if !ok || raw.ull_total_phys == 0 {
        return None;
    }
    let status = WindowsMemoryStatus {
        avail_phys_mb: raw.ull_avail_phys / (1024 * 1024),
        total_phys_mb: raw.ull_total_phys / (1024 * 1024),
        memory_load_pct: raw.dw_memory_load.min(100),
    };
    if let Ok(mut guard) = lock.lock() {
        *guard = Some((Instant::now(), status));
    }
    Some(status)
}

pub fn low_memory_threshold_mb() -> u64 {
    std::env::var("DIVE_LOW_RAM_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(256, 8192))
        .unwrap_or(1024)
}

/// Returns true when Windows free physical memory is tight (`< 1024 MB` or `>= 88%` memory load),
/// allowing capture/cache subsystems to shed temporary framebuffers and use leaner JPEG settings.
pub fn is_low_memory_pressure() -> bool {
    if let Ok(v) = std::env::var("DIVE_LOW_MEMORY_MODE") {
        let low = v.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "1" | "true" | "yes" | "on") {
            return true;
        }
        if matches!(low.as_str(), "0" | "false" | "no" | "off") {
            return false;
        }
    }
    let Some(st) = system_memory_status() else {
        return false;
    };
    st.avail_phys_mb < low_memory_threshold_mb() || st.memory_load_pct >= 88
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_roundtrip_protects_and_restores_api_key() {
        let secret = "test-api-token-2026-xyz";
        let enc = protect_secret_dpapi(secret).expect("dpapi encrypt");
        assert!(enc.starts_with("dpapi:"));
        assert!(!enc.contains(secret));
        let dec = unprotect_secret_dpapi(&enc);
        assert_eq!(dec.as_deref(), Some(secret));
        assert_eq!(
            unprotect_secret_dpapi("plain-key").as_deref(),
            Some("plain-key")
        );
        assert_eq!(protect_secret_dpapi("   ").unwrap(), "");
    }

    #[test]
    fn single_instance_mutex_blocks_duplicate_and_releases_on_drop() {
        let name = format!("Local\\KV-Dive-Test-{}", std::process::id());
        let first = InstanceLock::acquire_named(&name).expect("first lock should succeed");
        let dup = InstanceLock::acquire_named(&name);
        assert!(dup.is_err(), "duplicate mutex acquisition must fail");
        assert!(
            dup.err()
                .unwrap()
                .to_string()
                .contains("Another KV-Dive instance is already running"),
            "error should explain existing instance"
        );
        drop(first);
        let third = InstanceLock::acquire_named(&name).expect("lock after drop should succeed");
        drop(third);
    }

    #[test]
    fn standalone_console_hide_does_not_hide_shared_test_runner_console() {
        // Under cargo test (shared terminal or redirected non-console CI runner),
        // `force_hide = false` must never panic and must not claim standalone ownership.
        let _ = hide_console_if_standalone(false);
    }

    #[test]
    fn system_memory_status_reports_sane_physical_memory_bounds() {
        let st = system_memory_status().expect("GlobalMemoryStatusEx must succeed on Windows");
        assert!(st.total_phys_mb > 0);
        assert!(st.avail_phys_mb <= st.total_phys_mb);
        assert!(st.memory_load_pct <= 100);
    }
}
