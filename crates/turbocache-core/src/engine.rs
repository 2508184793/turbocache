use crate::backend::BlockBackend;
use crate::config::{CacheStrategy, CacheTaskConfig};
use crate::defer_write::DeferWriteScheduler;
use crate::l1::L1RamCache;
use crate::l2::{pread_exact, L2SsdCache};
use crate::metrics::{CacheMetrics, MetricsSnapshot};
use crate::prefetch;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

struct EngineInner {
    config: CacheTaskConfig,
    l1: L1RamCache,
    l2: Option<L2SsdCache>,
    scheduler: DeferWriteScheduler,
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
            })),
            operation: Arc::new(RwLock::new(())),
            metrics: Arc::new(CacheMetrics::default()),
            paused: Arc::new(AtomicBool::new(false)),
            system_idle: Arc::new(AtomicBool::new(true)),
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

    pub fn config(&self) -> CacheTaskConfig {
        self.inner.lock().unwrap().config.clone()
    }

    fn open_l2(config: &CacheTaskConfig) -> io::Result<Option<L2SsdCache>> {
        config.l2_storage_path.as_ref().filter(|_| config.l2_enabled)
            .map(|path| L2SsdCache::open_or_create(
                &config.id,
                path,
                config.l2_size_mb,
                config.block_size.bytes(),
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
            l2.update_options(new_cfg.l2_gather_interval, new_cfg.l2_trim_enabled);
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

                    if allow_read_cache {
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
                                        || g.l2.as_ref().is_some_and(|l2| l2.contains_block(bid))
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
                            if bid != next_bid || (l1_enabled && g.l1.contains(bid)) {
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
                    let mut big_buf = vec![0u8; batch_blocks * block_size];
                    self.backend
                        .read_at(block_id * block_size as u64, &mut big_buf)?;

                    let max_avail = batch_blocks * block_size - in_block_off;
                    let copy_len = max_avail.min(buf.len() - pos);
                    buf[pos..pos + copy_len]
                        .copy_from_slice(&big_buf[in_block_off..in_block_off + copy_len]);
                    pos += copy_len;

                    if allow_read_cache {
                        // 仅持锁一次将整批冷读块批量送入 L1 / L2 Gather 队列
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

        let (block_size, allow_write_cache, defer_enabled) = {
            let g = self.inner.lock().unwrap();
            (
                g.config.block_size.bytes(),
                !matches!(g.config.strategy, CacheStrategy::ReadOnly),
                g.config.defer_write.enabled,
            )
        };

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

            if allow_write_cache && defer_enabled {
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
                                // 重复覆盖同一脏块：减少实际物理盘写入！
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
                    // 写缓存已满 -> 触发紧急批量刷盘或直通写入物理盘
                    let _ = self.flush_urgent_batch(32);
                    let mut retry_ok = false;
                    {
                        let mut g = self.inner.lock().unwrap();
                        if let Ok((was_dirty, evicted_clean)) = g.l1.upsert_dirty(block_id, full_block.clone(), now) {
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
                        // 仍然满则紧急直通落盘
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
            } else {
                // Read-Only 或未开启 Defer-Write：写直通（Write-Through），同时同步更新缓存防止脏读
                self.backend
                    .write_at(block_id * block_size as u64, &full_block)?;
                self.metrics
                    .normal_flushed_bytes
                    .fetch_add(chunk_len as u64, Ordering::Relaxed);
                let mut g = self.inner.lock().unwrap();
                g.l1.update_if_present(block_id, &full_block);
                if let Some(ref mut l2) = g.l2 {
                    l2.invalidate_or_update(block_id, None)?;
                }
            }

            pos += chunk_len;
        }

        Ok(())
    }

    /// 处理 TRIM / Discard 请求（释放 L1/L2 中已删除文件的脏/干净块，大幅削减无用写入）
    pub fn trim(&self, offset: u64, len: u64) -> io::Result<()> {
        let _op = self.operation.read().unwrap();
        self.check_running()?;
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
        let (block_size, free_on_written, candidates) = {
            let g = self.inner.lock().unwrap();
            let bs = g.config.block_size.bytes();
            let fow = g.config.defer_write.free_cache_on_written;
            let ids = g.l1.collect_dirty_candidates(None, usize::MAX, Instant::now());
            (bs, fow, ids)
        };

        let flushed = self.flush_block_ids(&candidates, block_size, free_on_written, false)?;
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
        let (l2_cap, l2_used, l2_pending) = if let Some(ref l2) = g.l2 {
            (l2.capacity_bytes(), l2.used_bytes(), l2.pending_gather_count())
        } else {
            (0, 0, 0)
        };
        self.metrics.snapshot(
            g.l1.capacity_bytes(),
            g.l1.used_bytes(),
            g.l1.dirty_bytes(),
            g.l1.dirty_block_count(),
            l2_cap,
            l2_used,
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

    /// 顺序聚合刷盘：将连续的 block_id 合并为单次大 I/O 写入物理盘，显著提升机械硬盘写吞吐
    fn flush_block_ids(
        &self,
        sorted_ids: &[u64],
        block_size: usize,
        free_on_written: bool,
        urgent: bool,
    ) -> io::Result<usize> {
        if sorted_ids.is_empty() {
            return Ok(0);
        }

        let mut blocks_to_write: Vec<(u64, Vec<u8>)> = Vec::with_capacity(sorted_ids.len());
        {
            let g = self.inner.lock().unwrap();
            for &bid in sorted_ids {
                if let Some(data) = g.l1.clone_block_data(bid) {
                    blocks_to_write.push((bid, data));
                }
            }
        }

        let mut flushed_count = 0usize;
        let mut i = 0usize;
        while i < blocks_to_write.len() {
            let start_bid = blocks_to_write[i].0;
            let mut merged = blocks_to_write[i].1.clone();
            let mut j = i + 1;
            // 最多合并 64 个连续块为一次顺序写
            while j < blocks_to_write.len()
                && blocks_to_write[j].0 == blocks_to_write[j - 1].0 + 1
                && (j - i) < 64
            {
                merged.extend_from_slice(&blocks_to_write[j].1);
                j += 1;
            }

            self.backend
                .write_at(start_bid * block_size as u64, &merged)?;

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
                    g.l1.mark_flushed(blocks_to_write[k].0, free_on_written);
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
        let shutdown = Arc::clone(&self.shutdown_flag);

        let handle = thread::spawn(move || {
            let mut rapid_gather = false;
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

                // 1. 延迟写入调度刷盘
                let flush_job = {
                    let g = inner.lock().unwrap();
                    let dirty_count = g.l1.dirty_block_count();
                    let dirty_ratio = g.l1.dirty_ratio();
                    if let Some(plan) =
                        g.scheduler
                            .compute_plan(&g.config.defer_write, dirty_count, dirty_ratio, idle)
                    {
                        let ids = g.l1.collect_dirty_candidates(
                            plan.min_age_secs,
                            plan.max_blocks,
                            now,
                        );
                        if !ids.is_empty() {
                            let mut payload = Vec::with_capacity(ids.len());
                            for bid in ids {
                                if let Some(d) = g.l1.clone_block_data(bid) {
                                    payload.push((bid, d));
                                }
                            }
                            Some((
                                g.config.block_size.bytes(),
                                g.config.defer_write.free_cache_on_written,
                                payload,
                            ))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                if let Some((bs, free_on_written, payload)) = flush_job {
                    let mut i = 0;
                    while i < payload.len() {
                        let start_bid = payload[i].0;
                        let mut merged = payload[i].1.clone();
                        let mut j = i + 1;
                        while j < payload.len()
                            && payload[j].0 == payload[j - 1].0 + 1
                            && (j - i) < 64
                        {
                            merged.extend_from_slice(&payload[j].1);
                            j += 1;
                        }
                        if backend.write_at(start_bid * bs as u64, &merged).is_ok() {
                            metrics
                                .normal_flushed_bytes
                                .fetch_add(merged.len() as u64, Ordering::Relaxed);
                            let mut g = inner.lock().unwrap();
                            for k in i..j {
                                g.l1.mark_flushed(payload[k].0, free_on_written);
                            }
                        }
                        i = j;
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
            l2_read_ratio_percent: 100,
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
}
