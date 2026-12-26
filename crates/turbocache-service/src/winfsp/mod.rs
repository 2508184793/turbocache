pub(crate) mod cross_session;
pub(crate) mod ffi;
pub(crate) mod slots;
mod pacing;

use cross_session::CrossSessionDriveLink;
use ffi::*;
pub use ffi::try_init_winfsp;
pub use slots::VirtualFileSpaceBackend;
use slots::join_rel_path;

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_void, OsStr};
use std::fs::{self, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use turbocache_core::CacheEngine;

// -------------------------------------------------------------------------
// WinFsp 文件系统上下文与 C 回调函数
// -------------------------------------------------------------------------

struct FsState {
    source_dir: PathBuf,
    slot_namespace: Option<String>,
    stats: Arc<VolumeCounters>,
    pacing: Option<pacing::ReadPriority>,
    volume_label: String,
    read_only: bool,
    backend: Arc<VirtualFileSpaceBackend>,
    engine: Arc<CacheEngine>,
    cached_space: Mutex<Option<(std::time::Instant, u64, u64)>>,
    meta_cache: Mutex<HashMap<String, (std::time::Instant, fs::Metadata)>>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WriteActivityItem {
    pub path: String,
    pub bytes_written: u64,
    pub active: bool,
    pub last_write_sec: u64,
}

struct WriteActivityRecord {
    path: RwLock<String>,
    bytes_written: AtomicU64,
    last_write_sec: AtomicU64,
    active: AtomicBool,
}

#[derive(Default)]
struct VolumeCounters {
    writers: AtomicU64,
    read: AtomicU64,
    write: AtomicU64,
    l1: AtomicU64,
    l2: AtomicU64,
    recent_writes: Mutex<VecDeque<Arc<WriteActivityRecord>>>,
}

// Only open and close touch this counter. A sealed mount rejects new writable
// handles while a user-initiated detach is in progress.
const SEALED: u64 = u64::MAX;

struct WriterLease(Arc<VolumeCounters>);

impl Drop for WriterLease {
    fn drop(&mut self) {
        self.0.writers.fetch_sub(1, Ordering::Release);
    }
}

pub(crate) struct DetachGuard(Option<Arc<VolumeCounters>>);

impl DetachGuard {
    pub(crate) fn commit(mut self) {
        self.0.take();
    }
}

impl Drop for DetachGuard {
    fn drop(&mut self) {
        if let Some(volume) = &self.0 {
            volume.writers.store(0, Ordering::Release);
        }
    }
}

impl VolumeCounters {
    fn open_writer(self: &Arc<Self>) -> Option<WriterLease> {
        self.writers.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
            .ok().map(|_| WriterLease(Arc::clone(self)))
    }

    fn begin_detach(self: &Arc<Self>) -> Result<DetachGuard, String> {
        self.writers.compare_exchange(0, SEALED, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| DetachGuard(Some(Arc::clone(self))))
            .map_err(|n| if n == SEALED {
                "正在断开加速盘".into()
            } else {
                format!("仍有 {n} 个可写文件句柄，请先关闭正在使用这些文件的程序，再重试。")
            })
    }

    fn active_writers(&self) -> u64 {
        let n = self.writers.load(Ordering::Acquire);
        if n == SEALED { 0 } else { n }
    }

    fn register_write_activity(&self, path: String, now_sec: u64) -> Arc<WriteActivityRecord> {
        let rec = Arc::new(WriteActivityRecord {
            path: RwLock::new(path),
            bytes_written: AtomicU64::new(0),
            last_write_sec: AtomicU64::new(now_sec),
            active: AtomicBool::new(true),
        });
        let mut recent = self.recent_writes.lock().unwrap();
        while recent.len() >= 24 {
            if let Some(idx) = recent.iter().position(|r| !r.active.load(Ordering::Acquire)) {
                recent.remove(idx);
            } else {
                recent.pop_front();
            }
        }
        recent.push_back(Arc::clone(&rec));
        rec
    }

    fn recent_writes_snapshot(&self, drive_prefix: Option<&str>, limit: usize) -> Vec<WriteActivityItem> {
        let records: Vec<Arc<WriteActivityRecord>> = self.recent_writes.lock().unwrap().iter().cloned().collect();
        let mut by_key: HashMap<String, WriteActivityItem> = HashMap::new();
        for rec in records {
            let bytes = rec.bytes_written.load(Ordering::Relaxed);
            if bytes == 0 {
                continue;
            }
            let raw_path = rec.path.read().unwrap().clone();
            let display_path = match drive_prefix {
                Some(prefix) if !raw_path.is_empty() => format!("{prefix}\\{raw_path}"),
                Some(prefix) => prefix.to_string(),
                None => raw_path,
            };
            let key = display_path.to_ascii_lowercase();
            let active = rec.active.load(Ordering::Acquire);
            let last_sec = rec.last_write_sec.load(Ordering::Relaxed);
            by_key
                .entry(key)
                .and_modify(|item| {
                    item.bytes_written = item.bytes_written.saturating_add(bytes);
                    item.active |= active;
                    if last_sec >= item.last_write_sec {
                        item.last_write_sec = last_sec;
                        item.path = display_path.clone();
                    }
                })
                .or_insert(WriteActivityItem {
                    path: display_path,
                    bytes_written: bytes,
                    active,
                    last_write_sec: last_sec,
                });
        }
        let mut items: Vec<_> = by_key.into_values().collect();
        items.sort_by(|a, b| {
            b.active
                .cmp(&a.active)
                .then_with(|| b.last_write_sec.cmp(&a.last_write_sec))
                .then_with(|| b.bytes_written.cmp(&a.bytes_written))
        });
        items.truncate(limit);
        items
    }

    fn clear_inactive_writes(&self) {
        let mut recent = self.recent_writes.lock().unwrap();
        recent.retain(|r| r.active.load(Ordering::Acquire));
        for r in recent.iter() {
            r.bytes_written.store(0, Ordering::Relaxed);
        }
    }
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

    fn invalidate_meta_subtree(&self, rel_lower: &str) {
        let mut cache = self.meta_cache.lock().unwrap();
        cache.remove(rel_lower);
        let prefix = format!("{rel_lower}\\");
        cache.retain(|k, _| !k.starts_with(&prefix));
    }
}

#[inline]
fn align_alloc_size(sz: u64) -> u64 {
    sz.saturating_add(4095) & !4095
}

fn ffi_guard(name: &'static str, f: impl FnOnce() -> i32) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(status) => status,
        Err(_) => {
            crate::log_util::log_info(&format!("[WinFsp] 回调 {name} 捕获到内部 panic，已安全拦截"));
            STATUS_INTERNAL_ERROR
        }
    }
}

fn ffi_guard_void(name: &'static str, f: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(f)).is_err() {
        crate::log_util::log_info(&format!("[WinFsp] 回调 {name} 捕获到内部 panic，已安全拦截"));
    }
}

struct OpenHandle {
    _writer: Option<WriterLease>,
    write_record: OnceLock<Arc<WriteActivityRecord>>,
    path_state: RwLock<(String, PathBuf)>,
    is_dir: bool,
    slot_id: AtomicU64,
    file_size: AtomicU64,
    wrote_any: AtomicBool,
    new_write_only: AtomicBool,
    has_write_access: bool,
    dir_buf: Mutex<*mut c_void>,
    cached_info: Mutex<FspFileInfo>,
}

impl OpenHandle {
    fn current_rel_and_path(&self, st: &FsState) -> (String, PathBuf) {
        if !self.is_dir {
            let slot_id = self.slot_id.load(Ordering::Relaxed) as u32;
            if slot_id != 0 {
                if let Some((slot_rel, full_path)) = st.backend.slot_path_and_rel(slot_id) {
                    let rel_lower = match &st.slot_namespace {
                        Some(ns) => slot_rel
                            .strip_prefix(&format!("{ns}\\"))
                            .unwrap_or(&slot_rel)
                            .to_string(),
                        None => slot_rel,
                    };
                    return (rel_lower, full_path);
                }
            }
        }
        self.path_state.read().unwrap().clone()
    }

    fn display_rel_path(source_dir: &Path, full_path: &Path) -> String {
        full_path
            .strip_prefix(source_dir)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| full_path.to_string_lossy().into_owned())
    }

    fn update_path(&self, st: &FsState, rel_lower: String, full_path: PathBuf) {
        if let Some(rec) = self.write_record.get() {
            *rec.path.write().unwrap() = Self::display_rel_path(&st.source_dir, &full_path);
        }
        *self.path_state.write().unwrap() = (rel_lower, full_path);
    }

    fn snapshot_file_info(&self, out: &mut FspFileInfo) {
        let mut info = *self.cached_info.lock().unwrap();
        if !self.is_dir {
            let sz = self.file_size.load(Ordering::Relaxed);
            info.file_size = sz;
            info.allocation_size = align_alloc_size(sz);
        }
        *out = info;
    }
}

unsafe impl Send for OpenHandle {}
unsafe impl Sync for OpenHandle {}

impl Drop for OpenHandle {
    fn drop(&mut self) {
        if let Some(rec) = self.write_record.get() {
            rec.active.store(false, Ordering::Release);
        }
        if let Ok(ptr) = self.dir_buf.get_mut() {
            if !ptr.is_null() {
                if let Some(api) = load_winfsp_api() {
                    unsafe { (api.delete_dir_buf)(ptr) };
                }
                *ptr = null_mut();
            }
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
    out.allocation_size = align_alloc_size(out.file_size);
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
    ffi_guard("cb_get_volume_info", || unsafe {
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
    })
}

unsafe extern "system" fn cb_get_security_by_name(
    fs: *mut FspFileSystemHead,
    file_name: *mut u16,
    p_attrs: *mut u32,
    _sd: *mut c_void,
    p_sd_size: *mut usize,
) -> i32 {
    ffi_guard("cb_get_security_by_name", || unsafe {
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
    })
}

/// 基础安全描述符透传（先尝试读取物理文件真实 ACL；若 NAS/exFAT 不支持则安全回退到标准宽松 SDDL，提升游戏与安装程序兼容性）
unsafe extern "system" fn cb_get_security(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    sec_desc: *mut c_void,
    p_sec_desc_size: *mut usize,
) -> i32 {
    ffi_guard("cb_get_security", || unsafe {
        const OWNER_GROUP_DACL: u32 = 0x0000_0007;
        const SDDL_REVISION_1: u32 = 1;

        if p_sec_desc_size.is_null() {
            return STATUS_SUCCESS;
        }
        let st = fs_state(fs);
        let h = &*(ctx as *const OpenHandle);
        let (_, cur_path) = h.current_rel_and_path(st);
        let wide_path: Vec<u16> = cur_path.as_os_str().encode_wide().chain(Some(0)).collect();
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
    })
}

unsafe extern "system" fn cb_open(
    fs: *mut FspFileSystemHead,
    file_name: *mut u16,
    create_options: u32,
    granted_access: u32,
    p_ctx: *mut *mut c_void,
    file_info: *mut FspFileInfo,
) -> i32 {
    ffi_guard("cb_open", || unsafe {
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
        let writer = if !is_dir && granted_access & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0 {
            let Some(lease) = st.stats.open_writer() else { return STATUS_MEDIA_WRITE_PROTECTED; };
            Some(lease)
        } else {
            None
        };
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
            st.backend.acquire_open_handle(id);
            info.file_size = sz;
            info.allocation_size = align_alloc_size(sz);
            (id as u64, sz)
        } else {
            (0, 0)
        };
        if !file_info.is_null() {
            *file_info = info;
        }
        let handle = Box::new(OpenHandle {
            _writer: writer,
            write_record: OnceLock::new(),
            path_state: RwLock::new((rel_lower, full_path)),
            is_dir,
            slot_id: AtomicU64::new(slot_id),
            file_size: AtomicU64::new(logical_size),
            wrote_any: AtomicBool::new(false),
            new_write_only: AtomicBool::new(false),
            has_write_access: granted_access & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0,
            dir_buf: Mutex::new(null_mut()),
            cached_info: Mutex::new(info),
        });
        *p_ctx = Box::into_raw(handle) as *mut c_void;
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_create(
    fs: *mut FspFileSystemHead,
    file_name: *mut u16,
    create_options: u32,
    granted_access: u32,
    file_attributes: u32,
    _sd: *mut c_void,
    _allocation_size: u64,
    p_ctx: *mut *mut c_void,
    file_info: *mut FspFileInfo,
) -> i32 {
    ffi_guard("cb_create", || unsafe {
        let st = fs_state(fs);
        if st.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        st.engine.notify_foreground_activity();
        let name = wide_to_string(file_name);
        let (rel_lower, full_path) = resolve_paths(st, &name);
        let is_dir = (create_options & FILE_DIRECTORY_FILE) != 0;
        let writer = if !is_dir {
            let Some(lease) = st.stats.open_writer() else { return STATUS_MEDIA_WRITE_PROTECTED; };
            Some(lease)
        } else {
            None
        };
        let sanitized_attrs = file_attributes & (0x01 | 0x02 | 0x04 | 0x20 | 0x80);
        let immediate_attrs = sanitized_attrs & !0x01; // READONLY 延迟到关闭/刷盘后再应用，避免新建写入受阻
        let defer_readonly = (sanitized_attrs & 0x01) != 0;

        let (created_file, meta) = if is_dir {
            if let Err(e) = fs::create_dir(&full_path) {
                return io_err_to_ntstatus(e);
            }
            if sanitized_attrs != 0 {
                let wide: Vec<u16> = full_path.as_os_str().encode_wide().chain(Some(0)).collect();
                let _ = SetFileAttributesW(wide.as_ptr(), sanitized_attrs | FILE_ATTRIBUTE_DIRECTORY);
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
            if immediate_attrs != 0 && immediate_attrs != FILE_ATTRIBUTE_NORMAL {
                let wide: Vec<u16> = full_path.as_os_str().encode_wide().chain(Some(0)).collect();
                let _ = SetFileAttributesW(wide.as_ptr(), immediate_attrs);
            }
            let m = match f.metadata() {
                Ok(m) => m,
                Err(e) => return io_err_to_ntstatus(e),
            };
            (Some(Arc::new(f)), m)
        };

        let mut info = FspFileInfo::default();
        fill_file_info(&meta, &mut info);
        if defer_readonly && !is_dir {
            info.file_attributes |= 0x01;
        }
        st.put_metadata_cache(rel_lower.clone(), meta.clone());
        if !file_info.is_null() {
            *file_info = info;
        }
        let slot_id = if !is_dir {
            let id = st
                .backend
                .resolve_slot(&st.slot_key(&rel_lower), &full_path, 0, meta.last_write_time());
            st.backend.acquire_open_handle(id);
            if let Some(f) = created_file {
                st.backend.register_write_handle(id, f);
            }
            if defer_readonly {
                st.backend
                    .record_pending_basic_info(id, Some(sanitized_attrs), None, None, None);
            }
            id as u64
        } else {
            0
        };
        let handle = Box::new(OpenHandle {
            _writer: writer,
            write_record: OnceLock::new(),
            path_state: RwLock::new((rel_lower, full_path)),
            is_dir,
            slot_id: AtomicU64::new(slot_id),
            file_size: AtomicU64::new(0),
            wrote_any: AtomicBool::new(false),
            new_write_only: AtomicBool::new(!is_dir),
            has_write_access: granted_access & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0,
            dir_buf: Mutex::new(null_mut()),
            cached_info: Mutex::new(info),
        });
        *p_ctx = Box::into_raw(handle) as *mut c_void;
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_close(fs: *mut FspFileSystemHead, ctx: *mut c_void) {
    ffi_guard_void("cb_close", || unsafe {
        let st = fs_state(fs);
        if !ctx.is_null() {
            let handle = Box::from_raw(ctx as *mut OpenHandle);
            let slot_id = handle.slot_id.load(Ordering::Relaxed) as u32;
            if handle.wrote_any.load(Ordering::Relaxed) {
                let _slot_write = st.backend.slot_write_lock(slot_id);
                let (cur_rel, cur_path) = handle.current_rel_and_path(st);
                st.invalidate_meta(&cur_rel);
                if !handle.is_dir && !st.engine.is_defer_write_enabled() {
                    st.backend.close_direct_writer(slot_id, &cur_path);
                }
            }
            if !handle.is_dir && slot_id != 0 {
                st.backend.release_open_handle(slot_id);
            }
            drop(handle);
        }
    });
}

unsafe extern "system" fn cb_get_file_info(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    file_info: *mut FspFileInfo,
) -> i32 {
    ffi_guard("cb_get_file_info", || unsafe {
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
    })
}

unsafe extern "system" fn cb_read(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    buffer: *mut c_void,
    offset: u64,
    length: u32,
    p_bytes: *mut u32,
) -> i32 {
    ffi_guard("cb_read", || unsafe {
        let st = fs_state(fs);
        let h = &*(ctx as *const OpenHandle);
        if h.is_dir {
            return STATUS_INVALID_DEVICE_REQUEST;
        }
        if offset >= MAX_SLOT_FILE_SIZE {
            *p_bytes = 0;
            return STATUS_END_OF_FILE;
        }
        let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
        let file_size = st
            .backend
            .logical_file_size(slot_id)
            .unwrap_or_else(|| h.file_size.load(Ordering::Relaxed))
            .min(MAX_SLOT_FILE_SIZE);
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
        match st.engine.read_file_with_breakdown(voff, slice, h.has_write_access) {
            Ok(read) => {
                if let Some(pacing) = &st.pacing {
                    pacing.observe(slot_id, read.max_origin_latency);
                }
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
    })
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
    ffi_guard("cb_write", || unsafe {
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
        // 让路时不能占用文件槽位锁、引擎锁或源盘锁。
        if let Some(pacing) = &st.pacing {
            if length > 0 && st.engine.should_pace_direct_writes() {
                pacing.admit(slot_id, length);
            }
        }
        // 按槽位序列化并发写，彻底杜绝并发追加写丢偏移、未写完先扩容和失败回滚误截断并发写！
        let _slot_write = st.backend.slot_write_lock(slot_id);
        let mut range_err: Option<i32> = None;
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
                let Some(end_off) = actual_off.checked_add(write_len as u64) else {
                    range_err = Some(STATUS_INVALID_PARAMETER);
                    return None;
                };
                if end_off > MAX_SLOT_FILE_SIZE {
                    range_err = Some(STATUS_FILE_TOO_LARGE);
                    return None;
                }
                let new_size = cur_size.max(end_off);
                if new_size > cur_size {
                    st.backend.grow_slot_size(slot_id, new_size, st.engine.is_defer_write_enabled());
                }
                let voff = VirtualFileSpaceBackend::virtual_offset(slot_id, actual_off);
                Some((voff, write_len, (cur_size, new_size, write_len)))
            },
            |&(cur_size, new_size, _)| {
                if new_size > cur_size {
                    h.file_size.store(new_size, Ordering::Relaxed);
                }
                h.wrote_any.store(true, Ordering::Relaxed);
                let (cur_rel, _) = h.current_rel_and_path(st);
                st.invalidate_meta(&cur_rel);
            },
            |&(cur_size, new_size, _)| {
                if new_size > cur_size {
                    st.backend.rollback_grown_slot_size(slot_id, cur_size, new_size);
                    h.file_size.store(cur_size, Ordering::Relaxed);
                }
            },
        );
        if let Some(status) = range_err {
            *p_bytes = 0;
            return status;
        }
        match write_res {
            Ok(Some((_, _, write_len))) => {
                st.stats.write.fetch_add(write_len as u64, Ordering::Relaxed);
                let now_sec = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let rec = h.write_record.get_or_init(|| {
                    let (_, full) = h.current_rel_and_path(st);
                    st.stats.register_write_activity(
                        OpenHandle::display_rel_path(&st.source_dir, &full),
                        now_sec,
                    )
                });
                rec.bytes_written.fetch_add(write_len as u64, Ordering::Relaxed);
                rec.last_write_sec.store(now_sec, Ordering::Relaxed);
                *p_bytes = write_len as u32;
                if !file_info.is_null() {
                    h.snapshot_file_info(&mut *file_info);
                }
                STATUS_SUCCESS
            }
            Ok(None) => {
                *p_bytes = 0;
                if !file_info.is_null() {
                    if let Some(sz) = st.backend.logical_file_size(slot_id) {
                        h.file_size.store(sz, Ordering::Relaxed);
                    }
                    h.snapshot_file_info(&mut *file_info);
                }
                STATUS_SUCCESS
            }
            Err(e) => {
                *p_bytes = 0;
                io_err_to_ntstatus(e)
            }
        }
    })
}

unsafe extern "system" fn cb_flush(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    file_info: *mut FspFileInfo,
) -> i32 {
    ffi_guard("cb_flush", || unsafe {
        let st = fs_state(fs);
        if st.engine.io_is_frozen() {
            return io_err_to_ntstatus(io::Error::new(io::ErrorKind::NotConnected, "缓存正在停止"));
        }
        let handle = (ctx as *const OpenHandle).as_ref();
        if let Some(h) = handle.filter(|h| !h.is_dir) {
            let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
            let _slot_write = st.backend.slot_write_lock(slot_id);
            let result = st.engine.flush_file_range_from_client(
                VirtualFileSpaceBackend::virtual_offset(slot_id, 0),
                SLOT_OFFSET_MASK,
                || st.backend.flush_file(
                    slot_id,
                    !st.read_only && (h.has_write_access || h.wrote_any.load(Ordering::Relaxed)),
                ),
            );
            if let Err(e) = result {
                return io_err_to_ntstatus(e);
            }
            if !file_info.is_null() {
                if let Some(sz) = st.backend.logical_file_size(slot_id) {
                    h.file_size.store(sz, Ordering::Relaxed);
                }
                h.snapshot_file_info(&mut *file_info);
            }
            return STATUS_SUCCESS;
        }
        if let Err(e) = st.engine.flush_from_client() {
            return io_err_to_ntstatus(e);
        }
        if let Some(h) = handle {
            if !file_info.is_null() {
                h.snapshot_file_info(&mut *file_info);
            }
        }
        st.backend.save_slot_table_throttled();
        STATUS_SUCCESS
    })
}

unsafe fn set_file_size_inner(
    st: &FsState,
    h: &OpenHandle,
    new_size: u64,
    set_allocation_size: u8,
    file_info: *mut FspFileInfo,
) -> i32 {
    if st.read_only {
        return STATUS_MEDIA_WRITE_PROTECTED;
    }
    if h.is_dir {
        return STATUS_INVALID_DEVICE_REQUEST;
    }
    if new_size > MAX_SLOT_FILE_SIZE {
        return STATUS_FILE_TOO_LARGE;
    }
    let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
    let _slot_write = st.backend.slot_write_lock(slot_id);
    let cur_size = st
        .backend
        .logical_file_size(slot_id)
        .unwrap_or_else(|| h.file_size.load(Ordering::Relaxed));
    // Windows/WinFsp 语义：若缩减 AllocationSize 低于当前 FileSize，必须同步截断 FileSize！
    let should_apply = set_allocation_size == 0 || new_size < cur_size;
    if should_apply {
        let (cur_rel, cur_path) = h.current_rel_and_path(st);
        let result = st.engine.resize_file(
            VirtualFileSpaceBackend::virtual_offset(slot_id, 0),
            new_size,
            || {
                st.backend
                    .logical_file_size(slot_id)
                    .unwrap_or_else(|| h.file_size.load(Ordering::Relaxed))
            },
            |old_size| {
                if new_size < old_size && st.engine.is_defer_write_enabled() {
                    st.backend.mark_deferred_truncate(slot_id, new_size);
                } else if new_size != old_size {
                    st.backend.resize_physical(slot_id, &cur_path, new_size)?;
                }
                h.file_size.store(new_size, Ordering::Relaxed);
                h.wrote_any.store(true, Ordering::Relaxed);
                st.invalidate_meta(&cur_rel);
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

unsafe extern "system" fn cb_set_file_size(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    new_size: u64,
    set_allocation_size: u8,
    file_info: *mut FspFileInfo,
) -> i32 {
    ffi_guard("cb_set_file_size", || unsafe {
        set_file_size_inner(
            fs_state(fs),
            &*(ctx as *const OpenHandle),
            new_size,
            set_allocation_size,
            file_info,
        )
    })
}

unsafe extern "system" fn cb_overwrite(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    attrs: u32,
    replace_attrs: u8,
    _alloc: u64,
    file_info: *mut FspFileInfo,
) -> i32 {
    ffi_guard("cb_overwrite", || unsafe {
        let st = fs_state(fs);
        let h = &*(ctx as *const OpenHandle);
        let status = set_file_size_inner(st, h, 0, 0, null_mut());
        if status != STATUS_SUCCESS {
            return status;
        }
        let sanitized = attrs & (0x01 | 0x02 | 0x04 | 0x20 | 0x80);
        if sanitized != 0 {
            let final_attrs = {
                let mut info = h.cached_info.lock().unwrap();
                let next = if replace_attrs != 0 {
                    sanitized
                } else {
                    (info.file_attributes & (0x01 | 0x02 | 0x04 | 0x20 | 0x80)) | sanitized
                };
                info.file_attributes = next;
                next
            };
            let slot_id = h.slot_id.load(Ordering::Relaxed) as u32;
            if slot_id != 0 {
                st.backend
                    .record_pending_basic_info(slot_id, Some(final_attrs), None, None, None);
            }
        }
        h.wrote_any.store(true, Ordering::Relaxed);
        if !file_info.is_null() {
            h.snapshot_file_info(&mut *file_info);
        }
        STATUS_SUCCESS
    })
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
    ffi_guard("cb_set_basic_info", || unsafe {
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
            if upd_attrs.is_some() || upd_ctime.is_some() || upd_atime.is_some() || upd_wtime.is_some() {
                let (cur_rel, _) = h.current_rel_and_path(st);
                st.invalidate_meta(&cur_rel);
            }
        }
        if !file_info.is_null() {
            h.snapshot_file_info(&mut *file_info);
        }
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_can_delete(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    file_name: *mut u16,
) -> i32 {
    ffi_guard("cb_can_delete", || unsafe {
        let st = fs_state(fs);
        if st.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let h = &*(ctx as *const OpenHandle);
        if h.is_dir {
            let path = if !file_name.is_null() {
                resolve_paths(st, &wide_to_string(file_name)).1
            } else {
                h.current_rel_and_path(st).1
            };
            match fs::read_dir(&path).and_then(|mut entries| entries.next().transpose()) {
                Ok(Some(_)) => return STATUS_DIRECTORY_NOT_EMPTY,
                Err(error) => return io_err_to_ntstatus(error),
                Ok(None) => {}
            }
        }
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_cleanup(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    file_name: *mut u16,
    flags: u32,
) {
    ffi_guard_void("cb_cleanup", || unsafe {
        let st = fs_state(fs);
        if st.read_only {
            return;
        }
        let h = &*(ctx as *const OpenHandle);
        // WinFsp 在内核态追踪 FILE_DELETE_ON_CLOSE，仅在最后一个句柄关闭时置位 FSP_CLEANUP_DELETE
        if (flags & FSP_CLEANUP_DELETE) != 0 {
            st.engine.notify_foreground_activity();
            let (rel, path) = if !file_name.is_null() {
                resolve_paths(st, &wide_to_string(file_name))
            } else {
                h.current_rel_and_path(st)
            };
            if h.is_dir {
                st.invalidate_meta_subtree(&rel);
            } else {
                st.invalidate_meta(&rel);
            }
            st.backend.delete_path_safely(&st.slot_key(&rel), &path, h.is_dir, &st.engine);
        }
    });
}

unsafe extern "system" fn cb_rename(
    fs: *mut FspFileSystemHead,
    ctx: *mut c_void,
    file_name: *mut u16,
    new_file_name: *mut u16,
    replace_if_exists: u8,
) -> i32 {
    ffi_guard("cb_rename", || unsafe {
        let st = fs_state(fs);
        if st.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        st.engine.notify_foreground_activity();
        let h = &*(ctx as *const OpenHandle);
        let (old_rel, old_full) = resolve_paths(st, &wide_to_string(file_name));
        let new_name = wide_to_string(new_file_name);
        let (new_rel, new_full) = resolve_paths(st, &new_name);
        if old_rel != new_rel && new_full.exists() && replace_if_exists == 0 {
            return STATUS_OBJECT_NAME_COLLISION;
        }
        match st.backend.rename_path_safely(
            &st.slot_key(&old_rel),
            &st.slot_key(&new_rel),
            &old_full,
            &new_full,
            h.is_dir,
            replace_if_exists != 0,
            &st.engine,
        ) {
            Ok(()) => {
                h.update_path(st, new_rel.clone(), new_full);
                if h.is_dir {
                    st.invalidate_meta_subtree(&old_rel);
                    st.invalidate_meta_subtree(&new_rel);
                } else {
                    st.invalidate_meta(&old_rel);
                    st.invalidate_meta(&new_rel);
                }
                STATUS_SUCCESS
            }
            Err(e) => io_err_to_ntstatus(e),
        }
    })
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
    ffi_guard("cb_read_directory", || unsafe {
        let Some(api) = load_winfsp_api() else {
            return STATUS_INVALID_DEVICE_REQUEST;
        };
        let st = fs_state(fs);
        let h = &*(ctx as *const OpenHandle);
        if !h.is_dir {
            return STATUS_INVALID_DEVICE_REQUEST;
        }

        let (dir_rel, dir_full) = h.current_rel_and_path(st);
        let mut db_ptr = h.dir_buf.lock().unwrap();
        let reset: u8 = if marker.is_null() { 1 } else { 0 };
        let mut status = STATUS_SUCCESS;

        if (api.acquire_dir_buf)(&mut *db_ptr, reset, &mut status) != 0 {
            st.engine.notify_foreground_activity();
            let mut dir_info = FspDirInfoBuf::new();

            if !dir_rel.is_empty() {
                if let Ok(meta) = fs::metadata(&dir_full) {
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

            let entries = fs::read_dir(&dir_full);
            if let Ok(entries) = entries {
                let prefix = if dir_rel.is_empty() {
                    String::new()
                } else {
                    format!("{dir_rel}\\")
                };
                let mut slot_path = st.slot_namespace.as_ref().map(|name| format!("{name}\\"));
                let slot_prefix_len = slot_path.as_ref().map_or(0, String::len);
                for result in entries {
                    let (entry, meta) =
                        match result.and_then(|entry| entry.metadata().map(|meta| (entry, meta))) {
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
                        if let Some((size_ovr, basic_ovr)) = st.backend.slot_dir_overlay(key) {
                            if let Some(logical) = size_ovr {
                                dir_info.file_info.file_size = logical;
                                dir_info.file_info.allocation_size = align_alloc_size(logical);
                            }
                            if let Some(basic) = basic_ovr {
                                if let Some(a) = basic.attrs {
                                    dir_info.file_info.file_attributes = a;
                                }
                                if let Some(ct) = basic.ctime {
                                    dir_info.file_info.creation_time = ct;
                                }
                                if let Some(at) = basic.atime {
                                    dir_info.file_info.last_access_time = at;
                                }
                                if let Some(wt) = basic.wtime {
                                    dir_info.file_info.last_write_time = wt;
                                    dir_info.file_info.change_time = wt;
                                }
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

        let _ = (api.read_dir_buf)(&mut *db_ptr, marker, buffer, length, p_bytes);
        STATUS_SUCCESS
    })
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

#[test]
fn detach_waits_for_all_writers_and_rolls_back_on_failure() {
    let counters = Arc::new(VolumeCounters::default());
    let first = counters.open_writer().unwrap();
    let second = counters.open_writer().unwrap();
    drop(first);
    assert!(counters.begin_detach().is_err());
    drop(second);
    let guard = counters.begin_detach().unwrap();
    assert!(counters.open_writer().is_none());
    drop(guard);
    assert!(counters.open_writer().is_some());
    counters.begin_detach().unwrap().commit();
    assert!(counters.open_writer().is_none());
}

#[test]
fn write_activity_merges_paths_and_prioritizes_active_writers() {
    let counters = Arc::new(VolumeCounters::default());
    let first = counters.register_write_activity("VMware\\Ubuntu.vmdk".into(), 100);
    first.bytes_written.fetch_add(4096, Ordering::Relaxed);
    first.active.store(false, Ordering::Release);

    let second = counters.register_write_activity("vmware\\ubuntu.vmdk".into(), 120);
    second.bytes_written.fetch_add(8192, Ordering::Relaxed);
    second.active.store(false, Ordering::Release);

    let active = counters.register_write_activity("kali.7z".into(), 110);
    active.bytes_written.fetch_add(1024, Ordering::Relaxed);

    let list = counters.recent_writes_snapshot(Some("W:"), 5);
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].path, "W:\\kali.7z");
    assert!(list[0].active);
    assert_eq!(list[0].bytes_written, 1024);
    assert_eq!(list[1].path, "W:\\vmware\\ubuntu.vmdk");
    assert!(!list[1].active);
    assert_eq!(list[1].bytes_written, 12288);

    counters.clear_inactive_writes();
    let after_reset = counters.recent_writes_snapshot(None, 5);
    assert!(after_reset.is_empty());
}

impl WinFspMountHandle {
    pub(crate) fn begin_detach(&self) -> Result<DetachGuard, String> {
        self.stats.begin_detach()
    }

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
            pacing: (engine.config().adaptive_write_pacing
                && source_dir.to_string_lossy().to_ascii_lowercase().starts_with(r"\\?\volume{"))
                .then(pacing::ReadPriority::default),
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

    pub fn active_writers(&self) -> u64 {
        self.stats.active_writers()
    }

    pub fn recent_writes(&self, drive_prefix: Option<&str>, limit: usize) -> Vec<WriteActivityItem> {
        self.stats.recent_writes_snapshot(drive_prefix, limit)
    }

    pub fn reset_stats(&self) {
        for counter in [&self.stats.read, &self.stats.write, &self.stats.l1, &self.stats.l2] {
            counter.store(0, Ordering::Relaxed);
        }
        self.stats.clear_inactive_writes();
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
