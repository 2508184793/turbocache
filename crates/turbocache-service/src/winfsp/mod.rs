pub(crate) mod cross_session;
pub(crate) mod ffi;
pub(crate) mod slots;

use cross_session::CrossSessionDriveLink;
use ffi::*;
pub use ffi::try_init_winfsp;
pub use slots::VirtualFileSpaceBackend;
use slots::join_rel_path;

use std::collections::HashMap;
use std::ffi::{c_void, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use turbocache_core::CacheEngine;

// -------------------------------------------------------------------------
// WinFsp 文件系统上下文与 C 回调函数
// -------------------------------------------------------------------------

struct FsState {
    source_dir: PathBuf,
    slot_namespace: Option<String>,
    stats: Arc<VolumeCounters>,
    volume_label: String,
    read_only: bool,
    backend: Arc<VirtualFileSpaceBackend>,
    engine: Arc<CacheEngine>,
    cached_space: Mutex<Option<(std::time::Instant, u64, u64)>>,
    meta_cache: Mutex<HashMap<String, (std::time::Instant, fs::Metadata)>>,
}

#[derive(Default)]
struct VolumeCounters {
    read: AtomicU64,
    write: AtomicU64,
    l1: AtomicU64,
    l2: AtomicU64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VolumeStats {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub l1_read_bytes: u64,
    pub l2_read_bytes: u64,
}

impl FsState {
    fn slot_key<'a>(&self, relative: &'a str) -> std::borrow::Cow<'a, str> {
        match &self.slot_namespace {
            Some(namespace) => format!("{namespace}\\{relative}").into(),
            None => relative.into(),
        }
    }

    fn get_metadata_cached(&self, rel_lower: &str, full_path: &Path) -> io::Result<fs::Metadata> {
        {
            let cache = self.meta_cache.lock().unwrap();
            if let Some((ts, meta)) = cache.get(rel_lower) {
                if ts.elapsed().as_millis() < 250 {
                    return Ok(meta.clone());
                }
            }
        }
        self.engine.notify_foreground_activity();
        let meta = fs::metadata(full_path)?;
        self.put_metadata_cache(rel_lower.to_owned(), meta.clone());
        Ok(meta)
    }

    fn put_metadata_cache(&self, rel_lower: String, meta: fs::Metadata) {
        let mut cache = self.meta_cache.lock().unwrap();
        if cache.len() > 8192 {
            cache.clear();
        }
        cache.insert(rel_lower, (std::time::Instant::now(), meta));
    }

    fn invalidate_meta(&self, rel_lower: &str) {
        self.meta_cache.lock().unwrap().remove(rel_lower);
    }
}

struct OpenHandle {
    rel_key_lower: String,
    full_path: PathBuf,
    is_dir: bool,
    slot_id: AtomicU64,
    file_size: AtomicU64,
    wrote_any: AtomicBool,
    new_write_only: AtomicBool,
    has_write_access: bool,
    delete_on_close: AtomicBool,
    dir_buf: Mutex<*mut c_void>,
    write_handle: Mutex<Option<File>>,
    cached_info: Mutex<FspFileInfo>,
}

impl OpenHandle {
    fn snapshot_file_info(&self, out: &mut FspFileInfo) {
        let mut info = *self.cached_info.lock().unwrap();
        if !self.is_dir {
            let sz = self.file_size.load(Ordering::Relaxed);
            info.file_size = sz;
            info.allocation_size = (sz + 4095) & !4095;
        }
        *out = info;
    }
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
                let (nt, nf) = query_path_free_space(&st.source_dir).unwrap_or((t, f));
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
    let (rel_lower, full_path) = resolve_paths(st, &name);
    match st.get_metadata_cached(&rel_lower, &full_path) {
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

/// 基础安全描述符透传（先尝试读取物理文件真实 ACL；若 NAS/exFAT 不支持则安全回退到标准宽松 SDDL，提升游戏与安装程序兼容性）
unsafe extern "system" fn cb_get_security(
    _fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    sec_desc: *mut c_void,
    p_sec_desc_size: *mut usize,
) -> i32 {
    const OWNER_GROUP_DACL: u32 = 0x0000_0007;
    const SDDL_REVISION_1: u32 = 1;

    if p_sec_desc_size.is_null() {
        return STATUS_SUCCESS;
    }
    let h = &*(ctx as *const OpenHandle);
    let wide_path: Vec<u16> = h.full_path.as_os_str().encode_wide().chain(Some(0)).collect();
    let cap = if sec_desc.is_null() {
        0u32
    } else {
        (*p_sec_desc_size).min(u32::MAX as usize) as u32
    };
    let mut needed: u32 = 0;
    let ok = GetFileSecurityW(
        wide_path.as_ptr(),
        OWNER_GROUP_DACL,
        sec_desc,
        cap,
        &mut needed,
    );
    if ok != 0 {
        *p_sec_desc_size = needed as usize;
        return STATUS_SUCCESS;
    }
    let err = GetLastError();
    if err == ERROR_INSUFFICIENT_BUFFER && needed > 0 {
        *p_sec_desc_size = needed as usize;
        return STATUS_BUFFER_OVERFLOW;
    }

    // 兜底：部分 SMB/exFAT 卷不支持 GetFileSecurityW，返回标准通用安全描述符
    let sddl_w: Vec<u16> = OsStr::new("O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;WD)")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut sd_ptr: *mut c_void = null_mut();
    let mut sd_len: u32 = 0;
    if ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl_w.as_ptr(),
        SDDL_REVISION_1,
        &mut sd_ptr,
        &mut sd_len,
    ) == 0
        || sd_ptr.is_null()
    {
        *p_sec_desc_size = 0;
        return STATUS_SUCCESS;
    }
    let need_usize = sd_len as usize;
    if sec_desc.is_null() || *p_sec_desc_size < need_usize {
        LocalFree(sd_ptr);
        *p_sec_desc_size = need_usize;
        return STATUS_BUFFER_OVERFLOW;
    }
    std::ptr::copy_nonoverlapping(sd_ptr as *const u8, sec_desc as *mut u8, need_usize);
    LocalFree(sd_ptr);
    *p_sec_desc_size = need_usize;
    STATUS_SUCCESS
}

unsafe extern "system" fn cb_open(
    fs: *mut FspFileSystemHead,
    file_name: *mut u16,
    create_options: u32,
    granted_access: u32,
    p_ctx: *mut *mut c_void,
    file_info: *mut FspFileInfo,
) -> i32 {
    let st = fs_state(fs);
    if st.read_only && create_options & FILE_DELETE_ON_CLOSE != 0 {
        return STATUS_MEDIA_WRITE_PROTECTED;
    }
    let name = wide_to_string(file_name);
    let (rel_lower, full_path) = resolve_paths(st, &name);
    let meta = match st.get_metadata_cached(&rel_lower, &full_path) {
        Ok(m) => m,
        Err(e) => return io_err_to_ntstatus(e),
    };
    let is_dir = meta.is_dir();
    let mut info = FspFileInfo::default();
    fill_file_info(&meta, &mut info);
    let (slot_id, logical_size) = if !is_dir {
        let (id, sz) = st.backend.resolve_slot_for_open(
            &st.slot_key(&rel_lower),
            &full_path,
            meta.file_size(),
            meta.last_write_time(),
            &st.engine,
        );
        info.file_size = sz;
        info.allocation_size = (sz + 4095) & !4095;
        (id as u64, sz)
    } else {
        (0, 0)
    };
    if !file_info.is_null() {
        *file_info = info;
    }
    let handle = Box::new(OpenHandle {
        rel_key_lower: rel_lower,
        full_path,
        is_dir,
        slot_id: AtomicU64::new(slot_id),
        file_size: AtomicU64::new(logical_size),
        wrote_any: AtomicBool::new(false),
        new_write_only: AtomicBool::new(false),
        has_write_access: granted_access & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0,
        delete_on_close: AtomicBool::new((create_options & FILE_DELETE_ON_CLOSE) != 0),
        dir_buf: Mutex::new(null_mut()),
        write_handle: Mutex::new(None),
        cached_info: Mutex::new(info),
    });
    *p_ctx = Box::into_raw(handle) as *mut c_void;
    STATUS_SUCCESS
}

unsafe extern "system" fn cb_create(
    fs: *mut FspFileSystemHead,
    file_name: *mut u16,
    create_options: u32,
    granted_access: u32,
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
    st.engine.notify_foreground_activity();
    let name = wide_to_string(file_name);
    let (rel_lower, full_path) = resolve_paths(st, &name);
    let is_dir = (create_options & FILE_DIRECTORY_FILE) != 0;
    let (created_file, meta) = if is_dir {
        if let Err(e) = fs::create_dir(&full_path) {
            return io_err_to_ntstatus(e);
        }
        let m = match fs::metadata(&full_path) {
            Ok(m) => m,
            Err(e) => return io_err_to_ntstatus(e),
        };
        (None, m)
    } else {
        let f = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&full_path)
        {
            Ok(f) => f,
            Err(e) => return io_err_to_ntstatus(e),
        };
        let m = match f.metadata() {
            Ok(m) => m,
            Err(e) => return io_err_to_ntstatus(e),
        };
        (Some(Arc::new(f)), m)
    };

    let mut info = FspFileInfo::default();
    fill_file_info(&meta, &mut info);
    st.put_metadata_cache(rel_lower.clone(), meta.clone());
    if !file_info.is_null() {
        *file_info = info;
    }
    let slot_id = if !is_dir {
        let id = st
            .backend
            .resolve_slot(&st.slot_key(&rel_lower), &full_path, 0, meta.last_write_time());
        if let Some(f) = created_file {
            st.backend.register_write_handle(id, f);
        }
        id as u64
    } else {
        0
    };
    let handle = Box::new(OpenHandle {
        rel_key_lower: rel_lower,
        full_path,
        is_dir,
        slot_id: AtomicU64::new(slot_id),
        file_size: AtomicU64::new(0),
        wrote_any: AtomicBool::new(false),
        new_write_only: AtomicBool::new(!is_dir),
        has_write_access: granted_access & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0,
        delete_on_close: AtomicBool::new((create_options & FILE_DELETE_ON_CLOSE) != 0),
        dir_buf: Mutex::new(null_mut()),
        write_handle: Mutex::new(None),
        cached_info: Mutex::new(info),
    });
    *p_ctx = Box::into_raw(handle) as *mut c_void;
    STATUS_SUCCESS
}

unsafe extern "system" fn cb_close(fs: *mut FspFileSystemHead, ctx: *mut c_void) {
    let st = fs_state(fs);
    if !ctx.is_null() {
        let handle = Box::from_raw(ctx as *mut OpenHandle);
        if handle.wrote_any.load(Ordering::Relaxed) {
            st.invalidate_meta(&handle.rel_key_lower);
            // 直写模式下文件关闭时直接从写句柄取最新 size/mtime 再释放，减少小文件批量写入的额外路径查盘
            if !handle.is_dir && !st.engine.is_defer_write_enabled() {
                let slot_id = handle.slot_id.load(Ordering::Relaxed) as u32;
                if handle.new_write_only.load(Ordering::Relaxed) {
                    // Writes already updated the length. The next open will
                    // validate the fingerprint against fresh source metadata.
                    st.backend.release_write_handle(slot_id);
                } else {
                    let meta_pair = st
                        .backend
                        .release_write_handle_with_meta(slot_id)
                        .or_else(|| {
                            fs::metadata(&handle.full_path)
                                .ok()
                                .map(|m| (m.file_size(), m.last_write_time()))
                        });
                    if let Some((sz, mtime)) = meta_pair {
                        st.backend.update_slot_size(slot_id, sz, Some(mtime), true);
                    }
                }
            }
        }
        drop(handle);
    }
    st.backend.save_slot_table_throttled();
}

unsafe extern "system" fn cb_get_file_info(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    file_info: *mut FspFileInfo,
) -> i32 {
    let st = fs_state(fs);
    let h = &*(ctx as *const OpenHandle);
    if !h.is_dir {
        let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
        if let Some(sz) = st.backend.logical_file_size(slot_id) {
            h.file_size.store(sz, Ordering::Relaxed);
        }
    }
    h.snapshot_file_info(&mut *file_info);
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
    let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
    let file_size = st
        .backend
        .logical_file_size(slot_id)
        .unwrap_or_else(|| h.file_size.load(Ordering::Relaxed));
    h.file_size.store(file_size, Ordering::Relaxed);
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
    h.new_write_only.store(false, Ordering::Relaxed);
    let voff = VirtualFileSpaceBackend::virtual_offset(slot_id, offset);
    match st.engine.read_with_breakdown(voff, slice) {
        Ok(read) => {
            st.stats.read.fetch_add(to_read as u64, Ordering::Relaxed);
            st.stats.l1.fetch_add(read.l1_bytes, Ordering::Relaxed);
            st.stats.l2.fetch_add(read.l2_bytes, Ordering::Relaxed);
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
    let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
    let slice = if length == 0 {
        &[][..]
    } else {
        std::slice::from_raw_parts(buffer as *const u8, length as usize)
    };
    let write_res = st.engine.write_file(
        slice,
        || {
            let cur_size = st
                .backend
                .logical_file_size(slot_id)
                .unwrap_or_else(|| h.file_size.load(Ordering::Relaxed));
            h.file_size.store(cur_size, Ordering::Relaxed);
            let actual_off = if write_to_eof != 0 { cur_size } else { offset };
            let write_len = if constrained_io != 0 {
                if actual_off >= cur_size {
                    return None;
                }
                (length as u64).min(cur_size - actual_off) as usize
            } else {
                length as usize
            };
            if write_len == 0 {
                return None;
            }
            let new_size = cur_size.max(actual_off + write_len as u64);
            if new_size > cur_size {
                st.backend.grow_slot_size(slot_id, new_size);
            }
            let voff = VirtualFileSpaceBackend::virtual_offset(slot_id, actual_off);
            Some((voff, write_len, (cur_size, new_size, write_len)))
        },
        |&(cur_size, new_size, _)| {
            if new_size > cur_size {
                h.file_size.store(new_size, Ordering::Relaxed);
            }
            if !h.wrote_any.swap(true, Ordering::Relaxed) || new_size > cur_size {
                st.invalidate_meta(&h.rel_key_lower);
            }
        },
        |&(cur_size, new_size, _)| {
            if new_size > cur_size {
                st.backend.rollback_grown_slot_size(slot_id, cur_size, new_size);
                h.file_size.store(cur_size, Ordering::Relaxed);
            }
        },
    );
    match write_res {
        Ok(Some((_, _, write_len))) => {
            st.stats.write.fetch_add(write_len as u64, Ordering::Relaxed);
            *p_bytes = write_len as u32;
            if !file_info.is_null() {
                h.snapshot_file_info(&mut *file_info);
            }
            STATUS_SUCCESS
        }
        Ok(None) => {
            *p_bytes = 0;
            if !file_info.is_null() {
                let _ = cb_get_file_info(fs, ctx, file_info);
            }
            STATUS_SUCCESS
        }
        Err(e) => {
            *p_bytes = 0;
            io_err_to_ntstatus(e)
        }
    }
}

unsafe extern "system" fn cb_flush(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    file_info: *mut FspFileInfo,
) -> i32 {
    let st = fs_state(fs);
    if st.engine.io_is_frozen() {
        return io_err_to_ntstatus(io::Error::new(io::ErrorKind::NotConnected, "缓存正在停止"));
    }
    let handle = (ctx as *const OpenHandle).as_ref();
    if let Some(h) = handle.filter(|h| !h.is_dir) {
        let result = st.engine.flush_file_from_client(|| {
            st.backend.flush_file(
                h.slot_id.load(Ordering::Relaxed) as u32,
                !st.read_only && (h.has_write_access || h.wrote_any.load(Ordering::Relaxed)),
            )
        });
        if let Err(e) = result {
            return io_err_to_ntstatus(e);
        }
        if !file_info.is_null() {
            h.snapshot_file_info(&mut *file_info);
        }
        return STATUS_SUCCESS;
    }
    if !st.engine.is_defer_write_enabled() {
        // 非延迟写模式：严格同步数据与元数据，绝不吞掉底层刷盘错误！
        if let Err(e) = st.engine.flush_from_client() {
            return io_err_to_ntstatus(e);
        }
    } else {
        // 延迟写模式：将 L2 SSD 数据与崩溃恢复 WAL 刷至 SSD 物理介质，失败时如实返回错误
        if let Err(e) = st.engine.sync_l2_wal() {
            return io_err_to_ntstatus(e);
        }
    }
    if let Some(h) = handle {
        if !file_info.is_null() {
            h.snapshot_file_info(&mut *file_info);
        }
    }
    st.backend.save_slot_table_throttled();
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
        let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
        let result = st.engine.resize_file(
            VirtualFileSpaceBackend::virtual_offset(slot_id, 0),
            new_size,
            || st.backend.logical_file_size(slot_id)
                .unwrap_or_else(|| h.file_size.load(Ordering::Relaxed)),
            |old_size| {
                if new_size < old_size && st.engine.is_defer_write_enabled() {
                    st.backend.mark_deferred_truncate(slot_id, new_size);
                } else if new_size != old_size {
                    st.backend.resize_physical(slot_id, &h.full_path, new_size)?;
                }
                h.file_size.store(new_size, Ordering::Relaxed);
                st.invalidate_meta(&h.rel_key_lower);
                Ok(())
            },
        );
        if let Err(e) = result {
            return io_err_to_ntstatus(e);
        }
    }
    if !file_info.is_null() {
        h.snapshot_file_info(&mut *file_info);
    }
    STATUS_SUCCESS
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
    attrs: u32,
    ctime: u64,
    atime: u64,
    wtime: u64,
    chtime: u64,
    file_info: *mut FspFileInfo,
) -> i32 {
    let st = fs_state(fs);
    if st.read_only {
        return STATUS_MEDIA_WRITE_PROTECTED;
    }
    let h = &*(ctx as *const OpenHandle);
    let mut upd_attrs = None;
    let mut upd_ctime = None;
    let mut upd_atime = None;
    let mut upd_wtime = None;
    {
        let mut info = h.cached_info.lock().unwrap();
        if attrs != 0 && attrs != u32::MAX {
            info.file_attributes = attrs;
            upd_attrs = Some(attrs);
        }
        if ctime != 0 && ctime != u64::MAX {
            info.creation_time = ctime;
            upd_ctime = Some(ctime);
        }
        if atime != 0 && atime != u64::MAX {
            info.last_access_time = atime;
            upd_atime = Some(atime);
        }
        if wtime != 0 && wtime != u64::MAX {
            info.last_write_time = wtime;
            upd_wtime = Some(wtime);
        }
        if chtime != 0 && chtime != u64::MAX {
            info.change_time = chtime;
        }
    }
    // 异步记录时间戳与属性变更，后台空闲/刷盘时自动写回底层盘，既零同步延迟又兼容游戏平台 mtime 校验！
    if !h.is_dir {
        let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
        if slot_id != 0 {
            st.backend
                .record_pending_basic_info(slot_id, upd_attrs, upd_ctime, upd_atime, upd_wtime);
        }
    }
    if !file_info.is_null() {
        h.snapshot_file_info(&mut *file_info);
    }
    STATUS_SUCCESS
}

unsafe extern "system" fn cb_can_delete(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    file_name: *mut u16,
) -> i32 {
    if fs_state(fs).read_only {
        return STATUS_MEDIA_WRITE_PROTECTED;
    }
    let h = &*(ctx as *const OpenHandle);
    if h.is_dir {
        let current_path = (!file_name.is_null())
            .then(|| resolve_paths(fs_state(fs), &wide_to_string(file_name)).1);
        let path = current_path.as_deref().unwrap_or(&h.full_path);
        match fs::read_dir(path).and_then(|mut entries| entries.next().transpose()) {
            Ok(Some(_)) => return STATUS_DIRECTORY_NOT_EMPTY,
            Err(error) => return io_err_to_ntstatus(error),
            Ok(None) => {}
        }
    }
    STATUS_SUCCESS
}

unsafe extern "system" fn cb_cleanup(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    file_name: *mut u16,
    flags: u32,
) {
    let st = fs_state(fs);
    if st.read_only {
        return;
    }
    let h = &*(ctx as *const OpenHandle);
    if (flags & FSP_CLEANUP_DELETE) != 0 || h.delete_on_close.load(Ordering::Relaxed) {
        st.engine.notify_foreground_activity();
        drop(h.write_handle.lock().unwrap().take());
        let current = (!file_name.is_null()).then(|| resolve_paths(st, &wide_to_string(file_name)));
        let (rel, path) = current.as_ref().map(|(rel, path)| (rel, path))
            .unwrap_or((&h.rel_key_lower, &h.full_path));
        st.invalidate_meta(rel);
        st.backend.delete_path_safely(&st.slot_key(rel), path, h.is_dir, &st.engine);
    }
}

unsafe extern "system" fn cb_rename(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    file_name: *mut u16,
    new_file_name: *mut u16,
    replace_if_exists: u8,
) -> i32 {
    let st = fs_state(fs);
    if st.read_only {
        return STATUS_MEDIA_WRITE_PROTECTED;
    }
    st.engine.notify_foreground_activity();
    let h = &*(ctx as *const OpenHandle);
    let (old_rel, old_full) = resolve_paths(st, &wide_to_string(file_name));
    let new_name = wide_to_string(new_file_name);
    let (new_rel, new_full) = resolve_paths(st, &new_name);
    if new_full.exists() && replace_if_exists == 0 {
        return STATUS_OBJECT_NAME_COLLISION;
    }
    drop(h.write_handle.lock().unwrap().take());
    match st.backend.rename_path_safely(
        &st.slot_key(&old_rel),
        &st.slot_key(&new_rel),
        &old_full,
        &new_full,
        h.is_dir,
        &st.engine,
    ) {
        Ok(()) => {
            st.invalidate_meta(&old_rel);
            st.invalidate_meta(&new_rel);
            STATUS_SUCCESS
        }
        Err(e) => io_err_to_ntstatus(e),
    }
}

unsafe extern "system" fn cb_read_directory(
    fs: *mut FspFileSystemHead,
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
    let st = fs_state(fs);
    let h = &*(ctx as *const OpenHandle);
    if !h.is_dir {
        return STATUS_INVALID_DEVICE_REQUEST;
    }

    let mut db_ptr = h.dir_buf.lock().unwrap();
    let reset: u8 = if marker.is_null() { 1 } else { 0 };
    let mut status = STATUS_SUCCESS;

    if (api.acquire_dir_buf)(&mut *db_ptr, reset, &mut status) != 0 {
        st.engine.notify_foreground_activity();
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

        let entries = fs::read_dir(&h.full_path);
        if let Ok(entries) = entries {
            let prefix = if h.rel_key_lower.is_empty() {
                String::new()
            } else {
                format!("{}\\", h.rel_key_lower)
            };
            let mut slot_path = st.slot_namespace.as_ref().map(|name| format!("{name}\\"));
            let slot_prefix_len = slot_path.as_ref().map_or(0, String::len);
            for result in entries {
                let (entry, meta) = match result.and_then(|entry| entry.metadata().map(|meta| (entry, meta))) {
                    Ok(item) => item,
                    Err(error) => {
                        status = io_err_to_ntstatus(error);
                        break;
                    }
                };
                let file_name = entry.file_name();
                let name = file_name.to_string_lossy();
                let mut child_rel = String::with_capacity(prefix.len() + name.len());
                child_rel.push_str(&prefix);
                if name.is_ascii() {
                    child_rel.push_str(&name);
                    child_rel[prefix.len()..].make_ascii_lowercase();
                } else {
                    child_rel.push_str(&name.to_lowercase());
                }
                fill_file_info(&meta, &mut dir_info.file_info);
                if !meta.is_dir() {
                    let key = if let Some(path) = &mut slot_path {
                        path.truncate(slot_prefix_len);
                        path.push_str(&child_rel);
                        path.as_str()
                    } else {
                        child_rel.as_str()
                    };
                    if let Some(logical) = st.backend.logical_size_by_rel(key) {
                        if logical != dir_info.file_info.file_size {
                            dir_info.file_info.file_size = logical;
                            dir_info.file_info.allocation_size = (logical + 4095) & !4095;
                        }
                    }
                }
                st.put_metadata_cache(child_rel, meta);
                if dir_info.set_name(&file_name) {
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
        } else if let Err(error) = entries {
            status = io_err_to_ntstatus(error);
        }

        (api.release_dir_buf)(&mut *db_ptr);
        if status != STATUS_SUCCESS {
            (api.delete_dir_buf)(&mut *db_ptr);
            *db_ptr = null_mut();
        }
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
    get_security: Some(cb_get_security),
    set_security: None,
    read_directory: Some(cb_read_directory),
    reserved_rest: [0; 45],
};

pub struct WinFspMountHandle {
    fs_ptr: *mut FspFileSystemHead,
    state_ptr: *mut FsState,
    backend: Arc<VirtualFileSpaceBackend>,
    cross_session_link: Option<CrossSessionDriveLink>,
    stats: Arc<VolumeCounters>,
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
        slot_namespace: Option<String>,
    ) -> Result<Self, String> {
        let Some(api) = load_winfsp_api() else {
            return Err("未检测到 WinFsp 运行时 (winfsp-x64.dll)，请先安装 WinFsp".into());
        };

        let mut params = FspVolumeParams::default();
        params.version = size_of::<FspVolumeParams>() as u16;
        params.sector_size = 4096;
        params.sectors_per_allocation_unit = 1;
        params.max_component_length = 255;
        params.file_info_timeout = 1000;
        if let Some(serial) = volume_serial {
            params.volume_serial_number = serial;
        }

        // bit 1: CasePreservedNames | bit 2: UnicodeOnDisk | bit 10: PostCleanupWhenModifiedOnly
        // bit 12: AlwaysUseDoubleBuffering | bit 16: UmFileContextIsUserContext2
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

        // A Mount Manager drive lets Win32 resolve file handles back to their
        // DOS and volume paths. A session-only DOS alias cannot do that.
        let use_mount_manager = crate::volume_takeover::is_elevated()
            && (volume_serial.is_some()
                || source_dir.to_string_lossy().to_ascii_lowercase().starts_with(r"\\?\volume{"));
        let stats = Arc::new(VolumeCounters::default());
        let state_box = Box::new(FsState {
            source_dir,
            slot_namespace,
            stats: Arc::clone(&stats),
            volume_label,
            read_only: read_only_volume,
            backend: Arc::clone(&backend),
            engine,
            cached_space: Mutex::new(None),
            meta_cache: Mutex::new(HashMap::new()),
        });
        let state_ptr = Box::into_raw(state_box);
        unsafe {
            (*fs_ptr).user_context = state_ptr as *mut c_void;
        }

        let set_mount = |path: &str| {
            let wide: Vec<u16> = OsStr::new(path).encode_wide().chain(Some(0)).collect();
            unsafe { (api.set_mount_point)(fs_ptr, wide.as_ptr()) }
        };
        let registered = if use_mount_manager {
            let status = set_mount(&format!(r"\\.\{mount_point}"));
            if status != STATUS_SUCCESS {
                crate::log_util::log_info(&format!(
                    "[WinFsp] Mount Manager 注册 {mount_point} 失败 (NTSTATUS=0x{:08X})，尝试会话盘符。",
                    status as u32
                ));
            }
            status == STATUS_SUCCESS
        } else {
            false
        };
        let st_mp = if registered { STATUS_SUCCESS } else { set_mount(&mount_point) };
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

        let cross_session_link = if registered { None } else { CrossSessionDriveLink::publish(&mount_point) };

        Ok(Self {
            fs_ptr,
            state_ptr,
            backend,
            cross_session_link,
            stats,
        })
    }

    pub fn stats(&self) -> VolumeStats {
        VolumeStats {
            read_bytes: self.stats.read.load(Ordering::Relaxed),
            write_bytes: self.stats.write.load(Ordering::Relaxed),
            l1_read_bytes: self.stats.l1.load(Ordering::Relaxed),
            l2_read_bytes: self.stats.l2.load(Ordering::Relaxed),
        }
    }

    pub fn reset_stats(&self) {
        for counter in [&self.stats.read, &self.stats.write, &self.stats.l1, &self.stats.l2] {
            counter.store(0, Ordering::Relaxed);
        }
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
        if let Err(error) = self.backend.save_slot_table() {
            crate::log_util::log_info(&format!("[L2] 卸载时保存源文件槽位表失败：{error}"));
        }
    }
}

impl Drop for WinFspMountHandle {
    fn drop(&mut self) {
        self.unmount_now();
    }
}
