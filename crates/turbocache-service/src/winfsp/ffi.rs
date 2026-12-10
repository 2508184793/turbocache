use std::ffi::{c_void, OsStr, OsString};
use std::mem::{size_of, transmute};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::sync::OnceLock;

/// 每个文件槽位在 64 位虚拟地址空间占 1 TB（1 << 40 字节），天然对齐 4KB~512KB 所有块大小
pub(crate) const SLOT_SHIFT: u32 = 40;
pub(crate) const SLOT_OFFSET_MASK: u64 = (1u64 << SLOT_SHIFT) - 1;
pub(crate) const MAX_SLOT_FILE_SIZE: u64 = 1u64 << SLOT_SHIFT;
/// 兼容 `total_bytes = u64::MAX / 2` 与 40 位槽内偏移，有效槽位 ID 上限为 23 位
pub(crate) const MAX_SLOT_ID: u32 = (1u32 << 23) - 1;

pub(crate) const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub(crate) const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
pub(crate) const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
pub(crate) const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;
pub(crate) const FILE_WRITE_DATA: u32 = 0x0000_0002;
pub(crate) const FILE_APPEND_DATA: u32 = 0x0000_0004;
pub(crate) const FSP_CLEANUP_DELETE: u32 = 0x01;

pub(crate) const STATUS_SUCCESS: i32 = 0;
pub(crate) const STATUS_BUFFER_OVERFLOW: i32 = 0x8000_0005u32 as i32;
pub(crate) const STATUS_INVALID_PARAMETER: i32 = 0xC000_000Du32 as i32;
pub(crate) const STATUS_END_OF_FILE: i32 = 0xC000_0011u32 as i32;
pub(crate) const STATUS_INVALID_DEVICE_REQUEST: i32 = 0xC000_0010u32 as i32;
pub(crate) const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034u32 as i32;
pub(crate) const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035u32 as i32;
pub(crate) const STATUS_DIRECTORY_NOT_EMPTY: i32 = 0xC000_0101u32 as i32;
pub(crate) const STATUS_MEDIA_WRITE_PROTECTED: i32 = 0xC000_00A2u32 as i32;
pub(crate) const STATUS_INTERNAL_ERROR: i32 = 0xC000_00E5u32 as i32;
pub(crate) const STATUS_FILE_TOO_LARGE: i32 = 0xC000_0904u32 as i32;

pub(crate) const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

// -------------------------------------------------------------------------
// WinFsp 2.1 官方 C ABI 结构体（带编译期字节长度静态断言，零外部依赖）
// -------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct FspVolumeParams {
    pub version: u16,
    pub sector_size: u16,
    pub sectors_per_allocation_unit: u16,
    pub max_component_length: u16,
    pub volume_creation_time: u64,
    pub volume_serial_number: u32,
    pub transact_timeout: u32,
    pub irp_timeout: u32,
    pub irp_capacity: u32,
    pub file_info_timeout: u32,
    pub flags: u32,
    pub prefix: [u16; 192],
    pub file_system_name: [u16; 16],
    pub v1_flags: u32,
    pub volume_info_timeout: u32,
    pub dir_info_timeout: u32,
    pub security_timeout: u32,
    pub stream_info_timeout: u32,
    pub ea_timeout: u32,
    pub fsext_control_code: u32,
    pub reserved32: [u32; 1],
    pub reserved64: [u64; 2],
}

impl Default for FspVolumeParams {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(crate) struct FspVolumeInfo {
    pub total_size: u64,
    pub free_size: u64,
    pub volume_label_length: u16,
    pub volume_label: [u16; 32],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub(crate) struct FspFileInfo {
    pub file_attributes: u32,
    pub reparse_tag: u32,
    pub allocation_size: u64,
    pub file_size: u64,
    pub creation_time: u64,
    pub last_access_time: u64,
    pub last_write_time: u64,
    pub change_time: u64,
    pub index_number: u64,
    pub hard_links: u32,
    pub ea_size: u32,
}

#[repr(C)]
pub(crate) struct FspDirInfoBuf {
    pub size: u16,
    pub file_info: FspFileInfo,
    pub padding: [u8; 24],
    pub file_name: [u16; 255],
}

impl FspDirInfoBuf {
    pub fn new() -> Self {
        Self {
            size: 104,
            file_info: FspFileInfo::default(),
            padding: [0; 24],
            file_name: [0; 255],
        }
    }

    pub fn set_name(&mut self, name: &OsStr) -> bool {
        let mut length = 0;
        for unit in name.encode_wide() {
            let Some(dest) = self.file_name.get_mut(length) else {
                return false;
            };
            *dest = unit;
            length += 1;
        }
        self.size = (104 + length * 2) as u16;
        true
    }
}

#[repr(C)]
pub(crate) struct FspFileSystemHead {
    pub version: u16,
    pub user_context: *mut c_void,
}

#[repr(C)]
pub(crate) struct FspFileSystemInterface {
    pub get_volume_info: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut FspVolumeInfo) -> i32>,
    pub set_volume_label: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut u16, *mut FspVolumeInfo) -> i32>,
    pub get_security_by_name: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut u16, *mut u32, *mut c_void, *mut usize) -> i32>,
    pub create: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut u16, u32, u32, u32, *mut c_void, u64, *mut *mut c_void, *mut FspFileInfo) -> i32>,
    pub open: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut u16, u32, u32, *mut *mut c_void, *mut FspFileInfo) -> i32>,
    pub overwrite: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, u32, u8, u64, *mut FspFileInfo) -> i32>,
    pub cleanup: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut u16, u32)>,
    pub close: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void)>,
    pub read: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut c_void, u64, u32, *mut u32) -> i32>,
    pub write: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut c_void, u64, u32, u8, u8, *mut u32, *mut FspFileInfo) -> i32>,
    pub flush: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut FspFileInfo) -> i32>,
    pub get_file_info: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut FspFileInfo) -> i32>,
    pub set_basic_info: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, u32, u64, u64, u64, u64, *mut FspFileInfo) -> i32>,
    pub set_file_size: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, u64, u8, *mut FspFileInfo) -> i32>,
    pub can_delete: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut u16) -> i32>,
    pub rename: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut u16, *mut u16, u8) -> i32>,
    pub get_security: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut c_void, *mut usize) -> i32>,
    pub set_security: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, u32, *mut c_void) -> i32>,
    pub read_directory: Option<unsafe extern "system" fn(*mut FspFileSystemHead, *mut c_void, *mut u16, *mut u16, *mut c_void, u32, *mut u32) -> i32>,
    pub reserved_rest: [usize; 45],
}

// 编译期严格校验 WinFsp 2.1 ABI 结构体尺寸（与 fsctl.h / winfsp.h 静态断言 100% 一致）
const _: () = assert!(size_of::<FspVolumeParams>() == 504);
const _: () = assert!(size_of::<FspVolumeInfo>() == 88);
const _: () = assert!(size_of::<FspFileInfo>() == 72);
const _: () = assert!(size_of::<FspFileSystemInterface>() == 64 * size_of::<*const c_void>());

pub(crate) struct WinFspApi {
    pub create_fs: unsafe extern "system" fn(*const u16, *const FspVolumeParams, *const FspFileSystemInterface, *mut *mut FspFileSystemHead) -> i32,
    pub delete_fs: unsafe extern "system" fn(*mut FspFileSystemHead),
    pub set_mount_point: unsafe extern "system" fn(*mut FspFileSystemHead, *const u16) -> i32,
    pub remove_mount_point: unsafe extern "system" fn(*mut FspFileSystemHead),
    pub start_dispatcher: unsafe extern "system" fn(*mut FspFileSystemHead, u32) -> i32,
    pub stop_dispatcher: unsafe extern "system" fn(*mut FspFileSystemHead),
    pub acquire_dir_buf: unsafe extern "system" fn(*mut *mut c_void, u8, *mut i32) -> u8,
    pub fill_dir_buf: unsafe extern "system" fn(*mut *mut c_void, *mut c_void, *mut i32) -> u8,
    pub release_dir_buf: unsafe extern "system" fn(*mut *mut c_void),
    pub read_dir_buf: unsafe extern "system" fn(*mut *mut c_void, *mut u16, *mut c_void, u32, *mut u32) -> u8,
    pub delete_dir_buf: unsafe extern "system" fn(*mut *mut c_void),
    pub ntstatus_from_win32: unsafe extern "system" fn(u32) -> i32,
}

static WINFSP_API: OnceLock<WinFspApi> = OnceLock::new();

#[repr(C)]
pub(crate) struct FileTime {
    pub dw_low_date_time: u32,
    pub dw_high_date_time: u32,
}

impl FileTime {
    pub fn from_u64(v: u64) -> Self {
        Self {
            dw_low_date_time: v as u32,
            dw_high_date_time: (v >> 32) as u32,
        }
    }
}

#[repr(C)]
pub(crate) struct ProcessEntry32W {
    pub dw_size: u32,
    pub cnt_usage: u32,
    pub th32_process_id: u32,
    pub th32_default_heap_id: usize,
    pub th32_module_id: u32,
    pub cnt_threads: u32,
    pub th32_parent_process_id: u32,
    pub pc_pri_class_base: i32,
    pub dw_flags: u32,
    pub sz_exe_file: [u16; 260],
}

#[repr(C)]
pub(crate) struct UnicodeString {
    pub length: u16,
    pub maximum_length: u16,
    pub buffer: *mut u16,
}

#[repr(C)]
pub(crate) struct ObjectAttributes {
    pub length: u32,
    pub root_directory: isize,
    pub object_name: *mut UnicodeString,
    pub attributes: u32,
    pub security_descriptor: *mut c_void,
    pub security_quality_of_service: *mut c_void,
}

#[repr(C)]
pub(crate) struct DevBroadcastVolume {
    pub dbcv_size: u32,
    pub dbcv_devicetype: u32,
    pub dbcv_reserved: u32,
    pub dbcv_unitmask: u32,
    pub dbcv_flags: u16,
}

const _: () = assert!(size_of::<UnicodeString>() == 16);
const _: () = assert!(size_of::<ObjectAttributes>() == 48);

#[link(name = "kernel32")]
extern "system" {
    pub(crate) fn LoadLibraryW(lpLibFileName: *const u16) -> isize;
    pub(crate) fn FreeLibrary(hLibModule: isize) -> i32;
    pub(crate) fn GetProcAddress(hModule: isize, lpProcName: *const i8) -> isize;
    pub(crate) fn MoveFileExW(lpExistingFileName: *const u16, lpNewFileName: *const u16, dwFlags: u32) -> i32;
    pub(crate) fn CloseHandle(hObject: isize) -> i32;
    pub(crate) fn LocalFree(hMem: *mut c_void) -> *mut c_void;
    pub(crate) fn GetCurrentProcess() -> isize;
    pub(crate) fn GetCurrentProcessId() -> u32;
    pub(crate) fn ProcessIdToSessionId(dwProcessId: u32, pSessionId: *mut u32) -> i32;
    pub(crate) fn CreateToolhelp32Snapshot(dwFlags: u32, th32ProcessID: u32) -> isize;
    pub(crate) fn Process32FirstW(hSnapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
    pub(crate) fn Process32NextW(hSnapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
    pub(crate) fn GetLastError() -> u32;
    pub(crate) fn OpenProcess(
        dwDesiredAccess: u32,
        bInheritHandle: i32,
        dwProcessId: u32,
    ) -> isize;
    pub(crate) fn QueryDosDeviceW(
        lpDeviceName: *const u16,
        lpTargetPath: *mut u16,
        ucchMax: u32,
    ) -> u32;
    pub(crate) fn DefineDosDeviceW(
        dwFlags: u32,
        lpDeviceName: *const u16,
        lpTargetPath: *const u16,
    ) -> i32;
    pub(crate) fn GetDiskFreeSpaceExW(
        lpDirectoryName: *const u16,
        lpFreeBytesAvailableToCaller: *mut u64,
        lpTotalNumberOfBytes: *mut u64,
        lpTotalNumberOfFreeBytes: *mut u64,
    ) -> i32;
    pub(crate) fn SetFileTime(
        hFile: isize,
        lpCreationTime: *const FileTime,
        lpLastAccessTime: *const FileTime,
        lpLastWriteTime: *const FileTime,
    ) -> i32;
    pub(crate) fn SetFileAttributesW(lpFileName: *const u16, dwFileAttributes: u32) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    pub(crate) fn OpenProcessToken(
        process_handle: isize,
        desired_access: u32,
        token_handle: *mut isize,
    ) -> i32;
    pub(crate) fn GetTokenInformation(
        token_handle: isize,
        token_info_class: u32,
        token_info: *mut c_void,
        token_info_len: u32,
        return_len: *mut u32,
    ) -> i32;
    pub(crate) fn DuplicateTokenEx(
        hExistingToken: isize,
        dwDesiredAccess: u32,
        lpTokenAttributes: *mut c_void,
        impersonation_level: u32,
        token_type: u32,
        phNewToken: *mut isize,
    ) -> i32;
    pub(crate) fn ImpersonateLoggedOnUser(token_handle: isize) -> i32;
    pub(crate) fn RevertToSelf() -> i32;
    pub(crate) fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_sd: *const u16,
        string_sd_revision: u32,
        security_descriptor: *mut *mut c_void,
        security_descriptor_size: *mut u32,
    ) -> i32;
    pub(crate) fn GetFileSecurityW(
        lpFileName: *const u16,
        requested_information: u32,
        pSecurityDescriptor: *mut c_void,
        nLength: u32,
        lpnLengthNeeded: *mut u32,
    ) -> i32;
}

#[link(name = "user32")]
extern "system" {
    pub(crate) fn GetShellWindow() -> isize;
    pub(crate) fn GetWindowThreadProcessId(hWnd: isize, lpdwProcessId: *mut u32) -> u32;
    pub(crate) fn SendMessageTimeoutW(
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
    pub(crate) fn SHChangeNotify(
        wEventId: i32,
        uFlags: u32,
        dwItem1: *const c_void,
        dwItem2: *const c_void,
    );
}

#[link(name = "ntdll")]
extern "system" {
    pub(crate) fn NtCreateSymbolicLinkObject(
        link_handle: *mut isize,
        desired_access: u32,
        object_attributes: *mut ObjectAttributes,
        link_target: *mut UnicodeString,
    ) -> i32;
}

pub(crate) fn load_winfsp_api() -> Option<&'static WinFspApi> {
    if let Some(api) = WINFSP_API.get() {
        return Some(api);
    }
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
    candidates.push("winfsp-x64.dll".to_string());

    let mut hmod = 0isize;
    for c in &candidates {
        let wide: Vec<u16> = OsStr::new(c).encode_wide().chain(Some(0)).collect();
        hmod = unsafe { LoadLibraryW(wide.as_ptr()) };
        if hmod != 0 {
            break;
        }
    }
    if hmod == 0 {
        return None;
    }
    let loaded = unsafe {
        macro_rules! sym {
            ($name:expr) => {{
                let p = GetProcAddress(hmod, concat!($name, "\0").as_ptr() as *const i8);
                if p == 0 {
                    FreeLibrary(hmod);
                    return None;
                }
                transmute(p)
            }};
        }
        WinFspApi {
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
        }
    };
    let _ = WINFSP_API.set(loaded);
    WINFSP_API.get()
}

pub fn try_init_winfsp() -> bool {
    load_winfsp_api().is_some()
}

pub(crate) unsafe fn wide_to_string(ptr: *const u16) -> String {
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

pub(crate) fn query_path_free_space(path: &Path) -> Option<(u64, u64)> {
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
