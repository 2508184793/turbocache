use super::ffi::{FileTime, SetFileAttributesW, SetFileTime, SLOT_OFFSET_MASK, SLOT_SHIFT};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use turbocache_core::l2::{crc32_ieee, replace_cache_metadata};
use turbocache_core::{BlockBackend, CacheEngine};

const SLOT_BIN_MAGIC: &[u8; 8] = b"TCFSLTS2";

pub(crate) fn join_rel_path(root: &Path, rel: &str) -> PathBuf {
    let trimmed = rel.trim_start_matches('\\').trim_start_matches('/');
    if trimmed.is_empty() {
        root.to_path_buf()
    } else if trimmed.contains('/') {
        root.join(trimmed.replace('/', "\\"))
    } else {
        root.join(trimmed)
    }
}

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

/// 延迟落盘的文件基础元数据（时间戳与只读/隐藏/归档属性），避免前台复制/游戏更新时同步打 SMB
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PendingBasicInfo {
    pub attrs: Option<u32>,
    pub ctime: Option<u64>,
    pub atime: Option<u64>,
    pub wtime: Option<u64>,
}

impl PendingBasicInfo {
    fn is_empty(&self) -> bool {
        self.attrs.is_none() && self.ctime.is_none() && self.atime.is_none() && self.wtime.is_none()
    }

    fn merge(&mut self, attrs: Option<u32>, ctime: Option<u64>, atime: Option<u64>, wtime: Option<u64>) {
        if attrs.is_some() {
            self.attrs = attrs;
        }
        if ctime.is_some() {
            self.ctime = ctime;
        }
        if atime.is_some() {
            self.atime = atime;
        }
        if wtime.is_some() {
            self.wtime = wtime;
        }
    }
}

#[derive(Debug, Clone)]
struct SlotEntry {
    full_path: PathBuf,
    rel_key: String,
    file_size: u64,
    persisted_size: u64,
    written_locally: bool,
    pending_truncate: Option<u64>,
    pending_basic: Option<PendingBasicInfo>,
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
    entries: Vec<(u32, Arc<File>, std::time::Instant)>,
}

impl HandlePool {
    fn new(max_handles: usize) -> Self {
        Self {
            max_handles,
            entries: Vec::with_capacity(max_handles),
        }
    }

    fn get_or_open(&mut self, slot_id: u32, path: &Path) -> io::Result<Arc<File>> {
        let now = std::time::Instant::now();
        if let Some(idx) = self.entries.iter().position(|(id, _, _)| *id == slot_id) {
            let mut entry = self.entries.remove(idx);
            entry.2 = now;
            let arc = Arc::clone(&entry.1);
            self.entries.push(entry);
            return Ok(arc);
        }
        let f = Arc::new(File::open(path)?);
        if self.entries.len() >= self.max_handles {
            self.entries.remove(0);
        }
        self.entries.push((slot_id, Arc::clone(&f), now));
        Ok(f)
    }

    fn get_or_open_rw(&mut self, slot_id: u32, path: &Path) -> io::Result<Arc<File>> {
        let now = std::time::Instant::now();
        if let Some(idx) = self.entries.iter().position(|(id, _, _)| *id == slot_id) {
            let mut entry = self.entries.remove(idx);
            entry.2 = now;
            let arc = Arc::clone(&entry.1);
            self.entries.push(entry);
            return Ok(arc);
        }
        let f = Arc::new(OpenOptions::new().read(true).write(true).open(path)?);
        if self.entries.len() >= self.max_handles {
            self.entries.remove(0);
        }
        self.entries.push((slot_id, Arc::clone(&f), now));
        Ok(f)
    }

    fn insert_existing(&mut self, slot_id: u32, file: Arc<File>) {
        self.entries.retain(|(id, _, _)| *id != slot_id);
        if self.entries.len() >= self.max_handles {
            self.entries.remove(0);
        }
        self.entries.push((slot_id, file, std::time::Instant::now()));
    }

    fn evict_slot(&mut self, slot_id: u32) {
        self.entries.retain(|(id, _, _)| *id != slot_id);
    }

    fn evict_idle(&mut self, max_idle: std::time::Duration) {
        self.entries.retain(|(_, _, ts)| ts.elapsed() < max_idle);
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

fn seek_write_all(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        let n = file.seek_write(data, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "seek_write returned 0"));
        }
        offset += n as u64;
        data = &data[n..];
    }
    Ok(())
}

fn apply_basic_info_to_disk(path: &Path, info: &PendingBasicInfo, rw_file: Option<&File>) -> io::Result<()> {
    // 1. 若有时间戳变更，优先使用已打开的可写句柄（或短开句柄）调用 Win32 SetFileTime
    if info.ctime.is_some() || info.atime.is_some() || info.wtime.is_some() {
        let owned;
        let target_file = match rw_file {
            Some(f) => f,
            None => {
                owned = OpenOptions::new().write(true).open(path)?;
                &owned
            }
        };
        {
            let ct = info.ctime.map(FileTime::from_u64);
            let at = info.atime.map(FileTime::from_u64);
            let wt = info.wtime.map(FileTime::from_u64);
            let ok = unsafe {
                SetFileTime(
                    target_file.as_raw_handle() as isize,
                    ct.as_ref().map_or(std::ptr::null(), |v| v as *const FileTime),
                    at.as_ref().map_or(std::ptr::null(), |v| v as *const FileTime),
                    wt.as_ref().map_or(std::ptr::null(), |v| v as *const FileTime),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }

    // 2. 回写标准文件属性（只读 0x01 / 隐藏 0x02 / 系统 0x04 / 归档 0x20 / 常规 0x80）
    if let Some(raw_attrs) = info.attrs {
        let sanitized = raw_attrs & (0x01 | 0x02 | 0x04 | 0x20 | 0x80);
        if sanitized != 0 {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            if unsafe { SetFileAttributesW(wide.as_ptr(), sanitized) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// 多文件虚拟块空间后端（将目录/NAS/原盘中所有文件映射到 CacheEngine 64 位块空间）
pub struct VirtualFileSpaceBackend {
    verified_slot_table: bool,
    slot_table_bin_path: PathBuf,
    legacy_slot_table_json_path: PathBuf,
    registry: RwLock<SlotRegistry>,
    read_pool: Mutex<HandlePool>,
    write_pool: Mutex<HandlePool>,
    io_gate: RwLock<()>,
    metadata_writes: [Mutex<()>; 64],
    dirty_table: AtomicBool,
    last_slot_save: Mutex<std::time::Instant>,
}

impl VirtualFileSpaceBackend {
    pub fn new(source_dir: PathBuf, slot_table_path: PathBuf) -> Self {
        Self::open_slots(slot_table_path, false, |key| Some(join_rel_path(&source_dir, key)))
            .expect("single-root slot loading is infallible")
    }

    pub fn new_group(
        roots: &HashMap<String, PathBuf>,
        slot_table_path: PathBuf,
    ) -> io::Result<Self> {
        Self::open_slots(slot_table_path, true, |key| {
            let (namespace, rel) = key.split_once('\\')?;
            roots.get(namespace).map(|root| join_rel_path(root, rel))
        })
    }

    fn open_slots(
        slot_table_path: PathBuf,
        strict: bool,
        resolve: impl Fn(&str) -> Option<PathBuf>,
    ) -> io::Result<Self> {
        let (bin_path, legacy_json_path) = if slot_table_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            (slot_table_path.with_extension("bin"), slot_table_path)
        } else {
            let json = slot_table_path.with_extension("json");
            (slot_table_path, json)
        };

        let mut reg = SlotRegistry {
            next_slot_id: 1,
            by_fingerprint: HashMap::new(),
            by_rel_key: HashMap::new(),
            by_id: HashMap::new(),
        };

        // 优先加载紧凑二进制槽位表 (*.bin)，兼容回退读取旧版 *.json
        let binary = Self::load_binary_slots(&bin_path);
        let binary_valid = binary.is_some();
        let loaded = binary.or_else(|| Self::load_legacy_json_slots(&legacy_json_path));
        let verified_slot_table = binary_valid || (!bin_path.exists() && loaded.is_some());
        if strict && loaded.is_none() && (bin_path.exists() || legacy_json_path.exists()) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "共享缓存的文件索引无法读取"));
        }
        if let Some(table) = loaded {
            reg.next_slot_id = table.next_slot_id.max(1);
            for s in table.slots {
                let full_path = resolve(&s.rel_key).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "共享缓存的原卷已变化")
                })?;
                reg.by_fingerprint
                    .insert((s.rel_key.clone(), s.file_size, s.last_write_time), s.slot_id);
                reg.by_rel_key.insert(s.rel_key.clone(), s.slot_id);
                reg.by_id.insert(
                    s.slot_id,
                    SlotEntry {
                        full_path,
                        rel_key: s.rel_key,
                        file_size: s.file_size,
                        persisted_size: s.file_size,
                        written_locally: false,
                        pending_truncate: None,
                        pending_basic: None,
                        last_write_time: s.last_write_time,
                    },
                );
                if s.slot_id >= reg.next_slot_id {
                    reg.next_slot_id = s.slot_id + 1;
                }
            }
        }

        Ok(Self {
            verified_slot_table,
            slot_table_bin_path: bin_path,
            legacy_slot_table_json_path: legacy_json_path,
            registry: RwLock::new(reg),
            read_pool: Mutex::new(HandlePool::new(128)),
            write_pool: Mutex::new(HandlePool::new(64)),
            io_gate: RwLock::new(()),
            metadata_writes: std::array::from_fn(|_| Mutex::new(())),
            dirty_table: AtomicBool::new(false),
            last_slot_save: Mutex::new(std::time::Instant::now()),
        })
    }

    pub fn quarantinable_address(&self, offset: u64) -> bool {
        self.verified_slot_table
            && !self.registry.read().unwrap().by_id.contains_key(&((offset >> SLOT_SHIFT) as u32))
    }

    fn load_binary_slots(path: &Path) -> Option<PersistedSlotTable> {
        let bytes = fs::read(path).ok()?;
        // 头部: magic(8) + next_slot_id(4) + count(4) + crc32(4) = 20
        if bytes.len() < 20 || &bytes[0..8] != SLOT_BIN_MAGIC {
            return None;
        }
        let next_slot_id = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
        let count = u32::from_le_bytes(bytes[12..16].try_into().ok()?) as usize;
        let expected_crc = u32::from_le_bytes(bytes[16..20].try_into().ok()?);
        let payload = &bytes[20..];
        if crc32_ieee(payload) != expected_crc {
            return None;
        }
        let mut slots = Vec::with_capacity(count);
        let mut off = 0usize;
        for _ in 0..count {
            if off + 22 > payload.len() {
                return None;
            }
            let slot_id = u32::from_le_bytes(payload[off..off + 4].try_into().ok()?);
            let file_size = u64::from_le_bytes(payload[off + 4..off + 12].try_into().ok()?);
            let last_write_time = u64::from_le_bytes(payload[off + 12..off + 20].try_into().ok()?);
            let key_len = u16::from_le_bytes(payload[off + 20..off + 22].try_into().ok()?) as usize;
            off += 22;
            if off + key_len > payload.len() {
                return None;
            }
            let rel_key = std::str::from_utf8(&payload[off..off + key_len]).ok()?.to_string();
            off += key_len;
            slots.push(PersistedSlot {
                slot_id,
                rel_key,
                file_size,
                last_write_time,
            });
        }
        Some(PersistedSlotTable { next_slot_id, slots })
    }

    fn load_legacy_json_slots(path: &Path) -> Option<PersistedSlotTable> {
        let raw = fs::read_to_string(path).ok()?;
        serde_json::from_str::<PersistedSlotTable>(&raw).ok()
    }

    /// 解析打开文件对应的虚拟槽位：
    /// - 若该文件在缓存中仍有未刷盘脏块或延迟截断，则保留当前槽位以保护本地未落盘修改；
    /// - 若该文件已干净（无脏块）但底层磁盘的 `file_size` 或 `last_write_time` 发生变化（例如其他设备修改了 NAS 文件），
    ///   立即失效旧槽位的全部干净缓存块并分配新槽位，杜绝返回旧缓存内容！
    pub fn resolve_slot_for_open(
        &self,
        rel_key_lower: &str,
        full_path: &Path,
        disk_file_size: u64,
        last_write_time: u64,
        engine: &CacheEngine,
    ) -> (u32, u64) {
        {
            let reg = self.registry.read().unwrap();
            let Some(&id) = reg.by_rel_key.get(rel_key_lower) else {
                drop(reg);
                let id = self.resolve_slot(rel_key_lower, full_path, disk_file_size, last_write_time);
                return (id, disk_file_size);
            };
            if reg.by_id.get(&id).is_some_and(|entry| {
                !entry.written_locally
                    && entry.pending_truncate.is_none()
                    && entry.file_size == disk_file_size
                    && entry.last_write_time == last_write_time
            }) {
                // The normal open reuses an unchanged slot without locking the cache engine.
                return (id, disk_file_size);
            }
        }
        let mut stale_to_trim: Option<(u32, u64)> = None;
        {
            let mut reg = self.registry.write().unwrap();
            if let Some(&existing_id) = reg.by_rel_key.get(rel_key_lower) {
                if let Some(entry) = reg.by_id.get_mut(&existing_id) {
                    let vstart = Self::virtual_offset(existing_id, 0);
                    let vend = vstart.saturating_add(SLOT_OFFSET_MASK);
                    let has_local_dirty =
                        entry.pending_truncate.is_some() || engine.has_dirty_in_range(vstart, vend);

                    if has_local_dirty {
                        let sz = if entry.pending_truncate.is_some() {
                            entry.file_size
                        } else {
                            entry.file_size.max(disk_file_size)
                        };
                        return (existing_id, sz);
                    }

                    // 本地无未刷脏块：清理历史 written_locally 标记，严格校验 (size, mtime)
                    entry.written_locally = false;
                    if entry.file_size == disk_file_size
                        && entry.last_write_time == last_write_time
                    {
                        return (existing_id, disk_file_size);
                    }

                    // 外部设备或本机旁路改动了底层文件 -> 立即撤除旧槽位并准备 TRIM 旧干净缓存！
                    let old_size = entry.file_size;
                    if let Some(removed) = reg.by_id.remove(&existing_id) {
                        reg.by_rel_key.remove(rel_key_lower);
                        reg.by_fingerprint.remove(&(
                            removed.rel_key,
                            removed.file_size,
                            removed.last_write_time,
                        ));
                    }
                    self.read_pool.lock().unwrap().evict_slot(existing_id);
                    self.write_pool.lock().unwrap().evict_slot(existing_id);
                    self.dirty_table.store(true, Ordering::Relaxed);
                    stale_to_trim = Some((existing_id, old_size));
                }
            }
        }
        if let Some((old_slot, old_size)) = stale_to_trim {
            if old_size > 0 {
                let _ = engine.trim(Self::virtual_offset(old_slot, 0), old_size);
            }
        }
        let id = self.resolve_slot(rel_key_lower, full_path, disk_file_size, last_write_time);
        (id, disk_file_size)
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
            self.write_pool.lock().unwrap().evict_slot(old_id);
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
                persisted_size: file_size,
                written_locally: false,
                pending_truncate: None,
                pending_basic: None,
                last_write_time,
            },
        );
        self.dirty_table.store(true, Ordering::Relaxed);
        slot_id
    }

    pub fn logical_size_by_rel(&self, rel_key_lower: &str) -> Option<u64> {
        let reg = self.registry.read().unwrap();
        let id = reg.by_rel_key.get(rel_key_lower)?;
        reg.by_id.get(id).map(|e| e.file_size)
    }

    pub fn logical_file_size(&self, slot_id: u32) -> Option<u64> {
        self.registry.read().unwrap().by_id.get(&slot_id).map(|e| e.file_size)
    }

    pub fn register_write_handle(&self, slot_id: u32, file: Arc<File>) {
        self.write_pool.lock().unwrap().insert_existing(slot_id, file);
    }

    pub fn update_slot_size(&self, slot_id: u32, new_size: u64, new_mtime: Option<u64>, update_persisted: bool) {
        let mut reg = self.registry.write().unwrap();
        let updated_fps = if let Some(entry) = reg.by_id.get_mut(&slot_id) {
            let mtime = new_mtime.unwrap_or(entry.last_write_time);
            if entry.file_size == new_size && entry.last_write_time == mtime && !update_persisted {
                return;
            }
            let old_fp = (entry.rel_key.clone(), entry.file_size, entry.last_write_time);
            entry.file_size = new_size;
            entry.written_locally = true;
            if update_persisted {
                entry.persisted_size = new_size;
            } else if new_size < entry.persisted_size {
                entry.persisted_size = new_size;
            }
            entry.last_write_time = mtime;
            let new_fp = (entry.rel_key.clone(), new_size, mtime);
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

    pub fn grow_slot_size(&self, slot_id: u32, min_size: u64) {
        let mut reg = self.registry.write().unwrap();
        let updated_fps = if let Some(entry) = reg.by_id.get_mut(&slot_id) {
            if min_size <= entry.file_size {
                return;
            }
            let old_fp = (entry.rel_key.clone(), entry.file_size, entry.last_write_time);
            entry.file_size = min_size;
            entry.written_locally = true;
            let new_fp = (entry.rel_key.clone(), min_size, entry.last_write_time);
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

    pub fn rollback_grown_slot_size(&self, slot_id: u32, prev_size: u64, attempted_size: u64) {
        let mut reg = self.registry.write().unwrap();
        let updated_fps = if let Some(entry) = reg.by_id.get_mut(&slot_id) {
            if entry.file_size != attempted_size || entry.persisted_size > prev_size {
                return;
            }
            let old_fp = (entry.rel_key.clone(), entry.file_size, entry.last_write_time);
            entry.file_size = prev_size;
            let new_fp = (entry.rel_key.clone(), prev_size, entry.last_write_time);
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

    pub fn mark_deferred_truncate(&self, slot_id: u32, new_size: u64) {
        let mut reg = self.registry.write().unwrap();
        let updated_fps = if let Some(entry) = reg.by_id.get_mut(&slot_id) {
            let old_fp = (entry.rel_key.clone(), entry.file_size, entry.last_write_time);
            entry.file_size = new_size;
            entry.persisted_size = entry.persisted_size.min(new_size);
            entry.written_locally = true;
            entry.pending_truncate = Some(entry.pending_truncate.map_or(new_size, |size| size.min(new_size)));
            let new_fp = (entry.rel_key.clone(), new_size, entry.last_write_time);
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

    /// 记录延迟落盘的 FileTime 与文件属性，由后台空闲元数据同步或 flush() 异步写回物理盘
    pub fn record_pending_basic_info(
        &self,
        slot_id: u32,
        attrs: Option<u32>,
        ctime: Option<u64>,
        atime: Option<u64>,
        wtime: Option<u64>,
    ) {
        if attrs.is_none() && ctime.is_none() && atime.is_none() && wtime.is_none() {
            return;
        }
        let mut reg = self.registry.write().unwrap();
        if let Some(entry) = reg.by_id.get_mut(&slot_id) {
            entry
                .pending_basic
                .get_or_insert_with(PendingBasicInfo::default)
                .merge(attrs, ctime, atime, wtime);
            if let Some(wt) = wtime {
                entry.last_write_time = wt;
            }
            self.dirty_table.store(true, Ordering::Relaxed);
        }
    }

    pub fn resize_physical(&self, slot_id: u32, path: &Path, new_size: u64) -> io::Result<()> {
        let _gate = self.io_gate.write().unwrap();
        let (source_path, pending_truncate) = self.registry.read().unwrap().by_id.get(&slot_id)
            .map(|entry| (entry.full_path.clone(), entry.pending_truncate))
            .unwrap_or_else(|| (path.to_path_buf(), None));
        self.apply_source_size_with_retry(slot_id, &source_path, pending_truncate, new_size)?;
        let mut reg = self.registry.write().unwrap();
        if let Some(entry) = reg.by_id.get_mut(&slot_id) {
            entry.pending_truncate = None;
        }
        drop(reg);
        self.update_slot_size(slot_id, new_size, None, true);
        Ok(())
    }

    fn apply_source_size_with_retry(
        &self,
        slot_id: u32,
        path: &Path,
        pending_truncate: Option<u64>,
        new_size: u64,
    ) -> io::Result<Arc<File>> {
        let file = self.write_pool.lock().unwrap().get_or_open_rw(slot_id, path)?;
        if let Err(err) = Self::apply_source_size(&file, pending_truncate, new_size) {
            self.write_pool.lock().unwrap().evict_slot(slot_id);
            let fresh = self.write_pool.lock().unwrap().get_or_open_rw(slot_id, path)?;
            Self::apply_source_size(&fresh, pending_truncate, new_size).map_err(|_| err)?;
            return Ok(fresh);
        }
        Ok(file)
    }

    fn apply_source_size(file: &File, pending_truncate: Option<u64>, new_size: u64) -> io::Result<()> {
        // A logical extension must not erase an earlier deferred shrink. Applying
        // the smaller EOF first lets the filesystem zero the extended region.
        if let Some(cutoff) = pending_truncate.filter(|&cutoff| cutoff < new_size) {
            file.set_len(cutoff)?;
        }
        file.set_len(new_size)
    }

    pub fn invalidate_rel_path(&self, rel_key_lower: &str) -> Option<(u32, u64)> {
        let mut reg = self.registry.write().unwrap();
        if let Some(old_id) = reg.by_rel_key.remove(rel_key_lower) {
            self.read_pool.lock().unwrap().evict_slot(old_id);
            self.write_pool.lock().unwrap().evict_slot(old_id);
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

    pub fn delete_path_safely(
        &self,
        rel_key_lower: &str,
        full_path: &Path,
        is_dir: bool,
        engine: &CacheEngine,
    ) {
        let deleted = engine.retire_deleted_file(|| {
            let _gate = self.io_gate.write().unwrap();
            let slot = {
                let registry = self.registry.read().unwrap();
                registry.by_rel_key.get(rel_key_lower)
                    .and_then(|id| registry.by_id.get(id).map(|entry| (*id, entry.file_size)))
            };
            if let Some((id, _)) = slot {
                self.read_pool.lock().unwrap().evict_slot(id);
                self.write_pool.lock().unwrap().evict_slot(id);
            }
            let retired = slot.map(|(id, size)| (Self::virtual_offset(id, 0), size, SLOT_OFFSET_MASK));
            for attempt in 0..5 {
                let result = if is_dir { fs::remove_dir(full_path) } else { fs::remove_file(full_path) };
                match result {
                    Ok(()) => return Ok(retired),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(retired),
                    Err(e) if attempt == 4 => return Err(e),
                    Err(_) => {
                        if attempt == 0 {
                            self.release_all_handles();
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                }
            }
            unreachable!()
        });
        match deleted {
            Ok(()) => { self.invalidate_rel_path(rel_key_lower); }
            Err(e) => {
                crate::log_util::log_info(&format!("[Delete] 无法移除 {} 的缓存槽位：{e}", full_path.display()));
            }
        }
    }

    pub fn rename_path_safely(
        &self,
        old_rel_lower: &str,
        new_rel_lower: &str,
        old_full: &Path,
        new_full: &Path,
        is_dir: bool,
        engine: &CacheEngine,
    ) -> io::Result<()> {
        // WinFsp serializes namespace changes and guards I/O on the file being
        // renamed. Snapshot the slots without holding the registry during flush.
        let affected_slots = {
            let registry = self.registry.read().unwrap();
            [old_rel_lower, new_rel_lower].map(|key| {
                let &id = registry.by_rel_key.get(key)?;
                let entry = registry.by_id.get(&id)?;
                Some((id, entry.file_size, entry.pending_truncate.is_some() || entry.pending_basic.is_some()))
            })
        };
        let needs_flush = if is_dir {
            let stats = engine.metrics_snapshot();
            stats.l1_dirty_blocks > 0 || stats.l2_dirty_blocks > 0
        } else {
            affected_slots.iter().flatten().any(|&(id, _, pending)| {
                let start = Self::virtual_offset(id, 0);
                pending || engine.has_dirty_in_range(start, start.saturating_add(SLOT_OFFSET_MASK))
            })
        };
        if needs_flush {
            engine.flush_from_client()?;
        }

        let invalidated = {
            let _gate = self.io_gate.write().unwrap();
            let source_prefix = format!("{old_rel_lower}\\");
            let destination_prefix = format!("{new_rel_lower}\\");
            let matches_path = |key: &str, exact: &str, prefix: &str| {
                key == exact || (is_dir && key.starts_with(prefix))
            };
            let (moving, replaced) = {
                let registry = self.registry.read().unwrap();
                if is_dir {
                    let mut moving = Vec::new();
                    let mut replaced = Vec::new();
                    for (key, &id) in &registry.by_rel_key {
                        if matches_path(key, old_rel_lower, &source_prefix) {
                            moving.push((key.clone(), id));
                        } else if matches_path(key, new_rel_lower, &destination_prefix) {
                            replaced.push((key.clone(), id));
                        }
                    }
                    (moving, replaced)
                } else {
                    let lookup = |key: &str| registry.by_rel_key.get(key).map(|&id| (key.to_owned(), id));
                    let moving = lookup(old_rel_lower).into_iter().collect();
                    let replaced = if old_rel_lower == new_rel_lower {
                        Vec::new()
                    } else {
                        lookup(new_rel_lower).into_iter().collect()
                    };
                    (moving, replaced)
                }
            };
            {
                let mut reads = self.read_pool.lock().unwrap();
                let mut writes = self.write_pool.lock().unwrap();
                let ids: HashSet<_> = moving.iter().chain(&replaced).map(|(_, id)| *id).collect();
                reads.entries.retain(|(id, _, _)| !ids.contains(id));
                writes.entries.retain(|(id, _, _)| !ids.contains(id));
            }
            fs::rename(old_full, new_full)?;
            let invalidated: Vec<_> = replaced.iter()
                .filter_map(|(key, _)| self.invalidate_rel_path(key))
                .collect();
            let mut registry = self.registry.write().unwrap();
            for (key, id) in moving {
                if let Some(entry) = registry.by_id.get_mut(&id) {
                    // Keep source slot IDs stable across a rename so cache data,
                    // later flushes and pending metadata follow the new path.
                    let old_fingerprint = (key.clone(), entry.file_size, entry.last_write_time);
                    let new_key = format!("{new_rel_lower}{}", &key[old_rel_lower.len()..]);
                    let suffix: PathBuf = entry.full_path.components().skip(old_full.components().count()).collect();
                    entry.full_path = if suffix.as_os_str().is_empty() {
                        new_full.to_path_buf()
                    } else {
                        new_full.join(suffix)
                    };
                    entry.rel_key = new_key.clone();
                    let new_fingerprint = (new_key.clone(), entry.file_size, entry.last_write_time);
                    registry.by_fingerprint.remove(&old_fingerprint);
                    registry.by_fingerprint.insert(new_fingerprint, id);
                    registry.by_rel_key.remove(&key);
                    registry.by_rel_key.insert(new_key, id);
                    self.dirty_table.store(true, Ordering::Relaxed);
                }
            }
            invalidated
        };
        for (slot, size) in invalidated {
            if size > 0 {
                let _ = engine.trim(Self::virtual_offset(slot, 0), size);
            }
        }
        Ok(())
    }

    /// 取出并关闭该槽位的写句柄，同时直接复用句柄读取 (file_size, last_write_time)，省去额外路径查盘
    pub fn release_write_handle_with_meta(&self, slot_id: u32) -> Option<(u64, u64)> {
        use std::os::windows::fs::MetadataExt;
        let handle = {
            let mut pool = self.write_pool.lock().unwrap();
            let pos = pool.entries.iter().position(|(id, _, _)| *id == slot_id)?;
            pool.entries.remove(pos).1
        };
        let meta = handle.metadata().ok()?;
        let res = (meta.file_size(), meta.last_write_time());
        drop(handle);
        Some(res)
    }

    pub fn release_write_handle(&self, slot_id: u32) {
        self.write_pool.lock().unwrap().evict_slot(slot_id);
    }

    pub fn release_all_handles(&self) {
        self.read_pool.lock().unwrap().clear();
        self.write_pool.lock().unwrap().clear();
    }

    pub fn save_slot_table_throttled(&self) {
        if !self.dirty_table.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut last) = self.last_slot_save.try_lock() {
            if last.elapsed().as_secs() >= 5 {
                if let Err(error) = self.save_slot_table_locked(&mut last) {
                    crate::log_util::log_info(&format!("[L2] 保存源文件槽位表失败，稍后重试：{error}"));
                }
            }
        }
    }

    /// 紧凑二进制持久化槽位表（CRC32 + 原子替换，数十万文件毫秒级落盘），并自动清理已迁移的旧 .json
    pub fn save_slot_table(&self) -> io::Result<()> {
        self.save_slot_table_locked(&mut self.last_slot_save.lock().unwrap())
    }

    fn save_slot_table_locked(&self, last: &mut std::time::Instant) -> io::Result<()> {
        if !self.dirty_table.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        *last = std::time::Instant::now();
        let result = self.write_slot_table();
        if result.is_err() {
            self.dirty_table.store(true, Ordering::Relaxed);
        }
        result
    }

    fn write_slot_table(&self) -> io::Result<()> {
        let (next_slot_id, slots): (u32, Vec<PersistedSlot>) = {
            let reg = self.registry.read().unwrap();
            let list = reg
                .by_id
                .iter()
                .map(|(&slot_id, e)| PersistedSlot {
                    slot_id,
                    rel_key: e.rel_key.clone(),
                    file_size: e.file_size,
                    last_write_time: e.last_write_time,
                })
                .collect();
            (reg.next_slot_id, list)
        };

        let mut payload = Vec::with_capacity(slots.len() * 48);
        let mut written_count: u32 = 0;
        for s in &slots {
            let key_bytes = s.rel_key.as_bytes();
            if key_bytes.len() > u16::MAX as usize {
                continue;
            }
            payload.extend_from_slice(&s.slot_id.to_le_bytes());
            payload.extend_from_slice(&s.file_size.to_le_bytes());
            payload.extend_from_slice(&s.last_write_time.to_le_bytes());
            payload.extend_from_slice(&(key_bytes.len() as u16).to_le_bytes());
            payload.extend_from_slice(key_bytes);
            written_count = written_count.saturating_add(1);
        }
        let crc = crc32_ieee(&payload);
        let mut buf = Vec::with_capacity(20 + payload.len());
        buf.extend_from_slice(SLOT_BIN_MAGIC);
        buf.extend_from_slice(&next_slot_id.to_le_bytes());
        buf.extend_from_slice(&written_count.to_le_bytes());
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&payload);

        if let Some(parent) = self.slot_table_bin_path.parent() {
            fs::create_dir_all(parent)?;
        }
        replace_cache_metadata(&self.slot_table_bin_path, &buf)?;
        if self.legacy_slot_table_json_path.exists() {
            let _ = fs::remove_file(&self.legacy_slot_table_json_path);
        }
        Ok(())
    }

    pub fn virtual_offset(slot_id: u32, file_offset: u64) -> u64 {
        ((slot_id as u64) << SLOT_SHIFT) | (file_offset & SLOT_OFFSET_MASK)
    }

    fn sync_file_metadata(&self, slot_id: u32, flush_all_truncates: bool) -> io::Result<()> {
        let _metadata = self.metadata_writes[slot_id as usize % self.metadata_writes.len()].lock().unwrap();
        let (path, size, truncate, basic) = {
            let reg = self.registry.read().unwrap();
            let Some(entry) = reg.by_id.get(&slot_id) else { return Ok(()); };
            (
                entry.full_path.clone(),
                entry.file_size,
                entry.pending_truncate.filter(|_| flush_all_truncates || entry.persisted_size >= entry.file_size),
                entry.pending_basic.clone().filter(|info| !info.is_empty()),
            )
        };
        if let Some(cutoff) = truncate {
            self.apply_source_size_with_retry(slot_id, &path, Some(cutoff), size)?;
            if let Some(entry) = self.registry.write().unwrap().by_id.get_mut(&slot_id) {
                if entry.file_size == size && entry.pending_truncate == Some(cutoff) {
                    entry.pending_truncate = None;
                    entry.persisted_size = size;
                }
            }
        }
        if let Some(info) = basic {
            let rw = self.write_pool.lock().unwrap().get_or_open_rw(slot_id, &path).ok();
            apply_basic_info_to_disk(&path, &info, rw.as_deref())?;
            if let Some(entry) = self.registry.write().unwrap().by_id.get_mut(&slot_id) {
                if entry.pending_basic.as_ref() == Some(&info) {
                    entry.pending_basic = None;
                }
            }
        }
        Ok(())
    }

    fn sync_pending_items(&self, flush_all_truncates: bool, max_files: usize) -> io::Result<bool> {
        let files: Vec<_> = self.registry.read().unwrap().by_id.iter()
            .filter(|(_, entry)| {
                entry.pending_basic.as_ref().is_some_and(|info| !info.is_empty())
                    || (entry.pending_truncate.is_some() && (flush_all_truncates || entry.persisted_size >= entry.file_size))
            })
            .take(max_files)
            .map(|(&slot_id, _)| slot_id)
            .collect();
        let more_ready = files.len() == max_files;
        for slot_id in files {
            let _gate = self.io_gate.read().unwrap();
            self.sync_file_metadata(slot_id, flush_all_truncates)?;
        }
        Ok(more_ready)
    }

    pub fn flush_file(&self, slot_id: u32, has_write_access: bool) -> io::Result<()> {
        let _gate = self.io_gate.read().unwrap();
        let cached_file = self.write_pool.lock().unwrap().entries.iter()
            .find(|(id, _, _)| *id == slot_id)
            .map(|(_, file, _)| Arc::clone(file));
        let file = match (cached_file, has_write_access) {
            (Some(file), _) => Some(file),
            (None, true) => {
                let path = self.registry.read().unwrap().by_id.get(&slot_id)
                    .map(|entry| entry.full_path.clone())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "无法定位要刷盘的源文件"))?;
                Some(Arc::new(OpenOptions::new().write(true).open(path)?))
            }
            (None, false) => None,
        };
        self.sync_file_metadata(slot_id, true)?;
        if let Some(file) = file {
            file.sync_all()?;
        }
        Ok(())
    }
}

impl BlockBackend for VirtualFileSpaceBackend {
    fn total_bytes(&self) -> u64 {
        u64::MAX / 2
    }

    fn supports_background_readahead(&self) -> bool {
        // The source is opened with buffered Windows file handles. A second read
        // stream competes for the same disk or SMB connection and can read blocks
        // again while they are still waiting to be gathered into L2.
        false
    }

    fn readable_end_for_offset(&self, offset: u64) -> u64 {
        let slot_id = (offset >> SLOT_SHIFT) as u32;
        let reg = self.registry.read().unwrap();
        match reg.by_id.get(&slot_id) {
            Some(e) => Self::virtual_offset(slot_id, e.file_size),
            None => offset,
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let _gate = self.io_gate.read().unwrap();
        let slot_id = (offset >> SLOT_SHIFT) as u32;
        let file_off = offset & SLOT_OFFSET_MASK;
        let (path, persisted_size) = {
            let reg = self.registry.read().unwrap();
            match reg.by_id.get(&slot_id) {
                Some(e) => (e.full_path.clone(), e.persisted_size),
                None => {
                    buf.fill(0);
                    return Ok(());
                }
            }
        };

        if file_off >= persisted_size {
            buf.fill(0);
            return Ok(());
        }

        let valid_len = (persisted_size - file_off).min(buf.len() as u64) as usize;
        let file = self.read_pool.lock().unwrap().get_or_open(slot_id, &path)?;
        if let Err(err) = seek_read_padded(&file, file_off, &mut buf[..valid_len]) {
            self.read_pool.lock().unwrap().evict_slot(slot_id);
            let fresh = self.read_pool.lock().unwrap().get_or_open(slot_id, &path)?;
            seek_read_padded(&fresh, file_off, &mut buf[..valid_len]).map_err(|_| err)?;
        }
        if valid_len < buf.len() {
            buf[valid_len..].fill(0);
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let _gate = self.io_gate.read().unwrap();
        let slot_id = (offset >> SLOT_SHIFT) as u32;
        let file_off = offset & SLOT_OFFSET_MASK;
        let (path, max_len, pending_truncate) = {
            let reg = self.registry.read().unwrap();
            match reg.by_id.get(&slot_id) {
                Some(e) => (e.full_path.clone(), e.file_size, e.pending_truncate),
                None => return Err(io::Error::new(io::ErrorKind::NotFound, "无法定位待写数据的源文件槽位")),
            }
        };
        if file_off >= max_len {
            return Ok(());
        }
        let write_len = (data.len() as u64).min(max_len - file_off) as usize;
        if write_len == 0 {
            return Ok(());
        }

        let file = if let Some(cutoff) = pending_truncate {
            let f = self.apply_source_size_with_retry(slot_id, &path, Some(cutoff), max_len)?;
            if let Some(entry) = self.registry.write().unwrap().by_id.get_mut(&slot_id) {
                if entry.file_size == max_len && entry.pending_truncate == Some(cutoff) {
                    entry.pending_truncate = None;
                    entry.persisted_size = max_len;
                }
            }
            f
        } else {
            self.write_pool.lock().unwrap().get_or_open_rw(slot_id, &path)?
        };
        if let Err(err) = seek_write_all(&file, file_off, &data[..write_len]) {
            self.write_pool.lock().unwrap().evict_slot(slot_id);
            let fresh = self.write_pool.lock().unwrap().get_or_open_rw(slot_id, &path)?;
            seek_write_all(&fresh, file_off, &data[..write_len]).map_err(|_| err)?;
        }

        let end_off = file_off + write_len as u64;
        {
            let mut reg = self.registry.write().unwrap();
            if let Some(entry) = reg.by_id.get_mut(&slot_id) {
                if end_off > entry.persisted_size {
                    entry.persisted_size = end_off;
                }
            }
        }
        Ok(())
    }

    fn sync_pending_metadata(&self) -> io::Result<bool> {
        // The engine holds its source-write lock for this idle pass.
        // Limit the work so a mass copy cannot leave foreground writes queued
        // behind metadata updates for the entire file registry.
        let more_ready = self.sync_pending_items(false, 32)?;
        // 回收空闲超过 2 秒的写句柄与超过 5 秒的读句柄，防止其他设备/程序访问 NAS 或本地文件时发生句柄占用冲突！
        self.write_pool
            .lock()
            .unwrap()
            .evict_idle(std::time::Duration::from_secs(2));
        self.read_pool
            .lock()
            .unwrap()
            .evict_idle(std::time::Duration::from_secs(5));
        self.save_slot_table_throttled();
        Ok(more_ready)
    }

    fn flush(&self) -> io::Result<()> {
        self.sync_pending_items(true, usize::MAX)?;
        let handles: Vec<Arc<File>> = self
            .write_pool
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|(_, f, _)| Arc::clone(f))
            .collect();
        for f in handles {
            f.sync_data()?;
        }
        self.write_pool.lock().unwrap().clear();
        self.save_slot_table()
    }

    fn sync_cache_metadata(&self) -> io::Result<()> {
        self.save_slot_table()
    }
}

impl Drop for VirtualFileSpaceBackend {
    fn drop(&mut self) {
        let _ = self.save_slot_table();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_rename_and_file_flush_leave_unrelated_metadata_alone() {
        use std::os::windows::fs::MetadataExt;
        use turbocache_core::{BlockSize, CacheStrategy, CacheTaskConfig, DeferWriteConfig,
            GatherInterval, PrefetchConfig, TargetBackendConfig};
        let dir = std::env::temp_dir().join(format!("turbocache-scoped-flush-{}", std::process::id()));
        let source = dir.join("old");
        let destination = dir.join("new");
        fs::create_dir_all(&source).unwrap();
        let path = source.join("Payload.bin");
        fs::write(&path, b"payload").unwrap();
        let backend = Arc::new(VirtualFileSpaceBackend::new(dir.clone(), dir.join("slots.bin")));
        let slot_id = backend.resolve_slot("old\\payload.bin", &path, 7, 0);
        let unrelated_id = backend.resolve_slot("unavailable.bin", &dir.join("unavailable.bin"), 0, 0);
        let file_time = 133_000_000_000_000_000;
        backend.record_pending_basic_info(slot_id, None, None, None, Some(file_time));
        backend.record_pending_basic_info(unrelated_id, None, None, None, Some(file_time));
        let config = CacheTaskConfig {
            id: "scoped-flush".into(),
            name: "Scoped flush".into(),
            target: TargetBackendConfig::DirectoryProxy { source_dir: dir.clone(), mount_point: None },
            block_size: BlockSize::Kb4, strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 1, l1_read_ratio_percent: Some(100),
            l2_enabled: false, l2_storage_path: None, l2_size_mb: 0, l2_auto_size: false,
            l2_read_ratio_percent: None, l2_gather_interval: GatherInterval::Instant, l2_trim_enabled: true,
            defer_write: DeferWriteConfig { enabled: false, ..DeferWriteConfig::default() },
            prefetch: PrefetchConfig::default(),
        };
        let engine = Arc::new(CacheEngine::new(config, Arc::clone(&backend) as Arc<dyn BlockBackend>).unwrap());
        backend.rename_path_safely("old", "new", &source, &destination, true, &engine).unwrap();
        assert_eq!(backend.logical_size_by_rel("old\\payload.bin"), None);
        assert_eq!(backend.logical_size_by_rel("new\\payload.bin"), Some(7));
        engine.flush_file_from_client(|| backend.flush_file(slot_id, true)).unwrap();
        let renamed = destination.join("Payload.bin");
        assert_eq!(fs::metadata(&renamed).unwrap().last_write_time(), file_time);
        assert_eq!(fs::read(&renamed).unwrap(), b"payload");
        assert!(backend.registry.read().unwrap().by_id[&unrelated_id].pending_basic.is_some());
        if std::env::var_os("TURBOCACHE_TEST_WINFSP_MOUNTS").is_some() {
            #[link(name = "kernel32")]
            extern "system" {
                fn GetLogicalDrives() -> u32;
            }
            let used = unsafe { GetLogicalDrives() };
            assert_ne!(used, 0);
            let free = (3u8..26).rev().find(|index| used & (1 << index) == 0).unwrap();
            let drive = format!("{}:", char::from(b'A' + free));
            let mount = super::super::WinFspMountHandle::mount_with_options(
                dir.clone(), drive.clone(), "TurboCache flush test".into(), Arc::clone(&backend),
                Arc::clone(&engine), false, None, None, None,
            ).unwrap();
            fs::rename(format!(r"{drive}\new"), format!(r"{drive}\final")).unwrap();
            let file = OpenOptions::new().write(true).open(format!(r"{drive}\final\Payload.bin")).unwrap();
            seek_write_all(&file, 0, b"changed").unwrap();
            file.sync_all().unwrap();
            drop(file);
            assert_eq!(fs::read(dir.join("final").join("Payload.bin")).unwrap(), b"changed");
            drop(mount);
        }
        backend.invalidate_rel_path("unavailable.bin");
        engine.shutdown().unwrap();
        drop(engine);
        drop(backend);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deletion_retires_dirty_blocks_beyond_the_recorded_file_size() {
        use turbocache_core::{BlockSize, CacheStrategy, CacheTaskConfig, DeferWriteConfig,
            GatherInterval, PrefetchConfig, TargetBackendConfig};
        let dir = std::env::temp_dir().join(format!("turbocache-retire-file-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("old.bin");
        File::create(&source).unwrap();
        let vfs = Arc::new(VirtualFileSpaceBackend::new(dir.clone(), dir.join("slots.bin")));
        let id = vfs.resolve_slot("old.bin", &source, 0, 0);
        let cfg = CacheTaskConfig {
            id: "retire".into(), name: "retire".into(),
            target: TargetBackendConfig::DirectoryProxy { source_dir: dir.clone(), mount_point: None },
            block_size: BlockSize::Kb4, strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0, l1_read_ratio_percent: None,
            l2_enabled: true, l2_storage_path: Some(dir.join("test.tcl2")), l2_size_mb: 4, l2_auto_size: false,
            l2_read_ratio_percent: None, l2_gather_interval: GatherInterval::Instant,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig { enabled: true, latency_secs: 120, ..DeferWriteConfig::default() },
            prefetch: PrefetchConfig::default(),
        };
        let engine = CacheEngine::new(cfg, Arc::clone(&vfs) as Arc<dyn BlockBackend>).unwrap();
        let offset = VirtualFileSpaceBackend::virtual_offset(id, 4096);
        engine.write(offset, &[0x5c; 4096]).unwrap();
        assert_eq!(engine.metrics_snapshot().l2_dirty_blocks, 1);
        vfs.delete_path_safely("old.bin", &source, true, &engine);
        assert_eq!(engine.metrics_snapshot().l2_dirty_blocks, 1);
        assert!(source.is_file());
        vfs.delete_path_safely("old.bin", &source, false, &engine);
        assert_eq!(engine.metrics_snapshot().l2_dirty_blocks, 0);
        assert!(!source.exists());
        engine.shutdown().unwrap();
        drop(engine);
        drop(vfs);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn grouped_volumes_share_capacity_without_sharing_block_identity() {
        use turbocache_core::{BlockSize, CacheStrategy, CacheTaskConfig, DeferWriteConfig,
            GatherInterval, PrefetchConfig, TargetBackendConfig};
        let dir = std::env::temp_dir().join(format!("turbocache-group-slots-{}", std::process::id()));
        let first = dir.join("first");
        let second = dir.join("second");
        let roots = HashMap::from([("first".to_owned(), first.clone()), ("second".to_owned(), second.clone())]);
        for (path, byte) in [(&first, 0x31), (&second, 0xb2)] {
            fs::create_dir_all(path).unwrap();
            fs::write(path.join("same.bin"), vec![byte; 4096]).unwrap();
        }
        let table = dir.join("group.bin");
        let vfs = Arc::new(VirtualFileSpaceBackend::new_group(&roots, table.clone()).unwrap());
        let first_slot = vfs.resolve_slot("first\\same.bin", &first.join("same.bin"), 4096, 0);
        let second_slot = vfs.resolve_slot("second\\same.bin", &second.join("same.bin"), 4096, 0);
        assert_ne!(first_slot, second_slot);

        let cfg = CacheTaskConfig {
            id: "group-test".into(), name: "Group".into(),
            target: TargetBackendConfig::WindowsVolumeGroup { volume_letters: vec!["Y:".into(), "Z:".into()] },
            block_size: BlockSize::Kb4, strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 1, l1_read_ratio_percent: Some(100),
            l2_enabled: true, l2_storage_path: Some(dir.join("shared.tcl2")), l2_size_mb: 2, l2_auto_size: false,
            l2_read_ratio_percent: Some(100), l2_gather_interval: GatherInterval::Instant,
            l2_trim_enabled: true, defer_write: DeferWriteConfig { enabled: false, ..DeferWriteConfig::default() },
            prefetch: PrefetchConfig::default(),
        };
        let engine = CacheEngine::new(cfg.clone(), Arc::clone(&vfs) as Arc<dyn BlockBackend>).unwrap();
        let reads = [(first_slot, 0x31), (second_slot, 0xb2)];
        for (slot, expected) in reads {
            let mut data = [0; 4096];
            let offset = VirtualFileSpaceBackend::virtual_offset(slot, 0);
            engine.read(offset, &mut data).unwrap();
            assert_eq!(engine.read_with_breakdown(offset, &mut data).unwrap().l1_bytes, 4096);
            assert_eq!(data, [expected; 4096]);
        }
        let stats = engine.metrics_snapshot();
        assert_eq!(stats.l1_capacity_bytes, 1_048_576);
        assert_eq!(stats.l2_capacity_bytes, 2 * 1_048_576);
        engine.shutdown().unwrap();
        drop(engine);
        drop(vfs);
        assert!(VirtualFileSpaceBackend::new_group(&HashMap::new(), table.clone()).is_err());
        let vfs = Arc::new(VirtualFileSpaceBackend::new_group(&roots, table).unwrap());
        let engine = Arc::new(CacheEngine::new(
            CacheTaskConfig { l1_size_mb: 0, ..cfg },
            Arc::clone(&vfs) as Arc<dyn BlockBackend>,
        ).unwrap());
        for (slot, expected) in reads {
            let mut data = [0; 4096];
            let read = engine.read_with_breakdown(VirtualFileSpaceBackend::virtual_offset(slot, 0), &mut data).unwrap();
            assert_eq!(read.l2_bytes, 4096);
            assert_eq!(data, [expected; 4096]);
        }
        if std::env::var_os("TURBOCACHE_TEST_WINFSP_MOUNTS").is_some() {
            #[link(name = "kernel32")]
            extern "system" {
                fn GetLogicalDrives() -> u32;
            }
            let mask = unsafe { GetLogicalDrives() };
            assert_ne!(mask, 0);
            let mut free = (3u8..26).rev().filter(|index| mask & (1 << index) == 0);
            let mut mounts = Vec::new();
            for (root, namespace, expected) in [(first, "first", 0x31), (second, "second", 0xb2)] {
                let drive = format!("{}:", char::from(b'A' + free.next().expect("available test drive")));
                let mount = super::super::WinFspMountHandle::mount_with_options(
                    root, drive.clone(), "TurboCache test".into(), Arc::clone(&vfs),
                    Arc::clone(&engine), false, None, None, Some(namespace.into()),
                ).unwrap();
                assert_eq!(fs::read(format!("{drive}\\same.bin")).unwrap(), [expected; 4096]);
                assert!(mount.stats().read_bytes >= 4096);
                mounts.push(mount);
            }
        }
        engine.shutdown().unwrap();
        drop(engine);
        drop(vfs);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_binary_slot_table_roundtrip_and_legacy_json_migration() {
        let dir = std::env::temp_dir().join("turbocache_slot_bin_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        let json_path = dir.join("file_slots_test.json");
        let bin_path = dir.join("file_slots_test.bin");

        // 1. 写入旧版 JSON 槽位表，验证无损加载并迁移保存为 .bin
        let legacy = serde_json::json!({
            "next_slot_id": 10,
            "slots": [
                { "slot_id": 3, "rel_key": "games\\a.pak", "file_size": 123456, "last_write_time": 9999 }
            ]
        });
        fs::write(&json_path, legacy.to_string()).unwrap();

        {
            let vfs = VirtualFileSpaceBackend::new(src.clone(), json_path.clone());
            assert_eq!(vfs.logical_size_by_rel("games\\a.pak"), Some(123456));
            let new_id = vfs.resolve_slot("games\\b.pak", &src.join("games\\b.pak"), 654321, 8888);
            assert!(new_id >= 10);
            vfs.save_slot_table().unwrap();
        }
        assert!(bin_path.exists(), "应生成二进制槽位表 *.bin");
        assert!(!json_path.exists(), "迁移完成后应清理旧 *.json");

        // 2. 重启从 .bin 加载校验
        let vfs2 = VirtualFileSpaceBackend::new(src.clone(), json_path.clone());
        assert_eq!(vfs2.logical_size_by_rel("games\\a.pak"), Some(123456));
        assert_eq!(vfs2.logical_size_by_rel("games\\b.pak"), Some(654321));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_external_nas_modification_invalidates_clean_cache() {
        use std::os::windows::fs::MetadataExt;
        use turbocache_core::{
            BlockSize, CacheStrategy, CacheTaskConfig, DeferWriteConfig, DeferWriteMode,
            GatherInterval, PrefetchConfig, TargetBackendConfig,
        };

        let dir = std::env::temp_dir().join("turbocache_nas_ext_mod_test");
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("nas_share");
        fs::create_dir_all(&src).unwrap();

        let file_path = src.join("shared.bin");
        fs::write(&file_path, vec![0xAAu8; 32768]).unwrap();

        let vfs = Arc::new(VirtualFileSpaceBackend::new(
            src.clone(),
            dir.join("slots.bin"),
        ));
        let cfg = CacheTaskConfig {
            id: "nas-test".into(),
            name: "NAS 一致性测试".into(),
            target: TargetBackendConfig::DirectoryProxy {
                source_dir: src.clone(),
                mount_point: None,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 1,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(dir.join("l2.tcl2")),
            l2_size_mb: 2, l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig {
                enabled: true,
                latency_secs: 10,
                mode: DeferWriteMode::Intelligent,
                ignore_busy: false,
                free_cache_on_written: false,
                flush_on_sleep: true,
                skip_flush_on_shutdown: false,
            },
            prefetch: PrefetchConfig {
                prefetch_last_cache: false,
                lock_cache_content: false,
                snapshot_path: None,
            },
        };
        let engine = CacheEngine::new(cfg, Arc::clone(&vfs) as Arc<dyn BlockBackend>).unwrap();

        // 1. 本机写入并刷盘（模拟曾经 written_locally=true 后刷盘变干净的场景）
        let meta1 = fs::metadata(&file_path).unwrap();
        let (slot1, _) = vfs.resolve_slot_for_open(
            "shared.bin",
            &file_path,
            meta1.file_size(),
            meta1.last_write_time(),
            &engine,
        );
        vfs.update_slot_size(slot1, 32768, Some(meta1.last_write_time()), false);
        engine
            .write(VirtualFileSpaceBackend::virtual_offset(slot1, 0), &vec![0xAAu8; 32768])
            .unwrap();
        engine.flush_all().unwrap();

        let mut buf = vec![0u8; 32768];
        engine
            .read(VirtualFileSpaceBackend::virtual_offset(slot1, 0), &mut buf)
            .unwrap();
        assert_eq!(buf, vec![0xAAu8; 32768]);

        // 2. 模拟另一台电脑直接覆盖 NAS 文件（相同大小 32KB，内容变为 0xBB，时间戳递增！）
        fs::write(&file_path, vec![0xBBu8; 32768]).unwrap();
        let meta2 = fs::metadata(&file_path).unwrap();
        let bumped_mtime = meta1.last_write_time().saturating_add(20_000_000);
        let (slot2, sz2) =
            vfs.resolve_slot_for_open("shared.bin", &file_path, meta2.file_size(), bumped_mtime, &engine);
        assert_ne!(slot2, slot1, "外部设备修改文件后必须失效旧槽位并分配新槽位");
        assert_eq!(sz2, 32768);
        engine
            .read(VirtualFileSpaceBackend::virtual_offset(slot2, 0), &mut buf)
            .unwrap();
        assert_eq!(buf, vec![0xBBu8; 32768], "绝不能返回旧缓存 0xAA！");

        // 3. 模拟另一台电脑把文件截断并重写为 16KB 0xCC
        fs::write(&file_path, vec![0xCCu8; 16384]).unwrap();
        let meta3 = fs::metadata(&file_path).unwrap();
        let bumped_mtime3 = bumped_mtime.saturating_add(20_000_000);
        let (slot3, sz3) =
            vfs.resolve_slot_for_open("shared.bin", &file_path, meta3.file_size(), bumped_mtime3, &engine);
        assert_ne!(slot3, slot2);
        assert_eq!(sz3, 16384);
        let mut buf16 = vec![0u8; 16384];
        engine
            .read(VirtualFileSpaceBackend::virtual_offset(slot3, 0), &mut buf16)
            .unwrap();
        assert_eq!(buf16, vec![0xCCu8; 16384]);

        engine.shutdown().unwrap();
        drop(engine);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shrinking_overwritten_file_preserves_prefix_before_truncate_point() {
        use std::os::windows::fs::MetadataExt;
        use turbocache_core::{
            BlockSize, CacheStrategy, CacheTaskConfig, DeferWriteConfig, DeferWriteMode,
            GatherInterval, PrefetchConfig, TargetBackendConfig,
        };

        let dir = std::env::temp_dir().join(format!("turbocache-shrink-file-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let source_dir = dir.join("source");
        fs::create_dir_all(&source_dir).unwrap();
        let file_path = source_dir.join("doc.bin");
        // 原文件 16 KiB 内容为旧数据 0x11
        fs::write(&file_path, vec![0x11u8; 16384]).unwrap();

        let vfs = Arc::new(VirtualFileSpaceBackend::new(
            source_dir.clone(),
            dir.join("slots.bin"),
        ));
        let cfg = CacheTaskConfig {
            id: "shrink-prefix".into(),
            name: "缩短文件保留前半块".into(),
            target: TargetBackendConfig::DirectoryProxy {
                source_dir,
                mount_point: None,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(dir.join("l2.tcl2")),
            l2_size_mb: 2,
            l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig {
                enabled: true,
                latency_secs: 60,
                mode: DeferWriteMode::Intelligent,
                ignore_busy: false,
                free_cache_on_written: false,
                flush_on_sleep: true,
                skip_flush_on_shutdown: false,
            },
            prefetch: PrefetchConfig::default(),
        };
        let engine = CacheEngine::new(cfg, Arc::clone(&vfs) as Arc<dyn BlockBackend>).unwrap();

        let meta = fs::metadata(&file_path).unwrap();
        let (slot_id, _) = vfs.resolve_slot_for_open(
            "doc.bin",
            &file_path,
            meta.file_size(),
            meta.last_write_time(),
            &engine,
        );
        let base = VirtualFileSpaceBackend::virtual_offset(slot_id, 0);

        // 1. 延迟写入覆盖全部 16 KiB 为新数据 0x22
        engine.write(base, &vec![0x22u8; 16384]).unwrap();
        // 2. 缩短文件到 8 KiB（模拟 WinFsp cb_set_file_size）
        engine.trim(base + 8192, 8192).unwrap();
        vfs.mark_deferred_truncate(slot_id, 8192);
        // 3. 刷盘并检查真实落盘文件：必须为 8 KiB 且全部是新数据 0x22！
        engine.flush_all().unwrap();
        let on_disk = fs::read(&file_path).unwrap();
        assert_eq!(on_disk.len(), 8192);
        assert_eq!(on_disk, vec![0x22u8; 8192], "缩短文件后前 8 KiB 必须是新数据 0x22，不能回退成旧数据 0x11");

        // A length change alone must reach the source, even with no dirty blocks.
        engine.resize_file(base, 32768, || 8192, |_| {
            vfs.resize_physical(slot_id, &file_path, 32768)
        }).unwrap();
        assert_eq!(fs::metadata(&file_path).unwrap().len(), 32768);

        engine.write(base + 8192, &[0x33; 24576]).unwrap();
        engine.flush_all().unwrap();
        let before = fs::read(&file_path).unwrap();
        assert_eq!(&before[8192..], &[0x33; 24576]);

        // Regrow before the pending shrink reaches the source. The old tail must
        // not reappear after flushing, and the prefix must survive unchanged.
        engine.resize_file(base, 8192, || 32768, |_| {
            vfs.mark_deferred_truncate(slot_id, 8192);
            Ok(())
        }).unwrap();
        engine.resize_file(base, 32768, || 8192, |_| {
            vfs.resize_physical(slot_id, &file_path, 32768)
        }).unwrap();
        engine.flush_all().unwrap();
        let regrown = fs::read(&file_path).unwrap();
        assert_eq!(&regrown[..8192], &before[..8192]);
        assert_eq!(&regrown[8192..], &[0; 24576]);

        engine.shutdown().unwrap();
        drop(engine);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_file_rolls_back_size_on_error_and_apply_source_size_retries_stale_handle() {
        use std::os::windows::fs::MetadataExt;
        use turbocache_core::{
            BlockSize, CacheStrategy, CacheTaskConfig, DeferWriteConfig, DeferWriteMode,
            GatherInterval, PrefetchConfig, TargetBackendConfig,
        };

        let dir = std::env::temp_dir().join(format!(
            "turbocache-write-rollback-retry-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let source_dir = dir.join("source");
        fs::create_dir_all(&source_dir).unwrap();
        let file_path = source_dir.join("sample.bin");
        fs::write(&file_path, vec![0x44u8; 8192]).unwrap();

        let vfs = Arc::new(VirtualFileSpaceBackend::new(
            source_dir.clone(),
            dir.join("slots.bin"),
        ));
        let cfg = CacheTaskConfig {
            id: "write-rollback".into(),
            name: "写入失败回滚与过期句柄重试".into(),
            target: TargetBackendConfig::DirectoryProxy {
                source_dir,
                mount_point: None,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(dir.join("l2.tcl2")),
            l2_size_mb: 2,
            l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig {
                enabled: true,
                latency_secs: 60,
                mode: DeferWriteMode::Intelligent,
                ignore_busy: false,
                free_cache_on_written: false,
                flush_on_sleep: true,
                skip_flush_on_shutdown: false,
            },
            prefetch: PrefetchConfig::default(),
        };
        let engine = CacheEngine::new(cfg, Arc::clone(&vfs) as Arc<dyn BlockBackend>).unwrap();
        let meta = fs::metadata(&file_path).unwrap();
        let (slot_id, _) = vfs.resolve_slot_for_open(
            "sample.bin",
            &file_path,
            meta.file_size(),
            meta.last_write_time(),
            &engine,
        );

        // 1. 冻结引擎后调用 write_file：应直接报错且逻辑文件长度保持 8192（不会涨到 16384）
        engine.freeze_io();
        let err = engine.write_file(
            &[0x55u8; 8192],
            || {
                vfs.grow_slot_size(slot_id, 16384);
                Some((VirtualFileSpaceBackend::virtual_offset(slot_id, 8192), 8192, (8192u64, 16384u64)))
            },
            |_| {},
            |&(prev, next)| vfs.rollback_grown_slot_size(slot_id, prev, next),
        );
        assert!(err.is_err());
        assert_eq!(vfs.logical_size_by_rel("sample.bin"), Some(8192));
        engine.thaw_io();

        // 2. 在 write_pool 放入一个只读句柄模拟失效/权限异常的过期 SMB 句柄：
        //    apply_source_size_with_retry 应自动驱逐旧句柄并重开读写句柄完成截断！
        let ro_handle = Arc::new(OpenOptions::new().read(true).open(&file_path).unwrap());
        vfs.register_write_handle(slot_id, ro_handle);
        vfs.resize_physical(slot_id, &file_path, 4096).unwrap();
        assert_eq!(fs::metadata(&file_path).unwrap().len(), 4096);
        assert_eq!(vfs.logical_size_by_rel("sample.bin"), Some(4096));

        engine.shutdown().unwrap();
        drop(engine);
        let _ = fs::remove_dir_all(&dir);
    }
}
