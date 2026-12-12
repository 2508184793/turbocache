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
    pub is_admin: bool,
}

#[cfg(windows)]
mod win32 {
    use super::VolumeInfo;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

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
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenSCManagerW(machine: *const u16, database: *const u16, access: u32) -> isize;
        fn OpenServiceW(manager: isize, name: *const u16, access: u32) -> isize;
        fn QueryServiceStatus(service: isize, status: *mut ServiceStatus) -> i32;
        fn CloseServiceHandle(service: isize) -> i32;
    }

    #[repr(C)]
    #[derive(Default)]
    struct ServiceStatus {
        service_type: u32,
        current_state: u32,
        controls_accepted: u32,
        win32_exit_code: u32,
        service_exit_code: u32,
        check_point: u32,
        wait_hint: u32,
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

    pub fn query_volumes(skip_drives: &[String]) -> Vec<VolumeInfo> {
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
            let letter = OsString::from_wide(slice)
                .to_string_lossy()
                .trim_end_matches('\\')
                .to_string();

            // 跳过本服务自己挂载的 WinFsp 盘符，杜绝每秒轮询自重入阻塞！
            if skip_drives.iter().any(|d| d.eq_ignore_ascii_case(&letter)) {
                start = end + 1;
                continue;
            }

            let mut wide_z = slice.to_vec();
            wide_z.push(0);

            let dtype = unsafe { GetDriveTypeW(wide_z.as_ptr()) };
            if dtype != 2 && dtype != 3 && dtype != 4 && dtype != 6 {
                start = end + 1;
                continue;
            }
            let drive_type = match dtype {
                2 => "Removable",
                3 => "Fixed",
                4 => "Network",
                6 => "RAMDisk",
                _ => "Unknown",
            }
            .to_string();

            let mut free_avail = 0u64;
            let mut total = 0u64;
            let mut total_free = 0u64;
            // 映射网络盘（DRIVE_REMOTE=4）在断网时调用 GetDiskFreeSpaceExW 会阻塞 20~60s，跳过同步空间探测
            if dtype != 4 {
                unsafe {
                    GetDiskFreeSpaceExW(
                        wide_z.as_ptr(),
                        &mut free_avail,
                        &mut total,
                        &mut total_free,
                    );
                }
            }

            result.push(VolumeInfo {
                letter,
                drive_type,
                total_bytes: total,
                free_bytes: total_free,
            });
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
        const SC_MANAGER_CONNECT: u32 = 1;
        const SERVICE_QUERY_STATUS: u32 = 4;
        const SERVICE_RUNNING: u32 = 4;
        let name: Vec<u16> = "TurboCacheDrv\0".encode_utf16().collect();
        // Service status and attachment to any particular volume are independent.
        unsafe {
            let manager = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
            if manager == 0 {
                return false;
            }
            let service = OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_STATUS);
            CloseServiceHandle(manager);
            if service == 0 {
                return false;
            }
            let mut status = ServiceStatus::default();
            let queried = QueryServiceStatus(service, &mut status);
            CloseServiceHandle(service);
            queried != 0 && status.current_state == SERVICE_RUNNING
        }
    }
}

pub fn detect_winfsp() -> (bool, Option<String>) {
    let mut candidates: Vec<String> = Vec::new();
    for env_key in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Ok(base) = std::env::var(env_key) {
            if !base.is_empty() {
                candidates.push(format!(r"{base}\WinFsp\bin\winfsp-x64.dll"));
            }
        }
    }
    candidates.push(r"C:\Program Files (x86)\WinFsp\bin\winfsp-x64.dll".to_string());
    candidates.push(r"C:\Program Files\WinFsp\bin\winfsp-x64.dll".to_string());
    for c in candidates {
        if Path::new(&c).exists() {
            return (true, Some(c));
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

pub fn kernel_driver_loaded() -> bool {
    #[cfg(windows)]
    { win32::check_kernel_driver_loaded() }
    #[cfg(not(windows))]
    { false }
}

pub fn gather_memory_budget() -> usize {
    #[cfg(windows)]
    {
        let (_, available, _) = win32::query_memory();
        (available / 32).min(256 << 20) as usize
    }
    #[cfg(not(windows))]
    {
        128 << 20
    }
}

pub fn collect_system_info(
    cpu_busy_percent: f64,
    skip_drives: &[String],
    #[cfg(windows)] takeover_records: &[crate::volume_takeover::TakeoverRecord],
) -> SystemInfo {
    #[cfg(windows)]
    let (total_ram, avail_ram, ram_load) = win32::query_memory();
    #[cfg(not(windows))]
    let (total_ram, avail_ram, ram_load) = (16 * 1024 * 1024 * 1024, 8 * 1024 * 1024 * 1024, 50);

    #[cfg(windows)]
    let mut volumes = win32::query_volumes(skip_drives);
    #[cfg(not(windows))]
    let volumes = {
        let _ = skip_drives;
        Vec::new()
    };

    #[cfg(windows)]
    {
        for rec in takeover_records {
            if !volumes
                .iter()
                .any(|v| v.letter.eq_ignore_ascii_case(&rec.drive_letter))
            {
                volumes.push(crate::volume_takeover::query_taken_over_volume_info(rec));
            }
        }
        volumes.sort_by(|a, b| a.letter.cmp(&b.letter));
    }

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
        kernel_driver_loaded: kernel_driver_loaded(),
        is_admin: crate::volume_takeover::is_elevated(),
    }
}
