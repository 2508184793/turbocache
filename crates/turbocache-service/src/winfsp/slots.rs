use super::ffi::{FileTime, SetFileAttributesW, SetFileTime, SLOT_OFFSET_MASK, SLOT_SHIFT};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use turbocache_core::{BlockBackend, CacheEngine};

const SLOT_BIN_MAGIC: &[u8; 8] = b"TCFSLTS2";

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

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
#[derive(Debug, Clone, Default)]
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
    pending_truncate: bool,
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

    fn get_or_open_rw(&mut self, slot_id: u32, path: &Path) -> io::Result<Arc<File>> {
        if let Some(idx) = self.entries.iter().position(|(id, _)| *id == slot_id) {
            let entry = self.entries.remove(idx);
            let arc = Arc::clone(&entry.1);
            self.entries.push(entry);
            return Ok(arc);
        }
        let f = Arc::new(OpenOptions::new().read(true).write(true).open(path)?);
        if self.entries.len() >= self.max_handles {
            self.entries.remove(0);
        }
        self.entries.push((slot_id, Arc::clone(&f)));
        Ok(f)
    }

    fn insert_existing(&mut self, slot_id: u32, file: Arc<File>) {
        self.entries.retain(|(id, _)| *id != slot_id);
        if self.entries.len() >= self.max_handles {
            self.entries.remove(0);
        }
        self.entries.push((slot_id, file));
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

fn apply_basic_info_to_disk(path: &Path, info: &PendingBasicInfo, rw_file: Option<&File>) {
    // 1. 若有时间戳变更，优先使用已打开的可写句柄（或短开句柄）调用 Win32 SetFileTime
    if info.ctime.is_some() || info.atime.is_some() || info.wtime.is_some() {
        let owned;
        let target_file = match rw_file {
            Some(f) => Some(f),
            None => {
                owned = OpenOptions::new().write(true).open(path).ok();
                owned.as_ref()
            }
        };
        if let Some(f) = target_file {
            let ct = info.ctime.map(FileTime::from_u64);
            let at = info.atime.map(FileTime::from_u64);
            let wt = info.wtime.map(FileTime::from_u64);
            unsafe {
                SetFileTime(
                    f.as_raw_handle() as isize,
                    ct.as_ref().map_or(std::ptr::null(), |v| v as *const FileTime),
                    at.as_ref().map_or(std::ptr::null(), |v| v as *const FileTime),
                    wt.as_ref().map_or(std::ptr::null(), |v| v as *const FileTime),
                );
            }
        }
    }

    // 2. 回写标准文件属性（只读 0x01 / 隐藏 0x02 / 系统 0x04 / 归档 0x20 / 常规 0x80）
    if let Some(raw_attrs) = info.attrs {
        let sanitized = raw_attrs & (0x01 | 0x02 | 0x04 | 0x20 | 0x80);
        if sanitized != 0 {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            unsafe {
                SetFileAttributesW(wide.as_ptr(), sanitized);
            }
        }
    }
}

/// 多文件虚拟块空间后端（将目录/NAS/原盘中所有文件映射到 CacheEngine 64 位块空间）
pub struct VirtualFileSpaceBackend {
    slot_table_bin_path: PathBuf,
    legacy_slot_table_json_path: PathBuf,
    registry: RwLock<SlotRegistry>,
    read_pool: Mutex<HandlePool>,
    write_pool: Mutex<HandlePool>,
    io_gate: RwLock<()>,
    dirty_table: AtomicBool,
    last_slot_save: Mutex<std::time::Instant>,
}

impl VirtualFileSpaceBackend {
    pub fn new(source_dir: PathBuf, slot_table_path: PathBuf) -> Self {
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
        let loaded = Self::load_binary_slots(&bin_path)
            .or_else(|| Self::load_legacy_json_slots(&legacy_json_path));
        if let Some(table) = loaded {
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
                        persisted_size: s.file_size,
                        written_locally: false,
                        pending_truncate: false,
                        pending_basic: None,
                        last_write_time: s.last_write_time,
                    },
                );
                if s.slot_id >= reg.next_slot_id {
                    reg.next_slot_id = s.slot_id + 1;
                }
            }
        }

        Self {
            slot_table_bin_path: bin_path,
            legacy_slot_table_json_path: legacy_json_path,
            registry: RwLock::new(reg),
            read_pool: Mutex::new(HandlePool::new(128)),
            write_pool: Mutex::new(HandlePool::new(64)),
            io_gate: RwLock::new(()),
            dirty_table: AtomicBool::new(false),
            last_slot_save: Mutex::new(std::time::Instant::now()),
        }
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

    pub fn resolve_slot_for_open(
        &self,
        rel_key_lower: &str,
        full_path: &Path,
        disk_file_size: u64,
        last_write_time: u64,
    ) -> (u32, u64) {
        {
            let mut reg = self.registry.write().unwrap();
            if let Some(&existing_id) = reg.by_rel_key.get(rel_key_lower) {
                if let Some(entry) = reg.by_id.get_mut(&existing_id) {
                    if entry.pending_truncate
                        || (entry.written_locally && disk_file_size <= entry.file_size)
                        || entry.file_size > disk_file_size
                        || (entry.file_size == disk_file_size
                            && entry.last_write_time == last_write_time)
                    {
                        let sz = if entry.pending_truncate {
                            entry.file_size
                        } else {
                            entry.file_size.max(disk_file_size)
                        };
                        if entry.last_write_time != last_write_time {
                            let old_fp = (
                                entry.rel_key.clone(),
                                entry.file_size,
                                entry.last_write_time,
                            );
                            entry.last_write_time = last_write_time;
                            let new_fp = (entry.rel_key.clone(), entry.file_size, last_write_time);
                            reg.by_fingerprint.remove(&old_fp);
                            reg.by_fingerprint.insert(new_fp, existing_id);
                        }
                        return (existing_id, sz);
                    }
                }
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
                pending_truncate: false,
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

    pub fn mark_deferred_truncate(&self, slot_id: u32, new_size: u64) {
        let mut reg = self.registry.write().unwrap();
        let updated_fps = if let Some(entry) = reg.by_id.get_mut(&slot_id) {
            let old_fp = (entry.rel_key.clone(), entry.file_size, entry.last_write_time);
            entry.file_size = new_size;
            entry.persisted_size = entry.persisted_size.min(new_size);
            entry.written_locally = true;
            entry.pending_truncate = true;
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

    pub fn truncate_physical(&self, slot_id: u32, path: &Path, new_size: u64) -> io::Result<()> {
        let f = self.write_pool.lock().unwrap().get_or_open_rw(slot_id, path)?;
        f.set_len(new_size)?;
        let mut reg = self.registry.write().unwrap();
        if let Some(entry) = reg.by_id.get_mut(&slot_id) {
            entry.pending_truncate = false;
        }
        drop(reg);
        self.update_slot_size(slot_id, new_size, None, true);
        Ok(())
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
        if let Some((old_slot, old_size)) = self.invalidate_rel_path(rel_key_lower) {
            if old_size > 0 {
                let _ = engine.trim(
                    VirtualFileSpaceBackend::virtual_offset(old_slot, 0),
                    old_size,
                );
            }
        }
        let _gate = self.io_gate.write().unwrap();
        if let Some(old_id) = self.registry.read().unwrap().by_rel_key.get(rel_key_lower).copied() {
            self.read_pool.lock().unwrap().evict_slot(old_id);
            self.write_pool.lock().unwrap().evict_slot(old_id);
        }
        for attempt in 0..5 {
            let res = if is_dir {
                fs::remove_dir(full_path)
            } else {
                fs::remove_file(full_path)
            };
            match res {
                Ok(()) => return,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return,
                Err(e) => {
                    if attempt == 0 {
                        self.read_pool.lock().unwrap().clear();
                        self.write_pool.lock().unwrap().clear();
                    }
                    if attempt == 4 {
                        crate::log_util::log_info(&format!(
                            "[Delete] 删除 {} 失败: {}",
                            full_path.display(),
                            e
                        ));
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                }
            }
        }
    }

    pub fn rename_path_safely(
        &self,
        old_rel_lower: &str,
        new_rel_lower: &str,
        old_full: &Path,
        new_full: &Path,
        engine: &CacheEngine,
    ) -> io::Result<()> {
        let _ = engine.flush_all();
        if let Some((old_slot, old_size)) = self.invalidate_rel_path(old_rel_lower) {
            if old_size > 0 {
                let _ = engine.trim(
                    VirtualFileSpaceBackend::virtual_offset(old_slot, 0),
                    old_size,
                );
            }
        }
        self.invalidate_rel_path(new_rel_lower);
        let _gate = self.io_gate.write().unwrap();
        self.read_pool.lock().unwrap().clear();
        self.write_pool.lock().unwrap().clear();
        fs::rename(old_full, new_full)
    }

    pub fn release_all_handles(&self) {
        self.read_pool.lock().unwrap().clear();
        self.write_pool.lock().unwrap().clear();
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

    /// 紧凑二进制持久化槽位表（CRC32 + 原子替换，数十万文件毫秒级落盘），并自动清理已迁移的旧 .json
    pub fn save_slot_table(&self) {
        if !self.dirty_table.swap(false, Ordering::Relaxed) {
            return;
        }
        if let Ok(mut last) = self.last_slot_save.lock() {
            *last = std::time::Instant::now();
        }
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
            let _ = fs::create_dir_all(parent);
        }
        let mut tmp_os = self.slot_table_bin_path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp_path = PathBuf::from(tmp_os);
        if fs::write(&tmp_path, &buf).is_ok() {
            if fs::rename(&tmp_path, &self.slot_table_bin_path).is_err() {
                let _ = fs::write(&self.slot_table_bin_path, &buf);
                let _ = fs::remove_file(&tmp_path);
            }
            if self.legacy_slot_table_json_path.exists() {
                let _ = fs::remove_file(&self.legacy_slot_table_json_path);
            }
        }
    }

    pub fn virtual_offset(slot_id: u32, file_offset: u64) -> u64 {
        ((slot_id as u64) << SLOT_SHIFT) | (file_offset & SLOT_OFFSET_MASK)
    }

    fn sync_pending_items(&self, flush_all_truncates: bool) {
        let _gate = self.io_gate.read().unwrap();
        let pending_truncs: Vec<(u32, PathBuf, u64)> = {
            let reg = self.registry.read().unwrap();
            reg.by_id
                .iter()
                .filter(|(_, e)| {
                    e.pending_truncate
                        && (flush_all_truncates || e.file_size == 0 || e.persisted_size >= e.file_size)
                })
                .map(|(&id, e)| (id, e.full_path.clone(), e.file_size))
                .collect()
        };
        for (slot_id, path, sz) in pending_truncs {
            if let Ok(f) = self.write_pool.lock().unwrap().get_or_open_rw(slot_id, &path) {
                if f.set_len(sz).is_ok() {
                    let mut reg = self.registry.write().unwrap();
                    if let Some(entry) = reg.by_id.get_mut(&slot_id) {
                        if entry.file_size == sz {
                            entry.pending_truncate = false;
                            entry.persisted_size = sz;
                        }
                    }
                }
            }
        }

        let pending_basics: Vec<(u32, PathBuf, PendingBasicInfo)> = {
            let mut reg = self.registry.write().unwrap();
            let mut list = Vec::new();
            for (&id, e) in reg.by_id.iter_mut() {
                if let Some(info) = e.pending_basic.take() {
                    if !info.is_empty() {
                        list.push((id, e.full_path.clone(), info));
                    }
                }
            }
            list
        };
        for (slot_id, path, info) in pending_basics {
            let rw = self.write_pool.lock().unwrap().get_or_open_rw(slot_id, &path).ok();
            apply_basic_info_to_disk(&path, &info, rw.as_deref());
        }
    }
}

impl BlockBackend for VirtualFileSpaceBackend {
    fn total_bytes(&self) -> u64 {
        u64::MAX / 2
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

        let file = self.read_pool.lock().unwrap().get_or_open(slot_id, &path)?;
        if let Err(err) = seek_read_padded(&file, file_off, buf) {
            self.read_pool.lock().unwrap().evict_slot(slot_id);
            let fresh = self.read_pool.lock().unwrap().get_or_open(slot_id, &path)?;
            seek_read_padded(&fresh, file_off, buf).map_err(|_| err)?;
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let _gate = self.io_gate.read().unwrap();
        let slot_id = (offset >> SLOT_SHIFT) as u32;
        let file_off = offset & SLOT_OFFSET_MASK;
        let (path, max_len, need_trunc) = {
            let reg = self.registry.read().unwrap();
            match reg.by_id.get(&slot_id) {
                Some(e) => (e.full_path.clone(), e.file_size, e.pending_truncate),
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

        let file = self.write_pool.lock().unwrap().get_or_open_rw(slot_id, &path)?;
        if need_trunc {
            let _ = file.set_len(max_len);
        }
        if let Err(err) = seek_write_all(&file, file_off, &data[..write_len]) {
            self.write_pool.lock().unwrap().evict_slot(slot_id);
            let fresh = self.write_pool.lock().unwrap().get_or_open_rw(slot_id, &path)?;
            if need_trunc {
                let _ = fresh.set_len(max_len);
            }
            seek_write_all(&fresh, file_off, &data[..write_len]).map_err(|_| err)?;
        }

        let end_off = file_off + write_len as u64;
        {
            let mut reg = self.registry.write().unwrap();
            if let Some(entry) = reg.by_id.get_mut(&slot_id) {
                if end_off > entry.persisted_size {
                    entry.persisted_size = end_off;
                }
                if need_trunc && entry.file_size == max_len {
                    entry.pending_truncate = false;
                }
            }
        }
        Ok(())
    }

    fn sync_pending_metadata(&self) -> io::Result<()> {
        self.sync_pending_items(false);
        self.save_slot_table_throttled();
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        self.sync_pending_items(true);
        self.write_pool.lock().unwrap().clear();
        self.save_slot_table();
        Ok(())
    }
}

impl Drop for VirtualFileSpaceBackend {
    fn drop(&mut self) {
        self.save_slot_table();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            vfs.save_slot_table();
        }
        assert!(bin_path.exists(), "应生成二进制槽位表 *.bin");
        assert!(!json_path.exists(), "迁移完成后应清理旧 *.json");

        // 2. 重启从 .bin 加载校验
        let vfs2 = VirtualFileSpaceBackend::new(src.clone(), json_path.clone());
        assert_eq!(vfs2.logical_size_by_rel("games\\a.pak"), Some(123456));
        assert_eq!(vfs2.logical_size_by_rel("games\\b.pak"), Some(654321));

        let _ = fs::remove_dir_all(&dir);
    }
}
