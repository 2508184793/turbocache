use crate::backend::BlockBackend;
use crate::config::{CacheStrategy, CacheTaskConfig};
use crate::defer_write::DeferWriteScheduler;
use crate::l1::L1RamCache;
use crate::l2::{pread_exact, L2SsdCache};
use crate::metrics::{CacheMetrics, MetricsSnapshot};
use crate::prefetch;
use std::fs::OpenOptions;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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
    pub gather_bytes: u64,
    /// Slowest individual source fetch, excluding cache hits and L2 admission.
    pub max_origin_latency: std::time::Duration,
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

const WRITE_EPOCH_STRIPES: usize = 64;

/// 64 路按块区间分片的写纪元追踪器：
/// - 同一块区间的并发写/TRIM 仍严格阻断冷读/预读回填陈旧数据；
/// - 不同文件/不同区间的并发写入互不干扰，彻底避免后台写日志或临时文件时误杀其他文件的 L2 读缓存收集！
struct WriteEpochStripes {
    epochs: [AtomicU64; WRITE_EPOCH_STRIPES],
    active: [AtomicUsize; WRITE_EPOCH_STRIPES],
}

impl WriteEpochStripes {
    fn new() -> Self {
        Self {
            epochs: std::array::from_fn(|_| AtomicU64::new(0)),
            active: std::array::from_fn(|_| AtomicUsize::new(0)),
        }
    }

    #[inline]
    fn stripe_mask(start_bid: u64, end_bid: u64) -> u64 {
        if end_bid < start_bid {
            return 0;
        }
        // 每 256 块为一段（16 KiB 块即 4 MiB），混入高位移位覆盖全块大小下的不同文件 slot_id
        let start_chunk = start_bid >> 8;
        let end_chunk = end_bid >> 8;
        if end_chunk - start_chunk >= WRITE_EPOCH_STRIPES as u64 {
            return u64::MAX;
        }
        let mut mask = 0u64;
        for chunk in start_chunk..=end_chunk {
            // 不同文件的起始位置相差 1 TiB，乘法散列使高位也参与分片。
            let s = chunk.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58;
            mask |= 1u64 << s;
        }
        mask
    }

    fn snapshot_clean(&self, start_bid: u64, end_bid: u64) -> Option<EpochSnapshot> {
        let mask = Self::stripe_mask(start_bid, end_bid);
        let mut pairs = [(0u8, 0u64); 4];
        let mut len = 0usize;
        let mut full: Option<Box<[u64; WRITE_EPOCH_STRIPES]>> = None;
        let mut bits = mask;
        while bits != 0 {
            let s = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            if self.active[s].load(Ordering::SeqCst) != 0 {
                return None;
            }
            let ep = self.epochs[s].load(Ordering::SeqCst);
            if let Some(ref mut arr) = full {
                arr[s] = ep;
            } else if len < 4 {
                pairs[len] = (s as u8, ep);
                len += 1;
            } else {
                let mut arr = Box::new([0u64; WRITE_EPOCH_STRIPES]);
                for &(idx, val) in &pairs[..len] {
                    arr[idx as usize] = val;
                }
                arr[s] = ep;
                full = Some(arr);
            }
        }
        Some(EpochSnapshot {
            mask,
            pairs,
            len: len as u8,
            full,
        })
    }

    fn is_unchanged(&self, snap: &EpochSnapshot) -> bool {
        if let Some(ref arr) = snap.full {
            let mut bits = snap.mask;
            while bits != 0 {
                let s = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if self.active[s].load(Ordering::SeqCst) != 0
                    || self.epochs[s].load(Ordering::SeqCst) != arr[s]
                {
                    return false;
                }
            }
            true
        } else {
            for &(idx, ep) in &snap.pairs[..snap.len as usize] {
                let s = idx as usize;
                if self.active[s].load(Ordering::SeqCst) != 0
                    || self.epochs[s].load(Ordering::SeqCst) != ep
                {
                    return false;
                }
            }
            true
        }
    }
}

struct EpochSnapshot {
    mask: u64,
    pairs: [(u8, u64); 4],
    len: u8,
    full: Option<Box<[u64; WRITE_EPOCH_STRIPES]>>,
}

/// 在写入/TRIM 开始与结束时递增对应分片的 write_epoch 并追踪在途写数量，防止并发冷读/预读把旧数据回填污染缓存
struct WriteEpochGuard<'a> {
    stripes: &'a WriteEpochStripes,
    mask: u64,
}

impl<'a> WriteEpochGuard<'a> {
    fn enter_range(stripes: &'a WriteEpochStripes, start_bid: u64, end_bid: u64) -> Self {
        Self::enter_mask(stripes, WriteEpochStripes::stripe_mask(start_bid, end_bid))
    }

    fn enter_all(stripes: &'a WriteEpochStripes) -> Self {
        Self::enter_mask(stripes, u64::MAX)
    }

    fn enter_mask(stripes: &'a WriteEpochStripes, mask: u64) -> Self {
        let mut bits = mask;
        while bits != 0 {
            let s = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            stripes.active[s].fetch_add(1, Ordering::SeqCst);
            stripes.epochs[s].fetch_add(1, Ordering::SeqCst);
        }
        Self { stripes, mask }
    }
}

impl Drop for WriteEpochGuard<'_> {
    fn drop(&mut self) {
        let mut bits = self.mask;
        while bits != 0 {
            let s = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            self.stripes.epochs[s].fetch_add(1, Ordering::SeqCst);
            self.stripes.active[s].fetch_sub(1, Ordering::SeqCst);
        }
    }
}

const BLOCK_WRITE_STRIPES: usize = WRITE_EPOCH_STRIPES;

/// 按排序后的分片索引获取块级写锁，序列化对同一块的并发 RMW 写入且绝无死锁
fn lock_block_stripes<'a>(
    stripes: &'a [Mutex<()>; BLOCK_WRITE_STRIPES],
    start_bid: u64,
    end_bid: u64,
) -> Vec<std::sync::MutexGuard<'a, ()>> {
    let mut indices = Vec::new();
    let count = end_bid.saturating_sub(start_bid).saturating_add(1);
    if count >= BLOCK_WRITE_STRIPES as u64 {
        indices.extend(0..BLOCK_WRITE_STRIPES);
    } else {
        for bid in start_bid..=end_bid {
            indices.push((bid as usize) % BLOCK_WRITE_STRIPES);
        }
        indices.sort_unstable();
        indices.dedup();
    }
    indices
        .into_iter()
        .map(|idx| stripes[idx].lock().unwrap())
        .collect()
}

/// 多级块缓存引擎
pub struct CacheEngine {
    backend: Arc<dyn BlockBackend>,
    inner: Arc<Mutex<EngineInner>>,
    operation: Arc<RwLock<()>>,
    block_write_locks: Box<[Mutex<()>; BLOCK_WRITE_STRIPES]>,
    // 干净直写共享源盘访问权，刷脏、同步元数据和回退写需要独占。
    source_write: Arc<RwLock<()>>,
    metrics: Arc<CacheMetrics>,
    // Commit the denominator and all hit tiers together, even for reads spanning ticks.
    interval_reads: Mutex<(u64, u64, u64, u64)>,
    paused: Arc<AtomicBool>,
    io_frozen: Arc<AtomicBool>,
    system_idle: Arc<AtomicBool>,
    started_at: Instant,
    last_fg_io_ms: Arc<AtomicU64>,
    write_epochs: Arc<WriteEpochStripes>,
    shutdown_flag: Arc<AtomicBool>,
    stopped: AtomicBool,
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
            block_write_locks: Box::new(std::array::from_fn(|_| Mutex::new(()))),
            source_write: Arc::new(RwLock::new(())),
            metrics: Arc::new(CacheMetrics::default()),
            interval_reads: Mutex::default(),
            paused: Arc::new(AtomicBool::new(false)),
            io_frozen: Arc::new(AtomicBool::new(false)),
            system_idle: Arc::new(AtomicBool::new(true)),
            started_at: Instant::now(),
            last_fg_io_ms: Arc::new(AtomicU64::new(0)),
            write_epochs: Arc::new(WriteEpochStripes::new()),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            stopped: AtomicBool::new(false),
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

    pub fn should_pace_direct_writes(&self) -> bool {
        let g = self.inner.lock().unwrap();
        g.config.adaptive_write_pacing && !self.paused.load(Ordering::Acquire)
            && (matches!(g.config.strategy, CacheStrategy::ReadOnly)
                || !g.config.defer_write.enabled
                || !(g.config.l1_write_capable() || g.config.l2_write_capable()))
    }

    pub fn is_defer_write_enabled(&self) -> bool {
        let g = self.inner.lock().unwrap();
        !self.paused.load(Ordering::Acquire)
            && !matches!(g.config.strategy, CacheStrategy::ReadOnly)
            && g.config.defer_write.enabled
            && (g.config.l1_write_capable() || g.config.l2_write_capable())
    }

    /// 将 L2 脏块数据与 WAL 落盘到 SSD（不阻塞等待刷回慢速 NAS/HDD，供延迟写模式下的显式刷盘保证 SSD 持久化）
    pub fn sync_l2_wal(&self) -> io::Result<()> {
        self.backend.sync_cache_metadata()?;
        let mut g = self.inner.lock().unwrap();
        g.l2.as_mut().map_or(Ok(()), L2SsdCache::sync_dirty_wal)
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

    pub fn update_config(&self, new_cfg: CacheTaskConfig) -> io::Result<()> {
        self.apply_config(new_cfg, false)
    }

    pub fn update_config_preserving_l2(&self, new_cfg: CacheTaskConfig) -> io::Result<()> {
        self.apply_config(new_cfg, true)
    }

    /// Minimum quota that retains cached blocks at their current offsets.
    pub fn retained_l2_mb(&self) -> io::Result<u64> {
        Self::retained_l2_mb_locked(&self.inner.lock().unwrap())
    }

    fn retained_l2_mb_locked(inner: &EngineInner) -> io::Result<u64> {
        const MIB: u64 = 1_048_576;
        let cfg = &inner.config;
        let block_size = cfg.block_size.bytes();
        if let Some(l2) = &inner.l2 {
            if inner.l1.dirty_block_count() != 0 || l2.dirty_block_count() != 0 {
                return Ok(cfg.l2_size_mb);
            }
            let pending = l2.pending_gather_count() as u64 * block_size as u64;
            let needed = l2.occupied_tail_bytes()
                .max(l2.used_bytes() + pending)
                .min(l2.capacity_bytes());
            return Ok(needed.div_ceil(MIB));
        }
        let Some(path) = cfg.l2_storage_path.as_ref().filter(|_| cfg.l2_enabled) else {
            return Ok(0);
        };
        let path = L2SsdCache::task_storage_path(path, &cfg.id);
        if !path.try_exists()? {
            return Ok(0);
        }
        match L2SsdCache::closed_cache_tail_bytes(&path, &cfg.cache_identity(), block_size, cfg.l2_size_mb) {
            Ok(bytes) => Ok(bytes.div_ceil(MIB)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(cfg.l2_size_mb),
            Err(error) => Err(error),
        }
    }

    fn apply_config(&self, mut new_cfg: CacheTaskConfig, preserve_l2: bool) -> io::Result<()> {
        let _op = self.operation.write().unwrap();
        {
            let guard = self.inner.lock().unwrap();
            new_cfg.id = guard.config.id.clone();
            new_cfg.target = guard.config.target.clone();
        }
        new_cfg
            .validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        new_cfg.normalize();
        if self.backend.is_available() {
            self.flush_all_locked()?;
        }
        let mut guard = self.inner.lock().unwrap();
        if preserve_l2 && new_cfg.l2_size_mb < guard.config.l2_size_mb
            && Self::retained_l2_mb_locked(&guard)? > new_cfg.l2_size_mb
        {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "L2 缓存正在使用这些槽位，无法保留已有数据并缩容"));
        }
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
            || old.l2_storage_path != new_cfg.l2_storage_path
            || (new_cfg.l2_enabled && guard.l2.is_none());
        if replace_l2 {
            // 仅调整同一 L2 路径的容量（块大小不变）时原地内存交接，绝不把运行中的缓存标为 clean_shutdown=true！
            if !block_size_changed
                && old.l2_enabled
                && new_cfg.l2_enabled
                && old.l2_storage_path == new_cfg.l2_storage_path
            {
                if let Some(ref mut l2) = guard.l2 {
                    l2.resize_in_place(
                        new_cfg.l2_size_mb,
                        new_cfg.l2_read_ratio_percent,
                        new_cfg.l2_gather_interval,
                        new_cfg.l2_trim_enabled,
                        false,
                    )?;
                } else {
                    guard.l2 = Self::open_l2(&new_cfg)?;
                }
            } else {
                guard.l2 = Self::open_l2(&new_cfg)?;
            }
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
        if block_size_changed {
            guard.readahead = self
                .backend
                .supports_background_readahead()
                .then(ReadAheadTracker::new);
        }
        guard.config = new_cfg;
        drop(guard);
        if !self.shutdown_flag.load(Ordering::Acquire) && self.worker.lock().unwrap().is_none() {
            self.start_background_worker();
        }
        Ok(())
    }

    /// Adjust shared-cache capacity without flushing outstanding writes to the source.
    pub fn try_resize_shared_l2(
        &self,
        new_size_mb: u64,
        free_headroom_mb: Option<u64>,
    ) -> io::Result<()> {
        let busy = || io::Error::from(io::ErrorKind::WouldBlock);
        let _operation = self.operation.try_write().map_err(|_| busy())?;
        self.check_running()?;
        let mut inner = self.inner.lock().unwrap();
        if !inner.config.l2_auto_size || inner.l1.dirty_block_count() != 0 {
            return Err(busy());
        }
        let block_size = inner.config.block_size.bytes() as u64;
        let ratio = inner.config.l2_read_ratio_percent;
        let gather = inner.config.l2_gather_interval;
        let trim = inner.config.l2_trim_enabled;
        let l2 = inner.l2.as_mut().ok_or_else(busy)?;
        if let Some(headroom) = free_headroom_mb {
            let occupied_mb = (l2.used_bytes() + l2.pending_gather_count() as u64 * block_size)
                .div_ceil(1_048_576);
            let tail_mb = l2.occupied_tail_bytes().div_ceil(1_048_576);
            if occupied_mb.saturating_add(headroom).max(tail_mb) > new_size_mb {
                return Err(busy());
            }
        }
        l2.resize_in_place(new_size_mb, ratio, gather, trim, true)?;
        inner.config.l2_size_mb = new_size_mb;
        Ok(())
    }

    /// Return the quota released by a disconnected task, without opening its source disk.
    pub fn try_shrink_inactive_shared_l2(&self, target_mb: u64, preserve_read_cache: bool) -> io::Result<u64> {
        const MIB: u64 = 1_048_576;
        let busy = || io::Error::from(io::ErrorKind::WouldBlock);
        let _operation = self.operation.try_write().map_err(|_| busy())?;
        let mut inner = self.inner.lock().unwrap();
        let mut cfg = inner.config.clone();
        let old_size_mb = cfg.l2_size_mb;
        if (self.backend.is_available() && !self.io_frozen.load(Ordering::Acquire))
            || !cfg.l2_enabled || !cfg.l2_auto_size || inner.l1.dirty_block_count() != 0
        {
            return Err(busy());
        }
        let target_mb = target_mb.max(1);
        if target_mb >= old_size_mb {
            return Ok(0);
        }
        let block_size = cfg.block_size.bytes();
        let resize = |cache: &mut L2SsdCache, size_mb| {
            cache.resize_in_place(size_mb, cfg.l2_read_ratio_percent,
                cfg.l2_gather_interval, cfg.l2_trim_enabled, true)
        };
        let new_size_mb = if let Some(cache) = &mut inner.l2 {
            let size_mb = if preserve_read_cache {
                let occupied = cache.occupied_tail_bytes()
                    + cache.pending_gather_count() as u64 * block_size as u64;
                target_mb.max(occupied.div_ceil(MIB)).min(old_size_mb)
            } else {
                target_mb
            };
            if size_mb < old_size_mb {
                resize(cache, size_mb)?;
            }
            size_mb
        } else {
            let storage_path = cfg.l2_storage_path.as_ref().ok_or_else(busy)?;
            let file = L2SsdCache::task_storage_path(storage_path, &cfg.id);
            let data_file = match OpenOptions::new().write(true).open(&file) {
                Ok(file) => Some(file),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => return Err(err),
            };
            if let Some(data_file) = data_file {
                let occupied_mb = L2SsdCache::closed_cache_tail_bytes(
                    &file, &cfg.cache_identity(), block_size, old_size_mb,
                )?.div_ceil(MIB);
                let size_mb = if preserve_read_cache {
                    target_mb.max(occupied_mb).min(old_size_mb)
                } else {
                    target_mb
                };
                if size_mb < occupied_mb {
                    // Opening the smaller cache rewrites the index so a later expansion
                    // cannot recover mappings to cache data that has been truncated.
                    drop(data_file);
                    let mut cfg = cfg.clone();
                    cfg.l2_size_mb = size_mb;
                    let mut cache = Self::open_l2(&cfg)?.ok_or_else(busy)?;
                    resize(&mut cache, size_mb)?;
                    cache.shutdown_cleanly()?;
                } else if size_mb < old_size_mb && data_file.metadata()?.len() > size_mb * MIB {
                    data_file.set_len(size_mb * MIB)?;
                }
                size_mb
            } else {
                target_mb
            }
        };
        cfg.l2_size_mb = new_size_mb;
        inner.config = cfg;
        Ok(old_size_mb - new_size_mb)
    }

    pub fn total_bytes(&self) -> u64 {
        self.backend.total_bytes()
    }

    /// 透明块级读取（支持任意偏移和长度，并发无锁 L2 连续批量直读，彻底消除多线程/后台刷盘卡顿）
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read_with_breakdown(offset, buf).map(|_| ())
    }

    pub fn read_with_breakdown(&self, offset: u64, buf: &mut [u8]) -> io::Result<ReadBreakdown> {
        self.read_file_with_breakdown(offset, buf, false)
    }

    pub fn read_file_with_breakdown(&self, offset: u64, buf: &mut [u8], writable: bool) -> io::Result<ReadBreakdown> {
        let _op = self.operation.read().unwrap();
        self.check_running()?;
        let breakdown = self.read_inner(offset, buf, writable)?;
        let mut counters = self.interval_reads.lock().unwrap();
        counters.0 += buf.len() as u64;
        counters.1 += breakdown.l1_bytes;
        counters.2 += breakdown.l2_bytes;
        counters.3 += breakdown.gather_bytes;
        Ok(breakdown)
    }

    /// Bytes completed since the last sample: total, L1, L2 and gather queue.
    pub fn take_interval_reads(&self) -> (u64, u64, u64, u64) {
        std::mem::take(&mut *self.interval_reads.lock().unwrap())
    }

    fn read_inner(&self, offset: u64, buf: &mut [u8], writable: bool) -> io::Result<ReadBreakdown> {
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

        let (block_size, allow_read_cache, compact_zeros) = {
            let g = self.inner.lock().unwrap();
            (
                g.config.block_size.bytes(),
                !matches!(g.config.strategy, CacheStrategy::WriteOnly),
                writable && !g.l1.is_enabled() && g.l2.is_some(),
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
                GatherCopied,
                ZeroRun { bytes: usize, blocks: usize },
                L2Run { run: crate::l2::L2ReadRun, l1_enabled: bool },
                ColdMiss { batch_blocks: usize },
            }

            let (step, epoch_before) = {
                let mut g = self.inner.lock().unwrap();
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
                            if allow_read_cache && l2.is_zero(block_id) {
                                let mut blocks = 1;
                                while blocks < remaining_blocks && l2.is_zero(block_id + blocks as u64) {
                                    blocks += 1;
                                }
                                let bytes = (blocks * block_size - in_block_off).min(buf.len() - pos);
                                l2.zero_hit_bytes += bytes as u64;
                                Step::ZeroRun { bytes, blocks }
                            } else if let Some(data) = l2.gather_data(block_id).filter(|_| allow_read_cache) {
                                buf[pos..pos + chunk_len]
                                    .copy_from_slice(&data[in_block_off..in_block_off + chunk_len]);
                                l2.gather_hit_bytes += chunk_len as u64;
                                Step::GatherCopied
                            } else if let Some(run) =
                                l2.plan_contiguous_read(block_id, remaining_blocks, !allow_read_cache)
                            {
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
                                                l2.contains(bid)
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
                let epoch_before = match &s {
                    Step::L1Copied { .. } | Step::GatherCopied | Step::ZeroRun { .. } => None,
                    Step::L2Run { run, l1_enabled } if *l1_enabled && allow_read_cache => self
                        .write_epochs
                        .snapshot_clean(block_id, block_id + run.block_count as u64 - 1),
                    Step::L2Run { .. } => None,
                    Step::ColdMiss { batch_blocks } if allow_read_cache => self
                        .write_epochs
                        .snapshot_clean(block_id, block_id + *batch_blocks as u64 - 1),
                    Step::ColdMiss { .. } => None,
                };
                (s, epoch_before)
            };

            match step {
                Step::ZeroRun { bytes, blocks } => {
                    buf[pos..pos + bytes].fill(0);
                    breakdown.l2_bytes += bytes as u64;
                    self.metrics.cached_read_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
                    self.metrics.l2_read_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
                    self.metrics.read_hits.fetch_add(blocks as u64, Ordering::Relaxed);
                    pos += bytes;
                }
                Step::GatherCopied => {
                    breakdown.gather_bytes += chunk_len as u64;
                    self.metrics.cached_read_bytes.fetch_add(chunk_len as u64, Ordering::Relaxed);
                    self.metrics.read_hits.fetch_add(1, Ordering::Relaxed);
                    pos += chunk_len;
                }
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
                        // 仅在允许读缓存且读取区间无在途/并发写入时才晋升到 L1，防止旧数据覆盖新写入！
                        if allow_read_cache
                            && epoch_before
                                .as_ref()
                                .is_some_and(|ep| self.write_epochs.is_unchanged(ep))
                        {
                            let mut g = self.inner.lock().unwrap();
                            if epoch_before
                                .as_ref()
                                .is_some_and(|ep| self.write_epochs.is_unchanged(ep))
                            {
                                for bi in 0..run.block_count {
                                    let cur_bid = block_id + bi as u64;
                                    if g.l1.contains(cur_bid)
                                        || g.l2.as_ref().is_some_and(|l2| l2.is_dirty(cur_bid))
                                    {
                                        continue;
                                    }
                                    let s = bi * block_size;
                                    let _ = g.l1.insert_clean(
                                        cur_bid,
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
                    let started = Instant::now();
                    let full_blocks: &[u8] = if copy_len == batch_len {
                        self.backend.read_at(origin_offset, target)?;
                        target
                    } else {
                        cold_scratch.resize(batch_len, 0);
                        self.backend.read_at(origin_offset, &mut cold_scratch)?;
                        target.copy_from_slice(&cold_scratch[in_block_off..in_block_off + copy_len]);
                        &cold_scratch
                    };
                    breakdown.max_origin_latency = breakdown.max_origin_latency.max(started.elapsed());
                    self.metrics.origin_read_bytes.fetch_add(batch_len as u64, Ordering::Relaxed);

                    if allow_read_cache
                        && epoch_before
                            .as_ref()
                            .is_some_and(|ep| self.write_epochs.is_unchanged(ep))
                    {
                        // 持锁二次校验对应分片写纪元：仅阻断同区间并发写污染，不误杀其他文件冷读缓存！
                        // Compare the complete source blocks outside the lock.
                        static ZERO: [u8; 65536] = [0; 65536];
                        let all_zero = compact_zeros && copy_len >= ZERO.len()
                            && full_blocks.chunks(ZERO.len()).all(|part| part == &ZERO[..part.len()]);
                        let mut g = self.inner.lock().unwrap();
                        if epoch_before
                            .as_ref()
                            .is_some_and(|ep| self.write_epochs.is_unchanged(ep))
                        {
                            let l1_enabled = g.l1.is_enabled();
                            if all_zero {
                                if let Some(l2) = &mut g.l2 {
                                    l2.remember_zeros(block_id, batch_blocks);
                                    pos += copy_len;
                                    continue;
                                }
                            }
                            for bi in 0..batch_blocks {
                                let cur_bid = block_id + bi as u64;
                                if (l1_enabled && g.l1.contains(cur_bid))
                                    || g.l2.as_ref().is_some_and(|l2| l2.is_dirty(cur_bid))
                                {
                                    continue;
                                }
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
        self.write_locked(offset, data)
    }

    /// 将文件逻辑长度更新与缓存写入绑定在同一次引擎操作内（与 `resize_file` 互斥，失败时回调回滚长度）
    pub fn write_file<T>(
        &self,
        data: &[u8],
        prepare: impl FnOnce() -> Option<(u64, usize, T)>,
        on_success: impl FnOnce(&T),
        on_error: impl FnOnce(&T),
    ) -> io::Result<Option<T>> {
        let _op = self.operation.read().unwrap();
        self.check_running()?;
        let Some((offset, write_len, state)) = prepare() else {
            return Ok(None);
        };
        if write_len == 0 {
            on_success(&state);
            return Ok(Some(state));
        }
        match self.write_locked(offset, &data[..write_len]) {
            Ok(()) => {
                on_success(&state);
                Ok(Some(state))
            }
            Err(err) => {
                on_error(&state);
                Err(err)
            }
        }
    }

    fn write_clean_direct(&self, offset: u64, data: &[u8], start_bid: u64, end_bid: u64) -> io::Result<()> {
        // 先失效，部分写后报错也不能读到旧副本。仅在成功后补回原先命中的完整 L1 块。
        let mut refresh = Vec::new();
        let bs = {
            let mut g = self.inner.lock().unwrap();
            let bs = g.config.block_size.bytes();
            if g.l1.used_bytes() > 0 {
                let end = offset.saturating_add(data.len() as u64);
                let update = !self.paused.load(Ordering::Acquire);
                for bid in start_bid..=end_bid {
                    let block = bid * bs as u64;
                    if g.l1.discard_block(bid) && update && block >= offset && end - block >= bs as u64 {
                        refresh.push(bid);
                    }
                }
            }
            if let Some(l2) = &mut g.l2 {
                l2.invalidate_clean_range(start_bid, end_bid);
            }
            bs
        };
        self.backend.write_at(offset, data)?;
        if !refresh.is_empty() {
            let mut g = self.inner.lock().unwrap();
            for bid in refresh {
                let start = (bid * bs as u64 - offset) as usize;
                g.l1.insert_clean(bid, data[start..start + bs].to_vec());
            }
        }
        self.metrics.normal_flushed_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    // 回退写可能包含残留脏块。只撤销干净副本，保留未成功同步的修改供重试。
    fn invalidate_clean_copies(&self, start: u64, end: u64) -> io::Result<()> {
        let mut g = self.inner.lock().unwrap();
        for bid in start..=end {
            if !g.l1.is_dirty(bid) {
                g.l1.discard_block(bid);
            }
            if let Some(l2) = &mut g.l2 {
                if !l2.is_dirty(bid) {
                    l2.invalidate_or_update(bid, None)?;
                }
            }
        }
        Ok(())
    }

    fn write_locked(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.notify_foreground_activity();
        self.metrics
            .total_write_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.metrics.write_ops.fetch_add(1, Ordering::Relaxed);

        let (block_size, defer, l1_write_ok, l2_write_ok, clean_direct) = {
            let g = self.inner.lock().unwrap();
            let l1_write = g.config.l1_write_capable() && g.l1.is_enabled();
            let l2_write = g.l2.as_ref().is_some_and(|l2| l2.is_write_enabled());
            let defer = g.config.strategy != CacheStrategy::ReadOnly
                && g.config.defer_write.enabled && (l1_write || l2_write);
            // operation 读锁保证配置稳定。暂停中的延迟写任务仍走原来的脏块合并路径。
            let clean_direct = !defer && g.l1.dirty_block_count() == 0
                && g.l2.as_ref().is_none_or(|l2| l2.dirty_block_count() == 0);
            (g.config.block_size.bytes(), defer, l1_write, l2_write, clean_direct)
        };
        let bs = block_size as u64;
        let start_bid = offset / bs;
        let end_bid = offset.saturating_add(data.len() as u64 - 1) / bs;
        let epoch = WriteEpochGuard::enter_range(&self.write_epochs, start_bid, end_bid);
        if clean_direct {
            // 单分片直写只串行化本分片，跨分片直写独占源盘。
            if epoch.mask.is_power_of_two() {
                let stripe = epoch.mask.trailing_zeros() as usize;
                let _range = self.block_write_locks[stripe].lock().unwrap();
                let _source = self.source_write.read().unwrap();
                return self.write_clean_direct(offset, data, start_bid, end_bid);
            }
            let _source = self.source_write.write().unwrap();
            return self.write_clean_direct(offset, data, start_bid, end_bid);
        }
        // 按块号分片加写锁，避免并发部分块 RMW 写互相覆写丢失更新
        let _block_guards = lock_block_stripes(&self.block_write_locks, start_bid, end_bid);

        let is_paused = self.paused.load(Ordering::Acquire);
        // Write-Through / Paused 直通路径：若命中残留未落盘的脏 L1/L2 块（如崩溃恢复后切直写），
        // 必须先 RMW 合并并同步源盘后再失效脏块，绝不可直接丢弃同块内其余未刷字节！
        if is_paused || !defer {
            let _source_write = self.source_write.write().unwrap();
            let has_residual_dirty = {
                let g = self.inner.lock().unwrap();
                (start_bid..=end_bid).any(|bid| {
                    g.l1.is_dirty(bid) || g.l2.as_ref().is_some_and(|l2| l2.is_dirty(bid))
                })
            };
            self.invalidate_clean_copies(start_bid, end_bid)?;
            if has_residual_dirty {
                let mut pos = 0usize;
                let mut merged_blocks: Vec<(u64, Vec<u8>)> = Vec::new();
                while pos < data.len() {
                    let cur_off = offset + pos as u64;
                    let bid = cur_off / bs;
                    let in_off = (cur_off % bs) as usize;
                    let chunk_len = (block_size - in_off).min(data.len() - pos);
                    let full = if in_off == 0 && chunk_len == block_size {
                        data[pos..pos + chunk_len].to_vec()
                    } else {
                        let mut existing = self.fetch_block_for_rmw(bid, block_size)?;
                        existing[in_off..in_off + chunk_len]
                            .copy_from_slice(&data[pos..pos + chunk_len]);
                        existing
                    };
                    self.backend.write_back_at(bid * bs, &full)?;
                    merged_blocks.push((bid, full));
                    pos += chunk_len;
                }
                self.backend.sync_writebacks()?;
                self.metrics
                    .normal_flushed_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                let mut g = self.inner.lock().unwrap();
                for (bid, full) in &merged_blocks {
                    if is_paused {
                        g.l1.discard_block(*bid);
                    } else {
                        g.l1.update_if_present(*bid, full);
                    }
                    if let Some(ref mut l2) = g.l2 {
                        l2.invalidate_or_update(*bid, None)?;
                    }
                }
                return Ok(());
            }

            self.backend.write_at(offset, data)?;
            self.metrics.normal_flushed_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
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

            let full_block = self.merge_deferred_block(block_id, block_size, in_block_off, slice)?;

            let mut urgent_needed = false;
            {
                let mut g = self.inner.lock().unwrap();
                match g.l1.upsert_dirty(block_id, full_block.clone(), now) {
                    Ok((was_already_dirty, evicted_clean)) => {
                        if let Some(ref mut l2) = g.l2 {
                            if let Err(err) = l2.invalidate_or_update(block_id, None) {
                                g.l1.discard_block(block_id);
                                return Err(err);
                            }
                            if let Some((ev_bid, ev_data)) = evicted_clean {
                                l2.enqueue_gather(ev_bid, ev_data);
                            }
                        }
                        g.scheduler.record_incoming_write(1, now);
                        self.metrics
                            .deferred_write_bytes
                            .fetch_add(chunk_len as u64, Ordering::Relaxed);
                        if was_already_dirty {
                            self.metrics
                                .trimmed_write_bytes
                                .fetch_add(chunk_len as u64, Ordering::Relaxed);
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
                        if let Some(l2) = &mut g.l2 {
                            if let Err(err) = l2.invalidate_or_update(block_id, None) {
                                g.l1.discard_block(block_id);
                                return Err(err);
                            }
                            if let Some((ev_bid, ev_data)) = evicted_clean {
                                l2.enqueue_gather(ev_bid, ev_data);
                            }
                        }
                        g.scheduler.record_incoming_write(1, now);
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
                    let _source_write = self.source_write.write().unwrap();
                    self.invalidate_clean_copies(block_id, block_id)?;
                    self.backend
                        .write_back_at(block_id * block_size as u64, &full_block)?;
                    let l2_has_dirty = self
                        .inner
                        .lock()
                        .unwrap()
                        .l2
                        .as_ref()
                        .is_some_and(|l2| l2.is_dirty(block_id));
                    if l2_has_dirty {
                        self.backend.sync_writebacks()?;
                    }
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

    fn merge_deferred_block(
        &self, bid: u64, block_size: usize, within: usize, bytes: &[u8],
    ) -> io::Result<Vec<u8>> {
        if within == 0 && bytes.len() == block_size {
            return Ok(bytes.to_vec());
        }
        // Explorer often preallocates the entire file. If this write covers
        // every valid byte in its final block, no old bytes need fetching.
        let start = bid * block_size as u64;
        let mut block = if within == 0
            && self.backend.readable_end_for_offset(start) <= start.saturating_add(bytes.len() as u64)
        {
            vec![0; block_size]
        } else {
            self.fetch_block_for_rmw(bid, block_size)?
        };
        block[within..within + bytes.len()].copy_from_slice(bytes);
        Ok(block)
    }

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
            let full = self.merge_deferred_block(bid, block_size, in_off, &data[pos..pos + chunk_len])?;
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
                        l2.commit_dirty_write(plan, true, now)?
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

        // 兜底：若 L2 仍无空间，将已完成 RMW 合并的整块直通写入并同步到底层盘，再清理 L2 脏块与 WAL，
        // 避免部分块覆写时丢掉同块原有未落盘脏数据，也避免未同步源盘就清除 WAL！
        let _source_write = self.source_write.write().unwrap();
        self.invalidate_clean_copies(owned_blocks[0].0, owned_blocks.last().unwrap().0)?;
        let mut i = 0usize;
        let mut flushed_bytes = 0u64;
        while i < owned_blocks.len() {
            let start_bid = owned_blocks[i].0;
            let mut j = i + 1;
            while j < owned_blocks.len() && owned_blocks[j].0 == owned_blocks[j - 1].0 + 1 {
                j += 1;
            }
            let mut merged = Vec::with_capacity((j - i) * block_size);
            for k in i..j {
                merged.extend_from_slice(&owned_blocks[k].1);
            }
            self.backend
                .write_back_at(start_bid * block_size as u64, &merged)?;
            flushed_bytes += merged.len() as u64;
            i = j;
        }
        self.backend.sync_writebacks()?;
        self.metrics
            .urgent_flushed_bytes
            .fetch_add(flushed_bytes, Ordering::Relaxed);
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
        let _op = self.operation.write().unwrap();
        self.check_running()?;
        self.trim_locked(offset, len)
    }

    /// Keep cache trimming and the source's logical size change in one operation.
    pub fn resize_file(
        &self,
        file_offset: u64,
        new_size: u64,
        current_size: impl FnOnce() -> u64,
        resize_source: impl FnOnce(u64) -> io::Result<()>,
    ) -> io::Result<()> {
        let _op = self.operation.write().unwrap();
        self.check_running()?;
        let old_size = current_size();
        if new_size < old_size {
            self.trim_locked(file_offset + new_size, old_size - new_size)?;
        }
        resize_source(old_size)
    }

    fn trim_locked(&self, offset: u64, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        self.notify_foreground_activity();
        let block_size = self.inner.lock().unwrap().config.block_size.bytes() as u64;
        let bs = block_size as usize;
        let end_off = offset.saturating_add(len);
        let _epoch = WriteEpochGuard::enter_range(
            &self.write_epochs,
            offset / block_size,
            end_off.saturating_sub(1) / block_size,
        );

        // 1. 若截断/TRIM 起点落在块中间（如 16 KiB 块把文件缩到 8 KiB），
        //    绝对不能丢弃整块——必须保留仍属于文件的前半块 [0..start_in_block)，仅把被裁掉的区间置零！
        let start_in_block = (offset % block_size) as usize;
        if start_in_block != 0 {
            let head_bid = offset / block_size;
            let tail_end = (start_in_block as u64).saturating_add(len).min(block_size) as usize;
            let (l1_has, l1_dirty, l2_has, l2_dirty) = {
                let g = self.inner.lock().unwrap();
                let l1_has = g.l1.contains(head_bid);
                let l1_dirty = g.l1.is_dirty(head_bid);
                let l2_has = g.l2.as_ref().is_some_and(|l2| l2.contains(head_bid));
                let l2_dirty = g.l2.as_ref().is_some_and(|l2| l2.is_dirty(head_bid));
                (l1_has, l1_dirty, l2_has, l2_dirty)
            };
            if l1_dirty || l2_dirty {
                let mut block = self.fetch_block_for_rmw(head_bid, bs)?;
                block[start_in_block..tail_end].fill(0);
                let now = Instant::now();
                if l2_dirty {
                    let plan = {
                        let mut g = self.inner.lock().unwrap();
                        g.l2.as_mut()
                            .and_then(|l2| l2.prepare_dirty_write(&[(head_bid, block.as_slice())]).ok())
                    };
                    if let Some(plan) = plan {
                        match L2SsdCache::execute_dirty_write(&plan) {
                            Ok(ssd_written) => {
                                let mut g = self.inner.lock().unwrap();
                                if let Some(ref mut l2) = g.l2 {
                                    l2.commit_dirty_write(plan, true, now)?;
                                }
                                self.metrics
                                    .l2_written_bytes
                                    .fetch_add(ssd_written, Ordering::Relaxed);
                                g.l1.update_if_present(head_bid, &block);
                            }
                            Err(err) => {
                                let mut g = self.inner.lock().unwrap();
                                if let Some(ref mut l2) = g.l2 {
                                    let _ = l2.commit_dirty_write(plan, false, now);
                                }
                                return Err(err);
                            }
                        }
                    } else {
                        // L2 写空间暂满时：文件尾截断仅写前半块；块中段裁剪则写出完整修改块以保留 [tail_end..bs]！
                        let write_slice = if tail_end == bs {
                            &block[..start_in_block]
                        } else {
                            &block[..]
                        };
                        self.backend.write_back_at(head_bid * block_size, write_slice)?;
                        self.backend.sync_writebacks()?;
                        let mut g = self.inner.lock().unwrap();
                        if let Some(ref mut l2) = g.l2 {
                            l2.discard_block(head_bid)?;
                        }
                        g.l1.update_if_present(head_bid, &block);
                    }
                } else {
                    let mut g = self.inner.lock().unwrap();
                    let _ = g.l1.upsert_dirty(head_bid, block, now);
                    if l2_has {
                        if let Some(ref mut l2) = g.l2 {
                            l2.invalidate_or_update(head_bid, None)?;
                        }
                    }
                }
            } else if l1_has || l2_has {
                // 仅干净缓存：失效该块避免后续扩展读到已截断的旧字节
                let mut g = self.inner.lock().unwrap();
                if let Some(ref mut l2) = g.l2 {
                    l2.discard_block(head_bid)?;
                }
                g.l1.discard_block(head_bid);
            }
        }

        // 2. 仅整块丢弃完全落入被裁掉区间 [first_full_block .. full_end_block) 的完整块
        let first_full_block = offset.div_ceil(block_size);
        let full_end_block = end_off / block_size;
        let mut discarded = 0u64;
        if first_full_block < full_end_block {
            let mut g = self.inner.lock().unwrap();
            for bid in first_full_block..full_end_block {
                if let Some(ref mut l2) = g.l2 {
                    if l2.discard_block(bid)? {
                        discarded += 1;
                    }
                }
                if g.l1.discard_block(bid) {
                    discarded += 1;
                }
            }
        }

        // 3. 若裁剪终点落在后续某块中间（非块对齐尾部），必须保留该尾块 [end_in_block..bs) 的有效数据！
        let end_in_block = (end_off % block_size) as usize;
        if end_in_block != 0 && full_end_block >= first_full_block {
            let tail_bid = full_end_block;
            let (l1_has, l1_dirty, l2_has, l2_dirty) = {
                let g = self.inner.lock().unwrap();
                (
                    g.l1.contains(tail_bid),
                    g.l1.is_dirty(tail_bid),
                    g.l2.as_ref().is_some_and(|l2| l2.contains(tail_bid)),
                    g.l2.as_ref().is_some_and(|l2| l2.is_dirty(tail_bid)),
                )
            };
            if l1_dirty || l2_dirty {
                let mut block = self.fetch_block_for_rmw(tail_bid, bs)?;
                block[..end_in_block].fill(0);
                let now = Instant::now();
                if l2_dirty {
                    let plan = {
                        let mut g = self.inner.lock().unwrap();
                        g.l2.as_mut()
                            .and_then(|l2| l2.prepare_dirty_write(&[(tail_bid, block.as_slice())]).ok())
                    };
                    if let Some(plan) = plan {
                        match L2SsdCache::execute_dirty_write(&plan) {
                            Ok(ssd_written) => {
                                let mut g = self.inner.lock().unwrap();
                                if let Some(ref mut l2) = g.l2 {
                                    l2.commit_dirty_write(plan, true, now)?;
                                }
                                self.metrics
                                    .l2_written_bytes
                                    .fetch_add(ssd_written, Ordering::Relaxed);
                                g.l1.update_if_present(tail_bid, &block);
                            }
                            Err(err) => {
                                let mut g = self.inner.lock().unwrap();
                                if let Some(ref mut l2) = g.l2 {
                                    let _ = l2.commit_dirty_write(plan, false, now);
                                }
                                return Err(err);
                            }
                        }
                    } else {
                        self.backend.write_back_at(tail_bid * block_size, &block)?;
                        self.backend.sync_writebacks()?;
                        let mut g = self.inner.lock().unwrap();
                        if let Some(ref mut l2) = g.l2 {
                            l2.discard_block(tail_bid)?;
                        }
                        g.l1.update_if_present(tail_bid, &block);
                    }
                } else {
                    let mut g = self.inner.lock().unwrap();
                    let _ = g.l1.upsert_dirty(tail_bid, block, now);
                    if l2_has {
                        if let Some(ref mut l2) = g.l2 {
                            l2.invalidate_or_update(tail_bid, None)?;
                        }
                    }
                }
            } else if l1_has || l2_has {
                let mut g = self.inner.lock().unwrap();
                if let Some(ref mut l2) = g.l2 {
                    l2.discard_block(tail_bid)?;
                }
                g.l1.discard_block(tail_bid);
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
        let _epoch = WriteEpochGuard::enter_all(&self.write_epochs);
        let Some((offset, logical_len, slot_len)) = delete()? else {
            return Ok(());
        };
        {
            let mut g = self.inner.lock().unwrap();
            let bs = g.config.block_size.bytes() as u64;
            let start = offset / bs;
            let end = offset.saturating_add(slot_len).div_ceil(bs);
            let l2 = g
                .l2
                .as_mut()
                .map_or(Ok(0), |l2| l2.discard_file_blocks(start, end))?;
            let l1 = g.l1.discard_file_blocks(start, end);
            self.metrics
                .trim_discarded_blocks
                .fetch_add(l1 + l2, Ordering::Relaxed);
        }
        if logical_len > 0 {
            self.backend.trim(offset, logical_len)?;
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

    pub fn flush_file_from_client(&self, flush_source: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        self.flush_file_range_from_client(0, u64::MAX, flush_source)
    }

    /// WinFsp 持有对应的文件写锁。仅回写这个文件的 L1 脏块，其他文件仍可读写缓存。
    pub fn flush_file_range_from_client(
        &self,
        offset: u64,
        len: u64,
        flush_source: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let _op = self.operation.read().unwrap();
        self.check_running()?;
        if !self.is_defer_write_enabled() {
            return flush_source();
        }

        let l1_writes = self.inner.lock().unwrap().config.l1_write_capable();
        if !l1_writes {
            // 恢复 L2 脏块同时需要虚拟地址映射和 WAL。先同步槽位表，再确认数据和 WAL。
            return self.sync_l2_wal();
        }

        // 与后台及紧急回写互斥，防止旧快照在客户端刷盘后覆盖新数据。
        let _source = self.source_write.write().unwrap();
        let (bs, free_on_written, candidates) = {
            let g = self.inner.lock().unwrap();
            let bs = g.config.block_size.bytes();
            let start = offset / bs as u64;
            let end = offset.saturating_add(len).div_ceil(bs as u64);
            let mut ids = g.l1.collect_dirty_candidates(None, usize::MAX, Instant::now());
            ids.retain(|&(id, _)| id >= start && id < end);
            (bs, g.config.defer_write.free_cache_on_written, ids)
        };
        self.flush_block_ids(&candidates, bs, free_on_written, false, || {
            flush_source()?;
            self.sync_l2_wal()
        })?;
        Ok(())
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

        let mut flushed = 0;
        if !l1_candidates.is_empty() {
            flushed = self.flush_block_ids(&l1_candidates, block_size, free_on_written, false, || {
                self.backend.sync_writebacks()
            })?;
        }
        let mut synced_backend = flushed > 0;
        if let Some((l2_file, items)) = l2_job {
            let l2_flushed =
                self.flush_l2_items(&l2_file, &items, block_size, free_on_written, false)?;
            flushed += l2_flushed;
            if l2_flushed > 0 {
                synced_backend = true;
            }
        }
        drop(_l2_pin);
        self.backend.finish_flush(synced_backend)?;
        Ok(flushed)
    }

    /// 暂停缓存（自动先将脏数据安全刷盘）
    pub fn pause(&self) -> io::Result<()> {
        let _op = self.operation.write().unwrap();
        self.flush_all_locked()?;
        self.paused.store(true, Ordering::Release);
        Ok(())
    }

    /// Drain current I/O and prevent new requests and background write-back.
    /// Explicit flush remains available after the device identity is verified.
    pub fn freeze_io(&self) -> bool {
        let _operation = self.operation.write().unwrap();
        self.io_frozen.swap(true, Ordering::AcqRel)
    }

    pub fn io_is_frozen(&self) -> bool {
        self.io_frozen.load(Ordering::Acquire)
    }

    pub fn thaw_io(&self) {
        let _operation = self.operation.write().unwrap();
        self.io_frozen.store(false, Ordering::Release);
    }

    /// 恢复缓存（持 operation 写锁避免与在途暂停写竞态）
    pub fn resume(&self) {
        let _op = self.operation.write().unwrap();
        self.paused.store(false, Ordering::Release);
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
        g.readahead = self
            .backend
            .supports_background_readahead()
            .then(ReadAheadTracker::new);
        Ok(())
    }

    /// 强制清空全部 L1/L2 缓存（含未落盘脏块，供用户明确确认放弃离线待写数据时使用）
    pub fn force_clear_cache(&self) -> io::Result<()> {
        let _op = self.operation.write().unwrap();
        let mut g = self.inner.lock().unwrap();
        g.l1.clear_all();
        if let Some(ref mut l2) = g.l2 {
            l2.clear()?;
        }
        self.metrics.clear_flush_error();
        Ok(())
    }

    /// 重置性能统计计数器
    pub fn reset_metrics(&self) {
        let mut g = self.inner.lock().unwrap();
        self.metrics.reset();
        self.take_interval_reads();
        if let Some(l2) = &mut g.l2 {
            l2.reset_gather_metrics();
        }
    }

    pub fn sample_gather(&self, budget_bytes: usize) {
        if let Some(l2) = &mut self.inner.lock().unwrap().l2 {
            l2.sample_gather(budget_bytes);
        }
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
        let mut snapshot = self.metrics.snapshot(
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
        );
        if let Some(l2) = &g.l2 {
            snapshot.l2_pending_gather_bytes = (l2_pending * g.config.block_size.bytes()) as u64;
            snapshot.l2_gather_dropped_bytes = l2.gather_dropped_bytes;
            snapshot.l2_gather_failed_bytes = l2.gather_failed_bytes;
            snapshot.l2_gather_hit_bytes = l2.gather_hit_bytes;
            snapshot.l2_zero_fill_bytes = l2.zero_fill_bytes;
            snapshot.l2_zero_hit_bytes = l2.zero_hit_bytes;
            snapshot.l2_gather_mib_s = l2.gather_mib_s;
        }
        snapshot
    }

    /// 保存热点快照并执行安全关机流程（刷盘 + L2 索引安全落盘）
    pub fn shutdown(&self) -> io::Result<()> {
        self.stop(false)
    }

    /// Save the local L2 cache and its pending writes without accessing the source.
    pub fn shutdown_without_source_flush(&self) -> io::Result<()> {
        self.shutdown_flag.store(true, Ordering::Release);
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
        let _operation = self.operation.write().unwrap();
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut inner = self.inner.lock().unwrap();
        if let Some(l2) = &mut inner.l2 {
            self.backend.sync_cache_metadata()?;
            l2.shutdown_cleanly()?;
        }
        inner.l2 = None;
        self.stopped.store(true, Ordering::Release);
        Ok(())
    }

    pub fn remove_cache(&self) -> io::Result<()> {
        self.stop(true)
    }

    fn check_running(&self) -> io::Result<()> {
        if !self.backend.is_available() {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "原盘缓存尚未接管"));
        }
        if self.shutdown_flag.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "缓存任务已关闭"));
        }
        if self.io_frozen.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "设备正在断开或等待原盘恢复"));
        }
        Ok(())
    }

    fn stop(&self, discard_l2: bool) -> io::Result<()> {
        self.shutdown_flag.store(true, Ordering::Release);
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
        let _op = self.operation.write().unwrap();
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }

        let (skip_flush, prefetch_cfg, task_id, block_size, hot_blocks, has_l2) = {
            let g = self.inner.lock().unwrap();
            (
                g.config.defer_write.skip_flush_on_shutdown,
                g.config.prefetch.clone(),
                g.config.cache_identity(),
                g.config.block_size.bytes(),
                g.l1.top_hot_blocks(1024),
                g.l2.is_some(),
            )
        };

        if self.backend.is_available() && (discard_l2 || !skip_flush) {
            self.flush_all_locked()?;
        }

        if self.backend.is_available() && !discard_l2 && prefetch_cfg.prefetch_last_cache {
            if let Some(ref path) = prefetch_cfg.snapshot_path {
                let _ = prefetch::save_snapshot(path, &task_id, block_size, hot_blocks);
            }
        }

        if has_l2 {
            let mut g = self.inner.lock().unwrap();
            if let Some(ref mut l2) = g.l2 {
                if discard_l2 {
                    l2.clear()?;
                }
                self.backend.sync_cache_metadata()?;
                l2.shutdown_cleanly()?;
            }
            g.l2 = None;
        }
        self.stopped.store(true, Ordering::Release);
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
            // WAL 恢复的 L2 脏块比源盘新，不能让源盘旧数据在 L1 遮住它。
            {
                let g = self.inner.lock().unwrap();
                if g.l1.contains(bid) || g.l2.as_ref().is_some_and(|l2| l2.is_dirty(bid)) {
                    continue;
                }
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
        let _source_write = self.source_write.write().unwrap();
        let (block_size, free_on_written, candidates) = {
            let g = self.inner.lock().unwrap();
            (
                g.config.block_size.bytes(),
                g.config.defer_write.free_cache_on_written,
                g.l1.collect_dirty_candidates(None, max_blocks, Instant::now()),
            )
        };
        self.flush_block_ids(&candidates, block_size, free_on_written, true, || Ok(()))
    }

    fn flush_l2_urgent_batch(&self, max_blocks: usize) -> io::Result<usize> {
        let _source_write = self.source_write.write().unwrap();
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

    /// 从 L2 SSD 批量顺序读出脏块并按 2MB 连续大块聚合刷回 NAS/机械盘（全程锁外 I/O，按批次合并源盘同步与 WAL 清理）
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
        let sync_batch_blocks = (4 * 1024 * 1024 / block_size).clamp(256, 1024);
        let mut flushed_count = 0usize;
        let mut pending_pairs: Vec<(u64, u64)> = Vec::new();
        let mut pending_bytes: u64 = 0;

        let commit_batch = |pending_pairs: &mut Vec<(u64, u64)>,
                            pending_bytes: &mut u64,
                            flushed_count: &mut usize|
         -> io::Result<()> {
            if pending_pairs.is_empty() {
                return Ok(());
            }
            if let Err(err) = self.backend.sync_writebacks() {
                self.metrics.record_flush_error(err.to_string());
                return Err(err);
            }
            {
                let mut g = self.inner.lock().unwrap();
                if let Some(ref mut l2) = g.l2 {
                    if let Err(err) = l2.mark_dirty_flushed_batch(pending_pairs, free_on_written) {
                        self.metrics.record_flush_error(err.to_string());
                        return Err(err);
                    }
                }
            }
            self.metrics.clear_flush_error();
            if urgent {
                self.metrics
                    .urgent_flushed_bytes
                    .fetch_add(*pending_bytes, Ordering::Relaxed);
            } else {
                self.metrics
                    .normal_flushed_bytes
                    .fetch_add(*pending_bytes, Ordering::Relaxed);
            }
            *flushed_count += pending_pairs.len();
            pending_pairs.clear();
            *pending_bytes = 0;
            Ok(())
        };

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
                .write_back_at(start_bid * block_size as u64, &merged)
            {
                self.metrics.record_flush_error(err.to_string());
                return Err(err);
            }

            pending_pairs.extend(items[i..j].iter().map(|x| (x.block_id, x.dirty_gen)));
            pending_bytes += merged.len() as u64;
            i = j;

            if pending_pairs.len() >= sync_batch_blocks || i >= items.len() {
                commit_batch(&mut pending_pairs, &mut pending_bytes, &mut flushed_count)?;
            }
        }
        Ok(flushed_count)
    }

    /// 按连续区间分批拷贝，避免显式刷盘时一次复制整个 L1。同步失败保留脏标记以便重试。
    fn flush_block_ids(
        &self,
        sorted_ids: &[(u64, u64)],
        block_size: usize,
        free_on_written: bool,
        urgent: bool,
        sync: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<usize> {
        let max_merge = (2 * 1024 * 1024 / block_size).max(1);
        let mut merged = Vec::new();
        let mut i = 0;
        while i < sorted_ids.len() {
            let start = sorted_ids[i].0;
            let mut j = i + 1;
            while j < sorted_ids.len() && j - i < max_merge && sorted_ids[j].0 == sorted_ids[j - 1].0 + 1 {
                j += 1;
            }
            merged.clear();
            merged.reserve((j - i) * block_size);
            {
                let g = self.inner.lock().unwrap();
                for &(id, _) in &sorted_ids[i..j] {
                    let data = g.l1.clone_block_data(id)
                        .ok_or_else(|| io::Error::other("待刷 L1 块已不可用"))?;
                    merged.extend_from_slice(&data);
                }
            }
            if let Err(err) = self.backend.write_back_at(start * block_size as u64, &merged) {
                self.metrics.record_flush_error(err.to_string());
                return Err(err);
            }
            i = j;
        }

        if let Err(err) = sync() {
            self.metrics.record_flush_error(err.to_string());
            return Err(err);
        }
        if !sorted_ids.is_empty() {
            self.metrics.clear_flush_error();
            let counter = if urgent {
                &self.metrics.urgent_flushed_bytes
            } else {
                &self.metrics.normal_flushed_bytes
            };
            counter.fetch_add((sorted_ids.len() * block_size) as u64, Ordering::Relaxed);
            let mut g = self.inner.lock().unwrap();
            for &(id, generation) in sorted_ids {
                g.l1.mark_flushed(id, generation, free_on_written);
            }
        }
        Ok(sorted_ids.len())
    }

    fn start_background_worker(&self) {
        let inner = Arc::clone(&self.inner);
        let operation = Arc::clone(&self.operation);
        let source_write = Arc::clone(&self.source_write);
        let backend = Arc::clone(&self.backend);
        let metrics = Arc::clone(&self.metrics);
        let paused = Arc::clone(&self.paused);
        let io_frozen = Arc::clone(&self.io_frozen);
        let system_idle = Arc::clone(&self.system_idle);
        let started_at = self.started_at;
        let last_fg_io_ms = Arc::clone(&self.last_fg_io_ms);
        let write_epochs = Arc::clone(&self.write_epochs);
        let shutdown = Arc::clone(&self.shutdown_flag);

        let handle = thread::spawn(move || {
            let mut rapid_gather = false;
            let mut gather_batch_bytes = 8 * 1024 * 1024usize;
            let mut consecutive_flush_errors: u32 = 0;
            let mut flush_backoff_until: Option<Instant> = None;
            let mut last_meta_sync = Instant::now();
            let mut last_wal_sync = Instant::now();
            let mut more_metadata_ready = false;
            let mut last_checkpoint = Instant::now();
            let mut metadata_retry: Option<String> = None;

            while !shutdown.load(Ordering::Acquire) {
                if !rapid_gather {
                    thread::sleep(Duration::from_millis(25));
                }
                rapid_gather = false;
                let _op = operation.read().unwrap();
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if paused.load(Ordering::Acquire) || io_frozen.load(Ordering::Acquire) {
                    continue;
                }

                let idle = system_idle.load(Ordering::Relaxed);
                let now = Instant::now();
                // Take the gate before selecting snapshots so older data cannot
                // reach the source after a newer urgent or direct write.
                let source_writer = source_write.try_write().ok();
                let in_backoff = source_writer.is_none()
                    || flush_backoff_until.is_some_and(|until| now < until);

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
                        match backend.write_back_at(start_bid * bs as u64, &merged) {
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

                // 1B. L2 SSD 延迟写入调度刷盘（与 L1 一致遵守 source_writer 闸门与指数退避，防止旧快照晚于前台直通写到达源盘！）
                let l2_flush_job = if source_writer.is_none()
                    || flush_backoff_until.is_some_and(|u| Instant::now() < u)
                {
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
                    let sync_batch_blocks = (2 * 1024 * 1024 / bs).clamp(128, 512);
                    let mut i = 0usize;
                    let mut yielded = false;
                    let mut had_error = false;
                    let mut pending_pairs: Vec<(u64, u64)> = Vec::new();
                    let mut pending_bytes: u64 = 0;

                    let commit_worker_batch = |pending_pairs: &mut Vec<(u64, u64)>,
                                               pending_bytes: &mut u64,
                                               consecutive_flush_errors: &mut u32,
                                               flush_backoff_until: &mut Option<Instant>,
                                               had_error: &mut bool| {
                        if pending_pairs.is_empty() {
                            return;
                        }
                        let res = backend.sync_writebacks().and_then(|_| {
                            let mut g = inner.lock().unwrap();
                            if let Some(ref mut l2) = g.l2 {
                                l2.mark_dirty_flushed_batch(pending_pairs, free_on_written)?;
                            }
                            Ok(())
                        });
                        match res {
                            Ok(()) => {
                                *consecutive_flush_errors = 0;
                                *flush_backoff_until = None;
                                metrics.clear_flush_error();
                                metrics
                                    .normal_flushed_bytes
                                    .fetch_add(*pending_bytes, Ordering::Relaxed);
                                pending_pairs.clear();
                                *pending_bytes = 0;
                            }
                            Err(err) => {
                                *consecutive_flush_errors =
                                    consecutive_flush_errors.saturating_add(1);
                                let backoff_secs =
                                    (1u64 << (*consecutive_flush_errors - 1).min(3)).min(5);
                                *flush_backoff_until =
                                    Some(Instant::now() + Duration::from_secs(backoff_secs));
                                metrics.record_flush_error(err.to_string());
                                *had_error = true;
                            }
                        }
                    };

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
                        let mut read_err: Option<io::Error> = None;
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
                            if let Err(err) = pread_exact(&l2_file, src_off, &mut merged[k * bs..m * bs]) {
                                read_err = Some(err);
                                break;
                            }
                            k = m;
                        }
                        if let Some(err) = read_err {
                            consecutive_flush_errors =
                                consecutive_flush_errors.saturating_add(1);
                            let backoff_secs =
                                (1u64 << (consecutive_flush_errors - 1).min(3)).min(5);
                            flush_backoff_until =
                                Some(Instant::now() + Duration::from_secs(backoff_secs));
                            metrics.record_flush_error(format!("读取 L2 脏块失败: {err}"));
                            had_error = true;
                            break;
                        }
                        if let Err(err) = backend.write_back_at(start_bid * bs as u64, &merged) {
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
                        pending_pairs.extend(items[i..j].iter().map(|x| (x.block_id, x.dirty_gen)));
                        pending_bytes += merged.len() as u64;
                        i = j;

                        if pending_pairs.len() >= sync_batch_blocks {
                            commit_worker_batch(
                                &mut pending_pairs,
                                &mut pending_bytes,
                                &mut consecutive_flush_errors,
                                &mut flush_backoff_until,
                                &mut had_error,
                            );
                            if had_error {
                                break;
                            }
                        }
                    }
                    if !had_error && !pending_pairs.is_empty() {
                        commit_worker_batch(
                            &mut pending_pairs,
                            &mut pending_bytes,
                            &mut consecutive_flush_errors,
                            &mut flush_backoff_until,
                            &mut had_error,
                        );
                    }
                    if !yielded && !had_error {
                        rapid_gather = true;
                    }
                }

                // 1C. 前台空闲时定期同步纯元数据待落盘项（如 0 字节延迟截断、延迟时间戳与文件属性）
                if (more_metadata_ready || last_meta_sync.elapsed() >= Duration::from_secs(1))
                    && source_writer.is_some()
                    && !should_yield_to_foreground(started_at, &last_fg_io_ms, 0.0, false)
                    && !flush_backoff_until.is_some_and(|u| Instant::now() < u)
                {
                    last_meta_sync = Instant::now();
                    // Preallocated files already have their final length even
                    // when all their data is still dirty. Never publish a
                    // read-only attribute while a writeback is outstanding.
                    let dirty = {
                        let g = inner.lock().unwrap();
                        g.l1.dirty_block_count() != 0
                            || g.l2.as_ref().is_some_and(|l2| l2.dirty_block_count() != 0)
                    };
                    match (!dirty).then(|| backend.sync_pending_metadata()) {
                        None => more_metadata_ready = false,
                        Some(Ok(more)) => {
                            more_metadata_ready = more;
                            if let Some(previous) = metadata_retry.take() {
                                metrics.clear_matching_flush_error(&previous);
                            }
                        }
                        Some(Err(err)) => {
                            more_metadata_ready = false;
                            let message = format!("同步源文件元数据失败：{err}");
                            metrics.record_flush_error(message.clone());
                            metadata_retry = Some(message);
                        }
                    }
                }
                drop(source_writer);
                if last_checkpoint.elapsed() >= Duration::from_secs(1) {
                    last_checkpoint = Instant::now();
                    backend.checkpoint_if_due();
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
                        let avail_blocks = (valid_end - start_off).div_ceil(bs as u64);
                        let capped = (req_blocks as u64).min(avail_blocks) as usize;
                        let (fetch_count, ra_epoch) = {
                            let g = inner.lock().unwrap();
                            let l1_on = g.l1.is_enabled();
                            let mut n = 0usize;
                            while n < capped {
                                let bid = start_bid + n as u64;
                                if (l1_on && g.l1.contains(bid))
                                    || g.l2.as_ref().is_some_and(|l2| l2.contains(bid))
                                {
                                    break;
                                }
                                n += 1;
                            }
                            let ep = if n > 0 {
                                write_epochs.snapshot_clean(start_bid, start_bid + n as u64 - 1)
                            } else {
                                None
                            };
                            (n, ep)
                        };
                        if fetch_count > 0 && ra_epoch.is_some() && !shutdown.load(Ordering::Acquire) {
                            let mut ra_buf = vec![0u8; fetch_count * bs];
                            let read_ok = backend.read_at(start_off, &mut ra_buf).is_ok();
                            if read_ok {
                                metrics.readahead_origin_bytes.fetch_add(ra_buf.len() as u64, Ordering::Relaxed);
                            }
                            if read_ok
                                && ra_epoch
                                    .as_ref()
                                    .is_some_and(|ep| write_epochs.is_unchanged(ep))
                            {
                                let mut g = inner.lock().unwrap();
                                if ra_epoch
                                    .as_ref()
                                    .is_some_and(|ep| write_epochs.is_unchanged(ep))
                                {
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
                    let batch_blocks = (gather_batch_bytes / g.config.block_size.bytes()).max(1);
                    g.l2.as_mut()
                        .and_then(|l2| l2.begin_gather_batch(idle, false, batch_blocks))
                };
                if let Some(batch) = gather_batch {
                    let clear_gen = batch.clear_generation;
                    let started = Instant::now();
                    let results = L2SsdCache::execute_gather_batch(batch);
                    // 慢批次缩小下一批，给前台和延迟写调度留出机会。
                    let elapsed = started.elapsed();
                    if elapsed > Duration::from_millis(25) {
                        gather_batch_bytes = (gather_batch_bytes / 2).max(512 * 1024);
                    } else if elapsed < Duration::from_millis(8) {
                        gather_batch_bytes = (gather_batch_bytes * 2).min(16 * 1024 * 1024);
                    }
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

                // 3. 定期持久化 L2 WAL 并释放 CoW 隔离旧槽位 / 压缩膨胀 WAL
                if last_wal_sync.elapsed() >= Duration::from_secs(1) {
                    last_wal_sync = Instant::now();
                    let dirty = inner.lock().unwrap().l2.as_ref()
                        .is_some_and(|l2| l2.dirty_block_count() > 0);
                    if dirty {
                        // 不持引擎锁保存槽位表，避免磁盘 I/O 阻塞前台读写。
                        let sync = backend.sync_cache_metadata().and_then(|_| {
                            let mut g = inner.lock().unwrap();
                            g.l2.as_mut().map_or(Ok(()), L2SsdCache::sync_dirty_wal)
                        });
                        if let Err(error) = sync {
                            metrics.record_flush_error(error.to_string());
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
            l2_size_mb: 2, l2_auto_size: false,
            l2_read_ratio_percent: Some(100),
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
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
            l2_size_mb: 4, l2_auto_size: false,
            l2_read_ratio_percent: Some(50),
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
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
            l2_size_mb: 0, l2_auto_size: false,
            l2_read_ratio_percent: Some(100),
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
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
            l2_size_mb: 0, l2_auto_size: false,
            l2_read_ratio_percent: Some(100),
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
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
            l2_size_mb: 1, l2_auto_size: false,
            l2_read_ratio_percent: None, // 自动动态共享！
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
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
            l2_size_mb: 1, l2_auto_size: false, // 256 槽位 < 384 块，必然高频淘汰复用
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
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
            l2_size_mb: 1, l2_auto_size: false,
            l2_read_ratio_percent: Some(100),
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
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
            l2.commit_dirty_write(plan, true, Instant::now()).unwrap();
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
            l2_size_mb: 2, l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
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

    fn read_cache_config(dir: &std::path::Path) -> CacheTaskConfig {
        CacheTaskConfig {
            id: "pending".into(),
            name: "pending".into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join("disk.img"), size_mb: 4, simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb4,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(dir.join("cache.tcl2")),
            l2_size_mb: 2,
            l2_auto_size: false,
            l2_read_ratio_percent: Some(100),
            l2_gather_interval: GatherInterval::Slow,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        }
    }

    #[test]
    fn large_zero_reads_skip_ssd_and_follow_overwrites_and_trim() {
        let dir = std::env::temp_dir().join(format!("tc-zero-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let source = Arc::new(FileBlockBackend::open_or_create(dir.join("disk.img"), 4, 0).unwrap());
        let engine = CacheEngine::new(read_cache_config(&dir), source.clone()).unwrap();
        let mut buf = vec![0x7f; 128 * 1024];
        engine.read_file_with_breakdown(0, &mut buf, true).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
        let snapshot = engine.metrics_snapshot();
        assert_eq!(snapshot.l2_zero_fill_bytes, buf.len() as u64);
        assert_eq!(snapshot.l2_pending_gather_blocks, 0);
        assert_eq!(snapshot.l2_written_bytes, 0);
        buf.fill(1);
        engine.read(1, &mut buf[..65536]).unwrap();
        assert!(buf[..65536].iter().all(|&b| b == 0));
        assert_eq!(engine.metrics_snapshot().l2_zero_hit_bytes, 65536);
        engine.write(4095, &[7, 9]).unwrap();
        engine.read(0, &mut buf).unwrap();
        assert_eq!(&buf[4094..4098], &[0, 7, 9, 0]);
        engine.trim(8192, 4096).unwrap();
        source.write_at(8192, &[11]).unwrap();
        engine.read(8192, &mut buf[..1]).unwrap();
        assert_eq!(buf[0], 11);
        engine.clear_cache().unwrap();
        source.write_at(65536, &[42]).unwrap();
        engine.read_file_with_breakdown(0, &mut buf, true).unwrap();
        assert_eq!(buf[65536], 42);
        assert_eq!(engine.metrics_snapshot().l2_zero_fill_bytes, buf.len() as u64);
        drop(engine);
        drop(source);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clean_writes_overlap_and_partial_errors_invalidate_cached_data() {
        for l1_mb in [0, 1] {
            check_clean_writes(l1_mb);
        }
    }

    fn check_clean_writes(l1_mb: u64) {
        use std::sync::mpsc;
        struct Source {
            started: mpsc::Sender<()>,
            resume: Mutex<mpsc::Receiver<()>>,
            first_byte: AtomicUsize,
        }
        impl BlockBackend for Source {
            fn total_bytes(&self) -> u64 { 4 << 40 }
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                buf.fill(7);
                if offset == 0 {
                    buf[0] = self.first_byte.load(Ordering::Acquire) as u8;
                }
                Ok(())
            }
            fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
                if offset == 0 {
                    self.started.send(()).unwrap();
                    self.resume.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                    self.first_byte.store(data[0] as usize, Ordering::Release);
                    return Err(io::ErrorKind::WriteZero.into());
                }
                Ok(())
            }
            fn flush(&self) -> io::Result<()> { Ok(()) }
        }

        let dir = std::env::temp_dir().join(format!("tc-direct-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (started, wait_started) = mpsc::channel();
        let (resume, wait_resume) = mpsc::channel();
        let source = Arc::new(Source {
            started, resume: Mutex::new(wait_resume), first_byte: AtomicUsize::new(7),
        });
        let mut cfg = read_cache_config(&dir);
        cfg.l1_size_mb = l1_mb;
        let engine = CacheEngine::new(cfg, source).unwrap();
        engine.set_system_idle(false);
        engine.read(0, &mut [0; 4096]).unwrap();
        thread::scope(|scope| {
            let first = scope.spawn(|| engine.write(0, &[9; 4096]));
            wait_started.recv_timeout(Duration::from_secs(2)).unwrap();
            let (done, wait_done) = mpsc::channel();
            let writer = &engine;
            scope.spawn(move || done.send(writer.write(1 << 40, &[3; 4096])).unwrap());
            let result = wait_done.recv_timeout(Duration::from_secs(2));
            resume.send(()).unwrap();
            result.unwrap().unwrap();
            assert_eq!(first.join().unwrap().unwrap_err().kind(), io::ErrorKind::WriteZero);
        });
        let mut buf = [0; 2];
        engine.read(0, &mut buf).unwrap();
        assert_eq!(buf, [9, 7]);
        let stats = engine.metrics_snapshot();
        assert_eq!(stats.normal_flushed_bytes, 4096);
        assert_eq!(stats.deferred_write_bytes, 0);
        drop(engine);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn client_flush_syncs_l1_only_for_the_requested_file_and_retries_errors() {
        let dir = std::env::temp_dir().join(format!("tc-l1-client-sync-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = Arc::new(FileBlockBackend::open_or_create(dir.join("disk.img"), 4, 0).unwrap());
        let mut cfg = read_cache_config(&dir);
        cfg.l1_size_mb = 1;
        cfg.defer_write.enabled = true;
        cfg.defer_write.latency_secs = 60;
        let engine = CacheEngine::new(cfg, source.clone()).unwrap();
        engine.write(0, &[7; 4096]).unwrap();
        engine.write(4096, &[9; 4096]).unwrap();
        let failure = engine.flush_file_range_from_client(0, 4096, || Err(io::ErrorKind::WriteZero.into()));
        assert!(failure.is_err());
        assert_eq!(engine.metrics_snapshot().l1_dirty_blocks, 2);
        engine.flush_file_range_from_client(0, 4096, || source.flush()).unwrap();
        assert_eq!(engine.metrics_snapshot().l1_dirty_blocks, 1);
        let mut buf = vec![0; 8192];
        source.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..4096], &[7; 4096]);
        assert_eq!(&buf[4096..], &[0; 4096]);
        engine.flush_from_client().unwrap();
        source.read_at(4096, &mut buf[..4096]).unwrap();
        assert_eq!(&buf[..4096], &[9; 4096]);
        drop(engine);
        drop(source);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn client_flush_persists_slot_mapping_and_prefetch_respects_recovered_l2() {
        struct Source(AtomicBool);
        impl BlockBackend for Source {
            fn total_bytes(&self) -> u64 { 4 << 20 }
            fn read_at(&self, _offset: u64, data: &mut [u8]) -> io::Result<()> {
                data.fill(0);
                Ok(())
            }
            fn write_at(&self, _offset: u64, _data: &[u8]) -> io::Result<()> { Ok(()) }
            fn flush(&self) -> io::Result<()> { Ok(()) }
            fn sync_cache_metadata(&self) -> io::Result<()> {
                if self.0.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                Ok(())
            }
        }
        let dir = std::env::temp_dir().join(format!("tc-l2-client-sync-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = Arc::new(Source(AtomicBool::new(true)));
        let mut cfg = read_cache_config(&dir);
        cfg.l2_read_ratio_percent = None;
        cfg.defer_write.enabled = true;
        cfg.defer_write.latency_secs = 60;
        let engine = CacheEngine::new(cfg.clone(), source.clone()).unwrap();
        engine.write(0, &[7; 4096]).unwrap();
        assert!(engine.flush_file_from_client(|| panic!("unexpected source flush")).is_err());
        source.0.store(false, Ordering::Relaxed);
        engine.flush_file_from_client(|| panic!("unexpected source flush")).unwrap();
        assert_eq!(engine.metrics_snapshot().l2_dirty_blocks, 1);
        engine.shutdown_without_source_flush().unwrap();
        drop(engine);

        let snapshot = dir.join("prefetch.json");
        prefetch::save_snapshot(&snapshot, &cfg.cache_identity(), 4096, vec![0, 1]).unwrap();
        cfg.l1_size_mb = 1;
        cfg.l1_read_ratio_percent = Some(100);
        cfg.prefetch.prefetch_last_cache = true;
        cfg.prefetch.snapshot_path = Some(snapshot);
        let engine = CacheEngine::new(cfg, source).unwrap();
        let mut buf = [0; 4096];
        engine.read(0, &mut buf).unwrap();
        assert_eq!(buf, [7; 4096]);
        assert_eq!(engine.metrics_snapshot().prefetched_blocks, 1);
        drop(engine);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pending_reads_respect_overwrites_and_partial_trim() {
        let dir = std::env::temp_dir().join(format!("tc-pending-read-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("disk.img");
        let backend = Arc::new(FileBlockBackend::open_or_create(&path, 4, 0).unwrap());
        backend.write_at(0, &[7; 8192]).unwrap();
        let cfg = read_cache_config(&dir);
        let engine = CacheEngine::new(cfg, backend).unwrap();
        engine.set_system_idle(false);
        engine.read(4096, &mut [0; 4096]).unwrap();
        let mut buf = [0; 1024];
        let hit = engine.read_with_breakdown(3584, &mut buf).unwrap();
        assert_eq!(hit.gather_bytes, 512);
        assert_eq!(buf, [7; 1024]);
        engine.write(4096, &[9; 512]).unwrap();
        engine.read(4096, &mut buf).unwrap();
        assert_eq!(buf[..512], [9; 512]);
        engine.trim(4608, 512).unwrap();
        assert!(!engine.inner.lock().unwrap().l2.as_ref().unwrap().contains(1));
        engine.reset_metrics();
        assert_eq!(engine.metrics_snapshot().l2_gather_hit_bytes, 0);
        engine.shutdown().unwrap();
        drop(engine);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_l2_resize_preserves_warm_cache_and_data_integrity() {
        let dir = std::env::temp_dir().join(format!("turbocache_l2_resize_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let disk_path = dir.join("disk.img");
        let l2_path = dir.join("cache.tcl2");
        let backend = Arc::new(FileBlockBackend::open_or_create(&disk_path, 4, 0).unwrap());

        // 写入 128 个 16KB 确定性模式块（共 2 MiB）
        let bs = 16 * 1024usize;
        let expected_block = |bid: u64| -> Vec<u8> {
            (0..bs)
                .map(|i| ((bid.wrapping_mul(31).wrapping_add(i as u64)) & 0xFF) as u8)
                .collect()
        };
        for bid in 0..128u64 {
            backend.write_at(bid * bs as u64, &expected_block(bid)).unwrap();
        }
        backend.flush().unwrap();

        let l2_path_for_check = l2_path.clone();
        let mut cfg = CacheTaskConfig {
            id: "test-l2-resize".into(),
            name: "L2 扩缩容热缓存完整性测试".into(),
            target: TargetBackendConfig::FileImage {
                path: disk_path,
                size_mb: 4,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_path),
            l2_size_mb: 2,
            l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig {
                prefetch_last_cache: false,
                lock_cache_content: false,
                snapshot_path: None,
            },
        };

        let engine = CacheEngine::new(cfg.clone(), backend.clone()).unwrap();

        // 1. 预热 32 个跨步块（不触发顺序预读抢占槽位，确保全部落在前 64 个槽位内）
        let warm_bids: Vec<u64> = (0..32u64).map(|i| i * 3).collect();
        let mut buf = vec![0u8; bs];
        for &bid in &warm_bids {
            engine.read(bid * bs as u64, &mut buf).unwrap();
            assert_eq!(buf, expected_block(bid));
        }
        for _ in 0..40 {
            if engine.metrics_snapshot().l2_used_bytes >= (32 * bs) as u64 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(engine.metrics_snapshot().l2_used_bytes >= (32 * bs) as u64);

        // 2. 缩容 L2：2 MiB -> 1 MiB，应原地交接完整保留这 32 块热缓存且绝不写入 clean_shutdown=true！
        cfg.l2_size_mb = 1;
        engine.update_config(cfg.clone()).unwrap();
        let mut idx_os = l2_path_for_check.as_os_str().to_os_string();
        idx_os.push(".idx.bin");
        let idx_bytes = std::fs::read(&idx_os).unwrap();
        assert_eq!(idx_bytes[16], 0, "运行中扩缩容绝不能将磁盘索引标为 clean_shutdown=true");
        assert!(engine.metrics_snapshot().l2_used_bytes >= (32 * bs) as u64);
        let l2_hits_before = engine.metrics_snapshot().l2_read_bytes;
        for &bid in &warm_bids {
            engine.read(bid * bs as u64, &mut buf).unwrap();
            assert_eq!(buf, expected_block(bid), "shrink 后块 {bid} 数据必须逐字节一致");
        }
        let l2_hits_after = engine.metrics_snapshot().l2_read_bytes;
        assert!(
            l2_hits_after - l2_hits_before >= (32 * bs) as u64,
            "shrink 后 32 块热缓存应直接命中 L2"
        );

        // 3. 扩容 L2：1 MiB -> 3 MiB，旧块仍保留命中且新冷块也能顺利写入并命中
        cfg.l2_size_mb = 3;
        engine.update_config(cfg).unwrap();
        assert!(engine.metrics_snapshot().l2_used_bytes >= (32 * bs) as u64);
        let l2_before_grow_read = engine.metrics_snapshot().l2_read_bytes;
        for &bid in &warm_bids {
            engine.read(bid * bs as u64, &mut buf).unwrap();
            assert_eq!(buf, expected_block(bid), "grow 后旧块 {bid} 必须逐字节一致");
        }
        assert!(engine.metrics_snapshot().l2_read_bytes - l2_before_grow_read >= (32 * bs) as u64);

        for i in 0..32u64 {
            let bid = i * 3 + 1;
            engine.read(bid * bs as u64, &mut buf).unwrap();
            assert_eq!(buf, expected_block(bid));
        }
        for _ in 0..40 {
            if engine.metrics_snapshot().l2_used_bytes >= (64 * bs) as u64 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(engine.metrics_snapshot().l2_used_bytes >= (64 * bs) as u64);

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_force_clear_cache_discards_dirty_blocks_and_clears_flush_error() {
        let dir = std::env::temp_dir().join(format!("turbocache_force_clear_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let l2_path = dir.join("dirty.tcl2");

        struct OfflineWriteBackend;
        impl BlockBackend for OfflineWriteBackend {
            fn total_bytes(&self) -> u64 {
                1024 * 1024
            }
            fn read_at(&self, _offset: u64, buf: &mut [u8]) -> io::Result<()> {
                buf.fill(0);
                Ok(())
            }
            fn write_at(&self, _offset: u64, _data: &[u8]) -> io::Result<()> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "模拟原盘已拔出"))
            }
            fn flush(&self) -> io::Result<()> {
                Ok(())
            }
        }
        let backend = Arc::new(OfflineWriteBackend);

        let cfg = CacheTaskConfig {
            id: "test-force-clear".into(),
            name: "强制清空离线脏块测试".into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join("dummy.img"),
                size_mb: 1,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_path.clone()),
            l2_size_mb: 1,
            l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig {
                enabled: true,
                latency_secs: 1,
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

        let engine = CacheEngine::new(cfg, backend).unwrap();
        engine.write(0, &vec![0xCC; 32 * 1024]).unwrap();
        assert!(engine.metrics_snapshot().l2_dirty_blocks > 0);
        assert!(engine.flush_all().is_err());

        // 等后台或显式刷盘产生错误计数
        let mut saw_err = engine.metrics_snapshot().flush_error_count > 0;
        for _ in 0..30 {
            if engine.metrics_snapshot().flush_error_count > 0 {
                saw_err = true;
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }
        assert!(saw_err, "写入失败时应记录 flush_error_count");

        // 强制清空：所有脏块、缓存占用、刷盘错误告警与 WAL 全部清零
        engine.force_clear_cache().unwrap();
        let snap = engine.metrics_snapshot();
        assert_eq!(snap.l1_dirty_blocks, 0);
        assert_eq!(snap.l2_dirty_blocks, 0);
        assert_eq!(snap.l2_used_bytes, 0);
        assert_eq!(snap.flush_error_count, 0);
        assert!(snap.last_flush_error.is_none());

        let mut wal = l2_path.as_os_str().to_os_string();
        wal.push(".dirty.wal");
        let wal_len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        assert_eq!(wal_len, 0, "强制清空后 .dirty.wal 必须归零");

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_l2_wal_write_failure_propagates_error_without_dirty_commit() {
        let dir = std::env::temp_dir().join(format!(
            "turbocache-engine-wal-fail-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let disk_path = dir.join("disk.img");
        let l2_path = dir.join("l2.tcl2");
        let backend = Arc::new(FileBlockBackend::open_or_create(&disk_path, 2, 0).unwrap());

        let cfg = CacheTaskConfig {
            id: "test-wal-err".into(),
            name: "WAL写入失败阻断测试".into(),
            target: TargetBackendConfig::FileImage {
                path: disk_path,
                size_mb: 2,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_path.clone()),
            l2_size_mb: 2,
            l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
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

        let engine = CacheEngine::new(cfg, backend).unwrap();
        {
            let mut g = engine.inner.lock().unwrap();
            let l2 = g.l2.as_mut().unwrap();
            let wal_path = L2SsdCache::wal_path_for(l2.data_path());
            let ro = std::fs::OpenOptions::new().read(true).open(&wal_path).unwrap();
            l2.replace_wal_file_for_test(ro);
        }

        // 48 KiB 写入必须返回 Err，且内存中不得残留未记录到 WAL 的脏块
        let res = engine.write(0, &vec![0x5A; 48 * 1024]);
        assert!(res.is_err(), "WAL 写入失败时 write 必须报错，不能静默成功");
        let snap = engine.metrics_snapshot();
        assert_eq!(snap.l2_dirty_blocks, 0, "失败写入不得计入 l2_dirty_blocks");
        assert_eq!(snap.l2_dirty_bytes, 0, "失败写入不得计入 l2_dirty_bytes");
        assert_eq!(snap.deferred_write_bytes, 0, "失败写入不得计入 deferred_write_bytes");

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_trim_partial_head_block_preserves_prefix_in_l2_and_l1_defer_write() {
        for use_l2 in [true, false] {
            let dir = std::env::temp_dir().join(format!(
                "turbocache-trim-partial-{}-{}",
                if use_l2 { "l2" } else { "l1" },
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let disk_path = dir.join("disk.img");
            let l2_path = dir.join("l2.tcl2");
            let backend = Arc::new(FileBlockBackend::open_or_create(&disk_path, 2, 0).unwrap());
            // 原盘初始数据为 0x11（32 KiB）
            backend.write_at(0, &vec![0x11u8; 32 * 1024]).unwrap();
            backend.flush().unwrap();

            let cfg = CacheTaskConfig {
                id: format!("trim-partial-{}", use_l2),
                name: "缩短文件保留前半块测试".into(),
                target: TargetBackendConfig::FileImage {
                    path: disk_path,
                    size_mb: 2,
                    simulated_hdd_latency_us: 0,
                },
                block_size: BlockSize::Kb16,
                strategy: CacheStrategy::ReadWrite,
                l1_size_mb: if use_l2 { 0 } else { 2 },
                l1_read_ratio_percent: None,
                l2_enabled: use_l2,
                l2_storage_path: if use_l2 { Some(l2_path) } else { None },
                l2_size_mb: if use_l2 { 2 } else { 0 },
                l2_auto_size: false,
                l2_read_ratio_percent: None,
                l2_gather_interval: GatherInterval::Instant,
                adaptive_write_pacing: true,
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

            let engine = CacheEngine::new(cfg, Arc::clone(&backend) as Arc<dyn BlockBackend>).unwrap();
            // 覆盖 32 KiB 新数据（0x22）并缩到 8 KiB（跨 16 KiB 块 0 中间，同时丢弃完整块 1）
            engine.write(0, &vec![0x22u8; 32 * 1024]).unwrap();
            engine.trim(8192, 24 * 1024).unwrap();

            // 缓存读取：前 8 KiB 必须仍是新数据 0x22，被裁掉的 8..16 KiB 必须已清零
            let mut prefix = vec![0u8; 8192];
            engine.read(0, &mut prefix).unwrap();
            assert_eq!(prefix, vec![0x22u8; 8192]);
            let mut tail = vec![0u8; 8192];
            engine.read(8192, &mut tail).unwrap();
            assert_eq!(tail, vec![0x00u8; 8192]);

            // 刷盘后原盘前 8 KiB 必须是新数据 0x22，完整块 1（16..32 KiB）因已 TRIM 不应被覆写为 0x22
            engine.flush_all().unwrap();
            let mut on_disk_prefix = vec![0u8; 8192];
            backend.read_at(0, &mut on_disk_prefix).unwrap();
            assert_eq!(on_disk_prefix, vec![0x22u8; 8192], "缩短文件后前半块新数据不得丢失");
            let mut on_disk_blk1 = vec![0u8; 16384];
            backend.read_at(16384, &mut on_disk_blk1).unwrap();
            assert_eq!(on_disk_blk1, vec![0x11u8; 16384], "完整后续块应被 TRIM 丢弃");

            engine.shutdown().unwrap();
            drop(engine);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn test_random_l2_flush_batches_backend_syncs() {
        use std::sync::atomic::AtomicUsize;

        struct CountingBackend {
            data: Mutex<Vec<u8>>,
            flush_calls: AtomicUsize,
        }

        impl BlockBackend for CountingBackend {
            fn total_bytes(&self) -> u64 {
                self.data.lock().unwrap().len() as u64
            }
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                let g = self.data.lock().unwrap();
                let start = offset as usize;
                buf.copy_from_slice(&g[start..start + buf.len()]);
                Ok(())
            }
            fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
                let mut g = self.data.lock().unwrap();
                let start = offset as usize;
                g[start..start + data.len()].copy_from_slice(data);
                Ok(())
            }
            fn flush(&self) -> io::Result<()> {
                self.flush_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "turbocache-batched-sync-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let l2_path = dir.join("l2.tcl2");
        let backend = Arc::new(CountingBackend {
            data: Mutex::new(vec![0u8; 4 * 1024 * 1024]),
            flush_calls: AtomicUsize::new(0),
        });

        let cfg = CacheTaskConfig {
            id: "batched-sync".into(),
            name: "批量源盘同步测试".into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join("unused.img"),
                size_mb: 4,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb4,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_path),
            l2_size_mb: 4,
            l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig {
                enabled: true,
                latency_secs: 60,
                mode: DeferWriteMode::Intelligent,
                ignore_busy: false,
                free_cache_on_written: true,
                flush_on_sleep: true,
                skip_flush_on_shutdown: false,
            },
            prefetch: PrefetchConfig::default(),
        };

        let engine = CacheEngine::new(cfg, Arc::clone(&backend) as Arc<dyn BlockBackend>).unwrap();
        // 写入 128 个不连续的 4 KiB 脏块（偶数块号 0, 2, 4, ..., 254）
        for idx in 0..128u64 {
            let bid = idx * 2;
            let byte = (idx as u8).wrapping_add(1);
            engine.write(bid * 4096, &vec![byte; 4096]).unwrap();
        }
        assert_eq!(engine.metrics_snapshot().l2_dirty_blocks, 128);

        backend.flush_calls.store(0, Ordering::SeqCst);
        engine.flush_all().unwrap();

        let syncs = backend.flush_calls.load(Ordering::SeqCst);
        assert_eq!(syncs, 1, "128 个不连续 4 KiB 脏块一次刷盘应合并为 1 次源盘同步，实际为 {syncs}");
        assert_eq!(engine.metrics_snapshot().l2_dirty_blocks, 0);

        let disk = backend.data.lock().unwrap();
        for idx in 0..128u64 {
            let start = (idx * 2 * 4096) as usize;
            let byte = (idx as u8).wrapping_add(1);
            assert!(disk[start..start + 4096].iter().all(|&b| b == byte));
        }
        drop(disk);

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_urgent_l2_flush_cannot_overtake_older_background_write() {
        use std::sync::mpsc;

        struct DelayedSource {
            disk: FileBlockBackend,
            started: mpsc::Sender<()>,
            resume: Mutex<mpsc::Receiver<()>>,
        }

        impl BlockBackend for DelayedSource {
            fn total_bytes(&self) -> u64 {
                self.disk.total_bytes()
            }

            fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                self.disk.read_at(offset, buf)
            }

            fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
                if offset == 0 && data.first() == Some(&0x11) {
                    self.started.send(()).unwrap();
                    self.resume.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                }
                self.disk.write_at(offset, data)
            }

            fn flush(&self) -> io::Result<()> {
                self.disk.flush()
            }
        }

        let dir = std::env::temp_dir().join(format!("turbocache-l2-write-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let disk_path = dir.join("disk.img");
        let (started, wait_started) = mpsc::channel();
        let (resume, wait_resume) = mpsc::channel();
        let backend = Arc::new(DelayedSource {
            disk: FileBlockBackend::open_or_create(&disk_path, 2, 0).unwrap(),
            started,
            resume: Mutex::new(wait_resume),
        });
        let cfg = CacheTaskConfig {
            id: "write-order".into(),
            name: "write-order".into(),
            target: TargetBackendConfig::FileImage {
                path: disk_path, size_mb: 2, simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb512,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(dir.join("l2.tcl2")),
            l2_size_mb: 1,
            l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig {
                enabled: true,
                latency_secs: 1,
                mode: DeferWriteMode::Native,
                ignore_busy: true,
                free_cache_on_written: true,
                ..DeferWriteConfig::default()
            },
            prefetch: PrefetchConfig::default(),
        };
        let engine = CacheEngine::new(cfg, backend.clone()).unwrap();
        let bs = BlockSize::Kb512.bytes();
        engine.write(0, &vec![0x11; bs]).unwrap();
        wait_started.recv_timeout(Duration::from_secs(4)).unwrap();
        engine.write(0, &vec![0x22; bs]).unwrap();

        // The first copy's slot is pinned and the second occupies the only
        // other slot. A third write must trigger urgent write-back.
        thread::scope(|scope| {
            let (done, wait_done) = mpsc::channel();
            let engine_ref = &engine;
            scope.spawn(move || {
                done.send(engine_ref.write(bs as u64, &vec![0x33; bs])).unwrap();
            });
            let early = wait_done.recv_timeout(Duration::from_millis(150));
            resume.send(()).unwrap();
            assert!(matches!(early, Err(mpsc::RecvTimeoutError::Timeout)));
            wait_done.recv_timeout(Duration::from_secs(4)).unwrap().unwrap();
        });
        engine.flush_all().unwrap();
        let mut actual = vec![0; bs];
        backend.read_at(0, &mut actual).unwrap();
        assert!(actual.iter().all(|&byte| byte == 0x22));
        assert_eq!(engine.metrics_snapshot().l2_dirty_bytes, 0);

        engine.shutdown().unwrap();
        drop(engine);
        drop(backend);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_l2_full_fallback_preserves_partial_block_dirty_bytes_and_syncs() {
        use std::sync::atomic::AtomicUsize;

        struct FailOnceThenCountBackend {
            data: Mutex<Vec<u8>>,
            fail_remaining: AtomicUsize,
            flush_calls: AtomicUsize,
        }

        impl BlockBackend for FailOnceThenCountBackend {
            fn total_bytes(&self) -> u64 {
                self.data.lock().unwrap().len() as u64
            }
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                let g = self.data.lock().unwrap();
                let start = offset as usize;
                buf.copy_from_slice(&g[start..start + buf.len()]);
                Ok(())
            }
            fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
                let cur = self.fail_remaining.load(Ordering::SeqCst);
                if cur > 0
                    && self
                        .fail_remaining
                        .compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    return Err(io::Error::new(io::ErrorKind::Other, "transient urgent flush error"));
                }
                let mut g = self.data.lock().unwrap();
                let start = offset as usize;
                g[start..start + data.len()].copy_from_slice(data);
                Ok(())
            }
            fn flush(&self) -> io::Result<()> {
                self.flush_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "turbocache-l2-fallback-rmw-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backend = Arc::new(FailOnceThenCountBackend {
            data: Mutex::new(vec![0u8; 1024 * 1024]),
            fail_remaining: AtomicUsize::new(0),
            flush_calls: AtomicUsize::new(0),
        });
        // 1 MiB L2 + 16 KiB 块 + 99% 读占比 -> max_write_slots = 1（只能容纳 1 个脏块）
        let cfg = CacheTaskConfig {
            id: "l2-fallback-rmw".into(),
            name: "L2 兜底直通保留半块脏数据测试".into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join("unused.img"),
                size_mb: 1,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(dir.join("l2.tcl2")),
            l2_size_mb: 1,
            l2_auto_size: false,
            l2_read_ratio_percent: Some(99),
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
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
        let engine = CacheEngine::new(cfg, Arc::clone(&backend) as Arc<dyn BlockBackend>).unwrap();

        // 先写满唯一的脏槽位（块 0 = 0xAA），此时源盘仍全零
        engine.write(0, &vec![0xAAu8; 16384]).unwrap();
        assert_eq!(engine.metrics_snapshot().l2_dirty_blocks, 1);

        // 让 urgent flush 遇到一次瞬时失败，从而确保块 0 在进入 L2 满载兜底直通分支时仍是脏块；
        // 然后执行跨块 0 后半段 + 块 1 前半段的 20 KiB 覆写（2 块 > max_write_slots=1，必进兜底分支）
        backend.fail_remaining.store(1, Ordering::SeqCst);
        backend.flush_calls.store(0, Ordering::SeqCst);
        engine.write(4096, &vec![0xBBu8; 20480]).unwrap();

        assert!(
            backend.flush_calls.load(Ordering::SeqCst) >= 1,
            "兜底直通在清理 L2 WAL 前必须先同步源盘"
        );
        assert_eq!(engine.metrics_snapshot().l2_dirty_blocks, 0);

        let disk = backend.data.lock().unwrap();
        assert_eq!(
            &disk[..4096],
            &vec![0xAAu8; 4096][..],
            "块 0 前 4 KiB 原有脏数据 0xAA 绝不能在兜底直通时丢失"
        );
        assert_eq!(&disk[4096..24576], &vec![0xBBu8; 20480][..]);
        drop(disk);

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_background_l2_flush_respects_source_write_gate() {
        use std::sync::atomic::AtomicUsize;

        struct WriteCountBackend {
            data: Mutex<Vec<u8>>,
            write_calls: AtomicUsize,
        }

        impl BlockBackend for WriteCountBackend {
            fn total_bytes(&self) -> u64 {
                self.data.lock().unwrap().len() as u64
            }
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                let g = self.data.lock().unwrap();
                let start = offset as usize;
                buf.copy_from_slice(&g[start..start + buf.len()]);
                Ok(())
            }
            fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
                self.write_calls.fetch_add(1, Ordering::SeqCst);
                let mut g = self.data.lock().unwrap();
                let start = offset as usize;
                g[start..start + data.len()].copy_from_slice(data);
                Ok(())
            }
            fn flush(&self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "turbocache-bg-l2-gate-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backend = Arc::new(WriteCountBackend {
            data: Mutex::new(vec![0u8; 2 * 1024 * 1024]),
            write_calls: AtomicUsize::new(0),
        });
        let cfg = CacheTaskConfig {
            id: "bg-l2-gate".into(),
            name: "后台L2闸门测试".into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join("unused.img"),
                size_mb: 2,
                simulated_hdd_latency_us: 0,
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
            adaptive_write_pacing: true,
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
            prefetch: PrefetchConfig::default(),
        };
        let engine = CacheEngine::new(cfg, Arc::clone(&backend) as Arc<dyn BlockBackend>).unwrap();

        // 持有 source_write 期间写入脏块：后台 L2 刷盘必须等待闸门释放，不得并发写源盘
        let gate = engine.source_write.write().unwrap();
        engine.write(0, &vec![0x77u8; 16384]).unwrap();
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            backend.write_calls.load(Ordering::SeqCst),
            0,
            "前台持有 source_write 时后台 L2 不得写源盘"
        );
        drop(gate);

        // 释放 source_write 后后台应在短时间内完成刷盘
        let mut flushed = false;
        for _ in 0..40 {
            if engine.metrics_snapshot().l2_dirty_blocks == 0 {
                flushed = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(flushed, "释放 source_write 后后台 L2 应正常刷盘");
        assert_eq!(&backend.data.lock().unwrap()[..16384], &vec![0x77u8; 16384][..]);

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_eviction_queue_dedup_and_trim_tail_and_no_trim_invalidation() {
        // 1. 验证 AdaptiveLruLfu 高频热读去重，不再无限膨胀
        let mut ev = crate::eviction::AdaptiveLruLfu::new(16);
        ev.insert(1, false);
        ev.insert(2, false);
        for _ in 0..5000 {
            ev.touch(1);
            ev.touch(2);
        }
        assert!(ev.len() == 2);

        // 2. 验证 trim 非对齐尾部保留未裁掉字节 & l2_trim_enabled=false 仍会失效干净块
        let dir = std::env::temp_dir().join(format!(
            "turbocache_core_trim_tail_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let disk_path = dir.join("disk.img");
        let l2_path = dir.join("l2.tcl2");
        let backend = Arc::new(FileBlockBackend::open_or_create(&disk_path, 2, 0).unwrap());
        let cfg = CacheTaskConfig {
            id: "trim-tail".into(),
            name: "TrimTail".into(),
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
            l2_storage_path: Some(l2_path.clone()),
            l2_size_mb: 2,
            l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: false,
            defer_write: DeferWriteConfig {
                enabled: true,
                latency_secs: 300,
                mode: DeferWriteMode::Native,
                ignore_busy: false,
                free_cache_on_written: false,
                flush_on_sleep: true,
                skip_flush_on_shutdown: false,
            },
            prefetch: PrefetchConfig::default(),
        };
        let engine = CacheEngine::new(cfg, backend as Arc<dyn BlockBackend>).unwrap();
        let payload = vec![0xABu8; 32768];
        engine.write(0, &payload).unwrap();
        // 裁剪 [0 .. 20480)：块 0 全丢，块 1 [0..4096) 置零，[4096..16384) 必须保留 0xAB
        engine.trim(0, 20480).unwrap();
        let mut check = vec![0u8; 16384];
        engine.read(16384, &mut check).unwrap();
        assert!(check[..4096].iter().all(|&b| b == 0), "尾块被裁剪前半段应置零");
        assert!(
            check[4096..].iter().all(|&b| b == 0xAB),
            "尾块未裁剪后半段不得丢失"
        );

        // 验证存在未刷 .dirty.wal 时 truncate_storage_file 拒绝截断
        let trunc_err = L2SsdCache::truncate_storage_file(&l2_path, 1_048_576).unwrap_err();
        assert_eq!(trunc_err.kind(), io::ErrorKind::WouldBlock);

        // 刷盘后即使 l2_trim_enabled=false，trim 也必须失效干净 L2 块
        engine.flush_all().unwrap();
        engine.trim(16384, 16384).unwrap();
        assert_eq!(engine.metrics_snapshot().l2_used_bytes, 0);

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_concurrent_write_to_other_region_does_not_block_cold_read_caching() {
        let dir = std::env::temp_dir().join(format!(
            "turbocache_striped_epoch_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let disk_path = dir.join("disk.img");
        let l2_path = dir.join("l2.tcl2");
        let backend = Arc::new(FileBlockBackend::open_or_create(&disk_path, 32, 0).unwrap());
        let cfg = CacheTaskConfig {
            id: "striped-epoch".into(),
            name: "striped-epoch".into(),
            target: TargetBackendConfig::FileImage {
                path: disk_path,
                size_mb: 32,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_path),
            l2_size_mb: 8,
            l2_auto_size: false,
            l2_read_ratio_percent: Some(100),
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig {
                enabled: false,
                ..DeferWriteConfig::default()
            },
            prefetch: PrefetchConfig::default(),
        };
        let engine = CacheEngine::new(cfg, backend).unwrap();

        // 模拟另一区域（offset = 0，块 0）存在活跃写入时，读取另一独立区域（offset = 8 MiB）仍可正常进入 L2 缓存！
        let _active_writer_other_region = WriteEpochGuard::enter_range(&engine.write_epochs, 0, 0);
        let mut buf = vec![0u8; 64 * 1024];
        engine.read(8 * 1024 * 1024, &mut buf).unwrap();
        drop(_active_writer_other_region);

        for _ in 0..100 {
            if engine.metrics_snapshot().l2_used_bytes >= 64 * 1024 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(
            engine.metrics_snapshot().l2_used_bytes,
            64 * 1024,
            "其他文件/区域的并发写入绝不能阻止本区域的冷读缓存进 L2"
        );

        engine.shutdown().unwrap();
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
