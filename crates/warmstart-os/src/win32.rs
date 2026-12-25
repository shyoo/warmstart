//! Minimal Win32 `kernel32.dll` FFI bindings for `warmstart-os`.
//!
//! Zero external crate dependencies: keeps `Cargo.lock` completely untouched.

use std::ffi::{c_void, OsStr};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;

pub(crate) const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
pub(crate) const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
pub(crate) const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
pub(crate) const ERROR_ACCESS_DENIED: u32 = 5;
pub(crate) const ERROR_INVALID_PARAMETER: u32 = 87;
pub(crate) const STILL_ACTIVE: u32 = 259;

/// 100-nanosecond intervals between 1601-01-01 (Win32 FILETIME epoch) and 1970-01-01 (Unix epoch).
pub(crate) const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FileTime {
    pub(crate) low: u32,
    pub(crate) high: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct ProcessEntry32W {
    pub(crate) dw_size: u32,
    pub(crate) cnt_usage: u32,
    pub(crate) th32_process_id: u32,
    pub(crate) th32_default_heap_id: usize,
    pub(crate) th32_module_id: u32,
    pub(crate) cnt_threads: u32,
    pub(crate) th32_parent_process_id: u32,
    pub(crate) pc_pri_class_base: i32,
    pub(crate) dw_flags: u32,
    pub(crate) sz_exe_file: [u16; 260],
}

impl Default for ProcessEntry32W {
    fn default() -> Self {
        Self {
            dw_size: size_of::<Self>() as u32,
            cnt_usage: 0,
            th32_process_id: 0,
            th32_default_heap_id: 0,
            th32_module_id: 0,
            cnt_threads: 0,
            th32_parent_process_id: 0,
            pc_pri_class_base: 0,
            dw_flags: 0,
            sz_exe_file: [0; 260],
        }
    }
}

#[link(name = "kernel32")]
extern "system" {
    pub(crate) fn GetLastError() -> u32;
    pub(crate) fn CloseHandle(h_object: *mut c_void) -> i32;
    pub(crate) fn GetVolumePathNameW(
        lpsz_file_name: *const u16,
        lpsz_volume_path_name: *mut u16,
        cch_buffer_length: u32,
    ) -> i32;
    pub(crate) fn GetVolumeInformationW(
        lp_root_path_name: *const u16,
        lp_volume_name_buffer: *mut u16,
        n_volume_name_size: u32,
        lp_volume_serial_number: *mut u32,
        lp_maximum_component_length: *mut u32,
        lp_file_system_flags: *mut u32,
        lp_file_system_name_buffer: *mut u16,
        n_file_system_name_size: u32,
    ) -> i32;
    pub(crate) fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
    pub(crate) fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
    pub(crate) fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
    pub(crate) fn OpenProcess(
        dw_desired_access: u32,
        b_inherit_handle: i32,
        dw_process_id: u32,
    ) -> *mut c_void;
    pub(crate) fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
    pub(crate) fn GetProcessTimes(
        h_process: *mut c_void,
        lp_creation_time: *mut FileTime,
        lp_exit_time: *mut FileTime,
        lp_kernel_time: *mut FileTime,
        lp_user_time: *mut FileTime,
    ) -> i32;
    pub(crate) fn QueryFullProcessImageNameW(
        h_process: *mut c_void,
        dw_flags: u32,
        lp_exe_name: *mut u16,
        lpdw_size: *mut u32,
    ) -> i32;
}

/// RAII wrapper ensuring Win32 handles are closed on every return path.
pub(crate) struct HandleGuard(*mut c_void);

impl HandleGuard {
    pub(crate) fn from_raw(handle: *mut c_void) -> Option<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }

    pub(crate) fn as_raw(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub(crate) fn encode_wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

pub(crate) fn decode_wide_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

pub(crate) fn filetime_to_100ns(ft: FileTime) -> u64 {
    ((ft.high as u64) << 32) | (ft.low as u64)
}

pub(crate) fn filetime_to_unix_ms(ft: FileTime) -> Option<i64> {
    let ticks = filetime_to_100ns(ft);
    if ticks < WINDOWS_TO_UNIX_EPOCH_100NS {
        return None;
    }
    let ms = (ticks - WINDOWS_TO_UNIX_EPOCH_100NS) / 10_000;
    i64::try_from(ms).ok()
}

pub(crate) fn query_process_image_name(handle: *mut c_void) -> Option<String> {
    let mut capacity: usize = 512;
    loop {
        let mut buf = vec![0u16; capacity];
        let mut size = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) };
        if ok != 0 {
            let s = String::from_utf16_lossy(&buf[..size as usize]);
            return if s.is_empty() { None } else { Some(s) };
        }
        let err = unsafe { GetLastError() };
        // ERROR_INSUFFICIENT_BUFFER = 122
        if err == 122 && capacity < 32_768 {
            capacity *= 2;
            continue;
        }
        return None;
    }
}

pub(crate) fn query_process_times(handle: *mut c_void) -> Option<(FileTime, FileTime, FileTime)> {
    let mut creation = FileTime::default();
    let mut exit = FileTime::default();
    let mut kernel = FileTime::default();
    let mut user = FileTime::default();
    let ok =
        unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        None
    } else {
        Some((creation, kernel, user))
    }
}

pub(crate) fn query_volume_info(path: &OsStr) -> Result<(String, String, u32), u32> {
    let wide_path = encode_wide(path);
    let mut root_buf = vec![0u16; 1024];
    let root_ok = unsafe {
        GetVolumePathNameW(
            wide_path.as_ptr(),
            root_buf.as_mut_ptr(),
            root_buf.len() as u32,
        )
    };
    let mut root = if root_ok != 0 {
        decode_wide_nul(&root_buf)
    } else {
        extract_win32_root(&path.to_string_lossy())
    };
    if root.is_empty() {
        return Err(unsafe { GetLastError() });
    }
    if !root.ends_with('\\') {
        root.push('\\');
    }

    let wide_root = encode_wide(OsStr::new(&root));
    let mut vol_name = vec![0u16; 261];
    let mut fs_name = vec![0u16; 261];
    let mut serial: u32 = 0;
    let mut max_comp: u32 = 0;
    let mut flags: u32 = 0;
    let ok = unsafe {
        GetVolumeInformationW(
            wide_root.as_ptr(),
            vol_name.as_mut_ptr(),
            vol_name.len() as u32,
            &mut serial,
            &mut max_comp,
            &mut flags,
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(unsafe { GetLastError() });
    }
    Ok((root, decode_wide_nul(&fs_name), flags))
}

fn extract_win32_root(raw: &str) -> String {
    let s = raw.replace('/', "\\");
    let stripped = if let Some(rest) = s
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| s.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    };

    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return format!("{}:\\", (bytes[0] as char).to_ascii_uppercase());
    }
    if let Some(unc) = stripped.strip_prefix(r"\\") {
        let mut parts = unc.split('\\').filter(|p| !p.is_empty());
        if let (Some(server), Some(share)) = (parts.next(), parts.next()) {
            return format!(r"\\{server}\{share}\");
        }
    }
    String::new()
}

/// Snapshot `(pid, ppid, exe_name)` for all processes via Toolhelp32.
pub(crate) fn snapshot_process_entries() -> Result<Vec<(u32, u32, String)>, u32> {
    let raw_snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    let Some(snap) = HandleGuard::from_raw(raw_snap) else {
        return Err(unsafe { GetLastError() });
    };

    let mut entry: ProcessEntry32W = unsafe { zeroed() };
    entry.dw_size = size_of::<ProcessEntry32W>() as u32;

    let mut out = Vec::new();
    let mut ok = unsafe { Process32FirstW(snap.as_raw(), &mut entry) };
    while ok != 0 {
        let name = decode_wide_nul(&entry.sz_exe_file);
        out.push((entry.th32_process_id, entry.th32_parent_process_id, name));
        entry.sz_exe_file = [0; 260];
        ok = unsafe { Process32NextW(snap.as_raw(), &mut entry) };
    }
    Ok(out)
}
