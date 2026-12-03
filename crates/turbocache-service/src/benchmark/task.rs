use super::BenchmarkMetricPair;
use crate::winfsp::ffi::SLOT_OFFSET_MASK;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Barrier;
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use turbocache_core::CacheEngine;

const MIB: usize = 1024 * 1024;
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
}

#[derive(Debug, Serialize)]
pub struct TaskBenchmarkReport {
    pub suite: String,
    pub data_size_mb: u64,
    pub multi_file_count: usize,
    pub multi_file_kb: usize,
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
    pub first_read_task_bytes: u64,
    pub first_read_origin_bytes: u64,
    pub first_read_readahead_bytes: u64,
    pub first_read_l2_bytes: u64,
    pub elapsed_total_ms: u64,
}

pub fn run(
    source: &Path,
    mount: &Path,
    engine: &CacheEngine,
    data_size_mb: u64,
    local_volume: bool,
    suite: BenchmarkSuite,
    multi_file_count: Option<usize>,
    multi_file_kb: Option<usize>,
) -> Result<TaskBenchmarkReport, String> {
    if suite.includes_single_file() && data_size_mb == 0 {
        return Err("测试数据量必须为正整数".into());
    }
    let effective_size_mb = data_size_mb.max(1);
    let file_count = if suite.includes_multi_file() {
        multi_file_count.unwrap_or(64).clamp(16, 256)
    } else {
        0
    };
    // 严格按 4 KiB 对齐，满足本地卷 FILE_FLAG_NO_BUFFERING 要求
    let small_file_kb = if suite.includes_multi_file() {
        let raw = multi_file_kb.unwrap_or(DEFAULT_MULTI_FILE_KB).clamp(16, 4096);
        ((raw + 3) / 4) * 4
    } else {
        0
    };
    let small_file_bytes = small_file_kb * 1024;

    // WinFsp packs the file offset and slot ID into one address. Keep the EOF
    // representable as well as the offsets of the reads and writes.
    let total_bytes = effective_size_mb
        .checked_mul(MIB as u64)
        .filter(|&bytes| bytes <= SLOT_OFFSET_MASK)
        .ok_or("测试文件超过当前 WinFsp 缓存引擎可寻址的单文件大小（小于 1 TiB）")?;
    let start = Instant::now();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let run_id = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    let name = format!("TurboCache-benchmark-{}-{stamp:x}-{run_id}", std::process::id());
    let scratch = source.join(&name);
    let mount_scratch = mount.join(&name);
    fs::create_dir(&scratch).map_err(|e| format!("在源路径创建测试目录失败：{e}"))?;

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

    let cfg = engine.config();
    let defer_write_enabled = cfg.defer_write.enabled;
    let l1_size_mb = cfg.l1_size_mb;
    let l2_size_mb = if cfg.l2_enabled { cfg.l2_size_mb } else { 0 };

    let result = (|| -> io::Result<TaskBenchmarkReport> {
        let unbuffered_reads = local_volume || is_local_fixed_volume(source);
        let mut results = Vec::new();
        let before = engine.metrics_snapshot();
        let mut first_read_snapshot = before.clone();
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
                Some(measure_mixed_rw(&direct_file, &offsets)?)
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
                Some(measure_mixed_rw(&cached_file, &offsets)?)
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

        if suite.includes_multi_file() {
            if !suite.includes_single_file() {
                expected_first_read_bytes = (file_count * small_file_bytes) as u64;
            }
            fs::create_dir(&direct_multi_r)?;
            fs::create_dir(&cached_multi_r_backing)?;
            if suite.includes_multi_file_writes() {
                fs::create_dir(&direct_multi_w)?;
                fs::create_dir(&cached_multi_w_mount)?;
                cached_multi_w_created = true;
            }

            // 预置两组完全冷态的多文件（small_file_kb KiB × file_count）
            let mut seed_storage = vec![0x6B; small_file_bytes + IO_BUFFER_ALIGNMENT];
            let seed = aligned_buffer(&mut seed_storage, small_file_bytes);
            for dir in [&direct_multi_r, &cached_multi_r_backing] {
                for idx in 0..file_count {
                    let path = dir.join(small_file_name(idx));
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .custom_flags(read_flags(unbuffered_reads))
                        .open(&path)?;
                    file.write_all(seed)?;
                    if idx + 1 == file_count {
                        file.sync_all()?;
                    }
                }
            }

            let direct_first = measure_multi_file_reads(
                &direct_multi_r,
                file_count,
                small_file_bytes,
                unbuffered_reads,
            )?;
            let direct_repeat = measure_multi_file_reads(
                &direct_multi_r,
                file_count,
                small_file_bytes,
                unbuffered_reads,
            )?;
            let direct_conc_mbps = measure_multi_file_concurrent_reads(
                &direct_multi_r,
                file_count,
                small_file_bytes,
                unbuffered_reads,
                CONCURRENT_THREADS,
            )?;
            let direct_metadata = measure_directory_listing(&direct_multi_r, file_count)?;
            let direct_open = measure_file_opens(&direct_multi_r, file_count, unbuffered_reads)?;
            let direct_write_fps = if suite.includes_multi_file_writes() {
                Some(measure_multi_file_writes(
                    &direct_multi_w,
                    file_count,
                    small_file_bytes,
                )?)
            } else {
                None
            };

            cached_multi_r_opened = true;
            let cached_first = measure_multi_file_reads(
                &cached_multi_r_mount,
                file_count,
                small_file_bytes,
                unbuffered_reads,
            )?;
            if !suite.includes_single_file() {
                first_read_snapshot = engine.metrics_snapshot();
            }
            let cached_repeat = measure_multi_file_reads(
                &cached_multi_r_mount,
                file_count,
                small_file_bytes,
                unbuffered_reads,
            )?;
            let cached_conc_mbps = measure_multi_file_concurrent_reads(
                &cached_multi_r_mount,
                file_count,
                small_file_bytes,
                unbuffered_reads,
                CONCURRENT_THREADS,
            )?;
            let cached_metadata = measure_directory_listing(&cached_multi_r_mount, file_count)?;
            let cached_open = measure_file_opens(&cached_multi_r_mount, file_count, unbuffered_reads)?;
            let cached_write_fps = if suite.includes_multi_file_writes() {
                Some(measure_multi_file_writes(
                    &cached_multi_w_mount,
                    file_count,
                    small_file_bytes,
                )?)
            } else {
                None
            };

            results.push(BenchmarkMetricPair::categorized(
                "多文件",
                &format!("多文件首读（{file_count} × {small_file_kb} KiB）"),
                "文件/s",
                direct_first.files_per_sec,
                cached_first.files_per_sec,
            ));
            results.push(BenchmarkMetricPair::latency(
                "多文件", "小文件首读 P95（打开及读取）", direct_first.p95_ms, cached_first.p95_ms,
            ));
            results.push(BenchmarkMetricPair::categorized(
                "多文件",
                &format!("多文件复读（{file_count} × {small_file_kb} KiB）"),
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
            .saturating_sub(before.total_read_bytes);
        let first_read_origin_bytes = first_read_snapshot
            .origin_read_bytes
            .saturating_sub(before.origin_read_bytes);
        let first_read_readahead_bytes = first_read_snapshot
            .readahead_origin_bytes
            .saturating_sub(before.readahead_origin_bytes);
        let first_read_l2_bytes = first_read_snapshot
            .l2_read_bytes
            .saturating_sub(before.l2_read_bytes);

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
        if l1_size_mb == 0 && l2_size_mb > 0 && suite.includes_multi_file() && small_file_kb <= 64 {
            notes.push(
                "当前任务仅启用 L2（L1 = 0 MiB）且单文件仅 64 KiB，每次打开/关闭转发开销占比较高；可尝试将多文件单大小调至 256~512 KiB，或分配少量 L1 内存以提升散文件热读。".into(),
            );
        }
        if suite.includes_multi_file() && (file_count * small_file_bytes) <= 8 * MIB {
            let total_mib = (file_count * small_file_bytes) as f64 / MIB as f64;
            notes.push(format!(
                "本次多文件数据总量仅 {total_mib:.1} MiB，易全部命中移动硬盘自带硬件缓存；建议调大文件数或单文件大小（256~512 KiB）以更真实反映磁盘与缓存差距。"
            ));
        }

        Ok(TaskBenchmarkReport {
            suite: suite.as_str().to_string(),
            data_size_mb: if suite.includes_single_file() {
                effective_size_mb
            } else {
                ((file_count * small_file_bytes) as u64).div_ceil(MIB as u64)
            },
            multi_file_count: file_count,
            multi_file_kb: small_file_kb,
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
            file_count,
        ));
        if suite.includes_multi_file_writes() {
            cleanup_res = cleanup_res.and(cleanup_multi_dir(
                if cached_multi_w_created {
                    &cached_multi_w_mount
                } else {
                    &cached_multi_w_backing
                },
                file_count,
            ));
            cleanup_res = cleanup_res.and(cleanup_multi_dir(&direct_multi_w, file_count));
        }
        cleanup_res = cleanup_res.and(cleanup_multi_dir(&direct_multi_r, file_count));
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

fn measure_mixed_rw(path: &Path, offsets: &[u64]) -> io::Result<f64> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut rbuf = vec![0u8; 4096];
    let wbuf = vec![0x4Du8; 4096];
    let start = Instant::now();
    for (idx, &offset) in offsets.iter().enumerate() {
        file.seek(SeekFrom::Start(offset))?;
        if idx % 10 < 7 {
            file.read_exact(&mut rbuf)?;
        } else {
            file.write_all(&wbuf)?;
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
        let rank = (samples.len() * 95).div_ceil(100);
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
    count: usize,
    file_bytes: usize,
    unbuffered: bool,
) -> io::Result<FileTimings> {
    let mut storage = vec![0u8; file_bytes + IO_BUFFER_ALIGNMENT];
    let buf = aligned_buffer(&mut storage, file_bytes);
    let mut samples = Vec::with_capacity(count);
    let start = Instant::now();
    for idx in 0..count {
        let begin = Instant::now();
        let mut f = open_read(&dir.join(small_file_name(idx)), unbuffered)?;
        f.read_exact(buf)?;
        drop(f);
        samples.push(begin.elapsed().as_secs_f64() * 1000.0);
    }
    Ok(FileTimings::from_samples(start, samples))
}

fn measure_multi_file_concurrent_reads(
    dir: &Path,
    count: usize,
    file_bytes: usize,
    unbuffered: bool,
    threads: usize,
) -> io::Result<f64> {
    let threads = threads.max(1);
    let paths: Vec<PathBuf> = (0..count).map(|i| dir.join(small_file_name(i))).collect();
    let ready = Barrier::new(threads + 1);
    let start_gate = Barrier::new(threads + 1);
    let total_bytes = (threads * count * file_bytes) as f64;
    let start: Instant = thread::scope(|scope| -> io::Result<Instant> {
        let mut handles = Vec::with_capacity(threads);
        let stride = (count / threads).max(1);
        for tid in 0..threads {
            let paths_ref = &paths;
            let ready = &ready;
            let start_gate = &start_gate;
            handles.push(scope.spawn(move || -> io::Result<()> {
                let mut storage = vec![0u8; file_bytes + IO_BUFFER_ALIGNMENT];
                let buf = aligned_buffer(&mut storage, file_bytes);
                let start_idx = (tid * stride) % paths_ref.len();
                ready.wait();
                start_gate.wait();
                for step in 0..paths_ref.len() {
                    let idx = (start_idx + step) % paths_ref.len();
                    let mut f = open_read(&paths_ref[idx], unbuffered)?;
                    f.read_exact(buf)?;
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

fn measure_multi_file_writes(dir: &Path, count: usize, file_bytes: usize) -> io::Result<FileTimings> {
    let payload = vec![0xA5u8; file_bytes];
    let mut samples = Vec::with_capacity(count);
    let start = Instant::now();
    for idx in 0..count {
        let begin = Instant::now();
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(small_file_name(idx)))?;
        f.write_all(&payload)?;
        let mut sync_time = std::time::Duration::ZERO;
        if idx + 1 == count {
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
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        };
        let engine = CacheEngine::new(cfg, backend as Arc<dyn BlockBackend>).unwrap();

        // 全面套件覆盖数据吞吐、延迟、并发和目录操作。
        let full = run(
            &source,
            &source,
            &engine,
            2,
            true,
            BenchmarkSuite::Full,
            Some(16),
            Some(128),
        )
        .unwrap();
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
        let read_heavy = run(
            &source,
            &source,
            &engine,
            2,
            true,
            BenchmarkSuite::ReadHeavy,
            Some(16),
            Some(64),
        )
        .unwrap();
        assert_eq!(read_heavy.suite, "read_heavy");
        assert_eq!(read_heavy.results.len(), 9);
        assert_eq!(fs::read_dir(&source).unwrap().count(), 0);

        // 多文件套件允许省略单文件大小。
        let multi = run(
            &source,
            &source,
            &engine,
            0,
            true,
            BenchmarkSuite::MultiFile,
            Some(16),
            Some(256),
        )
        .unwrap();
        assert_eq!(multi.suite, "multi_file");
        assert_eq!(multi.multi_file_kb, 256);
        assert_eq!(multi.results.len(), 8);
        assert!(multi.results.iter().all(|r| r.category == "多文件"));
        assert_eq!(fs::read_dir(&source).unwrap().count(), 0);

        // 4. 快速单文件套件：5 项单文件
        let quick = run(&source, &source, &engine, 2, true, BenchmarkSuite::Quick, None, None).unwrap();
        assert_eq!(quick.suite, "quick");
        assert_eq!(quick.results.len(), 5);
        assert_eq!(fs::read_dir(&source).unwrap().count(), 0);

        engine.shutdown().unwrap();
        drop(engine);
        fs::remove_dir_all(&dir).unwrap();
    }
}
