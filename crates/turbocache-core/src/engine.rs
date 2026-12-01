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
    readahead: ReadAheadTracker,
}

/// 完整的 PrimoCache 等价多级缓存引擎
///
/// 核心能力：
/// - 透明任意偏移/任意长度块级读写（自动拆分为对齐的 Block 读写）
/// - L1 RAM + L2 SSD 两级分层缓存，支持独立读写比例 & L1->L2 淘汰降级
/// - 5 种延迟写入调度（后台异步线程自动刷盘 + 紧急写满保护 + 顺序写聚合 + 重复写消重）
/// - Prefetch Last Cache 开机预热 & Lock Cache 锁定
/// - 暂停/恢复、手动立即刷盘、清空缓存、重置统计、TRIM 丢弃
pub struct CacheEngine {
    backend: Arc<dyn BlockBackend>,
    inner: Arc<Mutex<EngineInner>>,
    operation: Arc<RwLock<()>>,
    metrics: Arc<CacheMetrics>,
    paused: Arc<AtomicBool>,
    system_idle: Arc<AtomicBool>,
    started_at: Instant,
    last_fg_io_ms: Arc<AtomicU64>,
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

        let engine = Self {
            backend,
            inner: Arc::new(Mutex::new(EngineInner {
                config: config.clone(),
                l1,
                l2,
                scheduler: DeferWriteScheduler::new(),
                readahead: ReadAheadTracker::new(),
            })),
            operation: Arc::new(RwLock::new(())),
            metrics: Arc::new(CacheMetrics::default()),
            paused: Arc::new(AtomicBool::new(false)),
            system_idle: Arc::new(AtomicBool::new(true)),
            started_at: Instant::now(),
            last_fg_io_ms: Arc::new(AtomicU64::new(0)),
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

    fn open_l2(config: &CacheTaskConfig) -> io::Result<Option<L2SsdCache>> {
        config.l2_storage_path.as_ref().filter(|_| config.l2_enabled)
            .map(|path| L2SsdCache::open_or_create(
                &config.id,
                path,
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
        let _op = self.operation.read().unwrap();
        self.check_running()?;
        if buf.is_empty() {
            return Ok(());
        }
        self.metrics
            .total_read_bytes
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        self.metrics.read_ops.fetch_add(1, Ordering::Relaxed);

        if self.paused.load(Ordering::Relaxed) {
            return self.backend.read_at(offset, buf);
        }

        let (block_size, allow_read_cache) = {
            let g = self.inner.lock().unwrap();
            (
                g.config.block_size.bytes(),
                !matches!(g.config.strategy, CacheStrategy::WriteOnly),
            )
        };
        let max_io_blocks = (1024 * 1024 / block_size).clamp(1, 256);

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

            let step = {
                let mut g = self.inner.lock().unwrap();
                let l1_enabled = g.l1.is_enabled();

                if l1_enabled && g.l1.contains(block_id) {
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
                }
            };

            match step {
                Step::L1Copied { bytes, hits } => {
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
                    // 锁外单次定位批量直读 L2 SSD（多线程完全并发，零锁阻塞！）
                    let max_avail = run.block_count * block_size - in_block_off;
                    let copy_len = max_avail.min(buf.len() - pos);
                    if !l1_enabled {
                        // 纯 L2 模式：零堆分配直接读入调用方缓冲区！
                        pread_exact(
                            &run.file,
                            run.file_offset + in_block_off as u64,
                            &mut buf[pos..pos + copy_len],
                        )?;
                    } else {
                        // L1+L2 模式：单次大读整个连续段，再一次性批量晋升到 L1
                        let mut big_buf = vec![0u8; run.block_count * block_size];
                        pread_exact(&run.file, run.file_offset, &mut big_buf)?;
                        buf[pos..pos + copy_len]
                            .copy_from_slice(&big_buf[in_block_off..in_block_off + copy_len]);
                        let mut g = self.inner.lock().unwrap();
                        for bi in 0..run.block_count {
                            let s = bi * block_size;
                            let _ = g
                                .l1
                                .insert_clean(block_id + bi as u64, big_buf[s..s + block_size].to_vec());
                        }
                    }
                    self.metrics
                        .cached_read_bytes
                        .fetch_add(copy_len as u64, Ordering::Relaxed);
                    self.metrics
                        .l2_read_bytes
                        .fetch_add(copy_len as u64, Ordering::Relaxed);
                    self.metrics
                        .read_hits
                        .fetch_add(run.block_count as u64, Ordering::Relaxed);
                    pos += copy_len;
                }
                Step::ColdMiss { batch_blocks } => {
                    self.notify_foreground_activity();
                    let mut big_buf = vec![0u8; batch_blocks * block_size];
                    self.backend
                        .read_at(block_id * block_size as u64, &mut big_buf)?;

                    let max_avail = batch_blocks * block_size - in_block_off;
                    let copy_len = max_avail.min(buf.len() - pos);
                    buf[pos..pos + copy_len]
                        .copy_from_slice(&big_buf[in_block_off..in_block_off + copy_len]);
                    pos += copy_len;

                    if allow_read_cache {
                        // 仅持锁一次将整批冷读块批量送入 L1 / L2 Gather 队列，并记录顺序冷读以触发后台预读
                        let mut g = self.inner.lock().unwrap();
                        let l1_enabled = g.l1.is_enabled();
                        for bi in 0..batch_blocks {
                            let cur_bid = block_id + bi as u64;
                            let s = bi * block_size;
                            let full_block = big_buf[s..s + block_size].to_vec();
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
                        g.readahead.on_cold_read(block_id, batch_blocks, block_size);
                    }
                }
            }
        }

        Ok(())
    }

    /// 透明块级写入（支持 Write-Back Defer-Write 与 Write-Through，自动处理非对齐读-改-写）
    pub fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let _op = self.operation.read().unwrap();
        self.check_running()?;
        if data.is_empty() {
            return Ok(());
        }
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

    /// 手动立即将所有延迟写入脏块刷回物理盘（对应 PrimoCache "Flush Deferred Write-Data"）
    pub fn flush_all(&self) -> io::Result<usize> {
        let _op = self.operation.write().unwrap();
        self.flush_all_locked()
    }

    fn flush_all_locked(&self) -> io::Result<usize> {
        let (block_size, free_on_written, l1_candidates, l2_job) = {
            let g = self.inner.lock().unwrap();
            let bs = g.config.block_size.bytes();
            let fow = g.config.defer_write.free_cache_on_written;
            let l1_ids = g.l1.collect_dirty_candidates(None, usize::MAX, Instant::now());
            let l2_job = g.l2.as_ref().and_then(|l2| {
                let items = l2.collect_dirty_flush_items(None, usize::MAX, Instant::now());
                if items.is_empty() {
                    None
                } else {
                    Some((l2.file_handle(), items))
                }
            });
            (bs, fow, l1_ids, l2_job)
        };

        let mut flushed = self.flush_block_ids(&l1_candidates, block_size, free_on_written, false)?;
        if let Some((l2_file, items)) = l2_job {
            flushed += self.flush_l2_items(&l2_file, &items, block_size, free_on_written, false)?;
        }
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
                g.config.id.clone(),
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
                g.config.id.clone(),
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
            let g = self.inner.lock().unwrap();
            let bs = g.config.block_size.bytes();
            let fow = g.config.defer_write.free_cache_on_written;
            g.l2.as_ref().and_then(|l2| {
                let items = l2.collect_dirty_flush_items(None, max_blocks, Instant::now());
                if items.is_empty() {
                    None
                } else {
                    Some((l2.file_handle(), items, bs, fow))
                }
            })
        };
        if let Some((file, items, bs, fow)) = job {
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
                    for item in &items[i..j] {
                        l2.mark_dirty_flushed(item.block_id, item.dirty_gen, free_on_written);
                    }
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
        let system_idle = Arc::clone(&self.system_idle);
        let started_at = self.started_at;
        let last_fg_io_ms = Arc::clone(&self.last_fg_io_ms);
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
                if paused.load(Ordering::Relaxed) {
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
                    let g = inner.lock().unwrap();
                    let ignore_busy = g.config.defer_write.ignore_busy;
                    g.l2.as_ref().and_then(|l2| {
                        let dirty_count = l2.dirty_block_count();
                        let dirty_ratio = l2.dirty_ratio();
                        if should_yield_to_foreground(
                            started_at,
                            &last_fg_io_ms,
                            dirty_ratio,
                            ignore_busy,
                        ) {
                            return None;
                        }
                        let plan = g.scheduler.compute_plan(
                            &g.config.defer_write,
                            dirty_count,
                            dirty_ratio,
                            idle,
                        )?;
                        let bs = g.config.block_size.bytes();
                        let batch_cap = plan.max_blocks.min((4 * 1024 * 1024 / bs).clamp(64, 1024));
                        let items = l2.collect_dirty_flush_items(plan.min_age_secs, batch_cap, now);
                        if items.is_empty() {
                            None
                        } else {
                            Some((
                                l2.file_handle(),
                                bs,
                                g.config.defer_write.free_cache_on_written,
                                dirty_ratio,
                                ignore_busy,
                                items,
                            ))
                        }
                    })
                };

                if let Some((l2_file, bs, free_on_written, dirty_ratio, ignore_busy, items)) =
                    l2_flush_job
                {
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
                                    for item in &items[i..j] {
                                        l2.mark_dirty_flushed(
                                            item.block_id,
                                            item.dirty_gen,
                                            free_on_written,
                                        );
                                    }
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

                // 1D. 顺序冷读后台预读（Read-Ahead）：连续顺序冷读时异步预取后续最多 2MB 进缓存，首遍冷读也提速！
                let ra_job = {
                    let mut g = inner.lock().unwrap();
                    let allow_read = !matches!(g.config.strategy, CacheStrategy::WriteOnly);
                    if allow_read {
                        g.readahead
                            .take_pending()
                            .map(|(start_bid, req_blocks)| (start_bid, req_blocks, g.config.block_size.bytes()))
                    } else {
                        let _ = g.readahead.take_pending();
                        None
                    }
                };
                if let Some((start_bid, req_blocks, bs)) = ra_job {
                    let start_off = start_bid.saturating_mul(bs as u64);
                    let valid_end = backend.readable_end_for_offset(start_off);
                    if start_off < valid_end {
                        let avail_blocks = ((valid_end - start_off) + bs as u64 - 1) / bs as u64;
                        let capped = (req_blocks as u64).min(avail_blocks) as usize;
                        // 过滤已命中缓存的块，仅预读连续未命中区段
                        let fetch_count = {
                            let g = inner.lock().unwrap();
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
                            n
                        };
                        if fetch_count > 0 && !shutdown.load(Ordering::Relaxed) {
                            let mut ra_buf = vec![0u8; fetch_count * bs];
                            if backend.read_at(start_off, &mut ra_buf).is_ok() {
                                let mut g = inner.lock().unwrap();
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

                // 2. 两阶段无锁处理 L2 Gather 收集队列：写 SSD 全程不持有 EngineInner 锁，彻底消除读取卡顿！
                let gather_batch = {
                    let mut g = inner.lock().unwrap();
                    g.l2.as_mut()
                        .and_then(|l2| l2.begin_gather_batch(idle, false, 1024))
                };
                if let Some(batch) = gather_batch {
                    let clear_gen = batch.clear_generation;
                    let results = L2SsdCache::execute_gather_batch(&batch);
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
}
