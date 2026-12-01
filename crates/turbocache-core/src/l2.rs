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
    pub items: Vec<(usize, u64)>,
}

pub struct L2GatherBatch {
    pub file: Arc<File>,
    pub clear_generation: u64,
    pub chunks: Vec<L2GatherWriteChunk>,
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
    block_size: usize,
    max_slots: usize,
    gather_interval: GatherInterval,
    trim_enabled: bool,

    file: Arc<File>,
    /// block_id -> slot_index
    block_to_slot: HashMap<u64, usize>,
    /// slot_index -> block_id
    slot_to_block: Vec<Option<u64>>,
    free_slots: VecDeque<usize>,
    evictor: AdaptiveLruLfu,

    /// 待异步写入 L2 的收集队列（Gather Queue）
    gather_queue: VecDeque<(u64, Vec<u8>)>,
    last_gather_flush: Instant,
    /// 并发锁外写盘期间的防竞态保护（跟踪期间被修改/失效的块与清表代数）
    clear_generation: u64,
    in_flight_invalidated: Option<HashSet<u64>>,
}

impl L2SsdCache {
    pub fn open_or_create(
        task_id: &str,
        storage_path: impl AsRef<Path>,
        size_mb: u64,
        block_size: usize,
        gather_interval: GatherInterval,
        trim_enabled: bool,
    ) -> io::Result<Self> {
        let data_path = storage_path.as_ref().to_path_buf();
        if let Some(parent) = data_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut index_os = data_path.as_os_str().to_os_string();
        index_os.push(".idx.json");
        let index_path = PathBuf::from(index_os);

        let total_bytes = size_mb.max(1) * 1024 * 1024;
        let max_slots = (total_bytes as usize / block_size).max(1);

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&data_path)?;
        let expected_len = (max_slots as u64) * (block_size as u64);
        if file.metadata()?.len() < expected_len {
            file.set_len(expected_len)?;
        }

        let mut block_to_slot = HashMap::new();
        let mut slot_to_block = vec![None; max_slots];
        let mut evictor = AdaptiveLruLfu::new(max_slots);

        // 尝试从持久化索引恢复 L2 热数据（仅在参数一致且上次安全关闭时恢复）
        if let Ok(raw) = std::fs::read_to_string(&index_path) {
            if let Ok(idx) = serde_json::from_str::<L2IndexFile>(&raw) {
                if idx.magic == L2_INDEX_MAGIC
                    && idx.task_id == task_id
                    && idx.block_size == block_size
                    && idx.max_slots == max_slots
                    && idx.clean_shutdown
                {
                    for (bid, slot) in idx.mapping {
                        if slot < max_slots && slot_to_block[slot].is_none() {
                            slot_to_block[slot] = Some(bid);
                            block_to_slot.insert(bid, slot);
                            evictor.insert(bid, false);
                        }
                    }
                }
            }
        }

        let mut free_slots = VecDeque::new();
        for (slot, occ) in slot_to_block.iter().enumerate() {
            if occ.is_none() {
                free_slots.push_back(slot);
            }
        }

        let cache = Self {
            task_id: task_id.to_string(),
            data_path,
            index_path,
            block_size,
            max_slots,
            gather_interval,
            trim_enabled,
            file: Arc::new(file),
            block_to_slot,
            slot_to_block,
            free_slots,
            evictor,
            gather_queue: VecDeque::new(),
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

    pub(crate) fn update_options(&mut self, gather_interval: GatherInterval, trim_enabled: bool) {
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
                Some(&slot) if slot == start_slot + count => {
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
        if self.block_to_slot.contains_key(&block_id) {
            return;
        }
        let max_pending = self
            .max_slots
            .min(8192)
            .min((128 * 1024 * 1024) / self.block_size)
            .max(1);
        if self.gather_queue.len() >= max_pending {
            self.gather_queue.pop_front();
        }
        self.gather_queue.push_back((block_id, data));
    }

    /// 如果 L2 中已存在某块且底层被写入了新数据，立即更新或失效以保持强一致性
    pub fn invalidate_or_update(&mut self, block_id: u64, new_data: Option<&[u8]>) -> io::Result<()> {
        if let Some(ref mut set) = self.in_flight_invalidated {
            set.insert(block_id);
        }
        self.gather_queue.retain(|(queued_id, _)| *queued_id != block_id);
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
        let mut staged: Vec<(usize, u64, Vec<u8>)> = Vec::with_capacity(count);
        let mut seen_in_batch: HashSet<u64> = HashSet::with_capacity(count);
        for _ in 0..count {
            let Some((block_id, data)) = self.gather_queue.pop_front() else {
                break;
            };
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
    pub fn execute_gather_batch(batch: &L2GatherBatch) -> Vec<(Vec<(usize, u64)>, u64, bool)> {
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
        results: Vec<(Vec<(usize, u64)>, u64, bool)>,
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
                    self.slot_to_block[slot] = None;
                    self.free_slots.push_back(slot);
                }
                continue;
            }
            written += bytes;
            for (slot, block_id) in items {
                if invalidated.contains(&block_id) || self.block_to_slot.contains_key(&block_id) {
                    self.slot_to_block[slot] = None;
                    self.free_slots.push_back(slot);
                } else {
                    self.block_to_slot.insert(block_id, slot);
                    self.slot_to_block[slot] = Some(block_id);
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

    fn reserve_slot_uncommitted(&mut self) -> Option<usize> {
        if let Some(free) = self.free_slots.pop_front() {
            Some(free)
        } else if let Some(victim_bid) = self.evictor.select_victim(false, |_| true) {
            let victim_slot = self.block_to_slot.remove(&victim_bid)?;
            self.slot_to_block[victim_slot] = None;
            Some(victim_slot)
        } else {
            None
        }
    }

    /// 直接写入 L2（用于 Instant 模式或测试）
    pub fn write_block_now(&mut self, block_id: u64, data: &[u8]) -> io::Result<()> {
        let slot = if let Some(&existing_slot) = self.block_to_slot.get(&block_id) {
            existing_slot
        } else if let Some(free) = self.free_slots.pop_front() {
            self.block_to_slot.insert(block_id, free);
            self.slot_to_block[free] = Some(block_id);
            self.evictor.insert(block_id, false);
            free
        } else if let Some(victim_bid) = self.evictor.select_victim(false, |_| true) {
            let victim_slot = self.block_to_slot.remove(&victim_bid).unwrap_or(0);
            self.block_to_slot.insert(block_id, victim_slot);
            self.slot_to_block[victim_slot] = Some(block_id);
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

    /// TRIM 支持：释放已删除文件占用的 L2 缓存槽位
    pub fn discard_block(&mut self, block_id: u64) -> bool {
        if !self.trim_enabled {
            return false;
        }
        if let Some(ref mut set) = self.in_flight_invalidated {
            set.insert(block_id);
        }
        self.gather_queue.retain(|(queued_id, _)| *queued_id != block_id);
        if let Some(&slot) = self.block_to_slot.get(&block_id) {
            self.remove_slot(block_id, slot);
            return true;
        }
        false
    }

    pub fn clear(&mut self) -> io::Result<()> {
        self.clear_generation = self.clear_generation.wrapping_add(1);
        self.in_flight_invalidated = None;
        self.block_to_slot.clear();
        self.slot_to_block.fill(None);
        self.free_slots.clear();
        for i in 0..self.max_slots {
            self.free_slots.push_back(i);
        }
        self.evictor.clear();
        self.gather_queue.clear();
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

    fn remove_slot(&mut self, block_id: u64, slot: usize) {
        self.block_to_slot.remove(&block_id);
        self.slot_to_block[slot] = None;
        self.free_slots.push_back(slot);
        self.evictor.remove(block_id);
    }

    fn persist_index(&self, clean_shutdown: bool) -> io::Result<()> {
        let idx = L2IndexFile {
            magic: L2_INDEX_MAGIC.to_string(),
            task_id: self.task_id.clone(),
            block_size: self.block_size,
            max_slots: self.max_slots,
            clean_shutdown,
            mapping: self.block_to_slot.iter().map(|(&b, &s)| (b, s)).collect(),
        };
        let json = serde_json::to_string(&idx)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        std::fs::write(&self.index_path, json)
    }
}
