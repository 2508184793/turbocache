use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Instant;
use turbocache_core::{
    BlockBackend, BlockSize, CacheEngine, CacheStrategy, CacheTaskConfig, DeferWriteConfig,
    DeferWriteMode, FileBlockBackend, GatherInterval, PrefetchConfig, TargetBackendConfig,
};

#[cfg(windows)]
pub mod task;

#[derive(Debug, Clone, Deserialize)]
pub struct BenchmarkRequest {
    /// 保留字段以兼容旧版 API（已移除人工延迟，恒按真实磁盘 0 延迟执行）
    #[allow(dead_code)]
    pub simulated_hdd_latency_us: Option<u64>,
    /// 测试数据总量（MB），默认 32MB
    pub data_size_mb: Option<u64>,
    /// 块大小（KB），默认 16KB
    pub block_size_kb: Option<usize>,
    /// 延迟写入模式
    pub defer_write_mode: Option<DeferWriteMode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkMetricPair {
    #[serde(default)]
    pub category: String,
    pub name: String,
    pub unit: String,
    pub direct_value: f64,
    pub cached_value: f64,
    pub speedup_factor: f64,
    #[serde(default)]
    pub lower_is_better: bool,
}

impl BenchmarkMetricPair {
    fn new(name: &str, unit: &str, direct: f64, cached: f64) -> Self {
        Self::categorized("", name, unit, direct, cached)
    }

    pub(crate) fn categorized(
        category: &str,
        name: &str,
        unit: &str,
        direct: f64,
        cached: f64,
    ) -> Self {
        let round = |v: f64| (v * 100.0).round() / 100.0;
        Self {
            category: category.into(),
            name: name.into(),
            unit: unit.into(),
            direct_value: round(direct),
            cached_value: round(cached),
            speedup_factor: round(cached / direct.max(0.01)),
            lower_is_better: false,
        }
    }

    pub(crate) fn latency(category: &str, name: &str, direct_ms: f64, cached_ms: f64) -> Self {
        let mut metric = Self::categorized(category, name, "ms", direct_ms, cached_ms);
        metric.direct_value = (direct_ms * 1000.0).round() / 1000.0;
        metric.cached_value = (cached_ms * 1000.0).round() / 1000.0;
        metric.speedup_factor = (100.0 * direct_ms / cached_ms.max(1e-6)).round() / 100.0;
        metric.lower_is_better = true;
        metric
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub simulated_hdd_latency_us: u64,
    pub data_size_mb: u64,
    pub block_size_kb: usize,
    pub results: Vec<BenchmarkMetricPair>,
    pub cache_hit_rate_percent: f64,
    pub write_reduction_percent: f64,
    pub elapsed_total_ms: u64,
}

pub fn run_comparison_benchmark(req: BenchmarkRequest) -> Result<BenchmarkReport, String> {
    let start_all = Instant::now();
    let latency_us = 0u64;
    let data_size_mb = req.data_size_mb.unwrap_or(16).clamp(4, 128);
    let block_kb = req.block_size_kb.unwrap_or(16);
    let block_size = BlockSize::from_kb(block_kb).unwrap_or(BlockSize::Kb16);
    let bs = block_size.bytes();
    let mode = req.defer_write_mode.unwrap_or(DeferWriteMode::Intelligent);

    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let bench_dir = std::env::temp_dir().join(format!(
        "turbocache_bench_run_{}_{stamp:x}",
        std::process::id()
    ));
    std::fs::create_dir_all(&bench_dir).map_err(|e| e.to_string())?;
    let _dir_guard = TempDirGuard(bench_dir.clone());

    let disk_path = bench_dir.join("bench_disk.img");
    let l2_path = bench_dir.join("bench_l2.cache");

    let backend = Arc::new(
        FileBlockBackend::open_or_create(&disk_path, data_size_mb, latency_us)
            .map_err(|e| e.to_string())?,
    );

    let cfg = CacheTaskConfig {
        id: "bench-tmp".into(),
        name: "基准压测任务".into(),
        target: TargetBackendConfig::FileImage {
            path: disk_path.clone(),
            size_mb: data_size_mb,
            simulated_hdd_latency_us: latency_us,
        },
        block_size,
        strategy: CacheStrategy::ReadWrite,
        l1_size_mb: (data_size_mb * 2).max(32),
        l1_read_ratio_percent: None,
        l2_enabled: true,
        l2_storage_path: Some(l2_path),
        l2_size_mb: (data_size_mb * 2).max(32), l2_auto_size: false,
        l2_read_ratio_percent: Some(100),
        l2_gather_interval: GatherInterval::Instant,
        adaptive_write_pacing: true,
        l2_trim_enabled: true,
        defer_write: DeferWriteConfig {
            enabled: true,
            latency_secs: 30,
            mode,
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

    let engine = CacheEngine::new(cfg, backend.clone()).map_err(|e| e.to_string())?;

    // 预备数据缓冲区
    let seq_chunk = vec![0x5Au8; 64 * 1024]; // 64KB 顺序块
    let seq_iters = ((data_size_mb as usize * 1024 * 1024) / seq_chunk.len()).min(128);
    let seq_bytes = (seq_iters * seq_chunk.len()) as f64;

    let rand_ops = 400usize;
    let rand_4k = vec![0x3Cu8; 4096];
    let mut read_buf_64k = vec![0u8; 64 * 1024];
    let mut read_buf_4k = vec![0u8; 4096];
    let total_4k_blocks = ((data_size_mb * 1024 * 1024) / 4096).max(1);

    // 伪随机偏移序列（确定性，确保直通和缓存测同样位置）
    let mut offsets = Vec::with_capacity(rand_ops);
    let mut seed: u64 = 0x1234_5678_9ABC_DEF0;
    for _ in 0..rand_ops {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        // 80/20 热点分布：80% 落在前 15% 热点区域，贴近真实操作系统/游戏工作负载
        let idx = if (seed & 0xFF) < 204 {
            (seed >> 16) % (total_4k_blocks / 6).max(1)
        } else {
            (seed >> 16) % total_4k_blocks
        };
        offsets.push(idx * 4096);
    }

    // 1) 顺序写：直通 vs 缓存延迟写
    let t0 = Instant::now();
    for i in 0..seq_iters {
        backend
            .write_at((i * seq_chunk.len()) as u64, &seq_chunk)
            .map_err(|e| e.to_string())?;
    }
    let direct_seq_w_mbps = (seq_bytes / 1_048_576.0) / t0.elapsed().as_secs_f64().max(1e-6);

    let t1 = Instant::now();
    for i in 0..seq_iters {
        engine
            .write((i * seq_chunk.len()) as u64, &seq_chunk)
            .map_err(|e| e.to_string())?;
    }
    let cached_seq_w_mbps = (seq_bytes / 1_048_576.0) / t1.elapsed().as_secs_f64().max(1e-6);

    // 2) 顺序读：直通 vs 缓存热读
    let t2 = Instant::now();
    for i in 0..seq_iters {
        backend
            .read_at((i * seq_chunk.len()) as u64, &mut read_buf_64k)
            .map_err(|e| e.to_string())?;
    }
    let direct_seq_r_mbps = (seq_bytes / 1_048_576.0) / t2.elapsed().as_secs_f64().max(1e-6);

    let t3 = Instant::now();
    for i in 0..seq_iters {
        engine
            .read((i * seq_chunk.len()) as u64, &mut read_buf_64k)
            .map_err(|e| e.to_string())?;
    }
    let cached_seq_r_mbps = (seq_bytes / 1_048_576.0) / t3.elapsed().as_secs_f64().max(1e-6);

    // 3) 随机 4K 读 IOPS：直通 vs 缓存（先预热一轮再测热点读）
    let t4 = Instant::now();
    for &off in &offsets {
        backend
            .read_at(off, &mut read_buf_4k)
            .map_err(|e| e.to_string())?;
    }
    let direct_4k_r_iops = (rand_ops as f64) / t4.elapsed().as_secs_f64().max(1e-6);

    for &off in &offsets {
        let _ = engine.read(off, &mut read_buf_4k);
    }
    let t5 = Instant::now();
    for &off in &offsets {
        engine
            .read(off, &mut read_buf_4k)
            .map_err(|e| e.to_string())?;
    }
    let cached_4k_r_iops = (rand_ops as f64) / t5.elapsed().as_secs_f64().max(1e-6);

    // 4) 随机 4K 写 IOPS（含重复热点写合并）：直通 vs 缓存延迟写
    let t6 = Instant::now();
    for &off in &offsets {
        backend.write_at(off, &rand_4k).map_err(|e| e.to_string())?;
    }
    let direct_4k_w_iops = (rand_ops as f64) / t6.elapsed().as_secs_f64().max(1e-6);

    let t7 = Instant::now();
    for &off in &offsets {
        engine.write(off, &rand_4k).map_err(|e| e.to_string())?;
    }
    let cached_4k_w_iops = (rand_ops as f64) / t7.elapsed().as_secs_f64().max(1e-6);

    let snap = engine.metrics_snapshot();
    let _ = engine.shutdown();
    drop(engine);
    drop(backend);
    let _ = std::fs::remove_dir_all(&bench_dir);

    let pair = BenchmarkMetricPair::new;

    Ok(BenchmarkReport {
        simulated_hdd_latency_us: latency_us,
        data_size_mb,
        block_size_kb: bs / 1024,
        results: vec![
            pair("顺序读取 (Seq Read)", "MB/s", direct_seq_r_mbps, cached_seq_r_mbps),
            pair("顺序写入 (Seq Write)", "MB/s", direct_seq_w_mbps, cached_seq_w_mbps),
            pair("随机 4K 读取 (Rand 4K Read)", "IOPS", direct_4k_r_iops, cached_4k_r_iops),
            pair("随机 4K 写入 (Rand 4K Write)", "IOPS", direct_4k_w_iops, cached_4k_w_iops),
        ],
        cache_hit_rate_percent: snap.cache_hit_rate_percent,
        write_reduction_percent: snap.write_reduction_percent,
        elapsed_total_ms: start_all.elapsed().as_millis() as u64,
    })
}
