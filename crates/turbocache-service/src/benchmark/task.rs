use super::BenchmarkMetricPair;
use crate::winfsp::ffi::{query_path_free_space, SLOT_OFFSET_MASK};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Barrier;
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use turbocache_core::CacheEngine;

const MIB: usize = 1024 * 1024;
const SECTOR_ALIGNMENT: usize = 4 * 1024;
const DEFAULT_MULTI_FILE_KB: usize = 256; // 默认 256 KiB（64 × 256 KiB = 16 MiB，避免 4 MiB 落入硬盘硬件缓存）
const CONCURRENT_THREADS: usize = 4;
const FILE_FLAG_NO_BUFFERING: u32 = 0x20000000;
const IO_BUFFER_ALIGNMENT: usize = 64 * 1024;
static NEXT_RUN: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchmarkSuite {
    Full,
    ReadHeavy,
    Quick,
    MultiFile,
}

impl Default for BenchmarkSuite {
    fn default() -> Self {
        Self::Full
    }
}

impl BenchmarkSuite {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::ReadHeavy => "read_heavy",
            Self::Quick => "quick",
            Self::MultiFile => "multi_file",
        }
    }

    pub fn includes_single_file(self) -> bool {
        matches!(self, Self::Full | Self::ReadHeavy | Self::Quick)
    }

    pub fn includes_single_file_writes(self) -> bool {
        matches!(self, Self::Full | Self::Quick)
    }

    pub fn includes_concurrent_random_read(self) -> bool {
        matches!(self, Self::Full | Self::ReadHeavy)
    }

    pub fn includes_mixed_rw(self) -> bool {
        matches!(self, Self::Full)
    }

    pub fn includes_multi_file(self) -> bool {
        matches!(self, Self::Full | Self::ReadHeavy | Self::MultiFile)
    }

    pub fn includes_multi_file_writes(self) -> bool {
        matches!(self, Self::Full | Self::MultiFile)
    }
}

#[derive(Deserialize)]
pub struct TaskBenchmarkRequest {
    pub data_size_mb: u64,
    pub volume_letter: Option<String>,
    #[serde(default)]
    pub suite: BenchmarkSuite,
    #[serde(default)]
    pub multi_file_count: Option<usize>,
    #[serde(default)]
    pub multi_file_kb: Option<usize>,
    #[serde(default)]
    pub multi_file_random: bool,
}

#[derive(Debug, Serialize)]
pub struct TaskBenchmarkReport {
    pub suite: String,
    pub data_size_mb: u64,
    pub multi_file_count: usize,
    pub multi_file_kb: usize,
    pub multi_file_random: bool,
    pub multi_file_bytes: u64,
    pub direct_path: String,
    pub cached_path: String,
    pub unbuffered_reads: bool,
    pub defer_write_enabled: bool,
    pub l1_size_mb: u64,
    pub l2_size_mb: u64,
    pub expected_first_read_bytes: u64,
    pub results: Vec<BenchmarkMetricPair>,
    pub notes: Vec<String>,
    pub l1_read_bytes: u64,
    pub l2_read_bytes: u64,
    pub gather_read_bytes: u64,
    pub first_read_gather_bytes: u64,
    pub first_read_l1_bytes: u64,
    pub first_read_task_bytes: u64,
    pub first_read_origin_bytes: u64,
    pub first_read_readahead_bytes: u64,
    pub first_read_l2_bytes: u64,
    pub elapsed_total_ms: u64,
}

struct MultiFileLayout {
    count: usize,
    max_kb: usize,
    random: bool,
    sizes: Vec<usize>,
    total_bytes: u64,
}

impl MultiFileLayout {
    fn new(count: usize, size_kb: usize, random: bool) -> Result<Self, String> {
        if count == 0 || count > 65_536 {
            return Err("文件数量必须在 1 ~ 65536 之间".into());
        }
        // 固定大小与随机大小上限均严格对齐 4 KiB 扇区，避免 FILE_FLAG_NO_BUFFERING 报 ERROR_INVALID_PARAMETER
        let align_kb = SECTOR_ALIGNMENT / 1024;
        let max_kb = (size_kb.clamp(16, 4096) / align_kb * align_kb).max(align_kb);
        let max_bytes = max_kb * 1024;
        let sizes = if random {
            // Reuse a shuffled set of sizes with a different starting point per cycle.
            // Each full cycle has the same byte total, even for very large counts.
            let mut sizes: Vec<_> = (SECTOR_ALIGNMENT..=max_bytes)
                .step_by(SECTOR_ALIGNMENT)
                .collect();
            let mut seed = 0x7D33_4F20_19A6_5C8Bu64;
            for index in (1..sizes.len()).rev() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                sizes.swap(index, (seed % (index + 1) as u64) as usize);
            }
            sizes
        } else {
            vec![max_bytes]
        };
        let cycle_bytes: u64 = sizes.iter().map(|&size| size as u64).sum();
        let last_cycle = count / sizes.len();
        let start = Self::cycle_start(last_cycle, sizes.len());
        let remainder: u64 = (0..count % sizes.len())
            .map(|index| sizes[(start + index) % sizes.len()] as u64)
            .sum();
        let total_bytes = cycle_bytes
            .checked_mul(last_cycle as u64)
            .and_then(|bytes| bytes.checked_add(remainder))
            .ok_or("测试临时数据总量超出支持范围")?;
        Ok(Self {
            count,
            max_kb,
            random,
            sizes,
            total_bytes,
        })
    }

    fn file_bytes(&self, index: usize) -> usize {
        let length = self.sizes.len();
        let start = Self::cycle_start(index / length, length);
        self.sizes[(start + index % length) % length]
    }

    fn cycle_start(cycle: usize, length: usize) -> usize {
        let mut seed = cycle as u64;
        seed = (seed ^ (seed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        seed = (seed ^ (seed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((seed ^ (seed >> 31)) % length as u64) as usize
    }

    fn max_bytes(&self) -> usize {
        self.max_kb * 1024
    }

    fn description(&self) -> String {
        if self.random {
            format!("{} 个，随机 4–{} KiB", self.count, self.max_kb)
        } else {
            format!("{} × {} KiB", self.count, self.max_kb)
        }
    }
}

pub fn run(
    source: &Path,
    mount: &Path,
    engine: &CacheEngine,
    local_volume: bool,
    request: &TaskBenchmarkRequest,
) -> Result<TaskBenchmarkReport, String> {
    let suite = request.suite;
    let data_size_mb = request.data_size_mb;
    if suite.includes_single_file() && data_size_mb == 0 {
        return Err("测试数据量必须为正整数".into());
    }
    let effective_size_mb = if suite.includes_single_file() {
        data_size_mb
    } else {
        0
    };
    let multi = if suite.includes_multi_file() {
        Some(MultiFileLayout::new(
            request.multi_file_count.unwrap_or(64),
            request.multi_file_kb.unwrap_or(DEFAULT_MULTI_FILE_KB),
            request.multi_file_random,
        )?)
    } else {
        None
    };

    // WinFsp packs the file offset and slot ID into one address. Keep the EOF
    // representable as well as the offsets of the reads and writes.
    let total_bytes = effective_size_mb
        .checked_mul(MIB as u64)
        .filter(|&bytes| bytes <= SLOT_OFFSET_MASK)
        .ok_or("测试文件超过当前 WinFsp 缓存引擎可寻址的单文件大小（小于 1 TiB）")?;
    let multi_bytes = multi.as_ref().map_or(0, |layout| layout.total_bytes);
    let multi_copies = if suite.includes_multi_file_writes() { 4 } else { 2 };
    let required_bytes = multi_bytes
        .checked_mul(multi_copies)
        .and_then(|bytes| bytes.checked_add(total_bytes * 2))
        .ok_or("测试临时数据总量超出支持范围")?;
    if let Some((_, free)) = query_path_free_space(source) {
        if required_bytes > free {
            return Err(format!(
                "源路径剩余 {:.1} MiB，测试数据至少需要 {:.1} MiB",
                free as f64 / MIB as f64,
                required_bytes as f64 / MIB as f64,
            ));
        }
    }
    let start = Instant::now();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let run_id = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    let name = format!("TurboCache-benchmark-{}-{stamp:x}-{run_id}", std::process::id());
    struct ScratchGuard(Option<std::path::PathBuf>);
    impl Drop for ScratchGuard {
        fn drop(&mut self) {
            if let Some(dir) = self.0.take() {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }
    let scratch = source.join(&name);
    let mount_scratch = mount.join(&name);
    fs::create_dir(&scratch).map_err(|e| format!("在源路径创建测试目录失败：{e}"))?;
    let _scratch_guard = ScratchGuard(Some(scratch.clone()));

    let direct_file = scratch.join("source.bin");
    let cached_backing = scratch.join("cached.bin");
    let cached_file = mount_scratch.join("cached.bin");

    let direct_multi_r = scratch.join("direct_multi_r");
    let cached_multi_r_backing = scratch.join("cached_multi_r");
    let cached_multi_r_mount = mount_scratch.join("cached_multi_r");
    let direct_multi_w = scratch.join("direct_multi_w");
    let cached_multi_w_backing = scratch.join("cached_multi_w");
    let cached_multi_w_mount = mount_scratch.join("cached_multi_w");

    let mut cached_file_opened = false;
    let mut cached_multi_r_opened = false;
    let mut cached_multi_w_created = false;
    let mut direct_multi_r_count = 0;
    let mut cached_multi_r_count = 0;
    let mut direct_multi_w_count = 0;
    let mut cached_multi_w_count = 0;

    let cfg = engine.config();
    let defer_write_enabled = cfg.defer_write.enabled;
    let l1_size_mb = cfg.l1_size_mb;
    let l2_size_mb = if cfg.l2_enabled { cfg.l2_size_mb } else { 0 };

    let result = (|| -> io::Result<TaskBenchmarkReport> {
        let unbuffered_reads = local_volume || is_local_fixed_volume(source);
        let mut results = Vec::new();
        let before = engine.metrics_snapshot();
        let mut first_read_snapshot = before.clone();
        let mut first_read_start = before.clone();
        let mut expected_first_read_bytes = 0u64;

        if suite.includes_single_file() {
            expected_first_read_bytes = total_bytes;
            let mut seed_storage = vec![0x57; MIB + IO_BUFFER_ALIGNMENT];
            let seed = aligned_buffer(&mut seed_storage, MIB);
            for path in [&direct_file, &cached_backing] {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .custom_flags(read_flags(unbuffered_reads))
                    .open(path)?;
                for _ in 0..effective_size_mb {
                    file.write_all(seed)?;
                }
                file.sync_all()?;
            }

            let offsets = random_offsets(total_bytes, 400);
            let direct_reads = {
                let mut read_file = open_read(&direct_file, unbuffered_reads)?;
                measure_reads(&mut read_file, effective_size_mb, &offsets, || ())?.0
            };
            let direct_conc_rand_r = if suite.includes_concurrent_random_read() {
                Some(measure_concurrent_random_reads(
                    &direct_file,
                    unbuffered_reads,
                    &offsets,
                    CONCURRENT_THREADS,
                )?)
            } else {
                None
            };
            let direct_mixed_rw = if suite.includes_mixed_rw() {
                Some(measure_mixed_rw(&direct_file, &offsets, unbuffered_reads)?)
            } else {
                None
            };
            let direct_writes = if suite.includes_single_file_writes() {
                let mut write_file = OpenOptions::new().write(true).open(&direct_file)?;
                Some(measure_writes(&mut write_file, effective_size_mb, &offsets)?)
            } else {
                None
            };

            let (cached_reads, first) = {
                let mut file = open_read(&cached_file, unbuffered_reads)?;
                cached_file_opened = true;
                first_read_start = engine.metrics_snapshot();
                measure_reads(&mut file, effective_size_mb, &offsets, || {
                    engine.metrics_snapshot()
                })?
            };
            first_read_snapshot = first;

            let cached_conc_rand_r = if suite.includes_concurrent_random_read() {
                Some(measure_concurrent_random_reads(
                    &cached_file,
                    unbuffered_reads,
                    &offsets,
                    CONCURRENT_THREADS,
                )?)
            } else {
                None
            };
            let cached_mixed_rw = if suite.includes_mixed_rw() {
                Some(measure_mixed_rw(&cached_file, &offsets, unbuffered_reads)?)
            } else {
                None
            };
            let cached_writes = if suite.includes_single_file_writes() {
                let mut file = OpenOptions::new().write(true).open(&cached_file)?;
                Some(measure_writes(&mut file, effective_size_mb, &offsets)?)
            } else {
                None
            };

            results.push(BenchmarkMetricPair::categorized(
                "单文件",
                "顺序首读（冷读）",
                "MiB/s",
                direct_reads[0],
                cached_reads[0],
            ));
            results.push(BenchmarkMetricPair::categorized(
                "单文件",
                "顺序复读（热读）",
                "MiB/s",
                direct_reads[1],
                cached_reads[1],
            ));
            if suite != BenchmarkSuite::ReadHeavy {
                results.push(BenchmarkMetricPair::categorized(
                    "单文件",
                    "随机 4 KiB 读取",
                    "IOPS",
                    direct_reads[2],
                    cached_reads[2],
                ));
            }
            if let (Some(d_conc), Some(c_conc)) = (direct_conc_rand_r, cached_conc_rand_r) {
                results.push(BenchmarkMetricPair::categorized(
                    "并发混合",
                    "4 线程并发随机 4 KiB 读取",
                    "IOPS",
                    d_conc,
                    c_conc,
                ));
            }
            if let (Some(d_mix), Some(c_mix)) = (direct_mixed_rw, cached_mixed_rw) {
                results.push(BenchmarkMetricPair::categorized(
                    "并发混合",
                    "混合随机 4 KiB（70读/30写）",
                    "IOPS",
                    d_mix,
                    c_mix,
                ));
            }
            if let (Some(dw), Some(cw)) = (direct_writes, cached_writes) {
                results.push(BenchmarkMetricPair::categorized(
                    "单文件",
                    "顺序写入（含刷盘调用）",
                    "MiB/s",
                    dw[0],
                    cw[0],
                ));
                results.push(BenchmarkMetricPair::categorized(
                    "单文件",
                    "随机 4 KiB 写入（末尾刷盘）",
                    "IOPS",
                    dw[1],
                    cw[1],
                ));
            }
        }

        if let Some(layout) = &multi {
            let file_count = layout.count;
            if !suite.includes_single_file() {
                expected_first_read_bytes = layout.total_bytes;
            }
            fs::create_dir(&direct_multi_r)?;
            fs::create_dir(&cached_multi_r_backing)?;
            if suite.includes_multi_file_writes() {
                fs::create_dir(&direct_multi_w)?;
                fs::create_dir(&cached_multi_w_mount)?;
                cached_multi_w_created = true;
            }

            // 两条路径使用相同文件大小和顺序，预置过程直接访问源路径。
            let mut seed_storage = vec![0x6B; layout.max_bytes() + IO_BUFFER_ALIGNMENT];
            let seed = aligned_buffer(&mut seed_storage, layout.max_bytes());
            for (dir, created) in [
                (&direct_multi_r, &mut direct_multi_r_count),
                (&cached_multi_r_backing, &mut cached_multi_r_count),
            ] {
                for idx in 0..file_count {
                    let path = dir.join(small_file_name(idx));
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .custom_flags(read_flags(unbuffered_reads))
                        .open(&path)?;
                    *created += 1;
                    file.write_all(&seed[..layout.file_bytes(idx)])?;
                    if idx + 1 == file_count {
                        file.sync_all()?;
                    }
                }
            }

            let direct_first = measure_multi_file_reads(
                &direct_multi_r,
                layout,
                unbuffered_reads,
            )?;
            let direct_repeat = measure_multi_file_reads(
                &direct_multi_r,
                layout,
                unbuffered_reads,
            )?;
            let direct_conc_mbps = measure_multi_file_concurrent_reads(
                &direct_multi_r,
                layout,
                unbuffered_reads,
                CONCURRENT_THREADS,
            )?;
            let direct_metadata = measure_directory_listing(&direct_multi_r, file_count)?;
            let direct_open = measure_file_opens(&direct_multi_r, file_count, unbuffered_reads)?;
            let direct_write_fps = if suite.includes_multi_file_writes() {
                Some(measure_multi_file_writes(
                    &direct_multi_w,
                    layout,
                    &mut direct_multi_w_count,
                )?)
            } else {
                None
            };

            cached_multi_r_opened = true;
            if !suite.includes_single_file() {
                first_read_start = engine.metrics_snapshot();
            }
            let cached_first = measure_multi_file_reads(
                &cached_multi_r_mount,
                layout,
                unbuffered_reads,
            )?;
            if !suite.includes_single_file() {
                first_read_snapshot = engine.metrics_snapshot();
            }
            let cached_repeat = measure_multi_file_reads(
                &cached_multi_r_mount,
                layout,
                unbuffered_reads,
            )?;
            let cached_conc_mbps = measure_multi_file_concurrent_reads(
                &cached_multi_r_mount,
                layout,
                unbuffered_reads,
                CONCURRENT_THREADS,
            )?;
            let cached_metadata = measure_directory_listing(&cached_multi_r_mount, file_count)?;
            let cached_open = measure_file_opens(&cached_multi_r_mount, file_count, unbuffered_reads)?;
            let cached_write_fps = if suite.includes_multi_file_writes() {
                Some(measure_multi_file_writes(
                    &cached_multi_w_mount,
                    layout,
                    &mut cached_multi_w_count,
                )?)
            } else {
                None
            };

            let description = layout.description();
            results.push(BenchmarkMetricPair::categorized(
                "多文件",
                &format!("多文件首读（{description}）"),
                "文件/s",
                direct_first.files_per_sec,
                cached_first.files_per_sec,
            ));
            results.push(BenchmarkMetricPair::latency(
                "多文件", "小文件首读 P95（打开及读取）", direct_first.p95_ms, cached_first.p95_ms,
            ));
            results.push(BenchmarkMetricPair::categorized(
                "多文件",
                &format!("多文件复读（{description}）"),
                "文件/s",
                direct_repeat.files_per_sec,
                cached_repeat.files_per_sec,
            ));
            results.push(BenchmarkMetricPair::categorized(
                "多文件",
                &format!("4 线程并发多文件热读（{file_count} 文件）"),
                "MiB/s",
                direct_conc_mbps,
                cached_conc_mbps,
            ));
            results.push(BenchmarkMetricPair::categorized(
                "多文件", "目录枚举及文件信息", "文件/s", direct_metadata, cached_metadata,
            ));
            results.push(BenchmarkMetricPair::categorized(
                "多文件", "逐个打开并关闭（无数据读取）", "文件/s",
                direct_open, cached_open,
            ));
            if let (Some(dw), Some(cw)) = (direct_write_fps, cached_write_fps) {
                results.push(BenchmarkMetricPair::categorized(
                    "多文件",
                    "批量创建写入（末文件刷盘）",
                    "文件/s",
                    dw.files_per_sec,
                    cw.files_per_sec,
                ));
                results.push(BenchmarkMetricPair::latency(
                    "多文件", "创建写入 P95（逐文件，含关闭）", dw.p95_ms, cw.p95_ms,
                ));
            }
        }

        let after = engine.metrics_snapshot();
        let first_read_task_bytes = first_read_snapshot
            .total_read_bytes
            .saturating_sub(first_read_start.total_read_bytes);
        let first_read_origin_bytes = first_read_snapshot
            .origin_read_bytes
            .saturating_sub(first_read_start.origin_read_bytes);
        let first_read_readahead_bytes = first_read_snapshot
            .readahead_origin_bytes
            .saturating_sub(first_read_start.readahead_origin_bytes);
        let first_read_l2_bytes = first_read_snapshot
            .l2_read_bytes
            .saturating_sub(first_read_start.l2_read_bytes);

        // 自动诊断提示：帮助用户一眼看懂环境因素（Defender 扫描、直写模式、硬件缓存、L1=0）
        let mut notes = Vec::new();
        if expected_first_read_bytes > 0
            && first_read_task_bytes > expected_first_read_bytes.saturating_mul(115) / 100
        {
            notes.push(format!(
                "首读阶段记录了 {:.2} MiB 请求，测试文件为 {:.2} MiB。任务计数可能包含同盘其他程序的读取。",
                first_read_task_bytes as f64 / MIB as f64,
                expected_first_read_bytes as f64 / MIB as f64,
            ));
        }
        if !defer_write_enabled
            && (suite.includes_single_file_writes() || suite.includes_multi_file_writes())
        {
            notes.push(
                "当前任务使用直写。批量创建的耗时包含 WinFsp 转发、源文件创建、写入和末文件刷盘。".into(),
            );
        }
        if l1_size_mb == 0 && l2_size_mb > 0 && multi.as_ref().is_some_and(|l| l.max_kb <= 64) {
            notes.push(
                "当前任务仅启用 L2，且每个测试文件不超过 64 KiB。打开及关闭文件的开销占比较高。".into(),
            );
        }
        if multi.is_some() && multi_bytes <= 8 * MIB as u64 {
            let total_mib = multi_bytes as f64 / MIB as f64;
            notes.push(format!(
                "本次多文件数据总量仅 {total_mib:.1} MiB，易全部命中移动硬盘自带硬件缓存；建议调大文件数或单文件大小（256~512 KiB）以更真实反映磁盘与缓存差距。"
            ));
        }

        Ok(TaskBenchmarkReport {
            suite: suite.as_str().to_string(),
            data_size_mb: if suite.includes_single_file() {
                effective_size_mb
            } else {
                multi_bytes.div_ceil(MIB as u64)
            },
            multi_file_count: multi.as_ref().map_or(0, |layout| layout.count),
            multi_file_kb: multi.as_ref().map_or(0, |layout| layout.max_kb),
            multi_file_random: multi.as_ref().is_some_and(|layout| layout.random),
            multi_file_bytes: multi_bytes,
            direct_path: source.display().to_string(),
            cached_path: mount.display().to_string(),
            unbuffered_reads,
            defer_write_enabled,
            l1_size_mb,
            l2_size_mb,
            expected_first_read_bytes,
            results,
            notes,
            l1_read_bytes: after.l1_read_bytes.saturating_sub(before.l1_read_bytes),
            l2_read_bytes: after.l2_read_bytes.saturating_sub(before.l2_read_bytes),
            gather_read_bytes: after.l2_gather_hit_bytes.saturating_sub(before.l2_gather_hit_bytes),
            first_read_gather_bytes: first_read_snapshot.l2_gather_hit_bytes
                .saturating_sub(first_read_start.l2_gather_hit_bytes),
            first_read_l1_bytes: first_read_snapshot.l1_read_bytes
                .saturating_sub(first_read_start.l1_read_bytes),
            first_read_task_bytes,
            first_read_origin_bytes,
            first_read_readahead_bytes,
            first_read_l2_bytes,
            elapsed_total_ms: start.elapsed().as_millis() as u64,
        })
    })();

    // 已通过挂载卷打开/创建的文件也必须通过挂载卷删除，让缓存层彻底撤销对应槽位。
    let mut cleanup_res: io::Result<()> = Ok(());
    if suite.includes_single_file() {
        cleanup_res = cleanup_res.and(remove_test_file(if cached_file_opened {
            &cached_file
        } else {
            &cached_backing
        }));
        cleanup_res = cleanup_res.and(remove_test_file(&direct_file));
    }
    if suite.includes_multi_file() {
        cleanup_res = cleanup_res.and(cleanup_multi_dir(
            if cached_multi_r_opened {
                &cached_multi_r_mount
            } else {
                &cached_multi_r_backing
            },
            cached_multi_r_count,
        ));
        if suite.includes_multi_file_writes() {
            cleanup_res = cleanup_res.and(cleanup_multi_dir(
                if cached_multi_w_created {
                    &cached_multi_w_mount
                } else {
                    &cached_multi_w_backing
                },
                cached_multi_w_count,
            ));
            cleanup_res = cleanup_res.and(cleanup_multi_dir(&direct_multi_w, direct_multi_w_count));
        }
        cleanup_res = cleanup_res.and(cleanup_multi_dir(&direct_multi_r, direct_multi_r_count));
    }
    cleanup_res = cleanup_res.and(remove_dir_if_exists(&scratch));

    let report = result.map_err(|e| format!("任务读写测试失败：{e}"));
    match cleanup_res {
        Ok(()) => report,
        Err(e) => {
            let detail = report
                .err()
                .map(|error| format!("{error}。"))
                .unwrap_or_default();
            Err(format!(
                "{detail}测试目录清理失败，请检查 {}：{e}",
                scratch.display()
            ))
        }
    }
}

fn small_file_name(idx: usize) -> String {
    format!("f_{idx:04}.bin")
}

fn cleanup_multi_dir(dir: &Path, count: usize) -> io::Result<()> {
    let mut cleanup = Ok(());
    for idx in 0..count {
        cleanup = cleanup.and(remove_test_file(&dir.join(small_file_name(idx))));
    }
    cleanup.and(remove_dir_if_exists(dir))
}

fn remove_dir_if_exists(dir: &Path) -> io::Result<()> {
    match fs::remove_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn is_local_fixed_volume(path: &Path) -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetVolumePathNameW(path: *const u16, root: *mut u16, size: u32) -> i32;
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = vec![0u16; 32768];
    const DRIVE_FIXED: u32 = 3;
    unsafe {
        GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
            && GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED
    }
}

fn read_flags(unbuffered: bool) -> u32 {
    if unbuffered {
        FILE_FLAG_NO_BUFFERING
    } else {
        0
    }
}

fn open_read(path: &Path, unbuffered: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(read_flags(unbuffered))
        .open(path)
}

fn aligned_buffer(storage: &mut [u8], len: usize) -> &mut [u8] {
    // Align the address for unbuffered I/O. Both read sizes and offsets are
    // multiples of 4 KiB, the smallest request in this workload.
    let start = storage.as_ptr().align_offset(IO_BUFFER_ALIGNMENT);
    &mut storage[start..start + len]
}

fn remove_test_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn random_offsets(total_bytes: u64, count: usize) -> Vec<u64> {
    let mut seed = 0x1234_5678_9abc_def0_u64;
    let blocks = (total_bytes / 4096).max(1);
    (0..count)
        .map(|_| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 16) % blocks) * 4096
        })
        .collect()
}

fn measure_reads<T>(
    file: &mut File,
    size_mb: u64,
    offsets: &[u64],
    after_first: impl FnOnce() -> T,
) -> io::Result<([f64; 3], T)> {
    let mut storage = vec![0; MIB + IO_BUFFER_ALIGNMENT];
    let buf = aligned_buffer(&mut storage, MIB);
    let mut sequential = || -> io::Result<f64> {
        file.rewind()?;
        let start = Instant::now();
        for _ in 0..size_mb {
            file.read_exact(buf)?;
        }
        Ok(size_mb as f64 / start.elapsed().as_secs_f64().max(1e-6))
    };
    let first = sequential()?;
    let first_stats = after_first();
    let second = sequential()?;
    let start = Instant::now();
    for &offset in offsets {
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut buf[..4096])?;
    }
    let random = offsets.len() as f64 / start.elapsed().as_secs_f64().max(1e-6);
    Ok(([first, second, random], first_stats))
}

fn measure_concurrent_random_reads(
    path: &Path,
    unbuffered: bool,
    offsets: &[u64],
    threads: usize,
) -> io::Result<f64> {
    if offsets.is_empty() {
        return Ok(0.0);
    }
    let threads = threads.max(1).min(offsets.len());
    let chunks = offsets.chunks(offsets.len().div_ceil(threads));
    let files = (0..chunks.len())
        .map(|_| open_read(path, unbuffered))
        .collect::<io::Result<Vec<_>>>()?;
    let ready = Barrier::new(chunks.len() + 1);
    let start_gate = Barrier::new(chunks.len() + 1);
    let result: io::Result<Instant> = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(chunks.len());
        for (chunk, mut f) in chunks.zip(files) {
            let ready = &ready;
            let start_gate = &start_gate;
            handles.push(scope.spawn(move || -> io::Result<()> {
                let mut storage = vec![0u8; 4096 + IO_BUFFER_ALIGNMENT];
                let buf = aligned_buffer(&mut storage, 4096);
                ready.wait();
                start_gate.wait();
                for &offset in chunk {
                    f.seek(SeekFrom::Start(offset))?;
                    f.read_exact(buf)?;
                }
                Ok(())
            }));
        }
        ready.wait();
        let start = Instant::now();
        start_gate.wait();
        for h in handles {
            h.join()
                .map_err(|_| io::Error::new(io::ErrorKind::Other, "并发读测试线程异常退出"))??;
        }
        Ok(start)
    });
    let start = result?;
    Ok(offsets.len() as f64 / start.elapsed().as_secs_f64().max(1e-6))
}

fn measure_mixed_rw(path: &Path, offsets: &[u64], unbuffered: bool) -> io::Result<f64> {
    let mut file = OpenOptions::new().read(true).write(true)
        .custom_flags(read_flags(unbuffered)).open(path)?;
    let mut reads = vec![0u8; 4096 + IO_BUFFER_ALIGNMENT];
    let mut writes = vec![0x4Du8; 4096 + IO_BUFFER_ALIGNMENT];
    let rbuf = aligned_buffer(&mut reads, 4096);
    let wbuf = aligned_buffer(&mut writes, 4096);
    let start = Instant::now();
    for (idx, &offset) in offsets.iter().enumerate() {
        file.seek(SeekFrom::Start(offset))?;
        if idx % 10 < 7 {
            file.read_exact(rbuf)?;
        } else {
            file.write_all(wbuf)?;
        }
    }
    file.sync_all()?;
    Ok(offsets.len() as f64 / start.elapsed().as_secs_f64().max(1e-6))
}

fn measure_writes(file: &mut File, size_mb: u64, offsets: &[u64]) -> io::Result<[f64; 2]> {
    let buf = vec![0x3c; MIB];
    file.rewind()?;
    let start = Instant::now();
    for _ in 0..size_mb {
        file.write_all(&buf)?;
    }
    file.sync_all()?;
    let seq = size_mb as f64 / start.elapsed().as_secs_f64().max(1e-6);
    let start = Instant::now();
    for &offset in offsets {
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&buf[..4096])?;
    }
    file.sync_all()?;
    Ok([seq, offsets.len() as f64 / start.elapsed().as_secs_f64().max(1e-6)])
}

struct FileTimings {
    files_per_sec: f64,
    p95_ms: f64,
}

impl FileTimings {
    fn from_samples(start: Instant, mut samples: Vec<f64>) -> Self {
        let files_per_sec = samples.len() as f64 / start.elapsed().as_secs_f64().max(1e-6);
        samples.sort_unstable_by(f64::total_cmp);
        let rank = samples.len() - samples.len() / 20;
        Self { files_per_sec, p95_ms: samples[rank - 1] }
    }
}

fn measure_directory_listing(dir: &Path, expected: usize) -> io::Result<f64> {
    let start = Instant::now();
    let mut files = 0;
    for entry in fs::read_dir(dir)? {
        if entry?.metadata()?.is_file() {
            files += 1;
        }
    }
    if files != expected {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "目录枚举返回的文件数量与测试配置不符"));
    }
    Ok(files as f64 / start.elapsed().as_secs_f64().max(1e-6))
}

fn measure_file_opens(dir: &Path, count: usize, unbuffered: bool) -> io::Result<f64> {
    let start = Instant::now();
    for idx in 0..count {
        drop(open_read(&dir.join(small_file_name(idx)), unbuffered)?);
    }
    Ok(count as f64 / start.elapsed().as_secs_f64().max(1e-6))
}

fn measure_multi_file_reads(
    dir: &Path,
    layout: &MultiFileLayout,
    unbuffered: bool,
) -> io::Result<FileTimings> {
    let file_bytes = layout.max_bytes();
    let mut storage = vec![0u8; file_bytes + IO_BUFFER_ALIGNMENT];
    let buf = aligned_buffer(&mut storage, file_bytes);
    let mut samples = Vec::new();
    samples.try_reserve_exact(layout.count)
        .map_err(|_| io::Error::other("内存不足，无法保存本次文件耗时样本"))?;
    let start = Instant::now();
    for idx in 0..layout.count {
        let begin = Instant::now();
        let mut f = open_read(&dir.join(small_file_name(idx)), unbuffered)?;
        f.read_exact(&mut buf[..layout.file_bytes(idx)])?;
        drop(f);
        samples.push(begin.elapsed().as_secs_f64() * 1000.0);
    }
    Ok(FileTimings::from_samples(start, samples))
}

fn measure_multi_file_concurrent_reads(
    dir: &Path,
    layout: &MultiFileLayout,
    unbuffered: bool,
    threads: usize,
) -> io::Result<f64> {
    let threads = threads.max(1);
    let count = layout.count;
    let file_bytes = layout.max_bytes();
    let ready = Barrier::new(threads + 1);
    let start_gate = Barrier::new(threads + 1);
    let total_bytes = threads as f64 * layout.total_bytes as f64;
    let start: Instant = thread::scope(|scope| -> io::Result<Instant> {
        let mut handles = Vec::with_capacity(threads);
        let stride = (count / threads).max(1);
        for tid in 0..threads {
            let ready = &ready;
            let start_gate = &start_gate;
            handles.push(scope.spawn(move || -> io::Result<()> {
                let mut storage = vec![0u8; file_bytes + IO_BUFFER_ALIGNMENT];
                let buf = aligned_buffer(&mut storage, file_bytes);
                let start_idx = (tid * stride) % count;
                ready.wait();
                start_gate.wait();
                for idx in (start_idx..count).chain(0..start_idx) {
                    let mut f = open_read(&dir.join(small_file_name(idx)), unbuffered)?;
                    f.read_exact(&mut buf[..layout.file_bytes(idx)])?;
                }
                Ok(())
            }));
        }
        ready.wait();
        let t0 = Instant::now();
        start_gate.wait();
        for h in handles {
            h.join()
                .map_err(|_| io::Error::new(io::ErrorKind::Other, "并发多文件读线程异常退出"))??;
        }
        Ok(t0)
    })?;
    Ok((total_bytes / MIB as f64) / start.elapsed().as_secs_f64().max(1e-6))
}

fn measure_multi_file_writes(
    dir: &Path,
    layout: &MultiFileLayout,
    created: &mut usize,
) -> io::Result<FileTimings> {
    let payload = vec![0xA5u8; layout.max_bytes()];
    let mut samples = Vec::new();
    samples.try_reserve_exact(layout.count)
        .map_err(|_| io::Error::other("内存不足，无法保存本次文件耗时样本"))?;
    let start = Instant::now();
    for idx in 0..layout.count {
        let begin = Instant::now();
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(small_file_name(idx)))?;
        *created += 1;
        f.write_all(&payload[..layout.file_bytes(idx)])?;
        let mut sync_time = std::time::Duration::ZERO;
        if idx + 1 == layout.count {
            let sync_start = Instant::now();
            f.sync_all()?;
            sync_time = sync_start.elapsed();
        }
        drop(f);
        samples.push(begin.elapsed().saturating_sub(sync_time).as_secs_f64() * 1000.0);
    }
    Ok(FileTimings::from_samples(start, samples))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use turbocache_core::{
        BlockBackend, BlockSize, CacheStrategy, CacheTaskConfig, DeferWriteConfig,
        FileBlockBackend, GatherInterval, PrefetchConfig, TargetBackendConfig,
    };

    #[test]
    fn benchmark_suites_cover_single_concurrent_and_multi_file_and_clean_up() {
        let dir = std::env::temp_dir().join(format!(
            "turbocache-task-bench-suite-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let source = dir.join("source");
        fs::create_dir_all(&source).unwrap();
        let img = dir.join("dummy.img");
        let backend = Arc::new(FileBlockBackend::open_or_create(&img, 1, 0).unwrap());
        let cfg = CacheTaskConfig {
            id: "bench-suite".into(),
            name: "跑分套件测试".into(),
            target: TargetBackendConfig::FileImage {
                path: img,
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
            l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        };
        let engine = CacheEngine::new(cfg, backend as Arc<dyn BlockBackend>).unwrap();
        let run_suite = |suite, data_size_mb, multi_file_count, multi_file_kb, multi_file_random| {
            run(
                &source,
                &source,
                &engine,
                true,
                &TaskBenchmarkRequest {
                    suite,
                    data_size_mb,
                    volume_letter: None,
                    multi_file_count,
                    multi_file_kb,
                    multi_file_random,
                },
            )
            .unwrap()
        };

        // 全面套件覆盖数据吞吐、延迟、并发和目录操作。
        let full = run_suite(BenchmarkSuite::Full, 2, Some(16), Some(128), false);
        assert_eq!(full.suite, "full");
        assert_eq!(full.multi_file_count, 16);
        assert_eq!(full.multi_file_kb, 128);
        assert_eq!(full.results.len(), 15);
        assert_eq!(full.results.iter().filter(|r| r.lower_is_better).count(), 2);
        assert!(full.results.iter().any(|r| r.category == "多文件"));
        assert!(full.results.iter().any(|r| r.category == "并发混合"));
        assert!(full.results.iter().filter(|r| !r.lower_is_better)
            .all(|r| r.direct_value > 0.0 && r.cached_value > 0.0));
        assert!(full.notes.iter().any(|n| n.contains("直写")));
        assert_eq!(fs::read_dir(&source).unwrap().count(), 0, "跑分结束后必须彻底清理临时目录");

        // 游戏与素材加载包含目录操作，但没有写入测试。
        let read_heavy = run_suite(BenchmarkSuite::ReadHeavy, 2, Some(16), Some(64), false);
        assert_eq!(read_heavy.suite, "read_heavy");
        assert_eq!(read_heavy.results.len(), 9);
        assert_eq!(fs::read_dir(&source).unwrap().count(), 0);

        // 多文件套件支持超过 256 个文件，并使用相同的随机大小进行读写。
        let layout = MultiFileLayout::new(300, 32, true).unwrap();
        let sizes: Vec<_> = (0..layout.count).map(|index| layout.file_bytes(index)).collect();
        assert_eq!(sizes.iter().copied().min(), Some(4 * 1024));
        assert_eq!(sizes.iter().copied().max(), Some(32 * 1024));
        assert_eq!(sizes.iter().sum::<usize>() as u64, layout.total_bytes);
        let multi = run_suite(BenchmarkSuite::MultiFile, 0, Some(300), Some(32), true);
        assert_eq!(multi.suite, "multi_file");
        assert_eq!(multi.multi_file_count, 300);
        assert_eq!(multi.multi_file_kb, 32);
        assert!(multi.multi_file_random);
        assert_eq!(multi.multi_file_bytes, layout.total_bytes);
        assert_eq!(multi.expected_first_read_bytes, layout.total_bytes);
        assert_eq!(multi.results.len(), 8);
        assert!(multi.results.iter().all(|r| r.category == "多文件"));
        assert_eq!(fs::read_dir(&source).unwrap().count(), 0);

        // 4. 快速单文件套件：5 项单文件
        let quick = run_suite(BenchmarkSuite::Quick, 2, None, None, false);
        assert_eq!(quick.suite, "quick");
        assert_eq!(quick.results.len(), 5);
        assert_eq!(fs::read_dir(&source).unwrap().count(), 0);

        engine.shutdown().unwrap();
        drop(engine);
        fs::remove_dir_all(&dir).unwrap();
    }
}
