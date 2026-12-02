//! Windows 原盘符无缝接管模块（方案 1：免内核驱动签名，通过 WinFsp 直接接管原盘符如 F:）
//!
//! 原理：
//! 1. 获取目标分区（如 `F:\`）的永久 Volume GUID 路径 `\\?\Volume{...}\` 以及卷标、序列号、文件系统名（如 `NTFS`）。
//! 2. 先将接管记录持久化写入 `<data_dir>/takeover_journal.json`（断电/异常崩溃可自愈）。
//! 3. 调用 `DeleteVolumeMountPointW("F:\\")` 释放原盘符（物理分区数据 100% 不动，且继续通过 `\\?\Volume{...}\` 直连读写）。
//! 4. 立即将 WinFsp 缓存文件系统挂载回 `F:`，底层读写走 `\\?\Volume{...}\`，上层所有软件/游戏/快捷方式保持原路径 `F:\...` 访问并享受 L1/L2 加速。
//! 5. 卸载/删除任务/退出软件时，先刷盘并卸载 WinFsp `F:`，再调用 `SetVolumeMountPointW("F:\\", volume_guid)` 无损还原原盘符。

#[cfg(windows)]
mod imp {
    use serde::{Deserialize, Serialize};
    use std::ffi::{c_void, OsStr, OsString};
    use std::io::{self, Write};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::thread;
    use std::time::Duration;

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    const DRIVE_RAMDISK: u32 = 6;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ELEVATION_CLASS: u32 = 20;

    const SHCNE_DRIVEADD: i32 = 0x0000_0100;
    const SHCNE_DRIVEREMOVED: i32 = 0x0000_0080;
    const SHCNF_PATHW: u32 = 0x0005;

    static JOURNAL_LOCK: Mutex<()> = Mutex::new(());

    #[repr(C)]
    struct TokenElevation {
        token_is_elevated: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn CloseHandle(h: isize) -> i32;
        fn GetLastError() -> u32;
        fn GetDriveTypeW(lpRootPathName: *const u16) -> u32;
        fn GetFinalPathNameByHandleW(handle: isize, path: *mut u16, len: u32, flags: u32) -> u32;
        fn GetVolumeNameForVolumeMountPointW(
            lpszVolumeMountPoint: *const u16,
            lpszVolumeName: *mut u16,
            cchBufferLength: u32,
        ) -> i32;
        fn GetVolumeInformationW(
            lpRootPathName: *const u16,
            lpVolumeNameBuffer: *mut u16,
            nVolumeNameSize: u32,
            lpVolumeSerialNumber: *mut u32,
            lpMaximumComponentLength: *mut u32,
            lpFileSystemFlags: *mut u32,
            lpFileSystemNameBuffer: *mut u16,
            nFileSystemNameSize: u32,
        ) -> i32;
        fn DeleteVolumeMountPointW(lpszVolumeMountPoint: *const u16) -> i32;
        fn SetVolumeMountPointW(
            lpszVolumeMountPoint: *const u16,
            lpszVolumeName: *const u16,
        ) -> i32;
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
        fn MoveFileExW(
            lpExistingFileName: *const u16,
            lpNewFileName: *const u16,
            dwFlags: u32,
        ) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(
            process_handle: isize,
            desired_access: u32,
            token_handle: *mut isize,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: isize,
            token_info_class: u32,
            token_info: *mut c_void,
            token_info_len: u32,
            return_len: *mut u32,
        ) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHChangeNotify(
            wEventId: i32,
            uFlags: u32,
            dwItem1: *const c_void,
            dwItem2: *const c_void,
        );
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct TakeoverRecord {
        pub task_id: String,
        /// 规范盘符，如 `"F:"`
        pub drive_letter: String,
        /// 永久 Volume GUID 路径，如 `"\\\\?\\Volume{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}\\"`
        pub volume_guid: String,
        pub volume_label: String,
        pub volume_serial: u32,
        pub fs_name: String,
        pub created_at_sec: u64,
    }

    #[derive(Debug, Default, Serialize, Deserialize)]
    struct TakeoverJournal {
        records: Vec<TakeoverRecord>,
    }

    fn to_wide_z(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    fn from_wide_z(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        OsString::from_wide(&buf[..len])
            .to_string_lossy()
            .into_owned()
    }

    fn normalize_drive(raw: &str) -> Result<(char, String, String), String> {
        let ch = raw
            .trim()
            .chars()
            .next()
            .filter(|c| c.is_ascii_alphabetic())
            .map(|c| c.to_ascii_uppercase())
            .ok_or_else(|| format!("无效的盘符：{raw}"))?;
        Ok((ch, format!("{ch}:"), format!("{ch}:\\")))
    }

    fn path_drive_letter(path: &Path) -> Option<char> {
        let s = path.to_string_lossy();
        let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
        let bytes = trimmed.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            Some((bytes[0] as char).to_ascii_uppercase())
        } else {
            None
        }
    }

    fn system_drive_letter() -> char {
        std::env::var("SystemDrive")
            .ok()
            .and_then(|v| v.chars().next())
            .filter(|c| c.is_ascii_alphabetic())
            .map(|c| c.to_ascii_uppercase())
            .unwrap_or('C')
    }

    /// 检查当前服务进程是否具有管理员权限（UAC 已提权）
    pub fn is_elevated() -> bool {
        unsafe {
            let mut token: isize = 0;
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let mut elev = TokenElevation {
                token_is_elevated: 0,
            };
            let mut ret_len: u32 = 0;
            let ok = GetTokenInformation(
                token,
                TOKEN_ELEVATION_CLASS,
                (&mut elev as *mut TokenElevation).cast(),
                std::mem::size_of::<TokenElevation>() as u32,
                &mut ret_len,
            );
            CloseHandle(token);
            ok != 0 && elev.token_is_elevated != 0
        }
    }

    pub fn query_volume_guid(mount_root: &str) -> Result<String, u32> {
        let wide_root = to_wide_z(mount_root);
        let mut buf = [0u16; 128];
        let ok = unsafe {
            GetVolumeNameForVolumeMountPointW(wide_root.as_ptr(), buf.as_mut_ptr(), buf.len() as u32)
        };
        if ok == 0 {
            Err(unsafe { GetLastError() })
        } else {
            Ok(from_wide_z(&buf))
        }
    }

    fn query_volume_info_checked(root_path: &str) -> Option<(String, u32, String)> {
        let wide_root = to_wide_z(root_path);
        let mut label_buf = [0u16; 128];
        let mut fs_buf = [0u16; 64];
        let mut serial: u32 = 0;
        let mut max_comp: u32 = 0;
        let mut flags: u32 = 0;
        let ok = unsafe {
            GetVolumeInformationW(
                wide_root.as_ptr(),
                label_buf.as_mut_ptr(),
                label_buf.len() as u32,
                &mut serial,
                &mut max_comp,
                &mut flags,
                fs_buf.as_mut_ptr(),
                fs_buf.len() as u32,
            )
        };
        if ok != 0 {
            let label = from_wide_z(&label_buf);
            let fs = from_wide_z(&fs_buf);
            Some((
                if label.is_empty() {
                    "本地磁盘".into()
                } else {
                    label
                },
                serial,
                if fs.is_empty() { "NTFS".into() } else { fs },
            ))
        } else {
            None
        }
    }

    pub fn query_volume_space(root_path: &str) -> Option<(u64, u64)> {
        let wide = to_wide_z(root_path);
        let mut avail = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
        if ok != 0 && total > 0 {
            Some((total, free))
        } else {
            None
        }
    }

    pub fn is_volume_guid_online(volume_guid: &str) -> bool {
        query_volume_space(volume_guid).is_some()
    }

    pub fn is_volume_identity_online(guid: &str, serial: u32) -> bool {
        is_volume_guid_online(guid)
            && query_volume_info_checked(guid).is_some_and(|(_, actual, _)| actual == serial)
    }

    pub fn local_drive_of_path(path: &Path) -> Option<String> {
        path_drive_letter(path).map(|ch| format!("{ch}:"))
    }

    #[derive(Debug, Deserialize, Serialize)]
    struct DeviceBinding {
        guid: String,
        serial: u32,
        #[serde(default)]
        directory: Option<PathBuf>,
    }

    impl DeviceBinding {
        fn matches(&self, guid: &str, serial: u32) -> bool {
            self.guid.eq_ignore_ascii_case(guid) && self.serial == serial
        }

        fn online(&self) -> bool {
            is_volume_identity_online(&self.guid, self.serial)
        }
    }

    fn device_binding_path(data_dir: &Path, task_id: &str, role: &str) -> PathBuf {
        let encoded: String = task_id.as_bytes().iter().map(|byte| format!("{byte:02x}")).collect();
        let role = role.trim_end_matches(':');
        data_dir.join("device-bindings").join(format!("{encoded}-{role}.json"))
    }

    fn load_device_binding(path: &Path) -> io::Result<Option<DeviceBinding>> {
        match std::fs::read(path) {
            Ok(raw) => serde_json::from_slice(&raw).map(Some).map_err(io::Error::from),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn remember_binding(path: &Path, binding: &DeviceBinding) -> Result<(), String> {
        let result = (|| -> io::Result<()> {
            let bytes = serde_json::to_vec(binding)?;
            std::fs::create_dir_all(path.parent().expect("binding directory"))?;
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
            file.write_all(&bytes)?;
            file.sync_all()
        })();
        result.map_err(|e| format!("无法保存原盘身份：{e}"))
    }

    fn require_binding_matches(
        binding: &DeviceBinding, guid: &str, serial: u32, letter: &str,
    ) -> Result<(), String> {
        if binding.matches(guid, serial) {
            Ok(())
        } else {
            Err(format!("{letter} 当前对应另一块磁盘或已重新格式化，请插回原盘；新盘请另建任务"))
        }
    }

    pub fn directory_source(data_dir: &Path, task_id: &str, source: &Path) -> Result<(PathBuf, Option<String>), String> {
        let binding_path = device_binding_path(data_dir, task_id, "directory");
        if let Some(binding) = load_device_binding(&binding_path).map_err(|e| format!("无法读取原盘身份：{e}"))? {
            if !binding.online() {
                return Err("原目录所在的磁盘未连接，请插回原盘".into());
            }
            let directory = binding.directory.ok_or("原目录身份记录缺少路径")?;
            if !directory.is_dir() {
                return Err("原磁盘已连接，但缓存源目录不可访问".into());
            }
            return Ok((directory, Some(binding.guid)));
        }

        let canonical = source.canonicalize().map_err(|e| format!("目标目录不可访问：{e}"))?;
        let canonical_name = canonical.to_string_lossy();
        if canonical_name.starts_with(r"\\?\UNC\") || (canonical_name.starts_with(r"\\") && !canonical_name.starts_with(r"\\?\")) {
            return Ok((source.to_owned(), None));
        }
        if let Some(letter) = path_drive_letter(&canonical) {
            if unsafe { GetDriveTypeW(to_wide_z(&format!("{letter}:\\")).as_ptr()) } == DRIVE_REMOTE {
                return Ok((source.to_owned(), None));
            }
        }

        // FILE_FLAG_BACKUP_SEMANTICS opens a directory handle. VOLUME_NAME_GUID
        // resolves both drive letters and directory junctions to their actual volume.
        let file = std::fs::OpenOptions::new().access_mode(0).custom_flags(0x0200_0000)
            .open(&canonical).map_err(|e| format!("无法打开原目录：{e}"))?;
        let mut wide = vec![0u16; 32768];
        let len = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle() as isize, wide.as_mut_ptr(), wide.len() as u32, 1) } as usize;
        if len == 0 || len >= wide.len() {
            return Err(format!("无法解析目录所在卷：{}", io::Error::last_os_error()));
        }
        let directory = PathBuf::from(OsString::from_wide(&wide[..len]));
        let name = directory.to_string_lossy();
        let end = name.find("}\\").ok_or("目录路径没有卷 GUID")? + 2;
        let guid = name[..end].to_owned();
        let (_, serial, _) = query_volume_info_checked(&guid).ok_or("无法取得目录所在卷的序列号")?;
        let binding = DeviceBinding {
            serial, guid, directory: Some(directory.clone()),
        };
        remember_binding(&binding_path, &binding)?;
        Ok((directory, Some(binding.guid)))
    }

    pub fn flush_volume(guid: &str) -> io::Result<()> {
        let volume = std::fs::OpenOptions::new().read(true).write(true).share_mode(7)
            .open(guid.trim_end_matches('\\'))?;
        volume.sync_all()
    }

    pub fn directory_volume_guid(data_dir: &Path, task_id: &str) -> Option<String> {
        load_device_binding(&device_binding_path(data_dir, task_id, "directory"))
            .ok().flatten().map(|pin| pin.guid)
    }

    pub fn is_directory_volume_online(data_dir: &Path, task_id: &str) -> bool {
        load_device_binding(&device_binding_path(data_dir, task_id, "directory"))
            .is_ok_and(|pin| pin.is_some_and(|binding| binding.online()))
    }

    pub fn bound_volume_guid(data_dir: &Path, task_id: &str, letter: &str) -> Result<String, String> {
        let (_, role, _) = normalize_drive(letter)?;
        let pin = load_device_binding(&device_binding_path(data_dir, task_id, &role))
            .map_err(|e| format!("无法读取原卷身份：{e}"))?
            .ok_or_else(|| format!("{role} 尚未记录原卷身份"))?;
        if !pin.online() {
            return Err(format!("{role} 的原卷未就绪"));
        }
        Ok(pin.guid)
    }

    pub fn is_drive_ready_for_takeover(data_dir: &Path, task_id: &str, drive_letter: &str) -> bool {
        let Ok((_ch, colon, root)) = normalize_drive(drive_letter) else {
            return false;
        };
        let Ok(expected) = load_device_binding(&device_binding_path(data_dir, task_id, &colon)) else {
            return false;
        };
        let prior = find_journal_by_drive(data_dir, &colon);
        if let Ok(guid) = query_volume_guid(&root) {
            let Some((_, serial, _)) = query_volume_info_checked(&root) else { return false; };
            return expected.as_ref().map_or_else(
                || prior.as_ref().map_or(true, |rec| rec.task_id == task_id
                    && rec.volume_guid.eq_ignore_ascii_case(&guid) && rec.volume_serial == serial),
                |pin| pin.matches(&guid, serial),
            );
        }
        prior.is_some_and(|rec| rec.task_id == task_id
            && is_volume_identity_online(&rec.volume_guid, rec.volume_serial)
            && expected.as_ref().map_or(true, |pin| pin.matches(&rec.volume_guid, rec.volume_serial)))
    }

    pub fn verify_native_volume(data_dir: &Path, task_id: &str, drive_letter: &str) -> Result<(), String> {
        let (_, letter, root) = normalize_drive(drive_letter)?;
        let guid = query_volume_guid(&root).map_err(|code| format!("原卷未就绪，Windows 错误 {code}"))?;
        let (_, serial, _) = query_volume_info_checked(&root).ok_or("无法读取原卷序列号")?;
        let path = device_binding_path(data_dir, task_id, &letter);
        if let Some(pin) = load_device_binding(&path).map_err(|e| e.to_string())? {
            require_binding_matches(&pin, &guid, serial, &letter)
        } else {
            if let Some(prior) = find_journal_by_drive(data_dir, &letter) {
                if prior.task_id != task_id || !prior.volume_guid.eq_ignore_ascii_case(&guid) || prior.volume_serial != serial {
                    return Err("当前卷与接管记录不符，请插回原盘".into());
                }
            }
            remember_binding(&path, &DeviceBinding { guid, serial, directory: None })
        }
    }

    fn notify_explorer_drive(mount_root: &str, added: bool) {
        let wide = to_wide_z(mount_root);
        let evt = if added {
            SHCNE_DRIVEADD
        } else {
            SHCNE_DRIVEREMOVED
        };
        unsafe {
            SHChangeNotify(evt, SHCNF_PATHW, wide.as_ptr().cast(), std::ptr::null());
        }
    }

    fn journal_path(data_dir: &Path) -> PathBuf {
        data_dir.join("takeover_journal.json")
    }

    fn load_journal_locked(data_dir: &Path) -> TakeoverJournal {
        let p = journal_path(data_dir);
        std::fs::read_to_string(&p)
            .ok()
            .and_then(|raw| serde_json::from_str::<TakeoverJournal>(&raw).ok())
            .unwrap_or_default()
    }

    fn save_journal_locked(data_dir: &Path, journal: &TakeoverJournal) -> Result<(), String> {
        use std::io::Write;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;

        let _ = std::fs::create_dir_all(data_dir);
        let p = journal_path(data_dir);
        let tmp = data_dir.join("takeover_journal.json.tmp");
        let json = serde_json::to_string_pretty(journal).map_err(|e| e.to_string())?;
        // 严格 sync_all() 刷至物理磁盘后再通过 MOVEFILE_WRITE_THROUGH 原子替换，防止刚解绑原盘符即断电丢失恢复记录！
        {
            let mut f = std::fs::File::create(&tmp)
                .map_err(|e| format!("创建临时接管日志失败: {e}"))?;
            f.write_all(json.as_bytes())
                .map_err(|e| format!("写入接管日志失败: {e}"))?;
            f.sync_all()
                .map_err(|e| format!("同步接管日志至物理盘失败: {e}"))?;
        }
        let tmp_w = to_wide_z(&tmp.to_string_lossy());
        let dst_w = to_wide_z(&p.to_string_lossy());
        let moved = unsafe {
            MoveFileExW(
                tmp_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if moved == 0 {
            let mut f = std::fs::File::create(&p)
                .map_err(|e| format!("保存接管日志失败: {e}"))?;
            f.write_all(json.as_bytes())
                .map_err(|e| format!("保存接管日志失败: {e}"))?;
            f.sync_all()
                .map_err(|e| format!("同步接管日志失败: {e}"))?;
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(())
    }

    fn upsert_journal(data_dir: &Path, rec: &TakeoverRecord) -> Result<(), String> {
        let _g = JOURNAL_LOCK.lock().unwrap();
        let mut j = load_journal_locked(data_dir);
        j.records
            .retain(|r| !r.drive_letter.eq_ignore_ascii_case(&rec.drive_letter));
        j.records.push(rec.clone());
        save_journal_locked(data_dir, &j)
    }

    fn remove_journal_by_drive(data_dir: &Path, drive_letter: &str) {
        let _g = JOURNAL_LOCK.lock().unwrap();
        let mut j = load_journal_locked(data_dir);
        let before = j.records.len();
        j.records
            .retain(|r| !r.drive_letter.eq_ignore_ascii_case(drive_letter));
        if j.records.len() != before {
            let _ = save_journal_locked(data_dir, &j);
        }
    }

    fn find_journal_by_drive(data_dir: &Path, drive_letter: &str) -> Option<TakeoverRecord> {
        let _g = JOURNAL_LOCK.lock().unwrap();
        let j = load_journal_locked(data_dir);
        j.records
            .into_iter()
            .find(|r| r.drive_letter.eq_ignore_ascii_case(drive_letter))
    }

    /// 仅校验硬性安全规则（不需要管理员权限即可提前拦截非法目标，例如系统盘或与 L2 同盘）
    pub fn validate_takeover_hard_rules(
        drive_letter: &str,
        data_dir: &Path,
        l2_path: Option<&Path>,
    ) -> Result<(char, String, String), String> {
        let (ch, colon, root) = normalize_drive(drive_letter)?;

        let sys_drive = system_drive_letter();
        if ch == sys_drive {
            return Err(format!(
                "不允许原位接管 Windows 系统盘 {colon}，请选择非系统盘（如机械硬盘数据/游戏分区）"
            ));
        }

        if let Ok(exe) = std::env::current_exe() {
            if path_drive_letter(&exe) == Some(ch) {
                return Err(format!(
                    "不能原位接管 TurboCache 程序自身所在分区 {colon}，请先将程序移至其他分区"
                ));
            }
        }

        if path_drive_letter(data_dir) == Some(ch) {
            return Err(format!(
                "不能原位接管 TurboCache 数据目录所在分区 {colon}"
            ));
        }

        if let Some(l2) = l2_path {
            if path_drive_letter(l2) == Some(ch) {
                return Err(format!(
                    "L2 二级缓存文件不能放在被接管的原盘 {colon} 上，请将 L2 创建在 SSD 等其他分区"
                ));
            }
        }

        Ok((ch, colon, root))
    }

    /// 校验目标盘符是否允许原位接管（含运行环境与管理员权限检查）
    pub fn validate_takeover_target(
        drive_letter: &str,
        data_dir: &Path,
        l2_path: Option<&Path>,
    ) -> Result<(char, String, String), String> {
        let (ch, colon, root) = validate_takeover_hard_rules(drive_letter, data_dir, l2_path)?;

        if !crate::winfsp_fs::try_init_winfsp() {
            return Err("未检测到 WinFsp 运行时，请先安装 WinFsp 后再使用原盘符接管".into());
        }

        if !is_elevated() {
            return Err(format!(
                "需要管理员权限才能接管原盘符 {colon}（请点击「以管理员重启」或右键以管理员身份运行 TurboCache）"
            ));
        }

        Ok((ch, colon, root))
    }

    /// 安全挂载点回退函数：把物理分区 Volume GUID 重新挂回原盘符（带重试，等待 WinFsp 释放盘符）
    pub fn restore_drive_mount_point(drive_letter: &str, volume_guid: &str) -> Result<(), String> {
        let (_, colon, root) = normalize_drive(drive_letter)?;
        let wide_root = to_wide_z(&root);
        let wide_guid = to_wide_z(volume_guid);

        // 若原盘符已指向同一物理卷，则直接视为已还原
        if let Ok(cur_guid) = query_volume_guid(&root) {
            if cur_guid.eq_ignore_ascii_case(volume_guid) {
                return Ok(());
            }
        }

        let mut last_err = 0u32;
        for attempt in 0..18 {
            let ok = unsafe { SetVolumeMountPointW(wide_root.as_ptr(), wide_guid.as_ptr()) };
            if ok != 0 {
                notify_explorer_drive(&root, true);
                return Ok(());
            }
            last_err = unsafe { GetLastError() };
            // 183 = ERROR_ALREADY_EXISTS, 145 = ERROR_DIR_NOT_EMPTY (WinFsp 正在卸载中)
            if attempt < 17 {
                thread::sleep(Duration::from_millis(80));
            }
        }

        Err(format!(
            "还原原盘符 {colon} 失败（Win32 错误码 {last_err}，卷 GUID: {volume_guid}）。可在磁盘管理中手动为其重新分配盘符 {colon}，数据完全无损。"
        ))
    }

    /// 进程持有该守卫期间，原盘符 `F:` 已从物理卷解绑，交由 WinFsp 接管；
    /// 释放守卫或调用 `restore_now()` 时自动把物理卷还原回 `F:`。
    pub struct VolumeTakeoverGuard {
        data_dir: PathBuf,
        record: TakeoverRecord,
        restored: bool,
    }

    impl VolumeTakeoverGuard {
        pub fn acquire(
            data_dir: &Path,
            task_id: &str,
            drive_letter: &str,
            l2_path: Option<&Path>,
        ) -> Result<Self, String> {
            let (_ch, colon, root) = validate_takeover_target(drive_letter, data_dir, l2_path)?;
            let pin_path = device_binding_path(data_dir, task_id, &colon);
            let pinned = load_device_binding(&pin_path).map_err(|e| format!("无法读取原盘身份：{e}"))?;
            let journal = find_journal_by_drive(data_dir, &colon);
            if pinned.is_none() && journal.is_none() {
                if let Some(path) = l2_path {
                    let child = turbocache_core::l2::L2SsdCache::task_storage_path(path, task_id);
                    let mut wal_path = child.into_os_string();
                    wal_path.push(".dirty.wal");
                    match std::fs::metadata(Path::new(&wal_path)) {
                        Ok(meta) if meta.len() != 0 => return Err("旧任务的 L2 还有待写数据，但缺少原卷身份记录。请先用原版本在原盘上完成恢复".into()),
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("无法检查 L2 写入日志：{e}")),
                    }
                }
            }

            // 检查该盘符当前状态：正常物理卷 vs 上次断电/强杀残留
            let wide_root = to_wide_z(&root);
            let dtype = unsafe { GetDriveTypeW(wide_root.as_ptr()) };

            if matches!(dtype, DRIVE_REMOTE | DRIVE_CDROM | DRIVE_RAMDISK) {
                return Err(format!(
                    "{colon} 不是本地物理磁盘分区（类型为 {dtype}），请改用「指定文件夹加速」模式"
                ));
            }

            let record = match query_volume_guid(&root) {
                Ok(volume_guid) => {
                    if !matches!(dtype, DRIVE_FIXED | DRIVE_REMOVABLE) {
                        return Err(format!("{colon} 不是支持的本地磁盘或移动硬盘分区"));
                    }
                    let (volume_label, volume_serial, fs_name) = query_volume_info_checked(&root)
                        .ok_or_else(|| format!("无法读取 {colon} 的卷序列号"))?;
                    if let Some(pin) = &pinned {
                        require_binding_matches(pin, &volume_guid, volume_serial, &colon)?;
                    } else {
                        if let Some(saved) = &journal {
                            if saved.task_id != task_id || !saved.volume_guid.eq_ignore_ascii_case(&volume_guid)
                                || saved.volume_serial != volume_serial {
                                return Err(format!("{colon} 与上次接管记录不一致，请先插回原盘"));
                            }
                        }
                        remember_binding(&pin_path, &DeviceBinding {
                            guid: volume_guid.clone(), serial: volume_serial, directory: None,
                        })?;
                    }
                    let rec = TakeoverRecord {
                        task_id: task_id.to_string(),
                        drive_letter: colon.clone(),
                        volume_guid,
                        volume_label,
                        volume_serial,
                        fs_name,
                        created_at_sec: crate::state::now_unix_secs(),
                    };

                    // 先落盘日志，再释放盘符，确保任何时刻断电都可自愈
                    upsert_journal(data_dir, &rec)?;

                    let del_ok = unsafe { DeleteVolumeMountPointW(wide_root.as_ptr()) };
                    if del_ok == 0 {
                        let err = unsafe { GetLastError() };
                        crate::log_util::log_info(&format!(
                            "[Takeover] DeleteVolumeMountPointW({root}) 失败 err={err}"
                        ));
                        remove_journal_by_drive(data_dir, &colon);
                        return Err(format!(
                            "释放原盘符 {colon} 失败（Win32 错误码 {err}，请确认已以管理员身份运行）"
                        ));
                    }
                    crate::log_util::log_info(&format!(
                        "[Takeover] 已释放原盘符 {colon} -> guid={} label={} fs={}",
                        rec.volume_guid, rec.volume_label, rec.fs_name
                    ));
                    notify_explorer_drive(&root, false);
                    rec
                }
                Err(_) => {
                    // 盘符当前不存在或已被上次异常退出残留解绑：尝试从接管日志自动自愈恢复
                    let Some(saved) = journal else {
                        return Err(format!(
                            "找不到分区 {colon}，请确认该硬盘已连接且盘符正确"
                        ));
                    };
                    if saved.task_id != task_id {
                        return Err(format!("{colon} 的接管记录属于其他任务"));
                    }
                    // 校验底层 Volume GUID 仍然在线可读
                    if query_volume_space(&saved.volume_guid).is_none() {
                        return Err(format!(
                            "检测到上次接管记录，但物理卷 {} 当前未就绪，请检查硬盘连接",
                            saved.volume_guid
                        ));
                    }
                    let (_, actual_serial, _) = query_volume_info_checked(&saved.volume_guid)
                        .ok_or_else(|| format!("无法读取 {colon} 原卷的序列号"))?;
                    if let Some(pin) = &pinned {
                        require_binding_matches(pin, &saved.volume_guid, actual_serial, &colon)?;
                    } else {
                        if saved.volume_serial != actual_serial {
                            return Err(format!("{colon} 原卷序列号已改变"));
                        }
                        remember_binding(&pin_path, &DeviceBinding {
                            guid: saved.volume_guid.clone(), serial: actual_serial, directory: None,
                        })?;
                    }
                    saved
                }
            };

            Ok(Self {
                data_dir: data_dir.to_path_buf(),
                record,
                restored: false,
            })
        }

        pub fn record(&self) -> &TakeoverRecord {
            &self.record
        }

        pub fn source_root_path(&self) -> PathBuf {
            PathBuf::from(&self.record.volume_guid)
        }

        pub fn restore_now(&mut self) -> Result<(), String> {
            if self.restored {
                return Ok(());
            }
            let res = restore_drive_mount_point(&self.record.drive_letter, &self.record.volume_guid);
            if res.is_ok() {
                remove_journal_by_drive(&self.data_dir, &self.record.drive_letter);
                self.restored = true;
            }
            res
        }

        /// 硬件异常拔出时调用：跳过无效的盘符还原重试，并保留 takeover_journal 供重插自愈
        pub fn mark_detached_keep_journal(&mut self) {
            self.restored = true;
        }
    }

    impl Drop for VolumeTakeoverGuard {
        fn drop(&mut self) {
            if !self.restored {
                let _ = self.restore_now();
            }
        }
    }

    /// 启动时自动检测并还原孤立的接管记录（例如上次任务已删除或强制断电残留）
    pub fn restore_orphan_records(data_dir: &Path, active_drives: &[String]) -> Vec<String> {
        let records = {
            let _g = JOURNAL_LOCK.lock().unwrap();
            load_journal_locked(data_dir).records
        };
        let mut restored_drives = Vec::new();
        for rec in records {
            if active_drives
                .iter()
                .any(|d| d.eq_ignore_ascii_case(&rec.drive_letter))
            {
                continue;
            }
            if restore_drive_mount_point(&rec.drive_letter, &rec.volume_guid).is_ok() {
                remove_journal_by_drive(data_dir, &rec.drive_letter);
                restored_drives.push(rec.drive_letter);
            }
        }
        restored_drives
    }

    /// 供 sysinfo 展示：返回已被接管盘符的底层物理卷容量（直接读 Volume GUID，绝不重入 WinFsp）
    pub fn query_taken_over_volume_info(rec: &TakeoverRecord) -> crate::sysinfo::VolumeInfo {
        let (total, free) = query_volume_space(&rec.volume_guid).unwrap_or((0, 0));
        crate::sysinfo::VolumeInfo {
            letter: rec.drive_letter.clone(),
            drive_type: "Takeover".into(),
            total_bytes: total,
            free_bytes: free,
        }
    }

    #[cfg(test)]
    mod identity_tests {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn temporary_root() -> PathBuf {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "turbocache-volume-binding-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&root).unwrap();
            root
        }

        #[test]
        fn existing_drive_letter_does_not_override_a_different_bound_volume() {
            let data = temporary_root();
            let letter = std::env::var("SystemDrive").unwrap();
            let root = format!("{letter}\\");
            let guid = query_volume_guid(&root).unwrap();
            let (_, serial, _) = query_volume_info_checked(&root).unwrap();
            let different_guid = r"\\?\Volume{00000000-0000-0000-0000-000000000000}\";
            for (id, expected_guid, expected_serial) in [
                ("matches", guid.as_str(), serial),
                ("wrong-volume", different_guid, serial),
                ("reformatted", guid.as_str(), serial.wrapping_add(1)),
            ] {
                remember_binding(&device_binding_path(&data, id, &letter), &DeviceBinding {
                    guid: expected_guid.into(), serial: expected_serial, directory: None,
                }).unwrap();
                assert_eq!(is_drive_ready_for_takeover(&data, id, &letter), id == "matches");
                assert_eq!(verify_native_volume(&data, id, &letter).is_ok(), id == "matches");
            }
            std::fs::remove_dir_all(data).unwrap();
        }

        #[test]
        fn local_directory_keeps_its_guid_path_on_restart() {
            let data = temporary_root();
            let original = data.join("original");
            let replacement = data.join("other");
            std::fs::create_dir(&original).unwrap();
            std::fs::create_dir(&replacement).unwrap();
            std::fs::write(original.join("sample"), b"original").unwrap();
            std::fs::write(replacement.join("sample"), b"other").unwrap();
            let (path, guid) = directory_source(&data, "directory", &original).unwrap();
            assert!(guid.is_some());
            assert!(path.to_string_lossy().starts_with(r"\\?\Volume{"));
            let (reopened, reopened_guid) = directory_source(&data, "directory", &replacement).unwrap();
            assert_eq!(reopened, path);
            assert_eq!(reopened_guid, guid);
            assert_eq!(std::fs::read(reopened.join("sample")).unwrap(), b"original");
            std::fs::remove_dir_all(data).unwrap();
        }
    }
}

#[cfg(windows)]
pub use imp::{
    bound_volume_guid, directory_source, directory_volume_guid, flush_volume, is_directory_volume_online,
    is_drive_ready_for_takeover, is_elevated, is_volume_identity_online,
    local_drive_of_path, query_taken_over_volume_info, restore_orphan_records,
    validate_takeover_hard_rules, verify_native_volume, TakeoverRecord, VolumeTakeoverGuard,
};

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn rejects_system_drive_and_same_drive_l2() {
        let data_dir = Path::new(r"C:\Users\test\AppData\Local\TurboCache");
        // 系统盘必须拦截
        let err_sys = validate_takeover_hard_rules("C:", data_dir, None).unwrap_err();
        assert!(err_sys.contains("系统盘"), "unexpected error: {err_sys}");

        // L2 与被接管原盘同盘符必须拦截
        let err_l2 = validate_takeover_hard_rules(
            "F:",
            data_dir,
            Some(Path::new(r"F:\cache\ssd.tcl2")),
        )
        .unwrap_err();
        assert!(err_l2.contains("不能放在被接管的原盘"), "unexpected error: {err_l2}");

        // 非系统盘且 L2 位于其他盘符应通过硬性安全校验
        let ok = validate_takeover_hard_rules(
            "Z:",
            data_dir,
            Some(Path::new(r"C:\cache\ssd.tcl2")),
        );
        assert!(ok.is_ok(), "expected ok, got: {:?}", ok);
    }
}
