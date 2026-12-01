#[cfg(windows)]
mod imp {
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;
    use std::ffi::{c_void, OsStr, OsString};
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Seek, SeekFrom, Write};
    use std::mem::{size_of, transmute};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, RwLock};
    use turbocache_core::{BlockBackend, CacheEngine};

    /// 每个文件槽位在 64 位虚拟地址空间占 1 TB（1 << 40 字节），天然对齐 4KB~512KB 所有块大小
    const SLOT_SHIFT: u32 = 40;
    const SLOT_OFFSET_MASK: u64 = (1u64 << SLOT_SHIFT) - 1;

    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
    const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;
    const FSP_CLEANUP_DELETE: u32 = 0x01;

    const STATUS_SUCCESS: i32 = 0;
    const STATUS_END_OF_FILE: i32 = 0xC000_0011u32 as i32;
    const STATUS_INVALID_DEVICE_REQUEST: i32 = 0xC000_0010u32 as i32;
    const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034u32 as i32;
    const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035u32 as i32;
    const STATUS_DIRECTORY_NOT_EMPTY: i32 = 0xC000_0101u32 as i32;
    const STATUS_MEDIA_WRITE_PROTECTED: i32 = 0xC000_00A2u32 as i32;

    // -------------------------------------------------------------------------
    // WinFsp 2.1 官方 C ABI 结构体（带编译期字节长度静态断言，零外部依赖）
    // -------------------------------------------------------------------------

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FspVolumeParams {
        version: u16,
        sector_size: u16,
        sectors_per_allocation_unit: u16,
        max_component_length: u16,
        volume_creation_time: u64,
        volume_serial_number: u32,
        transact_timeout: u32,
        irp_timeout: u32,
        irp_capacity: u32,
        file_info_timeout: u32,
        flags: u32,
        prefix: [u16; 192],
        file_system_name: [u16; 16],
        v1_flags: u32,
        volume_info_timeout: u32,
        dir_info_timeout: u32,
        security_timeout: u32,
        stream_info_timeout: u32,
        ea_timeout: u32,
        fsext_control_code: u32,
        reserved32: [u32; 1],
        reserved64: [u64; 2],
    }

    impl Default for FspVolumeParams {
        fn default() -> Self {
            unsafe { std::mem::zeroed() }
        }
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct FspVolumeInfo {
        total_size: u64,
        free_size: u64,
        volume_label_length: u16,
        volume_label: [u16; 32],
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct FspFileInfo {
        file_attributes: u32,
        reparse_tag: u32,
        allocation_size: u64,
        file_size: u64,
        creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        change_time: u64,
        index_number: u64,
        hard_links: u32,
        ea_size: u32,
    }

    #[repr(C)]
    struct FspDirInfoBuf {
        size: u16,
        file_info: FspFileInfo,
        padding: [u8; 24],
        file_name: [u16; 255],
    }

    impl FspDirInfoBuf {
        fn new() -> Self {
            Self {
                size: 104,
                file_info: FspFileInfo::default(),
                padding: [0; 24],
                file_name: [0; 255],
            }
        }

        fn set_name(&mut self, name: &OsStr) -> bool {
            let wide: Vec<u16> = name.encode_wide().collect();
            if wide.len() > 255 {
                return false;
            }
            self.file_name[..wide.len()].copy_from_slice(&wide);
            self.size = (104 + wide.len() * 2) as u16;
            true
        }
    }

    #[repr(C)]
    struct FspFileSystemHead {
        version: u16,
        user_context: *mut c_void,
    }

    #[repr(C)]
    struct FspFileSystemInterface {
        get_volume_info: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut FspVolumeInfo) -> i32>,
        set_volume_label: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut u16, *mut FspVolumeInfo) -> i32>,
        get_security_by_name: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut u16, *mut u32, *mut c_void, *mut usize) -> i32>,
        create: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut u16, u32, u32, u32, *mut c_void, u64, *mut *mut c_void, *mut FspFileInfo) -> i32>,
        open: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut u16, u32, u32, *mut *mut c_void, *mut FspFileInfo) -> i32>,
        overwrite: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, u32, u8, u64, *mut FspFileInfo) -> i32>,
        cleanup: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut u16, u32)>,
        close: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void)>,
        read: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut c_void, u64, u32, *mut u32) -> i32>,
        write: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut c_void, u64, u32, u8, u8, *mut u32, *mut FspFileInfo) -> i32>,
        flush: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut FspFileInfo) -> i32>,
        get_file_info: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut FspFileInfo) -> i32>,
        set_basic_info: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, u32, u64, u64, u64, u64, *mut FspFileInfo) -> i32>,
        set_file_size: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, u64, u8, *mut FspFileInfo) -> i32>,
        can_delete: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut u16) -> i32>,
        rename: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut u16, *mut u16, u8) -> i32>,
        get_security: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut c_void, *mut usize) -> i32>,
        set_security: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, u32, *mut c_void) -> i32>,
        read_directory: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut u16, *mut u16, *mut c_void, u32, *mut u32) -> i32>,
        reserved_rest: [usize; 45],
    }

    // 编译期严格校验 WinFsp 2.1 ABI 结构体尺寸（与 fsctl.h / winfsp.h 静态断言 100% 一致）
    const _: () = assert!(size_of::<FspVolumeParams>() == 504);
    const _: () = assert!(size_of::<FspVolumeInfo>() == 88);
    const _: () = assert!(size_of::<FspFileInfo>() == 72);
    const _: () = assert!(size_of::<FspFileSystemInterface>() == 64 * size_of::<*const c_void>());

    struct WinFspApi {
        create_fs: unsafe extern "system" fn(*const u16, *const FspVolumeParams, *const FspFileSystemInterface, *mut *mut FspFileSystemHead) -> i32,
        delete_fs: unsafe extern "system" fn(*mut FspFileSystemHead),
        set_mount_point: unsafe extern "system" fn(*mut FspFileSystemHead, *const u16) -> i32,
        remove_mount_point: unsafe extern "system" fn(*mut FspFileSystemHead),
        start_dispatcher: unsafe extern "system" fn(*mut FspFileSystemHead, u32) -> i32,
        stop_dispatcher: unsafe extern "system" fn(*mut FspFileSystemHead),
        acquire_dir_buf: unsafe extern "system" fn(*mut *mut c_void, u8, *mut i32) -> u8,
        fill_dir_buf: unsafe extern "system" fn(*mut *mut c_void, *mut c_void, *mut i32) -> u8,
        release_dir_buf: unsafe extern "system" fn(*mut *mut c_void),
        read_dir_buf: unsafe extern "system" fn(*mut *mut c_void, *mut u16, *mut c_void, u32, *mut u32),
        delete_dir_buf: unsafe extern "system" fn(*mut *mut c_void),
        ntstatus_from_win32: unsafe extern "system" fn(u32) -> i32,
    }

    static WINFSP_API: OnceLock<Option<WinFspApi>> = OnceLock::new();

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(lpLibFileName: *const u16) -> isize;
        fn GetProcAddress(hModule: isize, lpProcName: *const i8) -> isize;
        fn CloseHandle(hObject: isize) -> i32;
        fn LocalFree(hMem: *mut c_void) -> *mut c_void;
        fn GetCurrentProcess() -> isize;
        fn GetCurrentProcessId() -> u32;
        fn ProcessIdToSessionId(dwProcessId: u32, pSessionId: *mut u32) -> i32;
        fn CreateToolhelp32Snapshot(dwFlags: u32, th32ProcessID: u32) -> isize;
        fn Process32FirstW(hSnapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(hSnapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
        fn GetLastError() -> u32;
        fn OpenProcess(
            dwDesiredAccess: u32,
            bInheritHandle: i32,
            dwProcessId: u32,
        ) -> isize;
        fn QueryDosDeviceW(
            lpDeviceName: *const u16,
            lpTargetPath: *mut u16,
            ucchMax: u32,
        ) -> u32;
        fn DefineDosDeviceW(
            dwFlags: u32,
            lpDeviceName: *const u16,
            lpTargetPath: *const u16,
        ) -> i32;
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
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
        fn DuplicateTokenEx(
            hExistingToken: isize,
            dwDesiredAccess: u32,
            lpTokenAttributes: *mut c_void,
            impersonation_level: u32,
            token_type: u32,
            phNewToken: *mut isize,
        ) -> i32;
        fn ImpersonateLoggedOnUser(token_handle: isize) -> i32;
        fn RevertToSelf() -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_sd: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetShellWindow() -> isize;
        fn GetWindowThreadProcessId(hWnd: isize, lpdwProcessId: *mut u32) -> u32;
        fn SendMessageTimeoutW(
            hWnd: isize,
            Msg: u32,
            wParam: usize,
            lParam: isize,
            fuFlags: u32,
            uTimeout: u32,
            lpdwResult: *mut usize,
        ) -> isize;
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

    #[link(name = "ntdll")]
    extern "system" {
        fn NtCreateSymbolicLinkObject(
            link_handle: *mut isize,
            desired_access: u32,
            object_attributes: *mut ObjectAttributes,
            link_target: *mut UnicodeString,
        ) -> i32;
    }

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root_directory: isize,
        object_name: *mut UnicodeString,
        attributes: u32,
        security_descriptor: *mut c_void,
        security_quality_of_service: *mut c_void,
    }

    #[repr(C)]
    struct DevBroadcastVolume {
        dbcv_size: u32,
        dbcv_devicetype: u32,
        dbcv_reserved: u32,
        dbcv_unitmask: u32,
        dbcv_flags: u16,
    }

    const _: () = assert!(size_of::<UnicodeString>() == 16);
    const _: () = assert!(size_of::<ObjectAttributes>() == 48);

    fn load_winfsp_api() -> Option<&'static WinFspApi> {
        WINFSP_API
            .get_or_init(|| {
                let candidates = [
                    r"C:\Program Files (x86)\WinFsp\bin\winfsp-x64.dll",
                    r"C:\Program Files\WinFsp\bin\winfsp-x64.dll",
                    "winfsp-x64.dll",
                ];
                let mut hmod = 0isize;
                for c in candidates {
                    let wide: Vec<u16> = OsStr::new(c).encode_wide().chain(Some(0)).collect();
                    hmod = unsafe { LoadLibraryW(wide.as_ptr()) };
                    if hmod != 0 {
                        break;
                    }
                }
                if hmod == 0 {
                    return None;
                }
                unsafe {
                    macro_rules! sym {
                        ($name:expr) => {{
                            let p = GetProcAddress(hmod, concat!($name, "\0").as_ptr() as *const i8);
                            if p == 0 {
                                return None;
                            }
                            transmute(p)
                        }};
                    }
                    Some(WinFspApi {
                        create_fs: sym!("FspFileSystemCreate"),
                        delete_fs: sym!("FspFileSystemDelete"),
                        set_mount_point: sym!("FspFileSystemSetMountPoint"),
                        remove_mount_point: sym!("FspFileSystemRemoveMountPoint"),
                        start_dispatcher: sym!("FspFileSystemStartDispatcher"),
                        stop_dispatcher: sym!("FspFileSystemStopDispatcher"),
                        acquire_dir_buf: sym!("FspFileSystemAcquireDirectoryBuffer"),
                        fill_dir_buf: sym!("FspFileSystemFillDirectoryBuffer"),
                        release_dir_buf: sym!("FspFileSystemReleaseDirectoryBuffer"),
                        read_dir_buf: sym!("FspFileSystemReadDirectoryBuffer"),
                        delete_dir_buf: sym!("FspFileSystemDeleteDirectoryBuffer"),
                        ntstatus_from_win32: sym!("FspNtStatusFromWin32"),
                    })
                }
            })
            .as_ref()
    }

    pub fn try_init_winfsp() -> bool {
        load_winfsp_api().is_some()
    }

    #[allow(dead_code)]
    pub fn is_winfsp_initialized() -> bool {
        load_winfsp_api().is_some()
    }

    // -------------------------------------------------------------------------
    // 多文件虚拟块空间后端（将目录/NAS 中所有文件映射到 CacheEngine 64 位块空间）
    // -------------------------------------------------------------------------

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct PersistedSlot {
        slot_id: u32,
        rel_key: String,
        file_size: u64,
        last_write_time: u64,
    }

    #[derive(Debug, Default, Serialize, Deserialize)]
    struct PersistedSlotTable {
        next_slot_id: u32,
        slots: Vec<PersistedSlot>,
    }

    #[derive(Debug, Clone)]
    struct SlotEntry {
        full_path: PathBuf,
        rel_key: String,
        file_size: u64,
        last_write_time: u64,
    }

    struct SlotRegistry {
        next_slot_id: u32,
        by_fingerprint: HashMap<(String, u64, u64), u32>,
        by_rel_key: HashMap<String, u32>,
        by_id: HashMap<u32, SlotEntry>,
    }

    struct HandlePool {
        max_handles: usize,
        entries: Vec<(u32, Arc<File>)>,
    }

    impl HandlePool {
        fn new(max_handles: usize) -> Self {
            Self {
                max_handles,
                entries: Vec::with_capacity(max_handles),
            }
        }

        fn get_or_open(&mut self, slot_id: u32, path: &Path) -> io::Result<Arc<File>> {
            if let Some(idx) = self.entries.iter().position(|(id, _)| *id == slot_id) {
                let entry = self.entries.remove(idx);
                let arc = Arc::clone(&entry.1);
                self.entries.push(entry);
                return Ok(arc);
            }
            let f = Arc::new(File::open(path)?);
            if self.entries.len() >= self.max_handles {
                self.entries.remove(0);
            }
            self.entries.push((slot_id, Arc::clone(&f)));
            Ok(f)
        }

        fn evict_slot(&mut self, slot_id: u32) {
            self.entries.retain(|(id, _)| *id != slot_id);
        }

        fn clear(&mut self) {
            self.entries.clear();
        }
    }

    fn seek_read_padded(file: &File, mut offset: u64, buf: &mut [u8]) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        let mut total = 0usize;
        while total < buf.len() {
            let n = file.seek_read(&mut buf[total..], offset)?;
            if n == 0 {
                buf[total..].fill(0);
                break;
            }
            total += n;
            offset += n as u64;
        }
        Ok(())
    }

    pub struct VirtualFileSpaceBackend {
        slot_table_path: PathBuf,
        registry: RwLock<SlotRegistry>,
        read_pool: Mutex<HandlePool>,
        dirty_table: AtomicBool,
        last_slot_save: Mutex<std::time::Instant>,
    }

    impl VirtualFileSpaceBackend {
        pub fn new(source_dir: PathBuf, slot_table_path: PathBuf) -> Self {
            let mut reg = SlotRegistry {
                next_slot_id: 1,
                by_fingerprint: HashMap::new(),
                by_rel_key: HashMap::new(),
                by_id: HashMap::new(),
            };

            if let Ok(raw) = fs::read_to_string(&slot_table_path) {
                if let Ok(table) = serde_json::from_str::<PersistedSlotTable>(&raw) {
                    reg.next_slot_id = table.next_slot_id.max(1);
                    for s in table.slots {
                        let full_path = join_rel_path(&source_dir, &s.rel_key);
                        reg.by_fingerprint
                            .insert((s.rel_key.clone(), s.file_size, s.last_write_time), s.slot_id);
                        reg.by_rel_key.insert(s.rel_key.clone(), s.slot_id);
                        reg.by_id.insert(
                            s.slot_id,
                            SlotEntry {
                                full_path,
                                rel_key: s.rel_key,
                                file_size: s.file_size,
                                last_write_time: s.last_write_time,
                            },
                        );
                        if s.slot_id >= reg.next_slot_id {
                            reg.next_slot_id = s.slot_id + 1;
                        }
                    }
                }
            }

            Self {
                slot_table_path,
                registry: RwLock::new(reg),
                read_pool: Mutex::new(HandlePool::new(128)),
                dirty_table: AtomicBool::new(false),
                last_slot_save: Mutex::new(std::time::Instant::now()),
            }
        }

        pub fn resolve_slot(
            &self,
            rel_key_lower: &str,
            full_path: &Path,
            file_size: u64,
            last_write_time: u64,
        ) -> u32 {
            let fp = (rel_key_lower.to_string(), file_size, last_write_time);
            {
                let reg = self.registry.read().unwrap();
                if let Some(&id) = reg.by_fingerprint.get(&fp) {
                    return id;
                }
            }

            let mut reg = self.registry.write().unwrap();
            if let Some(&id) = reg.by_fingerprint.get(&fp) {
                return id;
            }

            if let Some(old_id) = reg.by_rel_key.get(rel_key_lower).copied() {
                self.read_pool.lock().unwrap().evict_slot(old_id);
            }

            let slot_id = reg.next_slot_id.max(1);
            reg.next_slot_id = slot_id.wrapping_add(1).max(1);

            reg.by_fingerprint.insert(fp, slot_id);
            reg.by_rel_key.insert(rel_key_lower.to_string(), slot_id);
            reg.by_id.insert(
                slot_id,
                SlotEntry {
                    full_path: full_path.to_path_buf(),
                    rel_key: rel_key_lower.to_string(),
                    file_size,
                    last_write_time,
                },
            );
            self.dirty_table.store(true, Ordering::Relaxed);
            slot_id
        }

        pub fn update_slot_size(&self, slot_id: u32, new_size: u64, new_mtime: u64) {
            let mut reg = self.registry.write().unwrap();
            let updated_fps = if let Some(entry) = reg.by_id.get_mut(&slot_id) {
                let old_fp = (entry.rel_key.clone(), entry.file_size, entry.last_write_time);
                entry.file_size = new_size;
                entry.last_write_time = new_mtime;
                let new_fp = (entry.rel_key.clone(), new_size, new_mtime);
                Some((old_fp, new_fp))
            } else {
                None
            };
            if let Some((old_fp, new_fp)) = updated_fps {
                reg.by_fingerprint.remove(&old_fp);
                reg.by_fingerprint.insert(new_fp, slot_id);
                self.dirty_table.store(true, Ordering::Relaxed);
            }
        }

        pub fn invalidate_rel_path(&self, rel_key_lower: &str) -> Option<(u32, u64)> {
            let mut reg = self.registry.write().unwrap();
            if let Some(old_id) = reg.by_rel_key.remove(rel_key_lower) {
                self.read_pool.lock().unwrap().evict_slot(old_id);
                if let Some(entry) = reg.by_id.remove(&old_id) {
                    reg.by_fingerprint.remove(&(
                        entry.rel_key,
                        entry.file_size,
                        entry.last_write_time,
                    ));
                    self.dirty_table.store(true, Ordering::Relaxed);
                    return Some((old_id, entry.file_size));
                }
            }
            None
        }

        pub fn release_all_handles(&self) {
            self.read_pool.lock().unwrap().clear();
        }

        pub fn save_slot_table_throttled(&self) {
            if !self.dirty_table.load(Ordering::Relaxed) {
                return;
            }
            let should_save = {
                let mut last = self.last_slot_save.lock().unwrap();
                if last.elapsed().as_secs() >= 5 {
                    *last = std::time::Instant::now();
                    true
                } else {
                    false
                }
            };
            if should_save {
                self.save_slot_table();
            }
        }

        pub fn save_slot_table(&self) {
            if !self.dirty_table.swap(false, Ordering::Relaxed) {
                return;
            }
            if let Ok(mut last) = self.last_slot_save.lock() {
                *last = std::time::Instant::now();
            }
            let reg = self.registry.read().unwrap();
            let slots: Vec<PersistedSlot> = reg
                .by_id
                .iter()
                .map(|(&slot_id, e)| PersistedSlot {
                    slot_id,
                    rel_key: e.rel_key.clone(),
                    file_size: e.file_size,
                    last_write_time: e.last_write_time,
                })
                .collect();
            let table = PersistedSlotTable {
                next_slot_id: reg.next_slot_id,
                slots,
            };
            drop(reg);
            if let Some(parent) = self.slot_table_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_string(&table) {
                let _ = fs::write(&self.slot_table_path, json);
            }
        }

        pub fn virtual_offset(slot_id: u32, file_offset: u64) -> u64 {
            ((slot_id as u64) << SLOT_SHIFT) | (file_offset & SLOT_OFFSET_MASK)
        }
    }

    impl BlockBackend for VirtualFileSpaceBackend {
        fn total_bytes(&self) -> u64 {
            u64::MAX / 2
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            let slot_id = (offset >> SLOT_SHIFT) as u32;
            let file_off = offset & SLOT_OFFSET_MASK;
            let path = {
                let reg = self.registry.read().unwrap();
                match reg.by_id.get(&slot_id) {
                    Some(e) => e.full_path.clone(),
                    None => {
                        buf.fill(0);
                        return Ok(());
                    }
                }
            };

            let file = self.read_pool.lock().unwrap().get_or_open(slot_id, &path)?;
            if let Err(err) = seek_read_padded(&file, file_off, buf) {
                self.read_pool.lock().unwrap().evict_slot(slot_id);
                let fresh = self.read_pool.lock().unwrap().get_or_open(slot_id, &path)?;
                seek_read_padded(&fresh, file_off, buf).map_err(|_| err)?;
            }
            Ok(())
        }

        fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
            let slot_id = (offset >> SLOT_SHIFT) as u32;
            let file_off = offset & SLOT_OFFSET_MASK;
            let (path, max_len) = {
                let reg = self.registry.read().unwrap();
                match reg.by_id.get(&slot_id) {
                    Some(e) => (e.full_path.clone(), e.file_size),
                    None => return Ok(()),
                }
            };
            if file_off >= max_len {
                return Ok(());
            }
            let write_len = (data.len() as u64).min(max_len - file_off) as usize;
            if write_len == 0 {
                return Ok(());
            }
            self.read_pool.lock().unwrap().evict_slot(slot_id);
            let mut f = OpenOptions::new().write(true).open(&path)?;
            f.seek(SeekFrom::Start(file_off))?;
            f.write_all(&data[..write_len])?;
            Ok(())
        }

        fn flush(&self) -> io::Result<()> {
            self.save_slot_table();
            Ok(())
        }
    }

    impl Drop for VirtualFileSpaceBackend {
        fn drop(&mut self) {
            self.save_slot_table();
        }
    }

    // -------------------------------------------------------------------------
    // WinFsp 文件系统上下文与 C 回调函数
    // -------------------------------------------------------------------------

    struct FsState {
        source_dir: PathBuf,
        volume_label: String,
        read_only: bool,
        backend: Arc<VirtualFileSpaceBackend>,
        engine: Arc<CacheEngine>,
        cached_space: Mutex<Option<(std::time::Instant, u64, u64)>>,
    }

    struct OpenHandle {
        rel_key_lower: String,
        full_path: PathBuf,
        is_dir: bool,
        slot_id: AtomicU64,
        file_size: AtomicU64,
        delete_on_close: AtomicBool,
        dir_buf: Mutex<*mut c_void>,
        write_handle: Mutex<Option<File>>,
    }

    unsafe impl Send for OpenHandle {}
    unsafe impl Sync for OpenHandle {}

    impl Drop for OpenHandle {
        fn drop(&mut self) {
            let mut ptr = self.dir_buf.lock().unwrap();
            if !ptr.is_null() {
                if let Some(api) = load_winfsp_api() {
                    unsafe { (api.delete_dir_buf)(&mut *ptr) };
                }
                *ptr = null_mut();
            }
        }
    }

    unsafe fn fs_state<'a>(fs: *mut FspFileSystemHead) -> &'a FsState {
        &*((*fs).user_context as *const FsState)
    }

    unsafe fn wide_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        OsString::from_wide(slice).to_string_lossy().into_owned()
    }

    fn resolve_paths(st: &FsState, raw_name: &str) -> (String, PathBuf) {
        let trimmed = raw_name.trim_start_matches('\\').trim_start_matches('/');
        let rel_lower = trimmed.to_lowercase();
        let full = join_rel_path(&st.source_dir, trimmed);
        (rel_lower, full)
    }

    fn fill_file_info(meta: &fs::Metadata, out: &mut FspFileInfo) {
        let mut attrs = meta.file_attributes();
        if attrs == 0 {
            attrs = if meta.is_dir() {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            };
        }
        out.file_attributes = attrs;
        out.reparse_tag = 0;
        out.file_size = if meta.is_dir() { 0 } else { meta.file_size() };
        out.allocation_size = (out.file_size + 4095) & !4095;
        out.creation_time = meta.creation_time();
        out.last_access_time = meta.last_access_time();
        out.last_write_time = meta.last_write_time();
        out.change_time = meta.last_write_time();
        out.index_number = 0;
        out.hard_links = 0;
        out.ea_size = 0;
    }

    fn io_err_to_ntstatus(e: io::Error) -> i32 {
        if let Some(code) = e.raw_os_error() {
            if let Some(api) = load_winfsp_api() {
                return unsafe { (api.ntstatus_from_win32)(code as u32) };
            }
        }
        match e.kind() {
            io::ErrorKind::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
            io::ErrorKind::AlreadyExists => STATUS_OBJECT_NAME_COLLISION,
            _ => 0xC000_00E9u32 as i32,
        }
    }

    unsafe extern "system" fn cb_get_volume_info(
        fs: *mut FspFileSystemHead,
        vol_info: *mut FspVolumeInfo,
    ) -> i32 {
        let st = fs_state(fs);
        let (total, free) = {
            let mut cache = st.cached_space.lock().unwrap();
            if let Some((ts, t, f)) = *cache {
                if ts.elapsed().as_secs() < 30 {
                    (t, f)
                } else {
                    let (nt, nf) = query_path_free_space(&st.source_dir)
                        .unwrap_or((t, f));
                    *cache = Some((std::time::Instant::now(), nt, nf));
                    (nt, nf)
                }
            } else {
                let (nt, nf) = query_path_free_space(&st.source_dir)
                    .unwrap_or((512 * 1024 * 1024 * 1024, 256 * 1024 * 1024 * 1024));
                *cache = Some((std::time::Instant::now(), nt, nf));
                (nt, nf)
            }
        };
        let out = &mut *vol_info;
        out.total_size = total;
        out.free_size = free;
        let wide: Vec<u16> = OsStr::new(&st.volume_label).encode_wide().collect();
        let n = wide.len().min(32);
        out.volume_label[..n].copy_from_slice(&wide[..n]);
        out.volume_label_length = (n * 2) as u16;
        STATUS_SUCCESS
    }

    unsafe extern "system" fn cb_get_security_by_name(
        fs: *mut FspFileSystemHead,
        file_name: *mut u16,
        p_attrs: *mut u32,
        _sd: *mut c_void,
        p_sd_size: *mut usize,
    ) -> i32 {
        let st = fs_state(fs);
        let name = wide_to_string(file_name);
        let (_, full_path) = resolve_paths(st, &name);
        match fs::metadata(&full_path) {
            Ok(meta) => {
                if !p_attrs.is_null() {
                    let mut attrs = meta.file_attributes();
                    if attrs == 0 {
                        attrs = if meta.is_dir() {
                            FILE_ATTRIBUTE_DIRECTORY
                        } else {
                            FILE_ATTRIBUTE_NORMAL
                        };
                    }
                    *p_attrs = attrs;
                }
                if !p_sd_size.is_null() {
                    *p_sd_size = 0;
                }
                STATUS_SUCCESS
            }
            Err(e) => io_err_to_ntstatus(e),
        }
    }

    unsafe extern "system" fn cb_open(
        fs: *mut FspFileSystemHead,
        file_name: *mut u16,
        create_options: u32,
        _granted_access: u32,
        p_ctx: *mut *mut c_void,
        file_info: *mut FspFileInfo,
    ) -> i32 {
        let st = fs_state(fs);
        if st.read_only && create_options & FILE_DELETE_ON_CLOSE != 0 {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let name = wide_to_string(file_name);
        let (rel_lower, full_path) = resolve_paths(st, &name);
        let meta = match fs::metadata(&full_path) {
            Ok(m) => m,
            Err(e) => return io_err_to_ntstatus(e),
        };
        let is_dir = meta.is_dir();
        if !file_info.is_null() {
            fill_file_info(&meta, &mut *file_info);
        }
        let slot_id = if !is_dir {
            st.backend
                .resolve_slot(&rel_lower, &full_path, meta.file_size(), meta.last_write_time())
                as u64
        } else {
            0
        };
        let handle = Box::new(OpenHandle {
            rel_key_lower: rel_lower,
            full_path,
            is_dir,
            slot_id: AtomicU64::new(slot_id),
            file_size: AtomicU64::new(if is_dir { 0 } else { meta.file_size() }),
            delete_on_close: AtomicBool::new((create_options & FILE_DELETE_ON_CLOSE) != 0),
            dir_buf: Mutex::new(null_mut()),
            write_handle: Mutex::new(None),
        });
        *p_ctx = Box::into_raw(handle) as *mut c_void;
        STATUS_SUCCESS
    }

    unsafe extern "system" fn cb_create(
        fs: *mut FspFileSystemHead,
        file_name: *mut u16,
        create_options: u32,
        _granted_access: u32,
        _file_attributes: u32,
        _sd: *mut c_void,
        _allocation_size: u64,
        p_ctx: *mut *mut c_void,
        file_info: *mut FspFileInfo,
    ) -> i32 {
        let st = fs_state(fs);
        if st.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let name = wide_to_string(file_name);
        let (rel_lower, full_path) = resolve_paths(st, &name);
        if full_path.exists() {
            return STATUS_OBJECT_NAME_COLLISION;
        }
        let is_dir = (create_options & FILE_DIRECTORY_FILE) != 0;
        let write_file = if is_dir {
            if let Err(e) = fs::create_dir(&full_path) {
                return io_err_to_ntstatus(e);
            }
            None
        } else {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&full_path)
            {
                Ok(f) => Some(f),
                Err(e) => return io_err_to_ntstatus(e),
            }
        };

        let meta = match fs::metadata(&full_path) {
            Ok(m) => m,
            Err(e) => return io_err_to_ntstatus(e),
        };
        if !file_info.is_null() {
            fill_file_info(&meta, &mut *file_info);
        }
        let slot_id = if !is_dir {
            st.backend
                .resolve_slot(&rel_lower, &full_path, 0, meta.last_write_time()) as u64
        } else {
            0
        };
        let handle = Box::new(OpenHandle {
            rel_key_lower: rel_lower,
            full_path,
            is_dir,
            slot_id: AtomicU64::new(slot_id),
            file_size: AtomicU64::new(0),
            delete_on_close: AtomicBool::new((create_options & FILE_DELETE_ON_CLOSE) != 0),
            dir_buf: Mutex::new(null_mut()),
            write_handle: Mutex::new(write_file),
        });
        *p_ctx = Box::into_raw(handle) as *mut c_void;
        STATUS_SUCCESS
    }

    unsafe extern "system" fn cb_close(fs: *mut FspFileSystemHead, ctx: *mut c_void) {
        if !ctx.is_null() {
            let handle = Box::from_raw(ctx as *mut OpenHandle);
            drop(handle);
        }
        fs_state(fs).backend.save_slot_table_throttled();
    }

    unsafe extern "system" fn cb_get_file_info(
        _fs: *mut FspFileSystemHead,
        ctx: *mut c_void,
        file_info: *mut FspFileInfo,
    ) -> i32 {
        let h = &*(ctx as *const OpenHandle);
        let meta = match fs::metadata(&h.full_path) {
            Ok(m) => m,
            Err(e) => return io_err_to_ntstatus(e),
        };
        let out = &mut *file_info;
        fill_file_info(&meta, out);
        if !h.is_dir {
            let cur_size = h.file_size.load(Ordering::Relaxed);
            if cur_size > out.file_size {
                out.file_size = cur_size;
                out.allocation_size = (cur_size + 4095) & !4095;
            }
        }
        STATUS_SUCCESS
    }

    unsafe extern "system" fn cb_read(
        fs: *mut FspFileSystemHead,
        ctx: *mut c_void,
        buffer: *mut c_void,
        offset: u64,
        length: u32,
        p_bytes: *mut u32,
    ) -> i32 {
        let st = fs_state(fs);
        let h = &*(ctx as *const OpenHandle);
        if h.is_dir {
            return STATUS_INVALID_DEVICE_REQUEST;
        }
        let file_size = h.file_size.load(Ordering::Relaxed);
        if offset >= file_size {
            *p_bytes = 0;
            return STATUS_END_OF_FILE;
        }
        let to_read = (length as u64).min(file_size - offset) as usize;
        if to_read == 0 {
            *p_bytes = 0;
            return STATUS_SUCCESS;
        }
        let slice = std::slice::from_raw_parts_mut(buffer as *mut u8, to_read);
        let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
        let voff = VirtualFileSpaceBackend::virtual_offset(slot_id, offset);
        match st.engine.read(voff, slice) {
            Ok(()) => {
                *p_bytes = to_read as u32;
                STATUS_SUCCESS
            }
            Err(e) => {
                *p_bytes = 0;
                io_err_to_ntstatus(e)
            }
        }
    }

    unsafe extern "system" fn cb_write(
        fs: *mut FspFileSystemHead,
        ctx: *mut c_void,
        buffer: *mut c_void,
        offset: u64,
        length: u32,
        write_to_eof: u8,
        constrained_io: u8,
        p_bytes: *mut u32,
        file_info: *mut FspFileInfo,
    ) -> i32 {
        let st = fs_state(fs);
        if st.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let h = &*(ctx as *const OpenHandle);
        if h.is_dir {
            return STATUS_INVALID_DEVICE_REQUEST;
        }
        let cur_size = h.file_size.load(Ordering::Relaxed);
        let actual_off = if write_to_eof != 0 { cur_size } else { offset };
        let write_len = if constrained_io != 0 {
            if actual_off >= cur_size {
                *p_bytes = 0;
                if !file_info.is_null() {
                    let _ = cb_get_file_info(fs, ctx, file_info);
                }
                return STATUS_SUCCESS;
            }
            (length as u64).min(cur_size - actual_off) as usize
        } else {
            length as usize
        };
        if write_len == 0 {
            *p_bytes = 0;
            if !file_info.is_null() {
                let _ = cb_get_file_info(fs, ctx, file_info);
            }
            return STATUS_SUCCESS;
        }

        let new_size = cur_size.max(actual_off + write_len as u64);
        let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
        if new_size > cur_size {
            let mut wh = h.write_handle.lock().unwrap();
            if wh.is_none() {
                match OpenOptions::new().read(true).write(true).open(&h.full_path) {
                    Ok(f) => *wh = Some(f),
                    Err(e) => return io_err_to_ntstatus(e),
                }
            }
            if let Some(ref f) = *wh {
                if let Err(e) = f.set_len(new_size) {
                    return io_err_to_ntstatus(e);
                }
            }
        }
        h.file_size.store(new_size, Ordering::Relaxed);
        let mtime = fs::metadata(&h.full_path)
            .map(|m| m.last_write_time())
            .unwrap_or(0);
        st.backend.update_slot_size(slot_id, new_size, mtime);

        let slice = std::slice::from_raw_parts(buffer as *const u8, write_len);
        let voff = VirtualFileSpaceBackend::virtual_offset(slot_id, actual_off);
        if let Err(e) = st.engine.write(voff, slice) {
            return io_err_to_ntstatus(e);
        }
        *p_bytes = write_len as u32;
        if !file_info.is_null() {
            let _ = cb_get_file_info(fs, ctx, file_info);
            (*file_info).file_size = new_size;
            (*file_info).allocation_size = (new_size + 4095) & !4095;
        }
        STATUS_SUCCESS
    }

    unsafe extern "system" fn cb_flush(
        fs: *mut FspFileSystemHead,
        ctx: *mut c_void,
        file_info: *mut FspFileInfo,
    ) -> i32 {
        let st = fs_state(fs);
        let _ = st.engine.flush_all();
        if !ctx.is_null() {
            let h = &*(ctx as *const OpenHandle);
            if let Some(ref f) = *h.write_handle.lock().unwrap() {
                let _ = f.sync_data();
            }
            if !file_info.is_null() {
                let _ = cb_get_file_info(fs, ctx, file_info);
            }
        }
        st.backend.save_slot_table();
        STATUS_SUCCESS
    }

    unsafe extern "system" fn cb_set_file_size(
        fs: *mut FspFileSystemHead,
        ctx: *mut c_void,
        new_size: u64,
        set_allocation_size: u8,
        file_info: *mut FspFileInfo,
    ) -> i32 {
        let st = fs_state(fs);
        if st.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let h = &*(ctx as *const OpenHandle);
        if h.is_dir {
            return STATUS_INVALID_DEVICE_REQUEST;
        }
        if set_allocation_size == 0 {
            let _ = st.engine.flush_all();
            let f = match OpenOptions::new().write(true).open(&h.full_path) {
                Ok(f) => f,
                Err(e) => return io_err_to_ntstatus(e),
            };
            if let Err(e) = f.set_len(new_size) {
                return io_err_to_ntstatus(e);
            }
            let old_size = h.file_size.swap(new_size, Ordering::Relaxed);
            let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
            let mtime = fs::metadata(&h.full_path)
                .map(|m| m.last_write_time())
                .unwrap_or(0);
            st.backend.update_slot_size(slot_id, new_size, mtime);
            if new_size < old_size {
                let voff = VirtualFileSpaceBackend::virtual_offset(slot_id, new_size);
                let _ = st.engine.trim(voff, old_size - new_size);
            }
        }
        if !file_info.is_null() {
            cb_get_file_info(fs, ctx, file_info)
        } else {
            STATUS_SUCCESS
        }
    }

    unsafe extern "system" fn cb_overwrite(
        fs: *mut FspFileSystemHead,
        ctx: *mut c_void,
        _attrs: u32,
        _replace_attrs: u8,
        _alloc: u64,
        file_info: *mut FspFileInfo,
    ) -> i32 {
        cb_set_file_size(fs, ctx, 0, 0, file_info)
    }

    unsafe extern "system" fn cb_set_basic_info(
        fs: *mut FspFileSystemHead,
        ctx: *mut c_void,
        _attrs: u32,
        _ctime: u64,
        _atime: u64,
        _wtime: u64,
        _chtime: u64,
        file_info: *mut FspFileInfo,
    ) -> i32 {
        if fs_state(fs).read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        if !file_info.is_null() {
            cb_get_file_info(fs, ctx, file_info)
        } else {
            STATUS_SUCCESS
        }
    }

    unsafe extern "system" fn cb_can_delete(
        fs: *mut FspFileSystemHead,
        ctx: *mut c_void,
        _file_name: *mut u16,
    ) -> i32 {
        if fs_state(fs).read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let h = &*(ctx as *const OpenHandle);
        if h.is_dir {
            if let Ok(mut rd) = fs::read_dir(&h.full_path) {
                if rd.next().is_some() {
                    return STATUS_DIRECTORY_NOT_EMPTY;
                }
            }
        }
        STATUS_SUCCESS
    }

    unsafe extern "system" fn cb_cleanup(
        fs: *mut FspFileSystemHead,
        ctx: *mut c_void,
        _file_name: *mut u16,
        flags: u32,
    ) {
        let st = fs_state(fs);
        if st.read_only {
            return;
        }
        let h = &*(ctx as *const OpenHandle);
        if (flags & FSP_CLEANUP_DELETE) != 0 || h.delete_on_close.load(Ordering::Relaxed) {
            drop(h.write_handle.lock().unwrap().take());
            if let Some((old_slot, old_size)) = st.backend.invalidate_rel_path(&h.rel_key_lower) {
                if old_size > 0 {
                    let _ = st
                        .engine
                        .trim(VirtualFileSpaceBackend::virtual_offset(old_slot, 0), old_size);
                }
            }
            if h.is_dir {
                let _ = fs::remove_dir(&h.full_path);
            } else {
                let _ = fs::remove_file(&h.full_path);
            }
        }
    }

    unsafe extern "system" fn cb_rename(
        fs: *mut FspFileSystemHead,
        ctx: *mut c_void,
        _file_name: *mut u16,
        new_file_name: *mut u16,
        replace_if_exists: u8,
    ) -> i32 {
        let st = fs_state(fs);
        if st.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let h = &*(ctx as *const OpenHandle);
        let new_name = wide_to_string(new_file_name);
        let (new_rel, new_full) = resolve_paths(st, &new_name);
        if new_full.exists() && replace_if_exists == 0 {
            return STATUS_OBJECT_NAME_COLLISION;
        }
        let _ = st.engine.flush_all();
        drop(h.write_handle.lock().unwrap().take());
        if let Some((old_slot, old_size)) = st.backend.invalidate_rel_path(&h.rel_key_lower) {
            if old_size > 0 {
                let _ = st
                    .engine
                    .trim(VirtualFileSpaceBackend::virtual_offset(old_slot, 0), old_size);
            }
        }
        st.backend.invalidate_rel_path(&new_rel);
        match fs::rename(&h.full_path, &new_full) {
            Ok(()) => STATUS_SUCCESS,
            Err(e) => io_err_to_ntstatus(e),
        }
    }

    unsafe extern "system" fn cb_read_directory(
        _fs: *mut FspFileSystemHead,
        ctx: *mut c_void,
        _pattern: *mut u16,
        marker: *mut u16,
        buffer: *mut c_void,
        length: u32,
        p_bytes: *mut u32,
    ) -> i32 {
        let Some(api) = load_winfsp_api() else {
            return STATUS_INVALID_DEVICE_REQUEST;
        };
        let h = &*(ctx as *const OpenHandle);
        if !h.is_dir {
            return STATUS_INVALID_DEVICE_REQUEST;
        }

        let mut db_ptr = h.dir_buf.lock().unwrap();
        let reset: u8 = if marker.is_null() { 1 } else { 0 };
        let mut status = STATUS_SUCCESS;

        if (api.acquire_dir_buf)(&mut *db_ptr, reset, &mut status) != 0 {
            let mut dir_info = FspDirInfoBuf::new();

            if !h.rel_key_lower.is_empty() {
                if let Ok(meta) = fs::metadata(&h.full_path) {
                    fill_file_info(&meta, &mut dir_info.file_info);
                    if dir_info.set_name(OsStr::new(".")) {
                        let _ = (api.fill_dir_buf)(
                            &mut *db_ptr,
                            (&mut dir_info as *mut FspDirInfoBuf).cast(),
                            &mut status,
                        );
                    }
                    fill_file_info(&meta, &mut dir_info.file_info);
                    if dir_info.set_name(OsStr::new("..")) {
                        let _ = (api.fill_dir_buf)(
                            &mut *db_ptr,
                            (&mut dir_info as *mut FspDirInfoBuf).cast(),
                            &mut status,
                        );
                    }
                }
            }

            if let Ok(entries) = fs::read_dir(&h.full_path) {
                for entry in entries.flatten() {
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    fill_file_info(&meta, &mut dir_info.file_info);
                    if dir_info.set_name(&entry.file_name()) {
                        if (api.fill_dir_buf)(
                            &mut *db_ptr,
                            (&mut dir_info as *mut FspDirInfoBuf).cast(),
                            &mut status,
                        ) == 0
                        {
                            break;
                        }
                    }
                }
            }

            (api.release_dir_buf)(&mut *db_ptr);
        }

        if status != STATUS_SUCCESS {
            return status;
        }

        (api.read_dir_buf)(&mut *db_ptr, marker, buffer, length, p_bytes);
        STATUS_SUCCESS
    }

    static FS_INTERFACE: FspFileSystemInterface = FspFileSystemInterface {
        get_volume_info: Some(cb_get_volume_info),
        set_volume_label: None,
        get_security_by_name: Some(cb_get_security_by_name),
        create: Some(cb_create),
        open: Some(cb_open),
        overwrite: Some(cb_overwrite),
        cleanup: Some(cb_cleanup),
        close: Some(cb_close),
        read: Some(cb_read),
        write: Some(cb_write),
        flush: Some(cb_flush),
        get_file_info: Some(cb_get_file_info),
        set_basic_info: Some(cb_set_basic_info),
        set_file_size: Some(cb_set_file_size),
        can_delete: Some(cb_can_delete),
        rename: Some(cb_rename),
        get_security: None,
        set_security: None,
        read_directory: Some(cb_read_directory),
        reserved_rest: [0; 45],
    };

    /// 将管理员提权进程挂载的 WinFsp 盘符同步发布到普通用户资源管理器（explorer.exe）会话，
    /// 通过 explorer.exe 的真实非提权令牌调用 DefineDosDeviceW 更新内核 DriveMap，
    /// 彻底解决 UAC 令牌隔离导致“此电脑（非提权资源管理器）”看不到原盘符或提示“不可用”的问题。
    struct CrossSessionDriveLink {
        drive_colon: String,
        target_device: String,
        explorer_defined: bool,
        global_link_handle: isize,
    }

    impl CrossSessionDriveLink {
        fn token_auth_luid(token: isize) -> Option<u64> {
            const TOKEN_STATISTICS: u32 = 10;
            // TOKEN_STATISTICS 头部: TokenId (LUID 8B) + AuthenticationId (LUID 8B) + ...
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
            // 优先通过 GetShellWindow 获取，若无窗口子系统返回 0 则通过 Toolhelp32 快照查找同会话的 explorer.exe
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

        fn define_in_explorer_session(drive_colon: &str, target_device: &str, remove: bool) -> bool {
            const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
            const TOKEN_DUPLICATE: u32 = 0x0002;
            const TOKEN_QUERY: u32 = 0x0008;
            const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
            const SECURITY_IMPERSONATION: u32 = 2;
            const TOKEN_IMPERSONATION: u32 = 2;
            const DDD_RAW_TARGET_PATH: u32 = 0x0000_0001;
            const DDD_REMOVE_DEFINITION: u32 = 0x0000_0002;
            const DDD_EXACT_MATCH_ON_REMOVE: u32 = 0x0000_0004;
            const DDD_NO_BROADCAST_SYSTEM: u32 = 0x0000_0008;

            unsafe {
                let Some(pid) = Self::find_explorer_pid() else {
                    crate::log_util::log_info("[CrossSession] 未找到 explorer.exe 进程");
                    return false;
                };
                let h_proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if h_proc == 0 {
                    let err = GetLastError();
                    crate::log_util::log_info(&format!(
                        "[CrossSession] OpenProcess(explorer pid={pid}) 失败 err={err}"
                    ));
                    return false;
                }
                let mut h_tok: isize = 0;
                let ok_tok = OpenProcessToken(h_proc, TOKEN_DUPLICATE | TOKEN_QUERY, &mut h_tok);
                CloseHandle(h_proc);
                if ok_tok == 0 || h_tok == 0 {
                    let err = GetLastError();
                    crate::log_util::log_info(&format!(
                        "[CrossSession] OpenProcessToken(explorer pid={pid}) 失败 err={err}"
                    ));
                    return false;
                }

                // 若当前进程与 explorer.exe 已经是同一登录会话（例如 UAC 已关闭或非提权运行），无需重复定义
                let cur_luid = Self::current_auth_luid();
                let exp_luid = Self::token_auth_luid(h_tok);
                if cur_luid.is_some() && cur_luid == exp_luid {
                    CloseHandle(h_tok);
                    crate::log_util::log_info(&format!(
                        "[CrossSession] 与 explorer(pid={pid}) 同一登录会话 LUID={:?}，跳过跨会话映射",
                        cur_luid
                    ));
                    return false;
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
                    return false;
                }

                let ok_imp = ImpersonateLoggedOnUser(imp_tok);
                let mut defined = false;
                let mut ddd_err = 0u32;
                if ok_imp != 0 {
                    let drv_w: Vec<u16> = OsStr::new(drive_colon).encode_wide().chain(Some(0)).collect();
                    let tgt_w: Vec<u16> = OsStr::new(target_device).encode_wide().chain(Some(0)).collect();
                    let flags = if remove {
                        DDD_RAW_TARGET_PATH
                            | DDD_REMOVE_DEFINITION
                            | DDD_EXACT_MATCH_ON_REMOVE
                            | DDD_NO_BROADCAST_SYSTEM
                    } else {
                        DDD_RAW_TARGET_PATH | DDD_NO_BROADCAST_SYSTEM
                    };
                    defined = DefineDosDeviceW(flags, drv_w.as_ptr(), tgt_w.as_ptr()) != 0;
                    if !defined {
                        ddd_err = GetLastError();
                    }
                    RevertToSelf();
                } else {
                    ddd_err = GetLastError();
                }
                CloseHandle(imp_tok);

                crate::log_util::log_info(&format!(
                    "[CrossSession] explorer(pid={pid}) remove={remove} {drive_colon} -> {target_device}: ok={defined} err={ddd_err} (cur_luid={:?} exp_luid={:?})",
                    cur_luid, exp_luid
                ));
                defined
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

        fn publish(mount_point: &str) -> Option<Self> {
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

            // 1. 优先通过 explorer.exe 非提权令牌执行 DefineDosDeviceW（真正更新普通用户会话内核 DriveMap！）
            let explorer_defined =
                Self::define_in_explorer_session(&drive_colon, &target_device, false);

            // 2. 仅当未能在 explorer 会话中 DefineDosDeviceW 时，尝试创建 \GLOBAL?? 符号链接兜底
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
                    global_link_handle,
                })
            } else {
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

        fn unpublish(&mut self) {
            let mut changed = false;
            if self.explorer_defined {
                let _ = Self::define_in_explorer_session(&self.drive_colon, &self.target_device, true);
                self.explorer_defined = false;
                changed = true;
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

    pub struct WinFspMountHandle {
        fs_ptr: *mut FspFileSystemHead,
        state_ptr: *mut FsState,
        backend: Arc<VirtualFileSpaceBackend>,
        cross_session_link: Option<CrossSessionDriveLink>,
    }

    unsafe impl Send for WinFspMountHandle {}

    impl WinFspMountHandle {
        pub fn mount(
            source_dir: PathBuf,
            mount_point: String,
            volume_label: String,
            backend: Arc<VirtualFileSpaceBackend>,
            engine: Arc<CacheEngine>,
            read_only_volume: bool,
        ) -> Result<Self, String> {
            Self::mount_with_options(
                source_dir,
                mount_point,
                volume_label,
                backend,
                engine,
                read_only_volume,
                None,
                None,
            )
        }

        pub fn mount_with_options(
            source_dir: PathBuf,
            mount_point: String,
            volume_label: String,
            backend: Arc<VirtualFileSpaceBackend>,
            engine: Arc<CacheEngine>,
            read_only_volume: bool,
            volume_serial: Option<u32>,
            file_system_name: Option<&str>,
        ) -> Result<Self, String> {
            let Some(api) = load_winfsp_api() else {
                return Err("未检测到 WinFsp 运行时 (winfsp-x64.dll)，请先安装 WinFsp".into());
            };

            let mut params = FspVolumeParams::default();
            params.version = size_of::<FspVolumeParams>() as u16;
            params.sector_size = 4096;
            params.sectors_per_allocation_unit = 1;
            params.max_component_length = 255;
            params.file_info_timeout = 5000;
            if let Some(serial) = volume_serial {
                params.volume_serial_number = serial;
            }

            // 位标志（对应 fsctl.h 第 206~227 行）:
            // bit 1: CasePreservedNames
            // bit 2: UnicodeOnDisk
            // bit 9: ReadOnlyVolume
            // bit 10: PostCleanupWhenModifiedOnly
            // bit 12: AlwaysUseDoubleBuffering
            // bit 16: UmFileContextIsUserContext2 (必须置 1！每个 Open 独立句柄，避免多开同一文件时重复 Close 触发堆损坏)
            let mut flags: u32 = (1 << 1) | (1 << 2) | (1 << 10) | (1 << 12) | (1 << 16);
            if read_only_volume {
                flags |= 1 << 9;
            }
            params.flags = flags;

            let fs_name_str = file_system_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("NTFS");
            let fs_name: Vec<u16> = OsStr::new(fs_name_str).encode_wide().collect();
            let n = fs_name.len().min(15);
            params.file_system_name[..n].copy_from_slice(&fs_name[..n]);

            let dev_name: Vec<u16> = OsStr::new("WinFsp.Disk").encode_wide().chain(Some(0)).collect();
            let mut fs_ptr: *mut FspFileSystemHead = null_mut();
            let st = unsafe {
                (api.create_fs)(dev_name.as_ptr(), &params, &FS_INTERFACE, &mut fs_ptr)
            };
            if st != STATUS_SUCCESS || fs_ptr.is_null() {
                return Err(format!("FspFileSystemCreate 失败 (NTSTATUS=0x{:08X})", st as u32));
            }

            let state_box = Box::new(FsState {
                source_dir,
                volume_label,
                read_only: read_only_volume,
                backend: Arc::clone(&backend),
                engine,
                cached_space: Mutex::new(None),
            });
            let state_ptr = Box::into_raw(state_box);
            unsafe {
                (*fs_ptr).user_context = state_ptr as *mut c_void;
            }

            let mp_wide: Vec<u16> = OsStr::new(&mount_point).encode_wide().chain(Some(0)).collect();
            let st_mp = unsafe { (api.set_mount_point)(fs_ptr, mp_wide.as_ptr()) };
            if st_mp != STATUS_SUCCESS {
                unsafe {
                    (api.delete_fs)(fs_ptr);
                    drop(Box::from_raw(state_ptr));
                }
                return Err(format!(
                    "挂载盘符 {} 失败（NTSTATUS=0x{:08X}，盘符可能已被占用）",
                    mount_point, st_mp as u32
                ));
            }

            let st_start = unsafe { (api.start_dispatcher)(fs_ptr, 0) };
            if st_start != STATUS_SUCCESS {
                unsafe {
                    (api.remove_mount_point)(fs_ptr);
                    (api.delete_fs)(fs_ptr);
                    drop(Box::from_raw(state_ptr));
                }
                return Err(format!(
                    "启动 WinFsp 调度线程失败 (NTSTATUS=0x{:08X})",
                    st_start as u32
                ));
            }

            // 同步发布到全局命名空间 / 普通用户会话，确保非提权“此电脑”和游戏立即可见该盘符
            let cross_session_link = CrossSessionDriveLink::publish(&mount_point);

            Ok(Self {
                fs_ptr,
                state_ptr,
                backend,
                cross_session_link,
            })
        }

        pub fn unmount_now(&mut self) {
            if let Some(ref mut link) = self.cross_session_link {
                link.unpublish();
            }
            self.cross_session_link = None;
            if !self.fs_ptr.is_null() {
                if let Some(api) = load_winfsp_api() {
                    unsafe {
                        (api.remove_mount_point)(self.fs_ptr);
                        (api.stop_dispatcher)(self.fs_ptr);
                        (api.delete_fs)(self.fs_ptr);
                    }
                }
                self.fs_ptr = null_mut();
            }
            if !self.state_ptr.is_null() {
                unsafe {
                    drop(Box::from_raw(self.state_ptr));
                }
                self.state_ptr = null_mut();
            }
            self.backend.release_all_handles();
            self.backend.save_slot_table();
        }
    }

    impl Drop for WinFspMountHandle {
        fn drop(&mut self) {
            self.unmount_now();
        }
    }

    fn join_rel_path(root: &Path, rel: &str) -> PathBuf {
        let trimmed = rel.trim_start_matches('\\').trim_start_matches('/');
        if trimmed.is_empty() {
            root.to_path_buf()
        } else if trimmed.contains('/') {
            root.join(trimmed.replace('/', "\\"))
        } else {
            root.join(trimmed)
        }
    }

    fn query_path_free_space(path: &Path) -> Option<(u64, u64)> {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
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
}

#[cfg(windows)]
pub use imp::{try_init_winfsp, VirtualFileSpaceBackend, WinFspMountHandle};
