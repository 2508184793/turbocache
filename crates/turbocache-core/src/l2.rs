use crate::config::GatherInterval;
use crate::eviction::AdaptiveLruLfu;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

const L2_INDEX_MAGIC: &str = "TURBOCACHE_L2_INDEX_V1";
const L2_BIN_INDEX_MAGIC: &[u8; 8] = b"TCL2IDX2";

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

/// 线程安全定位读（Windows 使用 ReadFile+OVERLAPPED 单次系统调用，无需持锁与 Seek）
pub(crate) fn pread_exact(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let n = file.seek_read(buf, offset)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "L2 pread EOF"));
            }
            offset += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }
}

/// 线程安全定位写（Windows 使用 WriteFile+OVERLAPPED 单次系统调用，无需持锁与 Seek）
pub(crate) fn pwrite_all(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        while !data.is_empty() {
            let n = file.seek_write(data, offset)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "L2 pwrite zero"));
            }
            offset += n as u64;
            data = &data[n..];
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_all_at(data, offset)
    }
}

/// 锁外批量连续读计划（单次最多 1 MB 连续槽位直读，零锁竞争）
pub struct L2ReadRun {
    pub file: Arc<File>,
    pub file_offset: u64,
    pub block_count: usize,
}

/// 两阶段无锁写盘计划（在锁外顺序批量写 SSD，完全不阻塞前台读取！）
pub struct L2GatherWriteChunk {
    pub file_offset: u64,
    pub data: Vec<u8>,
    pub items: Vec<(u32, u64)>,
}

pub struct L2GatherBatch {
    pub file: Arc<File>,
    pub clear_generation: u64,
    pub chunks: Vec<L2GatherWriteChunk>,
}

/// L2 SSD 延迟写缓存：锁外批量顺序写入计划
pub struct L2DirtyWriteChunk {
    pub file_offset: u64,
    pub data: Vec<u8>,
}

pub struct L2DirtyWritePlan {
    pub file: Arc<File>,
    pub clear_generation: u64,
    pub chunks: Vec<L2DirtyWriteChunk>,
    /// (slot_index, block_id, was_already_dirty)
    pub items: Vec<(u32, u64, bool)>,
}

/// L2 SSD 脏块刷回底层盘时的读出定位项
pub struct L2FlushItem {
    pub block_id: u64,
    pub dirty_gen: u64,
    pub l2_file_offset: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct L2IndexFile {
    magic: String,
    task_id: String,
    block_size: usize,
    max_slots: usize,
    clean_shutdown: bool,
    /// block_id -> slot_index
    mapping: Vec<(u64, usize)>,
}

/// 二级 SSD 持久化缓存（L2 SSD Cache）
///
/// 对应 PrimoCache 核心特性：
/// - 专用高速 SSD 缓存文件/卷，支持重启持久化保留热数据
/// - 崩溃一致性检查（clean_shutdown 标志校验）
/// - Gather Queue + Gather Interval（空闲收集，避免高负载时写入 L2 抢占带宽）
/// - TRIM / Discard 槽位回收
pub struct L2SsdCache {
    task_id: String,
    data_path: PathBuf,
    index_path: PathBuf,
    legacy_json_index_path: PathBuf,
    block_size: usize,
    max_slots: usize,
    /// None 表示自动动态共享读写空间；Some(0..=100) 表示固定读占比
    read_ratio_percent: Option<u8>,
    max_write_slots: usize,
    gather_interval: GatherInterval,
    trim_enabled: bool,

    file: Arc<File>,
    /// block_id -> slot_index (u32 节省 64 位内存占用一半，最高支持 42 亿槽位)
    block_to_slot: HashMap<u64, u32>,
    /// slot_index -> block_id
    slot_to_block: Vec<Option<u64>>,
    free_slots: VecDeque<u32>,
    evictor: AdaptiveLruLfu,
    /// L2 脏块映射：block_id -> (首次变脏时间, 写入代号防并发覆写竞态)
    dirty_blocks: HashMap<u64, (Instant, u64)>,
    dirty_gen_seq: u64,

    /// 待异步写入 L2 的收集队列（Gather Queue）
    gather_queue: VecDeque<(u64, Vec<u8>)>,
    /// O(1) 快速判断块是否在 gather_queue 中，避免写入时对 gather_queue 做 O(N) 线性扫描
    gather_queued_ids: HashSet<u64>,
    last_gather_flush: Instant,
    /// 并发锁外写盘期间的防竞态保护（跟踪期间被修改/失效的块与清表代数）
    clear_generation: u64,
    in_flight_invalidated: Option<HashSet<u64>>,
}

impl L2SsdCache {
    fn compute_max_write_slots(max_slots: usize, read_ratio_percent: Option<u8>) -> usize {
        if max_slots == 0 {
            return 0;
        }
        match read_ratio_percent {
            // 自动动态共享模式：读和写可按需动态共享全部 L2 空间（写突增时自动淘汰干净读块，刷盘后读缓存自然回收空间）
            None => max_slots,
            Some(r) => {
                let ratio = r.min(100);
                if ratio >= 100 {
                    0
                } else {
                    (((max_slots as u128) * ((100 - ratio) as u128)) / 100).max(1) as usize
                }
            }
        }
    }

    pub fn open_or_create(
        task_id: &str,
        storage_path: impl AsRef<Path>,
        size_mb: u64,
        block_size: usize,
        read_ratio_percent: Option<u8>,
        gather_interval: GatherInterval,
        trim_enabled: bool,
    ) -> io::Result<Self> {
        let data_path = storage_path.as_ref().to_path_buf();
        if let Some(parent) = data_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut bin_os = data_path.as_os_str().to_os_string();
        bin_os.push(".idx.bin");
        let index_path = PathBuf::from(bin_os);

        let mut json_os = data_path.as_os_str().to_os_string();
        json_os.push(".idx.json");
        let legacy_json_index_path = PathBuf::from(json_os);

        let total_bytes = size_mb.max(1) * 1024 * 1024;
        let max_slots = ((total_bytes / block_size as u64).min(u32::MAX as u64) as usize).max(1);

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&data_path)?;
        let expected_len = (max_slots as u64) * (block_size as u64);
        if file.metadata()?.len() < expected_len {
            file.set_len(expected_len)?;
        }

        let mut block_to_slot: HashMap<u64, u32> = HashMap::new();
        let mut slot_to_block = vec![None; max_slots];
        let mut evictor = AdaptiveLruLfu::new(max_slots);

        // 优先加载紧凑二进制索引 (*.idx.bin)；若不存在则无缝兼容读取旧版 *.idx.json
        let restored_pairs =
            Self::load_binary_index(&index_path, task_id, block_size, max_slots).or_else(|| {
                Self::load_legacy_json_index(&legacy_json_index_path, task_id, block_size, max_slots)
            });
        if let Some(pairs) = restored_pairs {
            block_to_slot.reserve(pairs.len());
            for (bid, slot) in pairs {
                let slot_usize = slot as usize;
                if slot_usize < max_slots && slot_to_block[slot_usize].is_none() {
                    slot_to_block[slot_usize] = Some(bid);
                    block_to_slot.insert(bid, slot);
                    evictor.insert(bid, false);
                }
            }
        }

        let mut free_slots = VecDeque::new();
        for (slot, occ) in slot_to_block.iter().enumerate() {
            if occ.is_none() {
                free_slots.push_back(slot as u32);
            }
        }

        let normalized_ratio = read_ratio_percent.map(|r| r.min(100));
        let max_write_slots = Self::compute_max_write_slots(max_slots, normalized_ratio);
        let cache = Self {
            task_id: task_id.to_string(),
            data_path,
            index_path,
            legacy_json_index_path,
            block_size,
            max_slots,
            read_ratio_percent: normalized_ratio,
            max_write_slots,
            gather_interval,
            trim_enabled,
            file: Arc::new(file),
            block_to_slot,
            slot_to_block,
            free_slots,
            evictor,
            dirty_blocks: HashMap::new(),
            dirty_gen_seq: 0,
            gather_queue: VecDeque::new(),
            gather_queued_ids: HashSet::new(),
            last_gather_flush: Instant::now(),
            clear_generation: 0,
            in_flight_invalidated: None,
        };

        // 启动时写入 clean_shutdown = false 标记，若异常断电则下次启动自动校验失效
        cache.persist_index(false)?;
        Ok(cache)
    }

    pub fn capacity_bytes(&self) -> u64 {
        (self.max_slots * self.block_size) as u64
    }

    pub fn used_bytes(&self) -> u64 {
        (self.block_to_slot.len() * self.block_size) as u64
    }

    pub fn pending_gather_count(&self) -> usize {
        self.gather_queue.len()
    }

    pub fn is_write_enabled(&self) -> bool {
        self.max_write_slots > 0
    }

    pub fn read_ratio_percent(&self) -> Option<u8> {
        self.read_ratio_percent
    }

    pub fn is_dirty(&self, block_id: u64) -> bool {
        self.dirty_blocks.contains_key(&block_id)
    }

    pub fn dirty_block_count(&self) -> usize {
        self.dirty_blocks.len()
    }

    pub fn dirty_bytes(&self) -> u64 {
        (self.dirty_blocks.len() * self.block_size) as u64
    }

    pub fn dirty_ratio(&self) -> f64 {
        if self.max_write_slots == 0 {
            0.0
        } else {
            self.dirty_blocks.len() as f64 / self.max_write_slots as f64
        }
    }

    pub fn file_handle(&self) -> Arc<File> {
        Arc::clone(&self.file)
    }

    pub(crate) fn update_options(
        &mut self,
        read_ratio_percent: Option<u8>,
        gather_interval: GatherInterval,
        trim_enabled: bool,
    ) {
        self.read_ratio_percent = read_ratio_percent.map(|r| r.min(100));
        self.max_write_slots = Self::compute_max_write_slots(self.max_slots, self.read_ratio_percent);
        self.gather_interval = gather_interval;
        self.trim_enabled = trim_enabled;
    }

    pub fn contains_block(&self, block_id: u64) -> bool {
        self.block_to_slot.contains_key(&block_id)
    }

    pub fn should_gather_now(&self, system_idle: bool) -> bool {
        if self.gather_queue.is_empty() {
            return false;
        }
        if self.gather_interval.ignore_busy() || system_idle {
            return true;
        }
        let interval_ms = self.gather_interval.as_millis();
        self.last_gather_flush.elapsed().as_millis() >= interval_ms as u128
    }

    /// 规划一段连续 L2 槽位批量读取（调用方解锁后通过 `pread_exact` 并发直读，彻底消除锁竞争与逐块 Seek）
    pub fn plan_contiguous_read(&mut self, start_block_id: u64, max_blocks: usize) -> Option<L2ReadRun> {
        let &start_slot = self.block_to_slot.get(&start_block_id)?;
        self.evictor.touch(start_block_id);
        let cap = max_blocks.min((1024 * 1024 / self.block_size).max(1));
        let mut count = 1usize;
        while count < cap {
            let next_bid = start_block_id + count as u64;
            match self.block_to_slot.get(&next_bid) {
                Some(&slot) if slot as usize == start_slot as usize + count => {
                    self.evictor.touch(next_bid);
                    count += 1;
                }
                _ => break,
            }
        }
        Some(L2ReadRun {
            file: Arc::clone(&self.file),
            file_offset: (start_slot as u64) * (self.block_size as u64),
            block_count: count,
        })
    }

    /// 从 L2 读取缓存块
    pub fn read_block(&mut self, block_id: u64) -> io::Result<Option<Vec<u8>>> {
        let Some(&slot) = self.block_to_slot.get(&block_id) else {
            return Ok(None);
        };
        let mut buf = vec![0u8; self.block_size];
        let offset = (slot as u64) * (self.block_size as u64);
        pread_exact(&self.file, offset, &mut buf)?;
        self.evictor.touch(block_id);
        Ok(Some(buf))
    }

    /// 零分配从 L2 直读指定块区间（纯 L2 模式下大幅减少堆分配开销）
    pub fn read_block_slice(&mut self, block_id: u64, in_block_off: usize, dst: &mut [u8]) -> io::Result<bool> {
        let Some(&slot) = self.block_to_slot.get(&block_id) else {
            return Ok(false);
        };
        let offset = (slot as u64) * (self.block_size as u64) + in_block_off as u64;
        pread_exact(&self.file, offset, dst)?;
        self.evictor.touch(block_id);
        Ok(true)
    }

    /// 将块加入 Gather 队列等待异步落入 L2（扩容至最高 128 MB 缓冲，防止大文件/大模型高速读丢块）
    pub fn enqueue_gather(&mut self, block_id: u64, data: Vec<u8>) {
        if self.read_ratio_percent == Some(0) {
            return;
        }
        if self.block_to_slot.contains_key(&block_id) || !self.gather_queued_ids.insert(block_id) {
            return;
        }
        let max_pending = self
            .max_slots
            .min(8192)
            .min((128 * 1024 * 1024) / self.block_size)
            .max(1);
        if self.gather_queue.len() >= max_pending {
            if let Some((dropped_id, _)) = self.gather_queue.pop_front() {
                self.gather_queued_ids.remove(&dropped_id);
            }
        }
        self.gather_queue.push_back((block_id, data));
    }

    /// 如果 L2 中已存在某块且底层被写入了新数据，立即更新或失效以保持强一致性
    pub fn invalidate_or_update(&mut self, block_id: u64, new_data: Option<&[u8]>) -> io::Result<()> {
        if let Some(ref mut set) = self.in_flight_invalidated {
            set.insert(block_id);
        }
        if self.gather_queued_ids.remove(&block_id) {
            self.gather_queue.retain(|(queued_id, _)| *queued_id != block_id);
        }
        if let Some(&slot) = self.block_to_slot.get(&block_id) {
            if let Some(data) = new_data {
                let offset = (slot as u64) * (self.block_size as u64);
                pwrite_all(&self.file, offset, data)?;
                self.evictor.touch(block_id);
            } else {
                self.remove_slot(block_id, slot);
            }
        }
        Ok(())
    }

    /// 第一阶段（极短持锁）：从 Gather 队列取出一批块，预留物理槽位并合并连续 2MB 大块写计划
    pub fn begin_gather_batch(
        &mut self,
        system_idle: bool,
        force: bool,
        max_batch: usize,
    ) -> Option<L2GatherBatch> {
        if self.gather_queue.is_empty() || self.in_flight_invalidated.is_some() {
            return None;
        }
        let now = Instant::now();
        if !force {
            let interval_ms = self.gather_interval.as_millis();
            if !self.gather_interval.ignore_busy() && !system_idle {
                if now.saturating_duration_since(self.last_gather_flush).as_millis() < interval_ms as u128 {
                    return None;
                }
            }
        }

        let count = self.gather_queue.len().min(max_batch);
        let mut staged: Vec<(u32, u64, Vec<u8>)> = Vec::with_capacity(count);
        let mut seen_in_batch: HashSet<u64> = HashSet::with_capacity(count);
        for _ in 0..count {
            let Some((block_id, data)) = self.gather_queue.pop_front() else {
                break;
            };
            self.gather_queued_ids.remove(&block_id);
            if self.block_to_slot.contains_key(&block_id) || !seen_in_batch.insert(block_id) {
                continue;
            }
            if let Some(slot) = self.reserve_slot_uncommitted() {
                staged.push((slot, block_id, data));
            }
        }
        if staged.is_empty() {
            self.last_gather_flush = now;
            return None;
        }

        staged.sort_unstable_by_key(|(slot, _, _)| *slot);

        let mut chunks = Vec::new();
        let mut i = 0usize;
        while i < staged.len() {
            let start_slot = staged[i].0;
            let mut j = i + 1;
            let mut total_bytes = staged[i].2.len();
            while j < staged.len()
                && staged[j].0 == staged[j - 1].0 + 1
                && total_bytes < 2 * 1024 * 1024
            {
                total_bytes += staged[j].2.len();
                j += 1;
            }
            let mut merged = Vec::with_capacity(total_bytes);
            let mut items = Vec::with_capacity(j - i);
            for k in i..j {
                merged.extend_from_slice(&staged[k].2);
                items.push((staged[k].0, staged[k].1));
            }
            chunks.push(L2GatherWriteChunk {
                file_offset: (start_slot as u64) * (self.block_size as u64),
                data: merged,
                items,
            });
            i = j;
        }

        self.in_flight_invalidated = Some(HashSet::new());
        Some(L2GatherBatch {
            file: Arc::clone(&self.file),
            clear_generation: self.clear_generation,
            chunks,
        })
    }

    /// 第二阶段（锁外执行）：批量写入 SSD，完全不持有 EngineInner 锁
    pub fn execute_gather_batch(batch: &L2GatherBatch) -> Vec<(Vec<(u32, u64)>, u64, bool)> {
        let mut results = Vec::with_capacity(batch.chunks.len());
        for chunk in &batch.chunks {
            let ok = pwrite_all(&batch.file, chunk.file_offset, &chunk.data).is_ok();
            results.push((chunk.items.clone(), chunk.data.len() as u64, ok));
        }
        results
    }

    /// 第三阶段（极短持锁）：提交已落盘的槽位索引；若写盘期间块被新写入覆盖或清空则安全丢弃
    pub fn commit_gather_batch(
        &mut self,
        clear_generation: u64,
        results: Vec<(Vec<(u32, u64)>, u64, bool)>,
    ) -> u64 {
        let invalidated = self.in_flight_invalidated.take().unwrap_or_default();
        self.last_gather_flush = Instant::now();

        if clear_generation != self.clear_generation {
            return 0;
        }

        let mut written = 0u64;
        for (items, bytes, ok) in results {
            if !ok {
                for (slot, _) in items {
                    self.slot_to_block[slot as usize] = None;
                    self.free_slots.push_back(slot);
                }
                continue;
            }
            written += bytes;
            for (slot, block_id) in items {
                if invalidated.contains(&block_id) || self.block_to_slot.contains_key(&block_id) {
                    self.slot_to_block[slot as usize] = None;
                    self.free_slots.push_back(slot);
                } else {
                    self.block_to_slot.insert(block_id, slot);
                    self.slot_to_block[slot as usize] = Some(block_id);
                    self.evictor.insert(block_id, false);
                }
            }
        }
        written
    }

    /// 同步 Gather（供关闭刷盘或单线程调用使用）
    pub fn process_gather(&mut self, system_idle: bool, force: bool, max_batch: usize) -> io::Result<u64> {
        let Some(batch) = self.begin_gather_batch(system_idle, force, max_batch) else {
            return Ok(0);
        };
        let gen = batch.clear_generation;
        let results = Self::execute_gather_batch(&batch);
        Ok(self.commit_gather_batch(gen, results))
    }

    fn reserve_slot_uncommitted(&mut self) -> Option<u32> {
        if let Some(free) = self.free_slots.pop_front() {
            Some(free)
        } else if let Some(victim_bid) = self
            .evictor
            .select_victim(false, |bid| !self.dirty_blocks.contains_key(&bid))
        {
            let victim_slot = self.block_to_slot.remove(&victim_bid)?;
            self.slot_to_block[victim_slot as usize] = None;
            Some(victim_slot)
        } else {
            None
        }
    }

    /// L2 SSD 延迟写缓存：阶段 1（短暂持锁预留槽位并合并连续块写计划）；空间不足返回 Err(()) 触发紧急刷盘
    pub fn prepare_dirty_write(
        &mut self,
        blocks: &[(u64, &[u8])],
    ) -> Result<L2DirtyWritePlan, ()> {
        if self.max_write_slots == 0 || blocks.is_empty() {
            return Err(());
        }
        // 统计本次将新增多少个脏块，校验不超过 L2 写缓存配额
        let mut new_dirty_needed = 0usize;
        for &(bid, _) in blocks {
            if !self.dirty_blocks.contains_key(&bid) {
                new_dirty_needed += 1;
            }
        }
        if self.dirty_blocks.len() + new_dirty_needed > self.max_write_slots {
            return Err(());
        }

        let mut assigned: Vec<(u32, u64, bool, usize)> = Vec::with_capacity(blocks.len());
        for (idx, &(bid, _)) in blocks.iter().enumerate() {
            if let Some(ref mut set) = self.in_flight_invalidated {
                set.insert(bid);
            }
            if self.gather_queued_ids.remove(&bid) {
                self.gather_queue.retain(|(qid, _)| *qid != bid);
            }
            let was_dirty = self.dirty_blocks.contains_key(&bid);
            let slot = if let Some(&existing) = self.block_to_slot.get(&bid) {
                existing
            } else {
                let Some(s) = self.reserve_slot_uncommitted() else {
                    // 回退前面已预留但尚未提交的新槽位
                    for (prev_slot, prev_bid, _, _) in assigned {
                        if !self.block_to_slot.contains_key(&prev_bid) {
                            self.slot_to_block[prev_slot as usize] = None;
                            self.free_slots.push_back(prev_slot);
                        }
                    }
                    return Err(());
                };
                s
            };
            assigned.push((slot, bid, was_dirty, idx));
        }

        // 按物理槽位排序合并连续槽位，把多块写入合并为单次 SSD 顺序写！
        let mut sorted = assigned.clone();
        sorted.sort_unstable_by_key(|(slot, _, _, _)| *slot);

        let mut chunks = Vec::new();
        let mut i = 0usize;
        while i < sorted.len() {
            let start_slot = sorted[i].0;
            let mut j = i + 1;
            let mut total_bytes = blocks[sorted[i].3].1.len();
            while j < sorted.len()
                && sorted[j].0 == sorted[j - 1].0 + 1
                && total_bytes < 2 * 1024 * 1024
            {
                total_bytes += blocks[sorted[j].3].1.len();
                j += 1;
            }
            let mut merged = Vec::with_capacity(total_bytes);
            for k in i..j {
                merged.extend_from_slice(blocks[sorted[k].3].1);
            }
            chunks.push(L2DirtyWriteChunk {
                file_offset: (start_slot as u64) * (self.block_size as u64),
                data: merged,
            });
            i = j;
        }

        let items = assigned
            .into_iter()
            .map(|(slot, bid, was_dirty, _)| (slot, bid, was_dirty))
            .collect();

        Ok(L2DirtyWritePlan {
            file: Arc::clone(&self.file),
            clear_generation: self.clear_generation,
            chunks,
            items,
        })
    }

    /// L2 SSD 延迟写缓存：阶段 2（锁外全速写入本地 SSD）
    pub fn execute_dirty_write(plan: &L2DirtyWritePlan) -> io::Result<u64> {
        let mut written = 0u64;
        for chunk in &plan.chunks {
            pwrite_all(&plan.file, chunk.file_offset, &chunk.data)?;
            written += chunk.data.len() as u64;
        }
        Ok(written)
    }

    /// L2 SSD 延迟写缓存：阶段 3（提交脏块映射与时间戳；写盘失败则归还预留槽位）
    pub fn commit_dirty_write(
        &mut self,
        plan: L2DirtyWritePlan,
        ok: bool,
        now: Instant,
    ) -> (usize, usize) {
        if plan.clear_generation != self.clear_generation {
            return (0, 0);
        }
        if !ok {
            for (slot, bid, _) in plan.items {
                if self.block_to_slot.get(&bid).copied() != Some(slot) {
                    self.slot_to_block[slot as usize] = None;
                    self.free_slots.push_back(slot);
                }
            }
            return (0, 0);
        }

        let mut total_blocks = 0usize;
        let mut trimmed_blocks = 0usize;
        for (slot, bid, was_dirty) in plan.items {
            self.dirty_gen_seq = self.dirty_gen_seq.wrapping_add(1);
            let gen = self.dirty_gen_seq;
            self.block_to_slot.insert(bid, slot);
            self.slot_to_block[slot as usize] = Some(bid);
            if self.evictor.contains(bid) {
                self.evictor.touch(bid);
            } else {
                self.evictor.insert(bid, false);
            }
            let first_ts = self
                .dirty_blocks
                .get(&bid)
                .map(|(ts, _)| *ts)
                .unwrap_or(now);
            self.dirty_blocks.insert(bid, (first_ts, gen));
            total_blocks += 1;
            if was_dirty {
                trimmed_blocks += 1;
            }
        }
        (total_blocks, trimmed_blocks)
    }

    /// 收集满足刷盘条件的 L2 脏块（按 block_id 升序排列以便顺序聚合刷回 NAS/机械盘）
    pub fn collect_dirty_flush_items(
        &self,
        min_age_secs: Option<u64>,
        max_blocks: usize,
        now: Instant,
    ) -> Vec<L2FlushItem> {
        let mut items: Vec<L2FlushItem> = self
            .dirty_blocks
            .iter()
            .filter_map(|(&bid, &(ts, gen))| {
                let age_ok = match min_age_secs {
                    None => true,
                    Some(secs) => now.saturating_duration_since(ts).as_secs() >= secs,
                };
                if !age_ok {
                    return None;
                }
                let &slot = self.block_to_slot.get(&bid)?;
                Some(L2FlushItem {
                    block_id: bid,
                    dirty_gen: gen,
                    l2_file_offset: (slot as u64) * (self.block_size as u64),
                })
            })
            .collect();
        items.sort_unstable_by_key(|x| x.block_id);
        if items.len() > max_blocks {
            items.truncate(max_blocks);
        }
        items
    }

    /// 脏块成功刷回底层盘后清理脏标记（校验代号，防止刷盘期间的新覆写被误清）
    pub fn mark_dirty_flushed(&mut self, block_id: u64, expected_gen: u64, free_on_written: bool) {
        if let Some(&(_, cur_gen)) = self.dirty_blocks.get(&block_id) {
            if cur_gen != expected_gen {
                return;
            }
            self.dirty_blocks.remove(&block_id);
            if free_on_written || self.read_ratio_percent == Some(0) {
                if let Some(&slot) = self.block_to_slot.get(&block_id) {
                    self.remove_slot(block_id, slot);
                }
            }
        }
    }

    /// 直接写入 L2（用于 Instant 模式或测试）
    pub fn write_block_now(&mut self, block_id: u64, data: &[u8]) -> io::Result<()> {
        let slot = if let Some(&existing_slot) = self.block_to_slot.get(&block_id) {
            existing_slot
        } else if let Some(free) = self.free_slots.pop_front() {
            self.block_to_slot.insert(block_id, free);
            self.slot_to_block[free as usize] = Some(block_id);
            self.evictor.insert(block_id, false);
            free
        } else if let Some(victim_bid) = self
            .evictor
            .select_victim(false, |bid| !self.dirty_blocks.contains_key(&bid))
        {
            let victim_slot = self.block_to_slot.remove(&victim_bid).unwrap_or(0);
            self.block_to_slot.insert(block_id, victim_slot);
            self.slot_to_block[victim_slot as usize] = Some(block_id);
            self.evictor.insert(block_id, false);
            victim_slot
        } else {
            return Ok(());
        };

        let offset = (slot as u64) * (self.block_size as u64);
        if let Err(err) = pwrite_all(&self.file, offset, data) {
            self.remove_slot(block_id, slot);
            return Err(err);
        }
        self.evictor.touch(block_id);
        Ok(())
    }

    /// TRIM / 文件截断删除支持：始终清除被删除/截断块的脏数据以保证强一致性；若启用 TRIM 则同时回收干净槽位
    pub fn discard_block(&mut self, block_id: u64) -> bool {
        if let Some(ref mut set) = self.in_flight_invalidated {
            set.insert(block_id);
        }
        if self.gather_queued_ids.remove(&block_id) {
            self.gather_queue.retain(|(queued_id, _)| *queued_id != block_id);
        }
        let was_dirty = self.dirty_blocks.remove(&block_id).is_some();
        if !was_dirty && !self.trim_enabled {
            return false;
        }
        if let Some(&slot) = self.block_to_slot.get(&block_id) {
            self.remove_slot(block_id, slot);
            return true;
        }
        was_dirty
    }

    pub fn clear(&mut self) -> io::Result<()> {
        self.clear_generation = self.clear_generation.wrapping_add(1);
        self.in_flight_invalidated = None;
        self.block_to_slot.clear();
        self.slot_to_block.fill(None);
        self.dirty_blocks.clear();
        self.free_slots.clear();
        for i in 0..self.max_slots {
            self.free_slots.push_back(i as u32);
        }
        self.evictor.clear();
        self.gather_queue.clear();
        self.gather_queued_ids.clear();
        self.persist_index(false)?;
        Ok(())
    }

    /// 安全关闭时落盘索引并标记 clean_shutdown = true
    pub fn shutdown_cleanly(&mut self) -> io::Result<()> {
        let _ = self.process_gather(true, true, 1024);
        self.file.sync_data()?;
        self.persist_index(true)
    }

    pub fn data_path(&self) -> &Path {
        &self.data_path
    }

    fn remove_slot(&mut self, block_id: u64, slot: u32) {
        self.block_to_slot.remove(&block_id);
        self.dirty_blocks.remove(&block_id);
        self.slot_to_block[slot as usize] = None;
        self.free_slots.push_back(slot);
        self.evictor.remove(block_id);
    }

    fn load_binary_index(
        path: &Path,
        expected_task_id: &str,
        expected_block_size: usize,
        expected_max_slots: usize,
    ) -> Option<Vec<(u64, u32)>> {
        let bytes = std::fs::read(path).ok()?;
        // 最小头部: magic(8) + block_size(4) + max_slots(4) + clean(1) + id_len(2) + count(8) + crc32(4) = 31
        if bytes.len() < 31 || &bytes[0..8] != L2_BIN_INDEX_MAGIC {
            return None;
        }
        let block_size = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
        let max_slots = u32::from_le_bytes(bytes[12..16].try_into().ok()?) as usize;
        let clean = bytes[16] != 0;
        if !clean || block_size != expected_block_size || max_slots != expected_max_slots {
            return None;
        }
        let id_len = u16::from_le_bytes(bytes[17..19].try_into().ok()?) as usize;
        let id_end = 19usize.checked_add(id_len)?;
        let header_end = id_end.checked_add(12)?; // count(8) + crc32(4)
        if bytes.len() < header_end {
            return None;
        }
        let task_id = std::str::from_utf8(&bytes[19..id_end]).ok()?;
        if task_id != expected_task_id {
            return None;
        }
        let count = u64::from_le_bytes(bytes[id_end..id_end + 8].try_into().ok()?) as usize;
        let expected_crc = u32::from_le_bytes(bytes[id_end + 8..header_end].try_into().ok()?);
        let payload = &bytes[header_end..];
        let payload_len = count.checked_mul(12)?;
        if payload.len() != payload_len {
            return None;
        }
        if crc32_ieee(payload) != expected_crc {
            return None;
        }
        let mut pairs = Vec::with_capacity(count);
        for chunk in payload.chunks_exact(12) {
            let bid = u64::from_le_bytes(chunk[0..8].try_into().ok()?);
            let slot = u32::from_le_bytes(chunk[8..12].try_into().ok()?);
            pairs.push((bid, slot));
        }
        Some(pairs)
    }

    fn load_legacy_json_index(
        path: &Path,
        expected_task_id: &str,
        expected_block_size: usize,
        expected_max_slots: usize,
    ) -> Option<Vec<(u64, u32)>> {
        let raw = std::fs::read_to_string(path).ok()?;
        let idx = serde_json::from_str::<L2IndexFile>(&raw).ok()?;
        if idx.magic == L2_INDEX_MAGIC
            && idx.task_id == expected_task_id
            && idx.block_size == expected_block_size
            && idx.max_slots == expected_max_slots
            && idx.clean_shutdown
        {
            Some(
                idx.mapping
                    .into_iter()
                    .filter_map(|(b, s)| u32::try_from(s).ok().map(|su| (b, su)))
                    .collect(),
            )
        } else {
            None
        }
    }

    /// 紧凑二进制持久化（每条映射仅 12 字节 + IEEE CRC32 校验 + 原子临时文件替换），20GB L2 启停从秒级降至毫秒级！
    fn persist_index(&self, clean_shutdown: bool) -> io::Result<()> {
        let id_bytes = self.task_id.as_bytes();
        let id_len = id_bytes.len().min(u16::MAX as usize);
        let entry_count = if clean_shutdown {
            self.block_to_slot.len()
        } else {
            0
        };
        let mut payload = Vec::with_capacity(entry_count * 12);
        if clean_shutdown {
            for (&bid, &slot) in &self.block_to_slot {
                payload.extend_from_slice(&bid.to_le_bytes());
                payload.extend_from_slice(&slot.to_le_bytes());
            }
        }
        let crc = crc32_ieee(&payload);

        let mut buf = Vec::with_capacity(31 + id_len + payload.len());
        buf.extend_from_slice(L2_BIN_INDEX_MAGIC);
        buf.extend_from_slice(&(self.block_size as u32).to_le_bytes());
        buf.extend_from_slice(&(self.max_slots as u32).to_le_bytes());
        buf.push(if clean_shutdown { 1 } else { 0 });
        buf.extend_from_slice(&(id_len as u16).to_le_bytes());
        buf.extend_from_slice(&id_bytes[..id_len]);
        buf.extend_from_slice(&(entry_count as u64).to_le_bytes());
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&payload);

        let mut tmp_os = self.index_path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp_path = PathBuf::from(tmp_os);
        std::fs::write(&tmp_path, &buf)?;
        if std::fs::rename(&tmp_path, &self.index_path).is_err() {
            std::fs::write(&self.index_path, &buf)?;
            let _ = std::fs::remove_file(&tmp_path);
        }
        // 成功写入新版二进制索引后，清理已迁移的旧版 JSON 索引释放磁盘空间
        if clean_shutdown && self.legacy_json_index_path.exists() {
            let _ = std::fs::remove_file(&self.legacy_json_index_path);
        }
        Ok(())
    }
}
