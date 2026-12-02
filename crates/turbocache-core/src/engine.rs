use crate::backend::BlockBackend;
use crate::config::{CacheStrategy, CacheTaskConfig};
use crate::defer_write::DeferWriteScheduler;
use crate::l1::L1RamCache;
use crate::l2::{pread_exact, L2SsdCache};
use crate::metrics::{CacheMetrics, MetricsSnapshot};
use crate::prefetch;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// 前台刚发生过 I/O 时，后台普通刷盘退让窗口（毫秒），防止后台刷盘抢占 NAS / 机械盘通道导致前台复制/读取掉速
const FOREGROUND_YIELD_MS: u64 = 2500;
/// 写缓存脏块占比达到该阈值时，后台不再退让，持续刷盘保底可用空间
const FORCE_FLUSH_DIRTY_RATIO: f64 = 0.80;

fn should_yield_to_foreground(
    started_at: Instant,
    last_fg_io_ms: &AtomicU64,
    dirty_ratio: f64,
    ignore_busy: bool,
) -> bool {
    if ignore_busy || dirty_ratio >= FORCE_FLUSH_DIRTY_RATIO {
        return false;
    }
    let last = last_fg_io_ms.load(Ordering::Relaxed);
    if last == 0 {
        return false;
    }
    let now_ms = started_at.elapsed().as_millis() as u64;
    now_ms.saturating_sub(last) < FOREGROUND_YIELD_MS
}

struct ReadAheadTracker {
    last_end_block: u64,
    seq_streak: u32,
    pending_range: Option<(u64, usize)>,
}

impl ReadAheadTracker {
    fn new() -> Self {
        Self {
            last_end_block: u64::MAX,
            seq_streak: 0,
            pending_range: None,
        }
    }

    /// 记录一次冷读区间 [start_bid, start_bid + batch_blocks)；连续 2 次顺序冷读时自动规划后续 2MB 预读
    fn on_cold_read(&mut self, start_bid: u64, batch_blocks: usize, block_size: usize) {
        let end_bid = start_bid.saturating_add(batch_blocks as u64);
        if start_bid == self.last_end_block {
            self.seq_streak = self.seq_streak.saturating_add(1);
        } else {
            self.seq_streak = 1;
        }
        self.last_end_block = end_bid;
        if self.seq_streak >= 2 {
            let ra_blocks = (2 * 1024 * 1024 / block_size).clamp(8, 256);
            self.pending_range = Some((end_bid, ra_blocks));
        }
    }

    fn take_pending(&mut self) -> Option<(u64, usize)> {
        self.pending_range.take()
    }
}

struct EngineInner {
    config: CacheTaskConfig,
    l1: L1RamCache,
    l2: Option<L2SsdCache>,
    scheduler: DeferWriteScheduler,
    readahead: Option<ReadAheadTracker>,
}

#[derive(Default)]
pub struct ReadBreakdown {
    pub l1_bytes: u64,
    pub l2_bytes: u64,
}

struct L2ReadPinGuard<'a> {
    inner: &'a Mutex<EngineInner>,
    start_slot: u32,
    block_count: usize,
}

impl Drop for L2ReadPinGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut g) = self.inner.lock() {
            if let Some(ref mut l2) = g.l2 {
                l2.unpin_contiguous(self.start_slot, self.block_count);
            }
        }
    }
}

struct L2FlushPinGuard<'a> {
    inner: &'a Mutex<EngineInner>,
    slots: Vec<u32>,
}

impl Drop for L2FlushPinGuard<'_> {
    fn drop(&mut self) {
        if self.slots.is_empty() {
            return;
        }
        if let Ok(mut g) = self.inner.lock() {
            if let Some(ref mut l2) = g.l2 {
                l2.unpin_slot_list(&self.slots);
            }
        }
    }
}

/// 在写入/TRIM 开始与结束时递增 write_epoch，防止并发冷读/预读把旧数据回填污染缓存
struct WriteEpochGuard<'a> {
    epoch: &'a AtomicU64,
}

impl<'a> WriteEpochGuard<'a> {
    fn enter(epoch: &'a AtomicU64) -> Self {
        epoch.fetch_add(1, Ordering::SeqCst);
        Self { epoch }
    }
}

impl Drop for WriteEpochGuard<'_> {
    fn drop(&mut self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }
}

/// 多级块缓存引擎
pub struct CacheEngine {
    backend: Arc<dyn BlockBackend>,
    inner: Arc<Mutex<EngineInner>>,
    operation: Arc<RwLock<()>>,
    metrics: Arc<CacheMetrics>,
    paused: Arc<AtomicBool>,
    io_frozen: Arc<AtomicBool>,
    system_idle: Arc<AtomicBool>,
    started_at: Instant,
    last_fg_io_ms: Arc<AtomicU64>,
    write_epoch: Arc<AtomicU64>,
    shutdown_flag: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl CacheEngine {
    pub fn new(mut config: CacheTaskConfig, backend: Arc<dyn BlockBackend>) -> io::Result<Self> {
        config
            .validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        config.normalize();

        let available = backend.is_available();
        let block_size = config.block_size.bytes();
        let l1_blocks = if available { config.l1_block_capacity() } else { 0 };
        let l1 = L1RamCache::new(
            block_size,
            l1_blocks,
            config.l1_read_ratio_percent,
            config.prefetch.lock_cache_content,
        );

        let l2 = if available { Self::open_l2(&config)? } else { None };
        let readahead = backend.supports_background_readahead().then(ReadAheadTracker::new);

        let engine = Self {
            backend,
            inner: Arc::new(Mutex::new(EngineInner {
                config: config.clone(),
                l1,
                l2,
                scheduler: DeferWriteScheduler::new(),
                readahead,
            })),
            operation: Arc::new(RwLock::new(())),
            metrics: Arc::new(CacheMetrics::default()),
            paused: Arc::new(AtomicBool::new(false)),
            io_frozen: Arc::new(AtomicBool::new(false)),
            system_idle: Arc::new(AtomicBool::new(true)),
            started_at: Instant::now(),
            last_fg_io_ms: Arc::new(AtomicU64::new(0)),
            write_epoch: Arc::new(AtomicU64::new(0)),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
        };

        // 如果启用了 Prefetch Last Cache，立即预热上次热点块
        if available {
            if config.prefetch.prefetch_last_cache {
                let _ = engine.run_prefetch();
            }
            engine.start_background_worker();
        }
        Ok(engine)
    }

    /// 供外部系统监控器定期更新 Windows 忙闲状态
    pub fn set_system_idle(&self, idle: bool) {
        self.system_idle.store(idle, Ordering::Relaxed);
    }

    /// 标记前台刚发生了读写或文件系统元数据操作，通知后台刷盘线程短暂退让，优先保障前台带宽
    pub fn notify_foreground_activity(&self) {
        let ms = self.started_at.elapsed().as_millis().max(1) as u64;
        self.last_fg_io_ms.store(ms, Ordering::Relaxed);
    }

    pub fn config(&self) -> CacheTaskConfig {
        self.inner.lock().unwrap().config.clone()
    }

    pub fn is_defer_write_enabled(&self) -> bool {
        let g = self.inner.lock().unwrap();
        !self.paused.load(Ordering::Relaxed)
            && !matches!(g.config.strategy, CacheStrategy::ReadOnly)
            && g.config.defer_write.enabled
            && (g.config.l1_write_capable() || g.config.l2_write_capable())
    }

    /// 将 L2 脏块数据与 WAL 落盘到 SSD（不阻塞等待刷回慢速 NAS/HDD，供延迟写模式下的显式刷盘保证 SSD 持久化）
    pub fn sync_l2_wal(&self) -> io::Result<()> {
        let g = self.inner.lock().unwrap();
        if let Some(ref l2) = g.l2 {
            l2.sync_dirty_wal()?;
        }
        Ok(())
    }

    pub fn quarantine_unmapped_l2_writes(
        &self,
        directory: &std::path::Path,
        is_missing: impl Fn(u64) -> bool,
    ) -> io::Result<Option<(usize, std::path::PathBuf)>> {
        let _operation = self.operation.write().unwrap();
        self.inner.lock().unwrap().l2.as_mut()
            .map_or(Ok(None), |l2| l2.quarantine_unmapped_writes(directory, is_missing))
    }

    /// 检查给定虚拟字节区间 [start_offset, end_offset) 在 L1 或 L2 中是否存在尚未刷盘的脏块
    pub fn has_dirty_in_range(&self, start_offset: u64, end_offset: u64) -> bool {
        if end_offset <= start_offset {
            return false;
        }
        let g = self.inner.lock().unwrap();
        let bs = g.config.block_size.bytes() as u64;
        let start_bid = start_offset / bs;
        let end_bid = (end_offset - 1) / bs;
        g.l1.has_dirty_in_range(start_bid, end_bid)
            || g.l2
                .as_ref()
                .is_some_and(|l2| l2.has_dirty_in_range(start_bid, end_bid))
    }

    fn open_l2(config: &CacheTaskConfig) -> io::Result<Option<L2SsdCache>> {
        config.l2_storage_path.as_ref().filter(|_| config.l2_enabled)
            .map(|path| L2SsdCache::open_or_create(
                &config.cache_identity(),
                L2SsdCache::task_storage_path(path, &config.id),
                config.l2_size_mb,
                config.block_size.bytes(),
                config.l2_read_ratio_percent,
                config.l2_gather_interval,
                config.l2_trim_enabled,
            ))
            .transpose()
    }

    pub fn update_config(&self, mut new_cfg: CacheTaskConfig) -> io::Result<()> {
        new_cfg
            .validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let _op = self.operation.write().unwrap();
        self.flush_all_locked()?;
        let mut guard = self.inner.lock().unwrap();
        new_cfg.id = guard.config.id.clone();
        new_cfg.target = guard.config.target.clone();
        new_cfg.normalize();
        if !self.backend.is_available() {
            guard.config = new_cfg;
            return Ok(());
        }
        let old = &guard.config;
        let block_size_changed = old.block_size != new_cfg.block_size;
        let replace_l1 = block_size_changed
            || old.l1_size_mb != new_cfg.l1_size_mb
            || old.l1_read_ratio_percent != new_cfg.l1_read_ratio_percent
            || old.prefetch.lock_cache_content != new_cfg.prefetch.lock_cache_content;
        let replace_l2 = block_size_changed
            || old.l2_enabled != new_cfg.l2_enabled
            || old.l2_size_mb != new_cfg.l2_size_mb
            || old.l2_storage_path != new_cfg.l2_storage_path;
        if replace_l2 {
            guard.l2 = Self::open_l2(&new_cfg)?;
        } else if let Some(l2) = &mut guard.l2 {
            l2.update_options(
                new_cfg.l2_read_ratio_percent,
                new_cfg.l2_gather_interval,
                new_cfg.l2_trim_enabled,
            );
        }
        if replace_l1 {
            guard.l1 = L1RamCache::new(
                new_cfg.block_size.bytes(),
                new_cfg.l1_block_capacity(),
                new_cfg.l1_read_ratio_percent,
                new_cfg.prefetch.lock_cache_content,
            );
        }
        guard.config = new_cfg;
        Ok(())
    }

    pub fn total_bytes(&self) -> u64 {
        self.backend.total_bytes()
    }

    /// 透明块级读取（支持任意偏移和长度，并发无锁 L2 连续批量直读，彻底消除多线程/后台刷盘卡顿）
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read_with_breakdown(offset, buf).map(|_| ())
    }

    pub fn read_with_breakdown(&self, offset: u64, buf: &mut [u8]) -> io::Result<ReadBreakdown> {
        let _op = self.operation.read().unwrap();
        self.check_running()?;
        let mut breakdown = ReadBreakdown::default();
        if buf.is_empty() {
            return Ok(breakdown);
        }
        self.metrics
            .total_read_bytes
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        self.metrics.read_ops.fetch_add(1, Ordering::Relaxed);

        if self.paused.load(Ordering::Relaxed) {
            self.backend.read_at(offset, buf)?;
            self.metrics.origin_read_bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
            return Ok(breakdown);
        }

        let (block_size, allow_read_cache) = {
            let g = self.inner.lock().unwrap();
            (
                g.config.block_size.bytes(),
                !matches!(g.config.strategy, CacheStrategy::WriteOnly),
            )
        };
        let max_io_blocks = (1024 * 1024 / block_size).clamp(1, 256);

        let mut cold_scratch = Vec::new();
        let mut pos = 0usize;
        while pos < buf.len() {
            let cur_off = offset + pos as u64;
            let block_id = cur_off / block_size as u64;
            let in_block_off = (cur_off % block_size as u64) as usize;
            let chunk_len = (block_size - in_block_off).min(buf.len() - pos);

            // 单次短暂持锁：优先连续拷贝所有 L1 命中块；若未命中 L1，则规划 L2 连续批量读或冷读批次
            enum Step {
                L1Copied { bytes: usize, hits: u64 },
                L2Run { run: crate::l2::L2ReadRun, l1_enabled: bool },
                ColdMiss { batch_blocks: usize },
            }

            let (step, epoch_before) = {
                let mut g = self.inner.lock().unwrap();
                let epoch_before = self.write_epoch.load(Ordering::SeqCst);
                let l1_enabled = g.l1.is_enabled();

                let s = if l1_enabled && g.l1.contains(block_id) {
                    let mut copied = 0usize;
                    let mut hits = 0u64;
                    let mut scan_pos = pos;
                    while scan_pos < buf.len() {
                        let s_off = offset + scan_pos as u64;
                        let s_bid = s_off / block_size as u64;
                        let s_in_off = (s_off % block_size as u64) as usize;
                        let s_len = (block_size - s_in_off).min(buf.len() - scan_pos);
                        if let Some(block_data) = g.l1.get(s_bid) {
                            buf[scan_pos..scan_pos + s_len]
                                .copy_from_slice(&block_data[s_in_off..s_in_off + s_len]);
                            scan_pos += s_len;
                            copied += s_len;
                            hits += 1;
                        } else {
                            break;
                        }
                    }
                    Step::L1Copied { bytes: copied, hits }
                } else {
                    // 计算本次读取覆盖的剩余块数上限
                    let end_off = offset + buf.len() as u64;
                    let end_bid = (end_off.saturating_sub(1)) / block_size as u64;
                    let remaining_blocks = ((end_bid - block_id) as usize + 1).min(max_io_blocks);

                    let l2_can_serve = allow_read_cache
                        || g.l2.as_ref().is_some_and(|l2| l2.is_dirty(block_id));
                    if l2_can_serve {
                        if let Some(ref mut l2) = g.l2 {
                            if let Some(run) = l2.plan_contiguous_read(block_id, remaining_blocks) {
                                Step::L2Run { run, l1_enabled }
                            } else {
                                // 扫描连续未命中块（单次合并最多 1 MB 顺序冷读）
                                let mut batch_blocks = 1usize;
                                let mut probe_pos = pos + chunk_len;
                                let mut next_bid = block_id + 1;
                                while probe_pos < buf.len() && batch_blocks < max_io_blocks {
                                    let probe_off = offset + probe_pos as u64;
                                    let bid = probe_off / block_size as u64;
                                    if bid != next_bid {
                                        break;
                                    }
                                    if (l1_enabled && g.l1.contains(bid))
                                        || g.l2.as_ref().is_some_and(|l2| {
                                            if allow_read_cache {
                                                l2.contains_block(bid)
                                            } else {
                                                l2.is_dirty(bid)
                                            }
                                        })
                                    {
                                        break;
                                    }
                                    probe_pos += block_size.min(buf.len() - probe_pos);
                                    batch_blocks += 1;
                                    next_bid += 1;
                                }
                                Step::ColdMiss { batch_blocks }
                            }
                        } else {
                            let mut batch_blocks = 1usize;
                            let mut probe_pos = pos + chunk_len;
                            let mut next_bid = block_id + 1;
                            while probe_pos < buf.len() && batch_blocks < max_io_blocks {
                                let probe_off = offset + probe_pos as u64;
                                let bid = probe_off / block_size as u64;
                                if bid != next_bid || (l1_enabled && g.l1.contains(bid)) {
                                    break;
                                }
                                probe_pos += block_size.min(buf.len() - probe_pos);
                                batch_blocks += 1;
                                next_bid += 1;
                            }
                            Step::ColdMiss { batch_blocks }
                        }
                    } else {
                        let mut batch_blocks = 1usize;
                        let mut probe_pos = pos + chunk_len;
                        let mut next_bid = block_id + 1;
                        while probe_pos < buf.len() && batch_blocks < max_io_blocks {
                            let probe_off = offset + probe_pos as u64;
                            let bid = probe_off / block_size as u64;
                            if bid != next_bid
                                || (l1_enabled && g.l1.contains(bid))
                                || g.l2.as_ref().is_some_and(|l2| l2.is_dirty(bid))
                            {
                                break;
                            }
                            probe_pos += block_size.min(buf.len() - probe_pos);
                            batch_blocks += 1;
                            next_bid += 1;
                        }
                        Step::ColdMiss { batch_blocks }
                    }
                };
                (s, epoch_before)
            };

            match step {
                Step::L1Copied { bytes, hits } => {
                    breakdown.l1_bytes += bytes as u64;
                    self.metrics
                        .cached_read_bytes
                        .fetch_add(bytes as u64, Ordering::Relaxed);
                    self.metrics
                        .l1_read_bytes
                        .fetch_add(bytes as u64, Ordering::Relaxed);
                    self.metrics.read_hits.fetch_add(hits, Ordering::Relaxed);
                    pos += bytes;
                }
                Step::L2Run { run, l1_enabled } => {
                    // RAII 槽位 Pin 守卫：确保锁外 pread_exact 期间该段 SSD 槽位绝不被淘汰或覆写复用！
                    let _pin_guard = L2ReadPinGuard {
                        inner: &self.inner,
                        start_slot: run.start_slot,
                        block_count: run.block_count,
                    };
                    let max_avail = run.block_count * block_size - in_block_off;
                    let copy_len = max_avail.min(buf.len() - pos);
                    if !l1_enabled {
                        pread_exact(
                            &run.file,
                            run.file_offset + in_block_off as u64,
                            &mut buf[pos..pos + copy_len],
                        )?;
                    } else {
                        let mut big_buf = vec![0u8; run.block_count * block_size];
                        pread_exact(&run.file, run.file_offset, &mut big_buf)?;
                        buf[pos..pos + copy_len]
                            .copy_from_slice(&big_buf[in_block_off..in_block_off + copy_len]);
                        // 仅在读取期间未发生并发写入时才晋升到 L1，防止旧数据覆盖新写入！
                        if self.write_epoch.load(Ordering::SeqCst) == epoch_before {
                            let mut g = self.inner.lock().unwrap();
                            if self.write_epoch.load(Ordering::SeqCst) == epoch_before {
                                for bi in 0..run.block_count {
                                    let s = bi * block_size;
                                    let _ = g.l1.insert_clean(
                                        block_id + bi as u64,
                                        big_buf[s..s + block_size].to_vec(),
                                    );
                                }
                            }
                        }
                    }
                    self.metrics
                        .cached_read_bytes
                        .fetch_add(copy_len as u64, Ordering::Relaxed);
                    self.metrics
                        .l2_read_bytes
                        .fetch_add(copy_len as u64, Ordering::Relaxed);
                    breakdown.l2_bytes += copy_len as u64;
                    self.metrics
                        .read_hits
                        .fetch_add(run.block_count as u64, Ordering::Relaxed);
                    pos += copy_len;
                }
                Step::ColdMiss { batch_blocks } => {
                    self.notify_foreground_activity();
                    let batch_len = batch_blocks * block_size;
                    let copy_len = (batch_len - in_block_off).min(buf.len() - pos);
                    let origin_offset = block_id * block_size as u64;
                    let target = &mut buf[pos..pos + copy_len];
                    let full_blocks: &[u8] = if copy_len == batch_len {
                        self.backend.read_at(origin_offset, target)?;
                        target
                    } else {
                        cold_scratch.resize(batch_len, 0);
                        self.backend.read_at(origin_offset, &mut cold_scratch)?;
                        target.copy_from_slice(&cold_scratch[in_block_off..in_block_off + copy_len]);
                        &cold_scratch
                    };
                    self.metrics.origin_read_bytes.fetch_add(batch_len as u64, Ordering::Relaxed);

                    if allow_read_cache && self.write_epoch.load(Ordering::SeqCst) == epoch_before {
                        // 持锁二次校验 write_epoch：若回源期间发生过写入，绝不把旧数据回填污染 L1/L2！
                        let mut g = self.inner.lock().unwrap();
                        if self.write_epoch.load(Ordering::SeqCst) == epoch_before {
                            let l1_enabled = g.l1.is_enabled();
                            for bi in 0..batch_blocks {
                                let cur_bid = block_id + bi as u64;
                                let s = bi * block_size;
                                let full_block = full_blocks[s..s + block_size].to_vec();
                                let evicted = if l1_enabled {
                                    g.l1.insert_clean(cur_bid, full_block.clone())
                                } else {
                                    None
                                };
                                if let Some(ref mut l2) = g.l2 {
                                    if !l1_enabled {
                                        l2.enqueue_gather(cur_bid, full_block);
                                    } else if let Some((ev_bid, ev_data)) = evicted {
                                        l2.enqueue_gather(ev_bid, ev_data);
                                    } else {
                                        l2.enqueue_gather(cur_bid, full_block);
                                    }
                                }
                            }
                            if let Some(readahead) = &mut g.readahead {
                                readahead.on_cold_read(block_id, batch_blocks, block_size);
                            }
                        }
                    }
                    pos += copy_len;
                }
            }
        }

        Ok(breakdown)
    }

    /// 透明块级写入（支持 Write-Back Defer-Write 与 Write-Through，自动处理非对齐读-改-写）
    pub fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let _op = self.operation.read().unwrap();
        self.check_running()?;
        if data.is_empty() {
            return Ok(());
        }
        let _epoch = WriteEpochGuard::enter(&self.write_epoch);
        self.notify_foreground_activity();
        self.metrics
            .total_write_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.metrics.write_ops.fetch_add(1, Ordering::Relaxed);

        if self.paused.load(Ordering::Relaxed) {
            self.backend.write_at(offset, data)?;
            let mut g = self.inner.lock().unwrap();
            let block_size = g.config.block_size.bytes() as u64;
            for id in offset / block_size..=offset.saturating_add(data.len() as u64 - 1) / block_size {
                g.l1.discard_block(id);
                if let Some(l2) = &mut g.l2 {
                    l2.invalidate_or_update(id, None)?;
                }
            }
            self.metrics
                .normal_flushed_bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            return Ok(());
        }

        let (block_size, allow_write_cache, defer_enabled, l1_write_ok, l2_write_ok) = {
            let g = self.inner.lock().unwrap();
            (
                g.config.block_size.bytes(),
                !matches!(g.config.strategy, CacheStrategy::ReadOnly),
                g.config.defer_write.enabled,
                g.config.l1_write_capable() && g.l1.is_enabled(),
                g.l2.as_ref().is_some_and(|l2| l2.is_write_enabled()),
            )
        };

        // Write-Through 直通快路径：整段数据单次大 I/O 写入底层（避免按 16KB 拆碎产生多次 SMB/磁盘往返）
        if !allow_write_cache || !defer_enabled || (!l1_write_ok && !l2_write_ok) {
            self.backend.write_at(offset, data)?;
            self.metrics
                .normal_flushed_bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            let bs = block_size as u64;
            let start_bid = offset / bs;
            let end_bid = (offset + data.len() as u64 - 1) / bs;
            let mut g = self.inner.lock().unwrap();
            for bid in start_bid..=end_bid {
                let b_start = bid * bs;
                let b_end = b_start + bs;
                if offset <= b_start && offset + data.len() as u64 >= b_end {
                    let s = (b_start - offset) as usize;
                    g.l1.update_if_present(bid, &data[s..s + block_size]);
                } else {
                    g.l1.discard_block(bid);
                }
                if let Some(ref mut l2) = g.l2 {
                    l2.invalidate_or_update(bid, None)?;
                }
            }
            return Ok(());
        }

        // L2 SSD 延迟写缓存快路径（当 L1 = 0 或未给 L1 写空间，而 L2 启用了写缓存占比时！）
        if !l1_write_ok && l2_write_ok {
            return self.write_to_l2_defer(offset, data, block_size);
        }

        let mut pos = 0usize;
        let now = Instant::now();

        while pos < data.len() {
            let cur_off = offset + pos as u64;
            let block_id = cur_off / block_size as u64;
            let in_block_off = (cur_off % block_size as u64) as usize;
            let chunk_len = (block_size - in_block_off).min(data.len() - pos);
            let slice = &data[pos..pos + chunk_len];

            // 准备完整的目标块数据（如果是部分块写入，需先 Read-Modify-Write）
            let full_block = if in_block_off == 0 && chunk_len == block_size {
                slice.to_vec()
            } else {
                let mut existing = self.fetch_block_for_rmw(block_id, block_size)?;
                existing[in_block_off..in_block_off + chunk_len].copy_from_slice(slice);
                existing
            };

            let mut urgent_needed = false;
            {
                let mut g = self.inner.lock().unwrap();
                match g.l1.upsert_dirty(block_id, full_block.clone(), now) {
                    Ok((was_already_dirty, evicted_clean)) => {
                        g.scheduler.record_incoming_write(1, now);
                        self.metrics
                            .deferred_write_bytes
                            .fetch_add(chunk_len as u64, Ordering::Relaxed);
                        if was_already_dirty {
                            self.metrics
                                .trimmed_write_bytes
                                .fetch_add(chunk_len as u64, Ordering::Relaxed);
                        }
                        if let Some(ref mut l2) = g.l2 {
                            l2.invalidate_or_update(block_id, None)?;
                            if let Some((ev_bid, ev_data)) = evicted_clean {
                                l2.enqueue_gather(ev_bid, ev_data);
                            }
                        }
                    }
                    Err(()) => {
                        urgent_needed = true;
                    }
                }
            }

            if urgent_needed {
                // 写缓存已满 -> 触发紧急批量顺序刷盘（一次刷最多 128~512 块，跑满 LAN/HDD 顺序写带宽）
                let urgent_batch = (2 * 1024 * 1024 / block_size).clamp(32, 512);
                let _ = self.flush_urgent_batch(urgent_batch);
                let mut retry_ok = false;
                {
                    let mut g = self.inner.lock().unwrap();
                    if let Ok((was_dirty, evicted_clean)) =
                        g.l1.upsert_dirty(block_id, full_block.clone(), now)
                    {
                        g.scheduler.record_incoming_write(1, now);
                        if let Some(l2) = &mut g.l2 {
                            l2.invalidate_or_update(block_id, None)?;
                            if let Some((ev_bid, ev_data)) = evicted_clean {
                                l2.enqueue_gather(ev_bid, ev_data);
                            }
                        }
                        retry_ok = true;
                        self.metrics
                            .deferred_write_bytes
                            .fetch_add(chunk_len as u64, Ordering::Relaxed);
                        if was_dirty {
                            self.metrics
                                .trimmed_write_bytes
                                .fetch_add(chunk_len as u64, Ordering::Relaxed);
                        }
                    }
                }
                if !retry_ok {
                    self.backend
                        .write_at(block_id * block_size as u64, &full_block)?;
                    self.metrics
                        .urgent_flushed_bytes
                        .fetch_add(block_size as u64, Ordering::Relaxed);
                    let mut g = self.inner.lock().unwrap();
                    g.l1.update_if_present(block_id, &full_block);
                    if let Some(ref mut l2) = g.l2 {
                        l2.invalidate_or_update(block_id, None)?;
                    }
                }
            }

            pos += chunk_len;
        }

        Ok(())
    }

    /// L2 SSD 延迟写缓存写入路径：无需 L1 内存，批量合并直写本地高速 SSD，后台 2MB 顺序聚合刷回 NAS/机械盘！
    fn write_to_l2_defer(&self, offset: u64, data: &[u8], block_size: usize) -> io::Result<()> {
        let now = Instant::now();
        // 1. 组装本次写入覆盖的全部完整块（对齐块直接零拷贝切片，仅头尾非对齐块做 RMW）
        let mut owned_blocks: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut pos = 0usize;
        while pos < data.len() {
            let cur_off = offset + pos as u64;
            let bid = cur_off / block_size as u64;
            let in_off = (cur_off % block_size as u64) as usize;
            let chunk_len = (block_size - in_off).min(data.len() - pos);
            let full = if in_off == 0 && chunk_len == block_size {
                data[pos..pos + chunk_len].to_vec()
            } else {
                let mut existing = self.fetch_block_for_rmw(bid, block_size)?;
                existing[in_off..in_off + chunk_len].copy_from_slice(&data[pos..pos + chunk_len]);
                existing
            };
            owned_blocks.push((bid, full));
            pos += chunk_len;
        }

        // 2. 向 L2 申请批量连续槽位（若写空间满则触发紧急顺序刷盘后再重试）
        let refs: Vec<(u64, &[u8])> = owned_blocks
            .iter()
            .map(|(bid, buf)| (*bid, buf.as_slice()))
            .collect();
        let mut plan = {
            let mut g = self.inner.lock().unwrap();
            g.l2.as_mut().and_then(|l2| l2.prepare_dirty_write(&refs).ok())
        };
        if plan.is_none() {
            let urgent_batch = (4 * 1024 * 1024 / block_size).clamp(64, 1024);
            let _ = self.flush_l2_urgent_batch(urgent_batch);
            let mut g = self.inner.lock().unwrap();
            plan = g.l2.as_mut().and_then(|l2| l2.prepare_dirty_write(&refs).ok());
        }

        if let Some(plan) = plan {
            // 3. 锁外全速顺序写入本地 NVMe/SATA SSD！
            match L2SsdCache::execute_dirty_write(&plan) {
                Ok(ssd_written) => {
                    let mut g = self.inner.lock().unwrap();
                    let (total_blks, trimmed_blks) = if let Some(ref mut l2) = g.l2 {
                        l2.commit_dirty_write(plan, true, now)
                    } else {
                        (0, 0)
                    };
                    if total_blks > 0 {
                        g.scheduler.record_incoming_write(total_blks, now);
                        self.metrics
                            .deferred_write_bytes
                            .fetch_add(data.len() as u64, Ordering::Relaxed);
                        self.metrics
                            .l2_written_bytes
                            .fetch_add(ssd_written, Ordering::Relaxed);
                        if trimmed_blks > 0 {
                            self.metrics
                                .trimmed_write_bytes
                                .fetch_add((trimmed_blks * block_size) as u64, Ordering::Relaxed);
                        }
                    }
                    // 同步刷新 L1 中可能存在的旧只读块，保证强一致性
                    for (bid, buf) in &owned_blocks {
                        g.l1.update_if_present(*bid, buf);
                    }
                    return Ok(());
                }
                Err(err) => {
                    let mut g = self.inner.lock().unwrap();
                    if let Some(ref mut l2) = g.l2 {
                        let _ = l2.commit_dirty_write(plan, false, now);
                    }
                    return Err(err);
                }
            }
        }

        // 兜底：若 L2 仍无空间，紧急直通写入底层盘
        self.backend.write_at(offset, data)?;
        self.metrics
            .urgent_flushed_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        let mut g = self.inner.lock().unwrap();
        for (bid, buf) in &owned_blocks {
            g.l1.update_if_present(*bid, buf);
            if let Some(ref mut l2) = g.l2 {
                l2.invalidate_or_update(*bid, None)?;
            }
        }
        Ok(())
    }

    /// 处理 TRIM / Discard 请求（释放 L1/L2 中已删除文件的脏/干净块，大幅削减无用写入）
    pub fn trim(&self, offset: u64, len: u64) -> io::Result<()> {
        let _op = self.operation.read().unwrap();
        self.check_running()?;
        self.trim_locked(offset, len)
    }

    fn trim_locked(&self, offset: u64, len: u64) -> io::Result<()> {
        let _epoch = WriteEpochGuard::enter(&self.write_epoch);
        self.notify_foreground_activity();
        let block_size = self.inner.lock().unwrap().config.block_size.bytes() as u64;
        let start_block = offset / block_size;
        let end_block = (offset + len + block_size - 1) / block_size;

        let mut discarded = 0u64;
        {
            let mut g = self.inner.lock().unwrap();
            for bid in start_block..end_block {
                if g.l1.discard_block(bid) {
                    discarded += 1;
                }
                if let Some(ref mut l2) = g.l2 {
                    if l2.discard_block(bid) {
                        discarded += 1;
                    }
                }
            }
        }
        if discarded > 0 {
            self.metrics
                .trim_discarded_blocks
                .fetch_add(discarded, Ordering::Relaxed);
        }
        self.backend.trim(offset, len)
    }

    /// Retire a slot only after its source file has actually been removed.
    pub fn retire_deleted_file(
        &self,
        delete: impl FnOnce() -> io::Result<Option<(u64, u64, u64)>>,
    ) -> io::Result<()> {
        let _op = self.operation.write().unwrap();
        self.check_running()?;
        let Some((offset, logical_len, slot_len)) = delete()? else {
            return Ok(());
        };
        {
            let mut g = self.inner.lock().unwrap();
            let bs = g.config.block_size.bytes() as u64;
            let start = offset / bs;
            let end = offset.saturating_add(slot_len).div_ceil(bs);
            let l2 = g.l2.as_mut().map_or(Ok(0), |l2| l2.discard_file_dirty_blocks(start, end))?;
            let l1 = g.l1.discard_file_dirty_blocks(start, end);
            self.metrics.trim_discarded_blocks.fetch_add(l1 + l2, Ordering::Relaxed);
        }
        if logical_len > 0 {
            self.trim_locked(offset, logical_len)?;
        }
        Ok(())
    }

    /// 手动立即将所有延迟写入脏块刷回物理盘（对应 PrimoCache "Flush Deferred Write-Data"）
    pub fn flush_all(&self) -> io::Result<usize> {
        let _op = self.operation.write().unwrap();
        self.flush_all_locked()
    }

    pub fn flush_from_client(&self) -> io::Result<usize> {
        let _op = self.operation.write().unwrap();
        self.check_running()?;
        self.flush_all_locked()
    }

    fn flush_all_locked(&self) -> io::Result<usize> {
        let (block_size, free_on_written, l1_candidates, l2_job) = {
            let mut g = self.inner.lock().unwrap();
            let bs = g.config.block_size.bytes();
            let fow = g.config.defer_write.free_cache_on_written;
            let l1_ids = g.l1.collect_dirty_candidates(None, usize::MAX, Instant::now());
            let l2_job = g.l2.as_mut().and_then(|l2| {
                let items = l2.collect_dirty_flush_items(None, usize::MAX, Instant::now());
                if items.is_empty() {
                    None
                } else {
                    Some((l2.file_handle(), items))
                }
            });
            (bs, fow, l1_ids, l2_job)
        };

        let _l2_pin = l2_job.as_ref().map(|(_, items)| L2FlushPinGuard {
            inner: &self.inner,
            slots: items.iter().map(|x| x.slot).collect(),
        });

        let mut flushed = self.flush_block_ids(&l1_candidates, block_size, free_on_written, false)?;
        if let Some((l2_file, items)) = l2_job {
            flushed += self.flush_l2_items(&l2_file, &items, block_size, free_on_written, false)?;
        }
        drop(_l2_pin);
        self.backend.flush()?;
        Ok(flushed)
    }

    /// 暂停缓存（自动先将脏数据安全刷盘）
    pub fn pause(&self) -> io::Result<()> {
        let _op = self.operation.write().unwrap();
        self.flush_all_locked()?;
        self.paused.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Drain current I/O and prevent new requests and background write-back.
    /// Explicit flush remains available after the device identity is verified.
    pub fn freeze_io(&self) -> bool {
        let _operation = self.operation.write().unwrap();
        self.io_frozen.swap(true, Ordering::Relaxed)
    }

    pub fn io_is_frozen(&self) -> bool {
        self.io_frozen.load(Ordering::Relaxed)
    }

    pub fn thaw_io(&self) {
        let _operation = self.operation.write().unwrap();
        self.io_frozen.store(false, Ordering::Relaxed);
    }

    /// 恢复缓存
    pub fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
    }

    /// 清空全部缓存内容（先刷盘保护脏数据，再清空 L1 & L2）
    pub fn clear_cache(&self) -> io::Result<()> {
        let _op = self.operation.write().unwrap();
        self.flush_all_locked()?;
        let mut g = self.inner.lock().unwrap();
        g.l1.clear_clean();
        if let Some(ref mut l2) = g.l2 {
            l2.clear()?;
        }
        Ok(())
    }

    /// 重置性能统计计数器
    pub fn reset_metrics(&self) {
        self.metrics.reset();
    }

    /// 获取实时性能指标快照
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        let g = self.inner.lock().unwrap();
        let (l2_cap, l2_used, l2_dirty_bytes, l2_dirty_blocks, l2_pending) =
            if let Some(ref l2) = g.l2 {
                (
                    l2.capacity_bytes(),
                    l2.used_bytes(),
                    l2.dirty_bytes(),
                    l2.dirty_block_count(),
                    l2.pending_gather_count(),
                )
            } else {
                (0, 0, 0, 0, 0)
            };
        self.metrics.snapshot(
            g.l1.capacity_bytes(),
            g.l1.used_bytes(),
            g.l1.dirty_bytes(),
            g.l1.dirty_block_count(),
            l2_cap,
            l2_used,
            l2_dirty_bytes,
            l2_dirty_blocks,
            l2_pending,
            self.paused.load(Ordering::Relaxed),
            self.system_idle.load(Ordering::Relaxed),
        )
    }

    /// 保存热点快照并执行安全关机流程（刷盘 + L2 索引安全落盘）
    pub fn shutdown(&self) -> io::Result<()> {
        self.stop(false)
    }

    /// Close an already-frozen engine after its local write log was synced.
    pub fn shutdown_without_source_flush(&self) {
        self.shutdown_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
        let _operation = self.operation.write().unwrap();
        self.inner.lock().unwrap().l2 = None;
    }

    pub fn remove_cache(&self) -> io::Result<()> {
        self.stop(true)
    }

    fn check_running(&self) -> io::Result<()> {
        if !self.backend.is_available() {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "原盘缓存尚未接管"));
        }
        if self.shutdown_flag.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "缓存任务已关闭"));
        }
        if self.io_frozen.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "设备正在断开或等待原盘恢复"));
        }
        Ok(())
    }

    fn stop(&self, discard_l2: bool) -> io::Result<()> {
        self.shutdown_flag.store(true, Ordering::Relaxed);
        let Some(handle) = self.worker.lock().unwrap().take() else { return Ok(()); };
        let _ = handle.join();
        let _op = self.operation.write().unwrap();

        let (skip_flush, prefetch_cfg, task_id, block_size, hot_blocks) = {
            let g = self.inner.lock().unwrap();
            (
                g.config.defer_write.skip_flush_on_shutdown,
                g.config.prefetch.clone(),
                g.config.cache_identity(),
                g.config.block_size.bytes(),
                g.l1.top_hot_blocks(1024),
            )
        };

        if discard_l2 || !skip_flush {
            self.flush_all_locked()?;
        }

        if !discard_l2 && prefetch_cfg.prefetch_last_cache {
            if let Some(ref path) = prefetch_cfg.snapshot_path {
                let _ = prefetch::save_snapshot(path, &task_id, block_size, hot_blocks);
            }
        }

        let mut g = self.inner.lock().unwrap();
        if let Some(ref mut l2) = g.l2 {
            if discard_l2 {
                l2.clear()?;
            }
            l2.shutdown_cleanly()?;
        }
        g.l2 = None;
        Ok(())
    }

    /// 执行一次启动预热（Prefetch Last Cache）
    pub fn run_prefetch(&self) -> io::Result<usize> {
        let _op = self.operation.write().unwrap();
        let (snap_path, task_id, block_size) = {
            let g = self.inner.lock().unwrap();
            if !g.l1.is_enabled() {
                return Ok(0);
            }
            (
                g.config.prefetch.snapshot_path.clone(),
                g.config.cache_identity(),
                g.config.block_size.bytes(),
            )
        };
        let Some(path) = snap_path else {
            return Ok(0);
        };
        let Ok(hot_blocks) = prefetch::load_snapshot(&path, &task_id, block_size) else {
            return Ok(0);
        };
        let max_valid_block = self.backend.total_bytes() / block_size as u64;
        let mut loaded = 0usize;
        for bid in hot_blocks {
            if bid >= max_valid_block {
                continue;
            }
            let mut buf = vec![0u8; block_size];
            if self.backend.read_at(bid * block_size as u64, &mut buf).is_ok() {
                let mut g = self.inner.lock().unwrap();
                let _ = g.l1.insert_clean(bid, buf);
                loaded += 1;
            }
        }
        if loaded > 0 {
            self.metrics
                .prefetched_blocks
                .fetch_add(loaded as u64, Ordering::Relaxed);
        }
        Ok(loaded)
    }

    fn fetch_block_for_rmw(&self, block_id: u64, block_size: usize) -> io::Result<Vec<u8>> {
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(data) = g.l1.get(block_id) {
                return Ok(data.to_vec());
            }
            if let Some(ref mut l2) = g.l2 {
                if let Some(data) = l2.read_block(block_id)? {
                    return Ok(data);
                }
            }
        }
        let mut buf = vec![0u8; block_size];
        self.backend.read_at(block_id * block_size as u64, &mut buf)?;
        Ok(buf)
    }

    fn flush_urgent_batch(&self, max_blocks: usize) -> io::Result<usize> {
        let (block_size, free_on_written, candidates) = {
            let g = self.inner.lock().unwrap();
            (
                g.config.block_size.bytes(),
                g.config.defer_write.free_cache_on_written,
                g.l1.collect_dirty_candidates(None, max_blocks, Instant::now()),
            )
        };
        self.flush_block_ids(&candidates, block_size, free_on_written, true)
    }

    fn flush_l2_urgent_batch(&self, max_blocks: usize) -> io::Result<usize> {
        let job = {
            let mut g = self.inner.lock().unwrap();
            let bs = g.config.block_size.bytes();
            let fow = g.config.defer_write.free_cache_on_written;
            g.l2.as_mut().and_then(|l2| {
                let items = l2.collect_dirty_flush_items(None, max_blocks, Instant::now());
                if items.is_empty() {
                    None
                } else {
                    Some((l2.file_handle(), items, bs, fow))
                }
            })
        };
        if let Some((file, items, bs, fow)) = job {
            let _pin = L2FlushPinGuard {
                inner: &self.inner,
                slots: items.iter().map(|x| x.slot).collect(),
            };
            self.flush_l2_items(&file, &items, bs, fow, true)
        } else {
            Ok(0)
        }
    }

    /// 从 L2 SSD 批量顺序读出脏块并按 2MB 连续大块聚合刷回 NAS/机械盘（全程锁外 I/O）
    fn flush_l2_items(
        &self,
        l2_file: &std::fs::File,
        items: &[crate::l2::L2FlushItem],
        block_size: usize,
        free_on_written: bool,
        urgent: bool,
    ) -> io::Result<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let max_merge_blocks = (2 * 1024 * 1024 / block_size).clamp(64, 512);
        let mut flushed_count = 0usize;
        let mut i = 0usize;
        while i < items.len() {
            let start_bid = items[i].block_id;
            let mut j = i + 1;
            while j < items.len()
                && items[j].block_id == items[j - 1].block_id + 1
                && (j - i) < max_merge_blocks
            {
                j += 1;
            }
            let run_blocks = j - i;
            let mut merged = vec![0u8; run_blocks * block_size];

            // 合并读取 L2 SSD 中物理连续的槽位，减少 SSD 读系统调用
            let mut k = 0usize;
            while k < run_blocks {
                let src_off = items[i + k].l2_file_offset;
                let mut m = k + 1;
                while m < run_blocks
                    && items[i + m].l2_file_offset == items[i + m - 1].l2_file_offset + block_size as u64
                {
                    m += 1;
                }
                let dst_slice = &mut merged[k * block_size..m * block_size];
                pread_exact(l2_file, src_off, dst_slice)?;
                k = m;
            }

            if let Err(err) = self
                .backend
                .write_at(start_bid * block_size as u64, &merged)
            {
                self.metrics.record_flush_error(err.to_string());
                return Err(err);
            }
            self.metrics.clear_flush_error();

            let written_bytes = merged.len() as u64;
            if urgent {
                self.metrics
                    .urgent_flushed_bytes
                    .fetch_add(written_bytes, Ordering::Relaxed);
            } else {
                self.metrics
                    .normal_flushed_bytes
                    .fetch_add(written_bytes, Ordering::Relaxed);
            }

            {
                let mut g = self.inner.lock().unwrap();
                if let Some(ref mut l2) = g.l2 {
                    let pairs: Vec<(u64, u64)> =
                        items[i..j].iter().map(|x| (x.block_id, x.dirty_gen)).collect();
                    l2.mark_dirty_flushed_batch(&pairs, free_on_written);
                }
            }

            flushed_count += run_blocks;
            i = j;
        }
        Ok(flushed_count)
    }

    /// 顺序聚合刷盘：将连续的 block_id 合并为单次大 I/O 写入物理盘，显著提升机械硬盘写吞吐
    fn flush_block_ids(
        &self,
        sorted_ids: &[(u64, u64)],
        block_size: usize,
        free_on_written: bool,
        urgent: bool,
    ) -> io::Result<usize> {
        if sorted_ids.is_empty() {
            return Ok(0);
        }

        let mut blocks_to_write: Vec<(u64, u64, Vec<u8>)> = Vec::with_capacity(sorted_ids.len());
        {
            let g = self.inner.lock().unwrap();
            for &(bid, dirty_gen) in sorted_ids {
                if let Some(data) = g.l1.clone_block_data(bid) {
                    blocks_to_write.push((bid, dirty_gen, data));
                }
            }
        }

        let mut flushed_count = 0usize;
        let max_merge_blocks = (2 * 1024 * 1024 / block_size).clamp(64, 512);
        let mut i = 0usize;
        while i < blocks_to_write.len() {
            let start_bid = blocks_to_write[i].0;
            let mut j = i + 1;
            // 最多合并 2MB 连续块为一次顺序写（跑满 NAS 千兆网 / 机械盘顺序写带宽）
            while j < blocks_to_write.len()
                && blocks_to_write[j].0 == blocks_to_write[j - 1].0 + 1
                && (j - i) < max_merge_blocks
            {
                j += 1;
            }
            let mut merged = Vec::with_capacity((j - i) * block_size);
            for k in i..j {
                merged.extend_from_slice(&blocks_to_write[k].2);
            }

            if let Err(err) = self
                .backend
                .write_at(start_bid * block_size as u64, &merged)
            {
                self.metrics.record_flush_error(err.to_string());
                return Err(err);
            }
            self.metrics.clear_flush_error();

            let written_bytes = merged.len() as u64;
            if urgent {
                self.metrics
                    .urgent_flushed_bytes
                    .fetch_add(written_bytes, Ordering::Relaxed);
            } else {
                self.metrics
                    .normal_flushed_bytes
                    .fetch_add(written_bytes, Ordering::Relaxed);
            }

            {
                let mut g = self.inner.lock().unwrap();
                for k in i..j {
                    g.l1.mark_flushed(
                        blocks_to_write[k].0,
                        blocks_to_write[k].1,
                        free_on_written,
                    );
                }
            }

            flushed_count += j - i;
            i = j;
        }

        Ok(flushed_count)
    }

    fn start_background_worker(&self) {
        let inner = Arc::clone(&self.inner);
        let operation = Arc::clone(&self.operation);
        let backend = Arc::clone(&self.backend);
        let metrics = Arc::clone(&self.metrics);
        let paused = Arc::clone(&self.paused);
        let io_frozen = Arc::clone(&self.io_frozen);
        let system_idle = Arc::clone(&self.system_idle);
        let started_at = self.started_at;
        let last_fg_io_ms = Arc::clone(&self.last_fg_io_ms);
        let write_epoch = Arc::clone(&self.write_epoch);
        let shutdown = Arc::clone(&self.shutdown_flag);

        let handle = thread::spawn(move || {
            let mut rapid_gather = false;
            let mut consecutive_flush_errors: u32 = 0;
            let mut flush_backoff_until: Option<Instant> = None;
            let mut last_meta_sync = Instant::now();

            while !shutdown.load(Ordering::Relaxed) {
                if !rapid_gather {
                    thread::sleep(Duration::from_millis(25));
                }
                rapid_gather = false;
                let _op = operation.read().unwrap();
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                if paused.load(Ordering::Relaxed) || io_frozen.load(Ordering::Relaxed) {
                    continue;
                }

                let idle = system_idle.load(Ordering::Relaxed);
                let now = Instant::now();
                let in_backoff = flush_backoff_until.is_some_and(|until| now < until);

                // 1. L1 延迟写入调度刷盘（前台忙碌且脏比 < 80% 时自动退让；失败自动指数退避，绝不空转）
                let flush_job = if in_backoff {
                    None
                } else {
                    let g = inner.lock().unwrap();
                    let dirty_count = g.l1.dirty_block_count();
                    let dirty_ratio = g.l1.dirty_ratio();
                    let ignore_busy = g.config.defer_write.ignore_busy;
                    if should_yield_to_foreground(started_at, &last_fg_io_ms, dirty_ratio, ignore_busy)
                    {
                        None
                    } else if let Some(plan) = g.scheduler.compute_plan(
                        &g.config.defer_write,
                        dirty_count,
                        dirty_ratio,
                        idle,
                    ) {
                        let bs = g.config.block_size.bytes();
                        let batch_cap = plan.max_blocks.min((4 * 1024 * 1024 / bs).clamp(64, 1024));
                        let ids = g.l1.collect_dirty_candidates(plan.min_age_secs, batch_cap, now);
                        if !ids.is_empty() {
                            let mut payload = Vec::with_capacity(ids.len());
                            for (bid, dirty_gen) in ids {
                                if let Some(d) = g.l1.clone_block_data(bid) {
                                    payload.push((bid, dirty_gen, d));
                                }
                            }
                            Some((
                                bs,
                                g.config.defer_write.free_cache_on_written,
                                dirty_ratio,
                                ignore_busy,
                                payload,
                            ))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                if let Some((bs, free_on_written, dirty_ratio, ignore_busy, payload)) = flush_job {
                    // 后台普通刷盘采用 1MB 分片：既能跑满 SMB/HDD 顺序写带宽，又能保证前台介入时 ~50ms 内立即让路
                    let max_merge = (1024 * 1024 / bs).clamp(32, 256);
                    let mut i = 0;
                    let mut yielded = false;
                    let mut had_error = false;
                    while i < payload.len() {
                        if shutdown.load(Ordering::Relaxed)
                            || should_yield_to_foreground(
                                started_at,
                                &last_fg_io_ms,
                                dirty_ratio,
                                ignore_busy,
                            )
                        {
                            yielded = true;
                            break;
                        }
                        let start_bid = payload[i].0;
                        let mut j = i + 1;
                        while j < payload.len()
                            && payload[j].0 == payload[j - 1].0 + 1
                            && (j - i) < max_merge
                        {
                            j += 1;
                        }
                        let mut merged = Vec::with_capacity((j - i) * bs);
                        for k in i..j {
                            merged.extend_from_slice(&payload[k].2);
                        }
                        match backend.write_at(start_bid * bs as u64, &merged) {
                            Ok(()) => {
                                consecutive_flush_errors = 0;
                                flush_backoff_until = None;
                                metrics.clear_flush_error();
                                metrics
                                    .normal_flushed_bytes
                                    .fetch_add(merged.len() as u64, Ordering::Relaxed);
                                let mut g = inner.lock().unwrap();
                                for k in i..j {
                                    g.l1.mark_flushed(
                                        payload[k].0,
                                        payload[k].1,
                                        free_on_written,
                                    );
                                }
                            }
                            Err(err) => {
                                consecutive_flush_errors =
                                    consecutive_flush_errors.saturating_add(1);
                                let backoff_secs =
                                    (1u64 << (consecutive_flush_errors - 1).min(3)).min(5);
                                flush_backoff_until =
                                    Some(Instant::now() + Duration::from_secs(backoff_secs));
                                metrics.record_flush_error(err.to_string());
                                had_error = true;
                                break;
                            }
                        }
                        i = j;
                    }
                    if !yielded && !had_error {
                        rapid_gather = true;
                    }
                }

                // 1B. L2 SSD 延迟写入调度刷盘（按 1MB 连续大块顺序刷回 NAS / 机械盘，前台活跃时暂停让路、失败指数退避！）
                let l2_flush_job = if flush_backoff_until.is_some_and(|u| Instant::now() < u) {
                    None
                } else {
                    let mut g = inner.lock().unwrap();
                    let ignore_busy = g.config.defer_write.ignore_busy;
                    let defer_cfg = g.config.defer_write.clone();
                    let bs = g.config.block_size.bytes();
                    let fow = g.config.defer_write.free_cache_on_written;
                    let (dirty_count, dirty_ratio) = match g.l2.as_ref() {
                        Some(l2) => (l2.dirty_block_count(), l2.dirty_ratio()),
                        None => (0, 0.0),
                    };
                    if dirty_count == 0
                        || should_yield_to_foreground(
                            started_at,
                            &last_fg_io_ms,
                            dirty_ratio,
                            ignore_busy,
                        )
                    {
                        None
                    } else if let Some(plan) =
                        g.scheduler.compute_plan(&defer_cfg, dirty_count, dirty_ratio, idle)
                    {
                        let batch_cap = plan.max_blocks.min((4 * 1024 * 1024 / bs).clamp(64, 1024));
                        g.l2.as_mut().and_then(|l2| {
                            let items = l2.collect_dirty_flush_items(plan.min_age_secs, batch_cap, now);
                            if items.is_empty() {
                                None
                            } else {
                                Some((l2.file_handle(), bs, fow, dirty_ratio, ignore_busy, items))
                            }
                        })
                    } else {
                        None
                    }
                };

                if let Some((l2_file, bs, free_on_written, dirty_ratio, ignore_busy, items)) =
                    l2_flush_job
                {
                    let _pin_guard = L2FlushPinGuard {
                        inner: &inner,
                        slots: items.iter().map(|x| x.slot).collect(),
                    };
                    let max_merge = (1024 * 1024 / bs).clamp(32, 256);
                    let mut i = 0usize;
                    let mut yielded = false;
                    let mut had_error = false;
                    while i < items.len() {
                        if shutdown.load(Ordering::Relaxed)
                            || should_yield_to_foreground(
                                started_at,
                                &last_fg_io_ms,
                                dirty_ratio,
                                ignore_busy,
                            )
                        {
                            yielded = true;
                            break;
                        }
                        let start_bid = items[i].block_id;
                        let mut j = i + 1;
                        while j < items.len()
                            && items[j].block_id == items[j - 1].block_id + 1
                            && (j - i) < max_merge
                        {
                            j += 1;
                        }
                        let run_blocks = j - i;
                        let mut merged = vec![0u8; run_blocks * bs];
                        let mut read_ok = true;
                        let mut k = 0usize;
                        while k < run_blocks {
                            let src_off = items[i + k].l2_file_offset;
                            let mut m = k + 1;
                            while m < run_blocks
                                && items[i + m].l2_file_offset
                                    == items[i + m - 1].l2_file_offset + bs as u64
                            {
                                m += 1;
                            }
                            if pread_exact(&l2_file, src_off, &mut merged[k * bs..m * bs]).is_err() {
                                read_ok = false;
                                break;
                            }
                            k = m;
                        }
                        if !read_ok {
                            had_error = true;
                            break;
                        }
                        match backend.write_at(start_bid * bs as u64, &merged) {
                            Ok(()) => {
                                consecutive_flush_errors = 0;
                                flush_backoff_until = None;
                                metrics.clear_flush_error();
                                metrics
                                    .normal_flushed_bytes
                                    .fetch_add(merged.len() as u64, Ordering::Relaxed);
                                let mut g = inner.lock().unwrap();
                                if let Some(ref mut l2) = g.l2 {
                                    let pairs: Vec<(u64, u64)> = items[i..j]
                                        .iter()
                                        .map(|x| (x.block_id, x.dirty_gen))
                                        .collect();
                                    l2.mark_dirty_flushed_batch(&pairs, free_on_written);
                                }
                            }
                            Err(err) => {
                                consecutive_flush_errors =
                                    consecutive_flush_errors.saturating_add(1);
                                let backoff_secs =
                                    (1u64 << (consecutive_flush_errors - 1).min(3)).min(5);
                                flush_backoff_until =
                                    Some(Instant::now() + Duration::from_secs(backoff_secs));
                                metrics.record_flush_error(err.to_string());
                                had_error = true;
                                break;
                            }
                        }
                        i = j;
                    }
                    if !yielded && !had_error {
                        rapid_gather = true;
                    }
                }

                // 1C. 前台空闲时定期同步纯元数据待落盘项（如 0 字节延迟截断、延迟时间戳与文件属性）
                if last_meta_sync.elapsed() >= Duration::from_secs(1)
                    && !should_yield_to_foreground(started_at, &last_fg_io_ms, 0.0, false)
                    && !flush_backoff_until.is_some_and(|u| Instant::now() < u)
                {
                    last_meta_sync = Instant::now();
                    let _ = backend.sync_pending_metadata();
                }

                // 1D. 顺序冷读后台预读（Read-Ahead）：带 write_epoch 校验，杜绝预读旧数据覆盖新写入！
                let ra_job = {
                    let mut g = inner.lock().unwrap();
                    let allow_read = !matches!(g.config.strategy, CacheStrategy::WriteOnly);
                    g.readahead
                        .as_mut()
                        .and_then(ReadAheadTracker::take_pending)
                        .filter(|_| allow_read)
                        .map(|(start_bid, req_blocks)| (start_bid, req_blocks, g.config.block_size.bytes()))
                };
                if let Some((start_bid, req_blocks, bs)) = ra_job {
                    let start_off = start_bid.saturating_mul(bs as u64);
                    let valid_end = backend.readable_end_for_offset(start_off);
                    if start_off < valid_end {
                        let avail_blocks = ((valid_end - start_off) + bs as u64 - 1) / bs as u64;
                        let capped = (req_blocks as u64).min(avail_blocks) as usize;
                        let (fetch_count, ra_epoch) = {
                            let g = inner.lock().unwrap();
                            let ep = write_epoch.load(Ordering::SeqCst);
                            let l1_on = g.l1.is_enabled();
                            let mut n = 0usize;
                            while n < capped {
                                let bid = start_bid + n as u64;
                                if (l1_on && g.l1.contains(bid))
                                    || g.l2.as_ref().is_some_and(|l2| l2.contains_block(bid))
                                {
                                    break;
                                }
                                n += 1;
                            }
                            (n, ep)
                        };
                        if fetch_count > 0 && !shutdown.load(Ordering::Relaxed) {
                            let mut ra_buf = vec![0u8; fetch_count * bs];
                            let read_ok = backend.read_at(start_off, &mut ra_buf).is_ok();
                            if read_ok {
                                metrics.readahead_origin_bytes.fetch_add(ra_buf.len() as u64, Ordering::Relaxed);
                            }
                            if read_ok && write_epoch.load(Ordering::SeqCst) == ra_epoch {
                                let mut g = inner.lock().unwrap();
                                if write_epoch.load(Ordering::SeqCst) == ra_epoch {
                                    let l1_on = g.l1.is_enabled();
                                    for bi in 0..fetch_count {
                                        let bid = start_bid + bi as u64;
                                        if (l1_on && g.l1.contains(bid))
                                            || g.l2.as_ref().is_some_and(|l2| l2.is_dirty(bid))
                                        {
                                            continue;
                                        }
                                        let s = bi * bs;
                                        let blk = ra_buf[s..s + bs].to_vec();
                                        let evicted = if l1_on {
                                            g.l1.insert_clean(bid, blk.clone())
                                        } else {
                                            None
                                        };
                                        if let Some(ref mut l2) = g.l2 {
                                            if !l1_on {
                                                l2.enqueue_gather(bid, blk);
                                            } else if let Some((ev_bid, ev_data)) = evicted {
                                                l2.enqueue_gather(ev_bid, ev_data);
                                            } else {
                                                l2.enqueue_gather(bid, blk);
                                            }
                                        }
                                    }
                                    metrics
                                        .readahead_blocks
                                        .fetch_add(fetch_count as u64, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                }

                // 2. 两阶段无锁处理 L2 Gather 收集队列：写 SSD 全程不持有 EngineInner 锁，彻底消除读取卡顿！
                let gather_batch = {
                    let mut g = inner.lock().unwrap();
                    g.l2.as_mut()
                        .and_then(|l2| l2.begin_gather_batch(idle, false, 1024))
                };
                if let Some(batch) = gather_batch {
                    let clear_gen = batch.clear_generation;
                    let results = L2SsdCache::execute_gather_batch(batch);
                    let mut g = inner.lock().unwrap();
                    if let Some(ref mut l2) = g.l2 {
                        let written = l2.commit_gather_batch(clear_gen, results);
                        if written > 0 {
                            metrics
                                .l2_written_bytes
                                .fetch_add(written, Ordering::Relaxed);
                        }
                        if l2.should_gather_now(idle) {
                            rapid_gather = true;
                        }
                    }
                }
            }
        });

        *self.worker.lock().unwrap() = Some(handle);
    }
}

impl Drop for CacheEngine {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::FileBlockBackend;
    use crate::config::{
        BlockSize, DeferWriteConfig, DeferWriteMode, GatherInterval, PrefetchConfig,
        TargetBackendConfig,
    };

    #[test]
    fn test_l1_l2_defer_write_and_prefetch() {
        let dir = std::env::temp_dir().join("turbocache_core_test_1");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let disk_path = dir.join("disk.img");
        let l2_path = dir.join("l2.cache");
        let snap_path = dir.join("prefetch.json");

        let backend = Arc::new(FileBlockBackend::open_or_create(&disk_path, 4, 0).unwrap());
        let cfg = CacheTaskConfig {
            id: "test-1".into(),
            name: "测试缓存任务".into(),
            target: TargetBackendConfig::FileImage {
                path: disk_path.clone(),
                size_mb: 4,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb4,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 1,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_path.clone()),
            l2_size_mb: 2,
            l2_read_ratio_percent: Some(100),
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
            prefetch: PrefetchConfig {
                prefetch_last_cache: true,
                lock_cache_content: false,
                snapshot_path: Some(snap_path.clone()),
            },
        };

        let engine = CacheEngine::new(cfg.clone(), backend.clone()).unwrap();

        // 连续重复写入同一块 -> 验证写合并（Trimmed Write）
        let data1 = vec![0xAAu8; 4096];
        let data2 = vec![0xBBu8; 4096];
        engine.write(0, &data1).unwrap();
        engine.write(0, &data2).unwrap();

        let mut read_back = vec![0u8; 4096];
        engine.read(0, &mut read_back).unwrap();
        assert_eq!(read_back, data2);

        let snap = engine.metrics_snapshot();
        assert_eq!(snap.trimmed_write_bytes, 4096);
        assert_eq!(snap.l1_read_bytes, 4096);
        assert_eq!(snap.l1_dirty_blocks, 1);

        // 手动刷盘并校验物理磁盘内容
        engine.flush_all().unwrap();
        let mut raw_disk = vec![0u8; 4096];
        backend.read_at(0, &mut raw_disk).unwrap();
        assert_eq!(raw_disk, data2);

        // 安全关闭，生成预取快照与 L2 持久化索引
        engine.shutdown().unwrap();
        drop(engine);

        // 重新启动引擎：验证 Prefetch Last Cache 自动预热命中 L1
        let engine2 = CacheEngine::new(cfg, backend).unwrap();
        let snap2 = engine2.metrics_snapshot();
        assert!(snap2.prefetched_blocks >= 1);

        let mut read_back2 = vec![0u8; 4096];
        engine2.read(0, &mut read_back2).unwrap();
        assert_eq!(read_back2, data2);
        assert!(engine2.metrics_snapshot().l1_read_bytes >= 4096);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_foreground_yield_pauses_then_resumes_background_flush() {
        let dir = std::env::temp_dir().join("turbocache_core_test_fg_yield");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let disk_path = dir.join("disk.img");
        let l2_path = dir.join("l2.cache");

        let backend = Arc::new(FileBlockBackend::open_or_create(&disk_path, 4, 0).unwrap());
        let cfg = CacheTaskConfig {
            id: "test-fg-yield".into(),
            name: "前台退让测试".into(),
            target: TargetBackendConfig::FileImage {
                path: disk_path.clone(),
                size_mb: 4,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_path.clone()),
            l2_size_mb: 4,
            l2_read_ratio_percent: Some(50),
            l2_gather_interval: GatherInterval::Instant,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig {
                enabled: true,
                latency_secs: 1,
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

        let engine = CacheEngine::new(cfg, backend.clone()).unwrap();
        let payload = vec![0x5Au8; 64 * 1024];
        engine.write(0, &payload).unwrap();
        assert_eq!(engine.metrics_snapshot().l2_dirty_blocks, 4);

        // 持续 1.4 秒模拟前台活跃（超过 latency_secs=1s，但因为前台忙碌且脏比远低于 80%，后台必须退让不刷盘）
        for _ in 0..7 {
            thread::sleep(Duration::from_millis(200));
            engine.notify_foreground_activity();
        }
        assert_eq!(
            engine.metrics_snapshot().l2_dirty_blocks,
            4,
            "前台持续活跃且脏比<80%时，后台刷盘应自动退让"
        );

        // 前台停手后（超过 2.5s 退让窗口），后台应自动恢复并将脏块全部刷回底层盘
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if engine.metrics_snapshot().l2_dirty_blocks == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(
            engine.metrics_snapshot().l2_dirty_blocks,
            0,
            "前台空闲超过退让窗口后，后台应自动完成刷盘"
        );

        let mut raw = vec![0u8; payload.len()];
        backend.read_at(0, &mut raw).unwrap();
        assert_eq!(raw, payload);

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_l1_dirty_gen_prevents_overwrite_loss() {
        let mut l1 = L1RamCache::new(4096, 16, None, false);
        let now = Instant::now();
        l1.upsert_dirty(7, vec![0x11; 4096], now).unwrap();
        let candidates = l1.collect_dirty_candidates(None, 16, now);
        assert_eq!(candidates.len(), 1);
        let (bid, old_gen) = candidates[0];
        assert_eq!(bid, 7);

        // 模拟后台刷盘期间前台覆写了同一块 -> dirty_gen 递增
        l1.upsert_dirty(7, vec![0x22; 4096], now).unwrap();

        // 后台拿着旧 gen 调用 mark_flushed(free_on_written=true)：绝不能把新块清掉或标干净！
        l1.mark_flushed(7, old_gen, true);
        assert_eq!(l1.dirty_block_count(), 1);
        assert_eq!(l1.get(7).unwrap(), &vec![0x22; 4096][..]);

        // 拿着最新 gen 刷盘后才真正清理
        let latest = l1.collect_dirty_candidates(None, 16, now);
        assert_eq!(latest.len(), 1);
        l1.mark_flushed(7, latest[0].1, true);
        assert_eq!(l1.dirty_block_count(), 0);
        assert!(!l1.contains(7));
    }

    #[test]
    fn test_l2_binary_index_roundtrip_and_legacy_json_migration() {
        let dir = std::env::temp_dir().join("turbocache_core_test_l2_bin_idx");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let l2_path = dir.join("cache.tcl2");
        let bin_idx = dir.join("cache.tcl2.idx.bin");
        let json_idx = dir.join("cache.tcl2.idx.json");

        // 1. 先构造旧版 JSON 索引 + 对应数据，验证无损迁移到二进制索引
        {
            let mut l2 = L2SsdCache::open_or_create(
                "task-mig",
                &l2_path,
                1,
                4096,
                Some(100),
                GatherInterval::Instant,
                true,
            )
            .unwrap();
            l2.write_block_now(12, &vec![0xAB; 4096]).unwrap();
            l2.shutdown_cleanly().unwrap();
            assert!(bin_idx.exists(), "应生成新版二进制索引 *.idx.bin");
        }

        // 删除 .idx.bin 并手动写一份旧版 .idx.json 模拟老版本升级
        std::fs::remove_file(&bin_idx).unwrap();
        let legacy = serde_json::json!({
            "magic": "TURBOCACHE_L2_INDEX_V1",
            "task_id": "task-mig",
            "block_size": 4096,
            "max_slots": 256,
            "clean_shutdown": true,
            "mapping": [[12, 0]]
        });
        std::fs::write(&json_idx, legacy.to_string()).unwrap();

        {
            let mut l2 = L2SsdCache::open_or_create(
                "task-mig",
                &l2_path,
                1,
                4096,
                Some(100),
                GatherInterval::Instant,
                true,
            )
            .unwrap();
            assert_eq!(l2.read_block(12).unwrap().unwrap(), vec![0xAB; 4096]);
            l2.write_block_now(99, &vec![0xCD; 4096]).unwrap();
            l2.shutdown_cleanly().unwrap();
            assert!(bin_idx.exists());
            assert!(!json_idx.exists(), "迁移完成后应清理旧版 .idx.json");
        }

        // 2. 二进制索引重启恢复校验
        {
            let mut l2 = L2SsdCache::open_or_create(
                "task-mig",
                &l2_path,
                1,
                4096,
                Some(100),
                GatherInterval::Instant,
                true,
            )
            .unwrap();
            assert_eq!(l2.read_block(12).unwrap().unwrap(), vec![0xAB; 4096]);
            assert_eq!(l2.read_block(99).unwrap().unwrap(), vec![0xCD; 4096]);
            l2.shutdown_cleanly().unwrap();
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_flush_error_exponential_backoff_and_recovery() {
        struct FlakyBackend {
            fail_writes: AtomicBool,
            write_attempts: std::sync::atomic::AtomicUsize,
            data: Mutex<Vec<u8>>,
        }
        impl BlockBackend for FlakyBackend {
            fn total_bytes(&self) -> u64 {
                1024 * 1024
            }
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                let d = self.data.lock().unwrap();
                let start = offset as usize;
                let end = (start + buf.len()).min(d.len());
                buf.fill(0);
                if start < end {
                    buf[..end - start].copy_from_slice(&d[start..end]);
                }
                Ok(())
            }
            fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
                self.write_attempts.fetch_add(1, Ordering::Relaxed);
                if self.fail_writes.load(Ordering::Relaxed) {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "模拟 NAS 暂时离线"));
                }
                let mut d = self.data.lock().unwrap();
                let start = offset as usize;
                let end = (start + data.len()).min(d.len());
                if start < end {
                    d[start..end].copy_from_slice(&data[..end - start]);
                }
                Ok(())
            }
            fn flush(&self) -> io::Result<()> {
                Ok(())
            }
        }

        let backend = Arc::new(FlakyBackend {
            fail_writes: AtomicBool::new(true),
            write_attempts: std::sync::atomic::AtomicUsize::new(0),
            data: Mutex::new(vec![0u8; 1024 * 1024]),
        });
        let cfg = CacheTaskConfig {
            id: "test-backoff".into(),
            name: "退避测试".into(),
            target: TargetBackendConfig::FileImage {
                path: std::path::PathBuf::from("mem.img"),
                size_mb: 1,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 1,
            l1_read_ratio_percent: None,
            l2_enabled: false,
            l2_storage_path: None,
            l2_size_mb: 0,
            l2_read_ratio_percent: Some(100),
            l2_gather_interval: GatherInterval::Instant,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig {
                enabled: true,
                latency_secs: 0,
                mode: DeferWriteMode::Native,
                ignore_busy: true,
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

        let engine = CacheEngine::new(cfg, backend.clone()).unwrap();
        engine.write(0, &vec![0x77; 16384]).unwrap();

        // 等待 1.3s：应只尝试 1~2 次（指数退避，绝不会在 1.3s 内狂试几十次！）
        thread::sleep(Duration::from_millis(1300));
        let attempts = backend.write_attempts.load(Ordering::Relaxed);
        assert!(
            (1..=3).contains(&attempts),
            "指数退避下 1.3s 内应仅尝试 1~3 次，实际: {attempts}"
        );
        let snap = engine.metrics_snapshot();
        assert!(snap.flush_error_count >= 1);
        assert!(snap.last_flush_error.is_some());

        // 恢复底层写入 -> 自动刷盘成功并清零告警
        backend.fail_writes.store(false, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if engine.metrics_snapshot().l1_dirty_blocks == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let snap2 = engine.metrics_snapshot();
        assert_eq!(snap2.l1_dirty_blocks, 0);
        assert_eq!(snap2.flush_error_count, 0);
        assert!(snap2.last_flush_error.is_none());

        engine.shutdown().unwrap();
    }

    #[test]
    fn test_sequential_readahead_populates_cache() {
        let dir = std::env::temp_dir().join("turbocache_core_test_readahead");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let disk_path = dir.join("disk.img");

        let backend = Arc::new(FileBlockBackend::open_or_create(&disk_path, 4, 0).unwrap());
        let pat: Vec<u8> = (0..(4 * 1024 * 1024)).map(|i| (i % 251) as u8).collect();
        backend.write_at(0, &pat).unwrap();

        let cfg = CacheTaskConfig {
            id: "test-ra".into(),
            name: "顺序预读测试".into(),
            target: TargetBackendConfig::FileImage {
                path: disk_path.clone(),
                size_mb: 4,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 4,
            l1_read_ratio_percent: None,
            l2_enabled: false,
            l2_storage_path: None,
            l2_size_mb: 0,
            l2_read_ratio_percent: Some(100),
            l2_gather_interval: GatherInterval::Instant,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig {
                prefetch_last_cache: false,
                lock_cache_content: false,
                snapshot_path: None,
            },
        };

        let engine = CacheEngine::new(cfg, backend).unwrap();
        let mut buf = vec![0u8; 64 * 1024];
        // 连续 2 次顺序冷读 -> 触发后台顺序预读后续 2MB
        engine.read(0, &mut buf).unwrap();
        engine.read(64 * 1024, &mut buf).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if engine.metrics_snapshot().readahead_blocks > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        assert!(
            engine.metrics_snapshot().readahead_blocks > 0,
            "连续顺序冷读应触发后台预读"
        );

        // 读取第 3 段 (128KB..192KB) 应直接命中 L1 缓存！
        let before_l1 = engine.metrics_snapshot().l1_read_bytes;
        engine.read(128 * 1024, &mut buf).unwrap();
        assert_eq!(buf, pat[128 * 1024..192 * 1024]);
        assert!(engine.metrics_snapshot().l1_read_bytes >= before_l1 + 64 * 1024);

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_l2_auto_dynamic_ratio_shares_read_and_write_space() {
        let dir = std::env::temp_dir().join("turbocache_core_test_l2_auto_ratio");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let disk_path = dir.join("disk.img");
        let l2_path = dir.join("l2.cache");
        let backend = Arc::new(FileBlockBackend::open_or_create(&disk_path, 2, 0).unwrap());

        let cfg = CacheTaskConfig {
            id: "test-l2-auto".into(),
            name: "L2 自动共享测试".into(),
            target: TargetBackendConfig::FileImage {
                path: disk_path.clone(),
                size_mb: 2,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_path),
            l2_size_mb: 1,
            l2_read_ratio_percent: None, // 自动动态共享！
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
            prefetch: PrefetchConfig {
                prefetch_last_cache: false,
                lock_cache_content: false,
                snapshot_path: None,
            },
        };

        let engine = CacheEngine::new(cfg, backend.clone()).unwrap();
        assert!(engine.is_defer_write_enabled(), "L2 自动共享模式下应支持延迟写");

        // 1. 先冷读填满读缓存，再连续写入 768KB（75% 容量）-> 自动淘汰干净读块承接写入
        let mut rbuf = vec![0u8; 512 * 1024];
        engine.read(0, &mut rbuf).unwrap();
        let wdata = vec![0x3Cu8; 768 * 1024];
        engine.write(0, &wdata).unwrap();
        let snap = engine.metrics_snapshot();
        assert_eq!(snap.l2_dirty_bytes, 768 * 1024);

        // 2. 立即读回命中 L2 缓存，刷盘后底层盘一致
        let mut verify = vec![0u8; wdata.len()];
        engine.read(0, &mut verify).unwrap();
        assert_eq!(verify, wdata);
        engine.flush_all().unwrap();
        assert_eq!(engine.metrics_snapshot().l2_dirty_blocks, 0);

        let mut raw = vec![0u8; wdata.len()];
        backend.read_at(0, &mut raw).unwrap();
        assert_eq!(raw, wdata);

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_l2_lazy_slot_allocation_zero_initial_free_queue() {
        let dir = std::env::temp_dir().join("turbocache_core_test_lazy_alloc");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let l2_path = dir.join("l2_lazy.tcl2");

        let l2 = L2SsdCache::open_or_create(
            "test-lazy",
            &l2_path,
            64,
            4096,
            None,
            GatherInterval::Instant,
            true,
        )
        .unwrap();
        assert_eq!(
            l2.free_slots_len(),
            0,
            "空 L2 启动时 free_slots 必须为 0（按需懒分配，不预分配百万槽位内存）"
        );
        drop(l2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_concurrent_l2_read_write_and_slot_eviction_never_returns_wrong_block() {
        let dir = std::env::temp_dir().join("turbocache_core_test_concurrent_l2");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let disk_path = dir.join("disk.img");
        let l2_path = dir.join("l2.tcl2");
        let bs = 4096usize;
        let total_blocks = 384usize; // 1.5 MB 底层盘 vs 0.5 MB L2 (128 槽位) -> 强制高频淘汰与槽位复用！
        let backend = Arc::new(FileBlockBackend::open_or_create(&disk_path, 2, 0).unwrap());

        let make_block = |bid: u64, gen: u64| -> Vec<u8> {
            let mut v = vec![0u8; bs];
            for off in (0..bs).step_by(16) {
                v[off..off + 8].copy_from_slice(&bid.to_le_bytes());
                v[off + 8..off + 16].copy_from_slice(&gen.to_le_bytes());
            }
            v
        };

        for bid in 0..total_blocks as u64 {
            backend.write_at(bid * bs as u64, &make_block(bid, 1)).unwrap();
        }

        let cfg = CacheTaskConfig {
            id: "test-concurrent-l2".into(),
            name: "并发 L2 槽位复用回归测试".into(),
            target: TargetBackendConfig::FileImage {
                path: disk_path.clone(),
                size_mb: 2,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb4,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_path),
            l2_size_mb: 1, // 256 槽位 < 384 块，必然高频淘汰复用
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig {
                enabled: true,
                latency_secs: 1,
                mode: DeferWriteMode::Buffer,
                ignore_busy: true,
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

        let engine = Arc::new(CacheEngine::new(cfg, backend).unwrap());
        let stop = Arc::new(AtomicBool::new(false));

        // 4 个并发读线程：持续随机+连续读取并逐 16 字节校验 block_id 与块内一致性（绝不允许错块或撕裂读！）
        let mut readers = Vec::new();
        for tid in 0..4u64 {
            let eng = Arc::clone(&engine);
            let st = Arc::clone(&stop);
            readers.push(thread::spawn(move || {
                let mut buf = vec![0u8; bs];
                let mut x = 0x1234_5678u64 ^ (tid.wrapping_mul(0x9E37_79B9));
                for _ in 0..400 {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let bid = x % total_blocks as u64;
                    eng.read(bid * bs as u64, &mut buf).unwrap();
                    let got_bid = u64::from_le_bytes(buf[0..8].try_into().unwrap());
                    let got_gen = u64::from_le_bytes(buf[8..16].try_into().unwrap());
                    assert_eq!(got_bid, bid, "并发读取返回了错误块！期望 {bid}，实际 {got_bid}");
                    assert!(got_gen >= 1, "无效块版本号 {got_gen}");
                    for off in (16..bs).step_by(16) {
                        let b2 = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
                        let g2 = u64::from_le_bytes(buf[off + 8..off + 16].try_into().unwrap());
                        assert_eq!(b2, bid, "块内偏移 {off} 出现错块撕裂！");
                        assert_eq!(g2, got_gen, "块内偏移 {off} 出现版本撕裂！");
                    }
                    if st.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }));
        }

        // 2 个并发写线程：持续覆写不同块触发 L2 CoW 与槽位高频淘汰
        let mut writers = Vec::new();
        for wid in 0..2u64 {
            let eng = Arc::clone(&engine);
            writers.push(thread::spawn(move || {
                for round in 2..120u64 {
                    let bid = ((round * 13 + wid * 17) % total_blocks as u64) as u64;
                    let mut v = vec![0u8; bs];
                    for off in (0..bs).step_by(16) {
                        v[off..off + 8].copy_from_slice(&bid.to_le_bytes());
                        v[off + 8..off + 16].copy_from_slice(&(round * 10 + wid).to_le_bytes());
                    }
                    eng.write(bid * bs as u64, &v).unwrap();
                }
            }));
        }

        for w in writers {
            w.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().unwrap();
        }

        engine.flush_all().unwrap();
        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cold_read_interleaved_with_write_does_not_poison_cache() {
        use std::sync::Barrier;

        struct InterleavedBackend {
            data: Mutex<Vec<u8>>,
            read_started: Barrier,
            write_done: Barrier,
            armed: AtomicBool,
        }
        impl BlockBackend for InterleavedBackend {
            fn total_bytes(&self) -> u64 {
                1024 * 1024
            }
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                let snap = {
                    let d = self.data.lock().unwrap();
                    d[offset as usize..offset as usize + buf.len()].to_vec()
                };
                if self.armed.swap(false, Ordering::SeqCst) {
                    // 通知写线程在本次冷读返回前完成写入
                    self.read_started.wait();
                    self.write_done.wait();
                }
                buf.copy_from_slice(&snap);
                Ok(())
            }
            fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
                let mut d = self.data.lock().unwrap();
                d[offset as usize..offset as usize + data.len()].copy_from_slice(data);
                Ok(())
            }
            fn flush(&self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = std::env::temp_dir().join("turbocache_core_test_cold_race");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let l2_path = dir.join("l2.tcl2");

        let backend = Arc::new(InterleavedBackend {
            data: Mutex::new(vec![0x11u8; 1024 * 1024]),
            read_started: Barrier::new(2),
            write_done: Barrier::new(2),
            armed: AtomicBool::new(true),
        });
        let cfg = CacheTaskConfig {
            id: "test-cold-race".into(),
            name: "冷读与并发写交错测试".into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join("mem.img"),
                size_mb: 1,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb4,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 1,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_path),
            l2_size_mb: 1,
            l2_read_ratio_percent: Some(100),
            l2_gather_interval: GatherInterval::Instant,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(), // Write-Through
            prefetch: PrefetchConfig {
                prefetch_last_cache: false,
                lock_cache_content: false,
                snapshot_path: None,
            },
        };

        let engine = Arc::new(CacheEngine::new(cfg, backend.clone()).unwrap());
        let eng_r = Arc::clone(&engine);
        let reader = thread::spawn(move || {
            let mut old_buf = vec![0u8; 4096];
            eng_r.read(0, &mut old_buf).unwrap();
        });

        // 等待冷读进入 backend.read_at 并拿到旧值 0x11 后，立刻并发写入新值 0xDD
        backend.read_started.wait();
        engine.write(0, &vec![0xDDu8; 4096]).unwrap();
        backend.write_done.wait();
        reader.join().unwrap();

        // 等待 L2 gather（若有）
        thread::sleep(Duration::from_millis(80));

        // 再次读取必须返回最新值 0xDD，绝不能被旧冷读 0x11 污染！
        let mut verify = vec![0u8; 4096];
        engine.read(0, &mut verify).unwrap();
        assert_eq!(verify, vec![0xDDu8; 4096], "旧冷读回填污染了缓存！");

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_l2_dirty_wal_recovers_after_unclean_crash() {
        let dir = std::env::temp_dir().join("turbocache_core_test_wal_crash");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let disk_path = dir.join("disk.img");
        let l2_path = dir.join("l2.tcl2");
        let payload: Vec<u8> = (0..(256 * 1024)).map(|i| ((i * 31 + 7) % 251) as u8).collect();

        // 1. 直接用 L2SsdCache 模拟异常崩溃：写入脏块并落盘 WAL，但不刷回原盘也不调用 shutdown_cleanly()！
        let backend = Arc::new(FileBlockBackend::open_or_create(&disk_path, 2, 0).unwrap());
        {
            let mut l2 = L2SsdCache::open_or_create(
                "test-wal",
                &l2_path,
                2,
                16384,
                None,
                GatherInterval::Instant,
                true,
            )
            .unwrap();
            let blocks: Vec<(u64, &[u8])> = (0..16u64)
                .map(|bid| (bid, &payload[bid as usize * 16384..(bid as usize + 1) * 16384]))
                .collect();
            let plan = l2.prepare_dirty_write(&blocks).unwrap();
            L2SsdCache::execute_dirty_write(&plan).unwrap();
            l2.commit_dirty_write(plan, true, Instant::now());
            l2.sync_dirty_wal().unwrap();
            // 刻意不调用 shutdown_cleanly()，模拟进程被强杀 / 断电！
        }

        // 确认原盘此时仍是全零（未落盘）
        let mut raw_before = vec![0u8; payload.len()];
        backend.read_at(0, &mut raw_before).unwrap();
        assert!(raw_before.iter().all(|&b| b == 0));

        // 2. 重启 CacheEngine：应从 *.dirty.wal 自动恢复全部 16 个脏块并安全刷回原盘！
        let cfg = CacheTaskConfig {
            id: "test-wal".into(),
            name: "崩溃 WAL 恢复测试".into(),
            target: TargetBackendConfig::FileImage {
                path: disk_path.clone(),
                size_mb: 2,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_path),
            l2_size_mb: 2,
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
        let engine = CacheEngine::new(cfg, backend.clone()).unwrap();

        // 立即读取应命中恢复出的脏块；显式刷盘后原盘应 100% 字节一致！
        let mut read_back = vec![0u8; payload.len()];
        engine.read(0, &mut read_back).unwrap();
        assert_eq!(read_back, payload, "重启后应从 WAL 恢复脏块可读");

        engine.flush_all().unwrap();
        assert_eq!(engine.metrics_snapshot().l2_dirty_blocks, 0);

        let mut raw_after = vec![0u8; payload.len()];
        backend.read_at(0, &mut raw_after).unwrap();
        assert_eq!(raw_after, payload, "WAL 恢复的脏块刷盘后原盘必须逐字节一致");

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
