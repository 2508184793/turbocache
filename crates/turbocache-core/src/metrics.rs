use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// 与 PrimoCache 一致的原子实时性能计数器
#[derive(Debug, Default)]
pub struct CacheMetrics {
    pub total_read_bytes: AtomicU64,
    pub cached_read_bytes: AtomicU64,
    pub l1_read_bytes: AtomicU64,
    pub l2_read_bytes: AtomicU64,
    pub origin_read_bytes: AtomicU64,
    pub readahead_origin_bytes: AtomicU64,
    pub read_ops: AtomicU64,
    pub read_hits: AtomicU64,

    pub total_write_bytes: AtomicU64,
    pub deferred_write_bytes: AtomicU64,
    /// 正常延迟刷回物理盘的字节数
    pub normal_flushed_bytes: AtomicU64,
    /// 写缓存满触发的紧急直通/刷盘字节数
    pub urgent_flushed_bytes: AtomicU64,
    /// 通过重复写合并/覆盖修剪掉的无效写入字节数
    pub trimmed_write_bytes: AtomicU64,
    pub write_ops: AtomicU64,

    pub l2_written_bytes: AtomicU64,
    pub prefetched_blocks: AtomicU64,
    pub readahead_blocks: AtomicU64,
    pub trim_discarded_blocks: AtomicU64,
    pub flush_error_count: AtomicU64,
    pub last_flush_error: Mutex<Option<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub total_read_bytes: u64,
    pub cached_read_bytes: u64,
    pub l1_read_bytes: u64,
    pub l2_read_bytes: u64,
    #[serde(default)]
    pub origin_read_bytes: u64,
    #[serde(default)]
    pub readahead_origin_bytes: u64,
    pub read_ops: u64,
    pub read_hits: u64,
    pub cache_hit_rate_percent: f64,

    pub total_write_bytes: u64,
    pub deferred_write_bytes: u64,
    pub normal_flushed_bytes: u64,
    pub urgent_flushed_bytes: u64,
    pub trimmed_write_bytes: u64,
    pub actual_disk_write_bytes: u64,
    pub write_reduction_percent: f64,
    pub write_ops: u64,

    pub l2_written_bytes: u64,
    pub prefetched_blocks: u64,
    #[serde(default)]
    pub readahead_blocks: u64,
    pub trim_discarded_blocks: u64,
    #[serde(default)]
    pub flush_error_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_flush_error: Option<String>,

    // 当前实时容量状态
    pub l1_capacity_bytes: u64,
    pub l1_used_bytes: u64,
    pub l1_free_bytes: u64,
    pub l1_dirty_bytes: u64,
    pub l1_dirty_blocks: usize,

    pub l2_capacity_bytes: u64,
    pub l2_used_bytes: u64,
    pub l2_free_bytes: u64,
    #[serde(default)]
    pub l2_dirty_bytes: u64,
    #[serde(default)]
    pub l2_dirty_blocks: usize,
    pub l2_pending_gather_blocks: usize,
    #[serde(default)]
    pub l2_pending_gather_bytes: u64,
    #[serde(default)]
    pub l2_gather_dropped_bytes: u64,
    #[serde(default)]
    pub l2_gather_failed_bytes: u64,
    #[serde(default)]
    pub l2_gather_hit_bytes: u64,
    #[serde(default)]
    pub l2_zero_fill_bytes: u64,
    #[serde(default)]
    pub l2_zero_hit_bytes: u64,
    #[serde(default)]
    pub l2_gather_mib_s: f64,

    pub paused: bool,
    pub system_idle: bool,
}

impl CacheMetrics {
    pub fn reset(&self) {
        self.total_read_bytes.store(0, Ordering::Relaxed);
        self.cached_read_bytes.store(0, Ordering::Relaxed);
        self.l1_read_bytes.store(0, Ordering::Relaxed);
        self.l2_read_bytes.store(0, Ordering::Relaxed);
        self.origin_read_bytes.store(0, Ordering::Relaxed);
        self.readahead_origin_bytes.store(0, Ordering::Relaxed);
        self.read_ops.store(0, Ordering::Relaxed);
        self.read_hits.store(0, Ordering::Relaxed);
        self.total_write_bytes.store(0, Ordering::Relaxed);
        self.deferred_write_bytes.store(0, Ordering::Relaxed);
        self.normal_flushed_bytes.store(0, Ordering::Relaxed);
        self.urgent_flushed_bytes.store(0, Ordering::Relaxed);
        self.trimmed_write_bytes.store(0, Ordering::Relaxed);
        self.write_ops.store(0, Ordering::Relaxed);
        self.l2_written_bytes.store(0, Ordering::Relaxed);
        self.prefetched_blocks.store(0, Ordering::Relaxed);
        self.readahead_blocks.store(0, Ordering::Relaxed);
        self.trim_discarded_blocks.store(0, Ordering::Relaxed);
        self.flush_error_count.store(0, Ordering::Relaxed);
        *self.last_flush_error.lock().unwrap() = None;
    }

    pub fn record_flush_error(&self, err: String) {
        let mut last = self.last_flush_error.lock().unwrap();
        self.flush_error_count.fetch_add(1, Ordering::Relaxed);
        *last = Some(err);
    }

    pub(crate) fn clear_matching_flush_error(&self, expected: &str) {
        let mut last = self.last_flush_error.lock().unwrap();
        if last.as_deref() == Some(expected) {
            self.flush_error_count.store(0, Ordering::Relaxed);
            *last = None;
        }
    }

    pub fn clear_flush_error(&self) {
        if self.flush_error_count.load(Ordering::Relaxed) > 0 {
            let mut last = self.last_flush_error.lock().unwrap();
            self.flush_error_count.store(0, Ordering::Relaxed);
            *last = None;
        }
    }

    pub fn snapshot(
        &self,
        l1_cap: u64,
        l1_used: u64,
        l1_dirty_bytes: u64,
        l1_dirty_blocks: usize,
        l2_cap: u64,
        l2_used: u64,
        l2_dirty_bytes: u64,
        l2_dirty_blocks: usize,
        l2_pending_gather: usize,
        paused: bool,
        system_idle: bool,
    ) -> MetricsSnapshot {
        let total_read = self.total_read_bytes.load(Ordering::Relaxed);
        let cached_read = self.cached_read_bytes.load(Ordering::Relaxed);
        let total_write = self.total_write_bytes.load(Ordering::Relaxed);
        let normal_flush = self.normal_flushed_bytes.load(Ordering::Relaxed);
        let urgent_flush = self.urgent_flushed_bytes.load(Ordering::Relaxed);
        let trimmed_write = self.trimmed_write_bytes.load(Ordering::Relaxed);
        let actual_disk_write = normal_flush + urgent_flush;

        let hit_rate = if total_read > 0 {
            (cached_read as f64 / total_read as f64 * 100.0).min(100.0)
        } else {
            0.0
        };

        let write_reduction = if total_write > 0 {
            (trimmed_write as f64 / total_write as f64 * 100.0).min(100.0)
        } else {
            0.0
        };

        MetricsSnapshot {
            total_read_bytes: total_read,
            cached_read_bytes: cached_read,
            l1_read_bytes: self.l1_read_bytes.load(Ordering::Relaxed),
            l2_read_bytes: self.l2_read_bytes.load(Ordering::Relaxed),
            origin_read_bytes: self.origin_read_bytes.load(Ordering::Relaxed),
            readahead_origin_bytes: self.readahead_origin_bytes.load(Ordering::Relaxed),
            read_ops: self.read_ops.load(Ordering::Relaxed),
            read_hits: self.read_hits.load(Ordering::Relaxed),
            cache_hit_rate_percent: (hit_rate * 100.0).round() / 100.0,

            total_write_bytes: total_write,
            deferred_write_bytes: self.deferred_write_bytes.load(Ordering::Relaxed),
            normal_flushed_bytes: normal_flush,
            urgent_flushed_bytes: urgent_flush,
            trimmed_write_bytes: trimmed_write,
            actual_disk_write_bytes: actual_disk_write,
            write_reduction_percent: (write_reduction * 100.0).round() / 100.0,
            write_ops: self.write_ops.load(Ordering::Relaxed),

            l2_written_bytes: self.l2_written_bytes.load(Ordering::Relaxed),
            prefetched_blocks: self.prefetched_blocks.load(Ordering::Relaxed),
            readahead_blocks: self.readahead_blocks.load(Ordering::Relaxed),
            trim_discarded_blocks: self.trim_discarded_blocks.load(Ordering::Relaxed),
            flush_error_count: self.flush_error_count.load(Ordering::Relaxed),
            last_flush_error: self.last_flush_error.lock().unwrap().clone(),

            l1_capacity_bytes: l1_cap,
            l1_used_bytes: l1_used,
            l1_free_bytes: l1_cap.saturating_sub(l1_used),
            l1_dirty_bytes,
            l1_dirty_blocks,

            l2_capacity_bytes: l2_cap,
            l2_used_bytes: l2_used,
            l2_free_bytes: l2_cap.saturating_sub(l2_used),
            l2_dirty_bytes,
            l2_dirty_blocks,
            l2_pending_gather_blocks: l2_pending_gather,

            paused,
            system_idle,
            ..Default::default()
        }
    }
}
