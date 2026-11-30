use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub letter: String,
    pub drive_type: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemInfo {
    pub total_ram_bytes: u64,
    pub available_ram_bytes: u64,
    pub ram_load_percent: u32,
    pub cpu_busy_percent: f64,
    pub system_idle: bool,
    pub volumes: Vec<VolumeInfo>,
    pub winfsp_installed: bool,
    pub winfsp_dll_path: Option<String>,
    pub kernel_driver_loaded: bool,
}

#[cfg(windows)]
mod win32 {
    use super::VolumeInfo;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    #[repr(C)]
    #[allow(non_snake_case)]
    struct MEMORYSTATUSEX {
        dwLength: u32,
        dwMemoryLoad: u32,
        ullTotalPhys: u64,
        ullAvailPhys: u64,
        ullTotalPageFile: u64,
        ullAvailPageFile: u64,
        ullTotalVirtual: u64,
        ullAvailVirtual: u64,
        ullAvailExtendedVirtual: u64,
    }

    #[repr(C)]
    #[allow(non_snake_case)]
    #[derive(Clone, Copy, Default)]
    pub struct FILETIME {
        pub dwLowDateTime: u32,
        pub dwHighDateTime: u32,
    }

    impl FILETIME {
        pub fn as_u64(self) -> u64 {
            ((self.dwHighDateTime as u64) << 32) | (self.dwLowDateTime as u64)
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(lpBuffer: *mut MEMORYSTATUSEX) -> i32;
        fn GetLogicalDriveStringsW(nBufferLength: u32, lpBuffer: *mut u16) -> u32;
        fn GetDriveTypeW(lpRootPathName: *const u16) -> u32;
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
        fn GetSystemTimes(
            lpIdleTime: *mut FILETIME,
            lpKernelTime: *mut FILETIME,
            lpUserTime: *mut FILETIME,
        ) -> i32;
        fn CreateFileW(
            lpFileName: *const u16,
            dwDesiredAccess: u32,
            dwShareMode: u32,
            lpSecurityAttributes: *const std::ffi::c_void,
            dwCreationDisposition: u32,
            dwFlagsAndAttributes: u32,
            hTemplateFile: *mut std::ffi::c_void,
        ) -> isize;
        fn CloseHandle(hObject: isize) -> i32;
    }

    pub fn query_memory() -> (u64, u64, u32) {
        let mut ms = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            dwMemoryLoad: 0,
            ullTotalPhys: 0,
            ullAvailPhys: 0,
            ullTotalPageFile: 0,
            ullAvailPageFile: 0,
            ullTotalVirtual: 0,
            ullAvailVirtual: 0,
            ullAvailExtendedVirtual: 0,
        };
        unsafe {
            if GlobalMemoryStatusEx(&mut ms) != 0 {
                return (ms.ullTotalPhys, ms.ullAvailPhys, ms.dwMemoryLoad);
            }
        }
        (0, 0, 0)
    }

    pub fn query_volumes() -> Vec<VolumeInfo> {
        let mut buf = vec![0u16; 512];
        let len = unsafe { GetLogicalDriveStringsW(buf.len() as u32, buf.as_mut_ptr()) } as usize;
        let mut result = Vec::new();
        if len == 0 || len > buf.len() {
            return result;
        }

        let mut start = 0;
        while start < len {
            let end = buf[start..len]
                .iter()
                .position(|&c| c == 0)
                .map(|p| start + p)
                .unwrap_or(len);
            if end == start {
                break;
            }
            let slice = &buf[start..end];
            let mut wide_z = slice.to_vec();
            wide_z.push(0);

            let dtype = unsafe { GetDriveTypeW(wide_z.as_ptr()) };
            let drive_type = match dtype {
                2 => "Removable",
                3 => "Fixed",
                4 => "Network",
                5 => "CDROM",
                6 => "RAMDisk",
                _ => "Unknown",
            }
            .to_string();

            let mut free_avail = 0u64;
            let mut total = 0u64;
            let mut total_free = 0u64;
            unsafe {
                GetDiskFreeSpaceExW(
                    wide_z.as_ptr(),
                    &mut free_avail,
                    &mut total,
                    &mut total_free,
                );
            }

            let letter = OsString::from_wide(slice)
                .to_string_lossy()
                .trim_end_matches('\\')
                .to_string();

            if dtype == 2 || dtype == 3 || dtype == 4 || dtype == 6 {
                result.push(VolumeInfo {
                    letter,
                    drive_type,
                    total_bytes: total,
                    free_bytes: total_free,
                });
            }
            start = end + 1;
        }
        result
    }

    pub fn query_cpu_times() -> Option<(u64, u64, u64)> {
        let mut idle = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        if ok != 0 {
            Some((idle.as_u64(), kernel.as_u64(), user.as_u64()))
        } else {
            None
        }
    }

    pub fn check_kernel_driver_loaded() -> bool {
        let wide: Vec<u16> = std::ffi::OsStr::new(r"\\.\TurboCacheCtrl")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        const OPEN_EXISTING: u32 = 3;
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                3,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle != -1 && handle != 0 {
            unsafe {
                CloseHandle(handle);
            }
            true
        } else {
            false
        }
    }
}

pub fn detect_winfsp() -> (bool, Option<String>) {
    let candidates = [
        r"C:\Program Files (x86)\WinFsp\bin\winfsp-x64.dll",
        r"C:\Program Files\WinFsp\bin\winfsp-x64.dll",
    ];
    for c in candidates {
        if Path::new(c).exists() {
            return (true, Some(c.to_string()));
        }
    }
    (false, None)
}

#[derive(Default)]
pub struct CpuIdleMonitor {
    last: Option<(u64, u64, u64)>,
    last_busy: f64,
}

impl CpuIdleMonitor {
    pub fn sample_busy_percent(&mut self) -> f64 {
        #[cfg(windows)]
        {
            if let Some(cur) = win32::query_cpu_times() {
                if let Some(prev) = self.last {
                    let d_idle = cur.0.saturating_sub(prev.0);
                    let d_kernel = cur.1.saturating_sub(prev.1);
                    let d_user = cur.2.saturating_sub(prev.2);
                    let total = d_kernel.saturating_add(d_user);
                    if total > 0 {
                        let busy = total.saturating_sub(d_idle) as f64 / total as f64 * 100.0;
                        self.last_busy = (busy * 10.0).round() / 10.0;
                    }
                }
                self.last = Some(cur);
            }
        }
        self.last_busy
    }
}

pub fn collect_system_info(cpu_busy_percent: f64) -> SystemInfo {
    #[cfg(windows)]
    let (total_ram, avail_ram, ram_load) = win32::query_memory();
    #[cfg(not(windows))]
    let (total_ram, avail_ram, ram_load) = (16 * 1024 * 1024 * 1024, 8 * 1024 * 1024 * 1024, 50);

    #[cfg(windows)]
    let volumes = win32::query_volumes();
    #[cfg(not(windows))]
    let volumes = Vec::new();

    #[cfg(windows)]
    let kernel_driver_loaded = win32::check_kernel_driver_loaded();
    #[cfg(not(windows))]
    let kernel_driver_loaded = false;

    let (winfsp_installed, winfsp_dll_path) = detect_winfsp();

    SystemInfo {
        total_ram_bytes: total_ram,
        available_ram_bytes: avail_ram,
        ram_load_percent: ram_load,
        cpu_busy_percent,
        system_idle: cpu_busy_percent < 20.0,
        volumes,
        winfsp_installed,
        winfsp_dll_path,
        kernel_driver_loaded,
    }
}
