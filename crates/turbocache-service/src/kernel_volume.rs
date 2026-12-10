use serde::Serialize;
use std::io;
#[cfg(windows)]
use std::{fs::File, path::Path};

#[cfg(windows)]
const PROTOCOL_VERSION: u32 = 1;
#[cfg(windows)]
const CAP_VOLUME_STATS: u32 = 1;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct VolumeObservation {
    pub version: u32,
    pub struct_bytes: u32,
    pub capabilities: u32,
    pub block_bytes: u32,
    pub capacity_bytes: u64,
    pub used_bytes: u64,
    pub read_bytes: u64,
    pub hit_bytes: u64,
    pub write_bytes: u64,
    pub l2_fill_bytes: u64,
    pub l2_hit_bytes: u64,
    pub l2_lookup_timeouts: u64,
    pub generation: u64,
    pub read_ops: u64,
    pub write_ops: u64,
    pub l2_hit_ops: u64,
}

const _: () = assert!(std::mem::size_of::<VolumeObservation>() == 112);

pub fn normalize_letter(input: &str) -> Option<char> {
    match input.as_bytes() {
        [letter] | [letter, b':'] if letter.is_ascii_alphabetic() => {
            Some(char::from(letter.to_ascii_uppercase()))
        }
        _ => None,
    }
}

#[cfg(windows)]
pub(super) fn open(letter: char, write: bool) -> io::Result<File> {
    open_device(&format!(r"\\.\{letter}:"), write)
}

#[cfg(windows)]
fn open_device(name: &str, write: bool) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).write(write).share_mode(3).open(name)
}

#[cfg(windows)]
pub(super) fn ioctl(volume: &File, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::io::{AsRawHandle, RawHandle};

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            device: RawHandle,
            code: u32,
            input: *const std::ffi::c_void,
            input_bytes: u32,
            output: *mut std::ffi::c_void,
            output_bytes: u32,
            transferred: *mut u32,
            overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }

    let mut transferred = 0;
    let input_ptr = if input.is_empty() { std::ptr::null() } else { input.as_ptr().cast() };
    let output_ptr = if output.is_empty() { std::ptr::null_mut() } else { output.as_mut_ptr().cast() };
    let input_len = u32::try_from(input.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "IOCTL 输入缓冲区过大"))?;
    let output_len = u32::try_from(output.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "IOCTL 输出缓冲区过大"))?;
    let ok = unsafe {
        DeviceIoControl(volume.as_raw_handle(), code, input_ptr, input_len,
            output_ptr, output_len, &mut transferred, std::ptr::null_mut())
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if transferred as usize > output.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(transferred as usize)
}

#[cfg(windows)]
pub fn query(letter: char) -> io::Result<VolumeObservation> {
    let volume = open(letter, false)?;
    query_handle(letter, &volume)
}

#[cfg(windows)]
pub(super) fn query_handle(letter: char, volume: &File) -> io::Result<VolumeObservation> {
    const IOCTL_QUERY: u32 = (0x8099 << 16) | (1 << 14) | (0x805 << 2);
    let mut observation = VolumeObservation::default();
    let expected = std::mem::size_of::<VolumeObservation>();
    // Integer-only repr(C) struct. The C and Rust layouts have size assertions.
    let output = unsafe {
        std::slice::from_raw_parts_mut((&mut observation as *mut VolumeObservation).cast(), expected)
    };
    let transferred = ioctl(volume, IOCTL_QUERY, &[], output).map_err(|error| {
        describe_probe_error(letter, error, crate::sysinfo::kernel_driver_loaded)
    })?;
    if transferred != expected
        || observation.struct_bytes as usize != expected
        || observation.version != PROTOCOL_VERSION
        || observation.capabilities & CAP_VOLUME_STATS == 0
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "卷过滤驱动协议不匹配"));
    }
    Ok(observation)
}

#[cfg(windows)]
fn describe_probe_error(letter: char, error: io::Error, driver_loaded: impl FnOnce() -> bool) -> io::Error {
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
    const ERROR_REVISION_MISMATCH: i32 = 1306;
    match error.raw_os_error() {
        Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED) => {
            let message = if driver_loaded() {
                format!("{letter}: 未响应 TurboCache 驱动查询，请检查驱动是否已绑定到该卷且版本匹配")
            } else {
                format!("TurboCache 卷过滤驱动未加载，{letter}: 的原盘 L2 无法启动")
            };
            io::Error::new(io::ErrorKind::Unsupported, message)
        }
        Some(ERROR_INSUFFICIENT_BUFFER | ERROR_REVISION_MISMATCH) => {
            io::Error::new(io::ErrorKind::InvalidData, "卷过滤驱动协议不匹配")
        }
        _ => error,
    }
}

#[cfg(windows)]
pub(super) fn ensure_separate_disks(source: char, backing_dir: &Path) -> io::Result<()> {
    let source_mount = volume_name(Path::new(&format!("{source}:\\")))?;
    let backing_mount = volume_name(backing_dir)?;
    if source_mount.eq_ignore_ascii_case(&backing_mount) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "缓存文件必须位于另一块物理磁盘"));
    }

    let source_disks = disk_extents(&open_device(&source_mount, false)?)?;
    let backing_disks = disk_extents(&open_device(&backing_mount, false)?)?;
    if backing_disks.iter().any(|disk| source_disks.contains(disk)) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "缓存文件必须位于另一块物理磁盘"));
    }
    Ok(())
}

#[cfg(windows)]
fn volume_name(path: &Path) -> io::Result<String> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetVolumePathNameW(path: *const u16, volume_root: *mut u16, root_size: u32) -> i32;
        fn GetVolumeNameForVolumeMountPointW(root: *const u16, volume: *mut u16, volume_size: u32) -> i32;
    }

    let input: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = vec![0u16; 32768];
    let mut volume = [0u16; 64];
    let root_found = unsafe { GetVolumePathNameW(input.as_ptr(), root.as_mut_ptr(), root.len() as u32) };
    if root_found == 0 {
        return Err(io::Error::last_os_error());
    }
    let name_found = unsafe {
        GetVolumeNameForVolumeMountPointW(root.as_ptr(), volume.as_mut_ptr(), volume.len() as u32)
    };
    if name_found == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = volume.iter().position(|&unit| unit == 0).unwrap_or(volume.len());
    let name = String::from_utf16_lossy(&volume[..end]);
    Ok(name.trim_end_matches('\\').to_owned())
}

#[cfg(windows)]
fn disk_extents(volume: &File) -> io::Result<Vec<u32>> {
    const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x00560000;
    // On x64 the count is followed by padding and 24-byte DISK_EXTENT entries.
    let mut bytes = vec![0u8; 65536];
    let len = ioctl(volume, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut bytes)?;
    let count = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    if len < 8 || count == 0 || count > (len - 8) / 24 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "无法验证卷的物理磁盘"));
    }
    Ok(bytes[8..8 + 24 * count].chunks_exact(24)
        .map(|entry| u32::from_le_bytes(entry[..4].try_into().unwrap()))
        .collect())
}

#[cfg(not(windows))]
pub fn query(_letter: char) -> io::Result<VolumeObservation> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;

    #[test]
    fn rejects_an_alias_on_the_source_volume_before_opening_any_raw_disk() {
        let system_drive = std::env::var("SystemDrive").unwrap();
        let drive = normalize_letter(&system_drive).unwrap();
        let directory = Path::new(&format!("{drive}:\\")).canonicalize().unwrap();
        let err = ensure_separate_disks(drive, &directory).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn unsupported_volume_query_distinguishes_unloaded_driver_from_unattached_volume() {
        let unloaded = describe_probe_error('F', io::Error::from_raw_os_error(1), || false);
        assert!(unloaded.to_string().contains("驱动未加载"));
        let unattached = describe_probe_error('F', io::Error::from_raw_os_error(1), || true);
        assert!(unattached.to_string().contains("F: 未响应"));
        let denied = describe_probe_error('F', io::Error::from_raw_os_error(5), || panic!());
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
    }
}
