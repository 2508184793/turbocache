use super::ffi::*;
use std::ffi::{c_void, OsStr, OsString};
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::ptr::null_mut;

/// 将管理员提权进程挂载的 WinFsp 盘符同步发布到普通用户资源管理器（explorer.exe）会话，
/// 通过 explorer.exe 的真实非提权令牌调用 DefineDosDeviceW 更新内核 DriveMap，
/// 彻底解决 UAC 令牌隔离导致“此电脑（非提权资源管理器）”看不到原盘符或提示“不可用”的问题。
pub(crate) struct CrossSessionDriveLink {
    drive_colon: String,
    target_device: String,
    explorer_defined: bool,
    explorer_token: isize,
    global_link_handle: isize,
}

impl CrossSessionDriveLink {
    fn token_auth_luid(token: isize) -> Option<u64> {
        const TOKEN_STATISTICS: u32 = 10;
        let mut buf = [0u64; 16];
        let mut ret_len: u32 = 0;
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_STATISTICS,
                buf.as_mut_ptr().cast(),
                std::mem::size_of_val(&buf) as u32,
                &mut ret_len,
            )
        };
        if ok != 0 {
            Some(buf[1])
        } else {
            None
        }
    }

    fn current_auth_luid() -> Option<u64> {
        const TOKEN_QUERY: u32 = 0x0008;
        let mut tok: isize = 0;
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) } == 0 {
            return None;
        }
        let luid = Self::token_auth_luid(tok);
        unsafe { CloseHandle(tok) };
        luid
    }

    fn find_explorer_pid() -> Option<u32> {
        unsafe {
            let shell_hwnd = GetShellWindow();
            if shell_hwnd != 0 {
                let mut pid: u32 = 0;
                GetWindowThreadProcessId(shell_hwnd, &mut pid);
                if pid != 0 {
                    return Some(pid);
                }
            }

            const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
            let mut cur_sess: u32 = 0;
            let has_sess = ProcessIdToSessionId(GetCurrentProcessId(), &mut cur_sess) != 0;

            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == 0 || snap == -1 {
                return None;
            }
            let mut pe: ProcessEntry32W = std::mem::zeroed();
            pe.dw_size = size_of::<ProcessEntry32W>() as u32;
            let mut fallback_pid = None;
            let mut found_pid = None;
            if Process32FirstW(snap, &mut pe) != 0 {
                loop {
                    let len = pe.sz_exe_file.iter().position(|&c| c == 0).unwrap_or(260);
                    let name = OsString::from_wide(&pe.sz_exe_file[..len])
                        .to_string_lossy()
                        .into_owned();
                    if name.eq_ignore_ascii_case("explorer.exe") {
                        if fallback_pid.is_none() {
                            fallback_pid = Some(pe.th32_process_id);
                        }
                        if has_sess {
                            let mut s: u32 = 0;
                            if ProcessIdToSessionId(pe.th32_process_id, &mut s) != 0
                                && s == cur_sess
                            {
                                found_pid = Some(pe.th32_process_id);
                                break;
                            }
                        } else {
                            found_pid = Some(pe.th32_process_id);
                            break;
                        }
                    }
                    if Process32NextW(snap, &mut pe) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
            found_pid.or(fallback_pid)
        }
    }

    fn capture_explorer_impersonation_token() -> Option<(u32, isize, Option<u64>, Option<u64>)> {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const TOKEN_DUPLICATE: u32 = 0x0002;
        const TOKEN_QUERY: u32 = 0x0008;
        const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
        const SECURITY_IMPERSONATION: u32 = 2;
        const TOKEN_IMPERSONATION: u32 = 2;

        unsafe {
            let Some(pid) = Self::find_explorer_pid() else {
                crate::log_util::log_info("[CrossSession] 未找到 explorer.exe 进程");
                return None;
            };
            let h_proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h_proc == 0 {
                let err = GetLastError();
                crate::log_util::log_info(&format!(
                    "[CrossSession] OpenProcess(explorer pid={pid}) 失败 err={err}"
                ));
                return None;
            }
            let mut h_tok: isize = 0;
            let ok_tok = OpenProcessToken(h_proc, TOKEN_DUPLICATE | TOKEN_QUERY, &mut h_tok);
            CloseHandle(h_proc);
            if ok_tok == 0 || h_tok == 0 {
                let err = GetLastError();
                crate::log_util::log_info(&format!(
                    "[CrossSession] OpenProcessToken(explorer pid={pid}) 失败 err={err}"
                ));
                return None;
            }

            let cur_luid = Self::current_auth_luid();
            let exp_luid = Self::token_auth_luid(h_tok);
            if cur_luid.is_some() && cur_luid == exp_luid {
                CloseHandle(h_tok);
                crate::log_util::log_info(&format!(
                    "[CrossSession] 与 explorer(pid={pid}) 同一登录会话 LUID={:?}，跳过跨会话映射",
                    cur_luid
                ));
                return None;
            }

            let mut imp_tok: isize = 0;
            let ok_dup = DuplicateTokenEx(
                h_tok,
                MAXIMUM_ALLOWED,
                null_mut(),
                SECURITY_IMPERSONATION,
                TOKEN_IMPERSONATION,
                &mut imp_tok,
            );
            CloseHandle(h_tok);
            if ok_dup == 0 || imp_tok == 0 {
                let err = GetLastError();
                crate::log_util::log_info(&format!(
                    "[CrossSession] DuplicateTokenEx(explorer pid={pid}) 失败 err={err}"
                ));
                return None;
            }
            Some((pid, imp_tok, cur_luid, exp_luid))
        }
    }

    /// 在独立短生命周期线程中执行令牌冒充与 DefineDosDeviceW，确保即使 RevertToSelf 失败也绝不污染主/工作线程
    fn run_define_with_token(imp_tok: isize, drive_colon: &str, target_device: &str, remove: bool) -> (bool, u32) {
        const DDD_RAW_TARGET_PATH: u32 = 0x0000_0001;
        const DDD_REMOVE_DEFINITION: u32 = 0x0000_0002;
        const DDD_EXACT_MATCH_ON_REMOVE: u32 = 0x0000_0004;
        const DDD_NO_BROADCAST_SYSTEM: u32 = 0x0000_0008;

        let drv = drive_colon.to_string();
        let tgt = target_device.to_string();
        std::thread::spawn(move || unsafe {
            let ok_imp = ImpersonateLoggedOnUser(imp_tok);
            if ok_imp == 0 {
                return (false, GetLastError());
            }
            let drv_w: Vec<u16> = OsStr::new(&drv).encode_wide().chain(Some(0)).collect();
            let tgt_w: Vec<u16> = OsStr::new(&tgt).encode_wide().chain(Some(0)).collect();
            let flags = if remove {
                DDD_RAW_TARGET_PATH
                    | DDD_REMOVE_DEFINITION
                    | DDD_EXACT_MATCH_ON_REMOVE
                    | DDD_NO_BROADCAST_SYSTEM
            } else {
                DDD_RAW_TARGET_PATH | DDD_NO_BROADCAST_SYSTEM
            };
            let defined = DefineDosDeviceW(flags, drv_w.as_ptr(), tgt_w.as_ptr()) != 0;
            let ddd_err = if defined { 0 } else { GetLastError() };
            if RevertToSelf() == 0 {
                crate::log_util::log_info(&format!(
                    "[CrossSession] RevertToSelf 失败 err={}（隔离线程退出自动回收）",
                    GetLastError()
                ));
            }
            (defined, ddd_err)
        })
        .join()
        .unwrap_or((false, 0))
    }

    fn define_in_explorer_session(
        drive_colon: &str,
        target_device: &str,
        remove: bool,
        saved_token: Option<isize>,
    ) -> (bool, isize) {
        if let Some(tok) = saved_token.filter(|&t| t != 0) {
            let (defined, ddd_err) = Self::run_define_with_token(tok, drive_colon, target_device, remove);
            crate::log_util::log_info(&format!(
                "[CrossSession] saved_token remove={remove} {drive_colon} -> {target_device}: ok={defined} err={ddd_err}"
            ));
            return (defined, tok);
        }
        let Some((pid, imp_tok, cur_luid, exp_luid)) = Self::capture_explorer_impersonation_token() else {
            return (false, 0);
        };
        let (defined, ddd_err) = Self::run_define_with_token(imp_tok, drive_colon, target_device, remove);
        crate::log_util::log_info(&format!(
            "[CrossSession] explorer(pid={pid}) remove={remove} {drive_colon} -> {target_device}: ok={defined} err={ddd_err} (cur_luid={:?} exp_luid={:?})",
            cur_luid, exp_luid
        ));
        if defined && !remove {
            (true, imp_tok)
        } else {
            unsafe { CloseHandle(imp_tok) };
            (defined, 0)
        }
    }

    fn create_global_symlink(drive_colon: &str, target_device: &str) -> isize {
        const SYMBOLIC_LINK_ALL_ACCESS: u32 = 0x000F_0001;
        const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
        const SDDL_REVISION_1: u32 = 1;

        let link_name_str = format!(r"\GLOBAL??\{drive_colon}");
        let mut link_name_w: Vec<u16> = OsStr::new(&link_name_str).encode_wide().collect();
        let mut target_w: Vec<u16> = OsStr::new(target_device).encode_wide().collect();
        let sddl_w: Vec<u16> = OsStr::new("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;WD)")
            .encode_wide()
            .chain(Some(0))
            .collect();

        let mut sd_ptr: *mut c_void = null_mut();
        let sd_ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd_ptr,
                null_mut(),
            )
        };

        let mut us_name = UnicodeString {
            length: (link_name_w.len() * 2) as u16,
            maximum_length: (link_name_w.len() * 2) as u16,
            buffer: link_name_w.as_mut_ptr(),
        };
        let mut us_target = UnicodeString {
            length: (target_w.len() * 2) as u16,
            maximum_length: (target_w.len() * 2) as u16,
            buffer: target_w.as_mut_ptr(),
        };
        let mut oa = ObjectAttributes {
            length: size_of::<ObjectAttributes>() as u32,
            root_directory: 0,
            object_name: &mut us_name,
            attributes: OBJ_CASE_INSENSITIVE,
            security_descriptor: if sd_ok != 0 { sd_ptr } else { null_mut() },
            security_quality_of_service: null_mut(),
        };
        let mut handle: isize = 0;
        let st = unsafe {
            NtCreateSymbolicLinkObject(
                &mut handle,
                SYMBOLIC_LINK_ALL_ACCESS,
                &mut oa,
                &mut us_target,
            )
        };
        if !sd_ptr.is_null() {
            unsafe {
                LocalFree(sd_ptr);
            }
        }
        crate::log_util::log_info(&format!(
            "[CrossSession] NtCreateSymbolicLinkObject({link_name_str} -> {target_device}) status=0x{:08X} handle={handle}",
            st as u32
        ));
        if st == STATUS_SUCCESS {
            handle
        } else {
            0
        }
    }

    pub fn publish(mount_point: &str) -> Option<Self> {
        let trimmed = mount_point.trim();
        let bytes = trimmed.as_bytes();
        if bytes.len() != 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
            return None;
        }
        let drive_colon = format!("{}:", (bytes[0] as char).to_ascii_uppercase());
        let drive_wide: Vec<u16> = OsStr::new(&drive_colon).encode_wide().chain(Some(0)).collect();
        let mut target_buf = [0u16; 512];
        let n = unsafe {
            QueryDosDeviceW(
                drive_wide.as_ptr(),
                target_buf.as_mut_ptr(),
                target_buf.len() as u32,
            )
        };
        if n == 0 {
            let err = unsafe { GetLastError() };
            crate::log_util::log_info(&format!(
                "[CrossSession] QueryDosDeviceW({drive_colon}) 失败 err={err}"
            ));
            return None;
        }
        let len = target_buf.iter().position(|&c| c == 0).unwrap_or(n as usize);
        let target_device = OsString::from_wide(&target_buf[..len])
            .to_string_lossy()
            .into_owned();
        if target_device.is_empty() {
            return None;
        }
        crate::log_util::log_info(&format!(
            "[CrossSession] 检测到 WinFsp 盘符 {drive_colon} -> {target_device} (is_admin={})",
            crate::volume_takeover::is_elevated()
        ));

        let (explorer_defined, explorer_token) =
            Self::define_in_explorer_session(&drive_colon, &target_device, false, None);

        let global_link_handle = if !explorer_defined && crate::volume_takeover::is_elevated() {
            Self::create_global_symlink(&drive_colon, &target_device)
        } else {
            0
        };

        if explorer_defined || global_link_handle != 0 {
            Self::broadcast_drive_change(&drive_colon, true);
            Some(Self {
                drive_colon,
                target_device,
                explorer_defined,
                explorer_token,
                global_link_handle,
            })
        } else {
            if explorer_token != 0 {
                unsafe { CloseHandle(explorer_token) };
            }
            None
        }
    }

    fn broadcast_drive_change(drive_colon: &str, arrived: bool) {
        const WM_DEVICECHANGE: u32 = 0x0219;
        const DBT_DEVICEARRIVAL: usize = 0x8000;
        const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;
        const DBT_DEVTYP_VOLUME: u32 = 2;
        const HWND_BROADCAST: isize = 0xFFFF;
        const SMTO_ABORTIFHUNG: u32 = 0x0002;
        const SHCNE_DRIVEADD: i32 = 0x0000_0100;
        const SHCNE_DRIVEREMOVED: i32 = 0x0000_0080;
        const SHCNF_PATHW: u32 = 0x0005;

        let Some(ch) = drive_colon.chars().next() else {
            return;
        };
        let idx = (ch.to_ascii_uppercase() as u32).saturating_sub('A' as u32);
        if idx >= 26 {
            return;
        }
        let dbv = DevBroadcastVolume {
            dbcv_size: size_of::<DevBroadcastVolume>() as u32,
            dbcv_devicetype: DBT_DEVTYP_VOLUME,
            dbcv_reserved: 0,
            dbcv_unitmask: 1u32 << idx,
            dbcv_flags: 0,
        };
        let mut result: usize = 0;
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_DEVICECHANGE,
                if arrived {
                    DBT_DEVICEARRIVAL
                } else {
                    DBT_DEVICEREMOVECOMPLETE
                },
                (&dbv as *const DevBroadcastVolume) as isize,
                SMTO_ABORTIFHUNG,
                400,
                &mut result,
            );
        }
        let root = format!("{drive_colon}\\");
        let root_w: Vec<u16> = OsStr::new(&root).encode_wide().chain(Some(0)).collect();
        unsafe {
            SHChangeNotify(
                if arrived {
                    SHCNE_DRIVEADD
                } else {
                    SHCNE_DRIVEREMOVED
                },
                SHCNF_PATHW,
                root_w.as_ptr().cast(),
                null_mut(),
            );
        }
    }

    pub fn unpublish(&mut self) {
        let mut changed = false;
        if self.explorer_defined {
            let saved = (self.explorer_token != 0).then_some(self.explorer_token);
            let (ok, _) = Self::define_in_explorer_session(&self.drive_colon, &self.target_device, true, saved);
            if !ok && saved.is_some() {
                let _ = Self::define_in_explorer_session(&self.drive_colon, &self.target_device, true, None);
            }
            self.explorer_defined = false;
            changed = true;
        }
        if self.explorer_token != 0 {
            unsafe {
                CloseHandle(self.explorer_token);
            }
            self.explorer_token = 0;
        }
        if self.global_link_handle != 0 {
            unsafe {
                CloseHandle(self.global_link_handle);
            }
            self.global_link_handle = 0;
            changed = true;
        }
        if changed {
            Self::broadcast_drive_change(&self.drive_colon, false);
        }
    }
}

impl Drop for CrossSessionDriveLink {
    fn drop(&mut self) {
        self.unpublish();
    }
}
