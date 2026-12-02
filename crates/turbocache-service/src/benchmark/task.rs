use super::BenchmarkMetricPair;
use crate::winfsp::ffi::SLOT_OFFSET_MASK;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use turbocache_core::CacheEngine;

const MIB: usize = 1024 * 1024;
const FILE_FLAG_NO_BUFFERING: u32 = 0x20000000;
const IO_BUFFER_ALIGNMENT: usize = 64 * 1024;
static NEXT_RUN: AtomicU64 = AtomicU64::new(0);

#[derive(Deserialize)]
pub struct TaskBenchmarkRequest {
    pub data_size_mb: u64,
    pub volume_letter: Option<String>,
}

#[derive(Serialize)]
pub struct TaskBenchmarkReport {
    data_size_mb: u64,
    direct_path: String,
    cached_path: String,
    unbuffered_reads: bool,
    results: Vec<BenchmarkMetricPair>,
    l1_read_bytes: u64,
    l2_read_bytes: u64,
    first_read_task_bytes: u64,
    first_read_origin_bytes: u64,
    first_read_readahead_bytes: u64,
    first_read_l2_bytes: u64,
    elapsed_total_ms: u64,
}

pub fn run(
    source: &Path,
    mount: &Path,
    engine: &CacheEngine,
    data_size_mb: u64,
    local_volume: bool,
) -> Result<TaskBenchmarkReport, String> {
    if data_size_mb == 0 {
        return Err("测试数据量必须为正整数".into());
    }
    // WinFsp packs the file offset and slot ID into one address. Keep the EOF
    // representable as well as the offsets of the reads and writes.
    let total_bytes = data_size_mb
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
    fs::create_dir(&scratch).map_err(|e| format!("在源路径创建测试目录失败：{e}"))?;

    let direct_file = scratch.join("source.bin");
    let cached_backing = scratch.join("cached.bin");
    let cached_file = mount.join(&name).join("cached.bin");
    let mut cached_opened = false;
    let result = (|| -> io::Result<_> {
        let mut seed_storage = vec![0x57; MIB + IO_BUFFER_ALIGNMENT];
        let seed = aligned_buffer(&mut seed_storage);
        let unbuffered_reads = local_volume || is_local_fixed_volume(source);
        for path in [&direct_file, &cached_backing] {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(read_flags(unbuffered_reads))
                .open(path)?;
            for _ in 0..data_size_mb {
                file.write_all(seed)?;
            }
            file.sync_all()?;
        }

        let offsets = random_offsets(total_bytes);
        let (direct_reads, direct_writes) = {
            let mut read_file = open_read(&direct_file, unbuffered_reads)?;
            let reads = measure_reads(&mut read_file, data_size_mb, &offsets, || ())?.0;
            drop(read_file);
            let mut write_file = OpenOptions::new().write(true).open(&direct_file)?;
            (
                reads,
                measure_writes(&mut write_file, data_size_mb, &offsets)?,
            )
        };
        let mut file = open_read(&cached_file, unbuffered_reads)?;
        cached_opened = true;
        let before = engine.metrics_snapshot();
        let (cached_reads, first) =
            measure_reads(&mut file, data_size_mb, &offsets, || engine.metrics_snapshot())?;
        let after = engine.metrics_snapshot();
        drop(file);
        let mut file = OpenOptions::new().write(true).open(&cached_file)?;
        let cached_writes = measure_writes(&mut file, data_size_mb, &offsets)?;
        let pair = BenchmarkMetricPair::new;
        Ok(TaskBenchmarkReport {
            data_size_mb,
            direct_path: source.display().to_string(),
            cached_path: mount.display().to_string(),
            unbuffered_reads,
            results: vec![
                pair("顺序首读", "MiB/s", direct_reads[0], cached_reads[0]),
                pair("顺序复读", "MiB/s", direct_reads[1], cached_reads[1]),
                pair("随机 4 KiB 读取", "IOPS", direct_reads[2], cached_reads[2]),
                pair("顺序写入（含刷盘调用）", "MiB/s", direct_writes[0], cached_writes[0]),
                pair("随机 4 KiB 写入（末尾刷盘）", "IOPS", direct_writes[1], cached_writes[1]),
            ],
            l1_read_bytes: after.l1_read_bytes.saturating_sub(before.l1_read_bytes),
            l2_read_bytes: after.l2_read_bytes.saturating_sub(before.l2_read_bytes),
            first_read_task_bytes: first.total_read_bytes.saturating_sub(before.total_read_bytes),
            first_read_origin_bytes: first.origin_read_bytes.saturating_sub(before.origin_read_bytes),
            first_read_readahead_bytes: first.readahead_origin_bytes.saturating_sub(before.readahead_origin_bytes),
            first_read_l2_bytes: first.l2_read_bytes.saturating_sub(before.l2_read_bytes),
            elapsed_total_ms: start.elapsed().as_millis() as u64,
        })
    })();

    // 已通过挂载卷打开的文件也通过挂载卷删除，让缓存层撤销对应的槽位。
    let cached_cleanup = remove_test_file(if cached_opened { &cached_file } else { &cached_backing });
    let direct_cleanup = remove_test_file(&direct_file);
    let dir_cleanup = fs::remove_dir(&scratch);

    let report = result.map_err(|e| format!("任务读写测试失败：{e}"));
    match cached_cleanup.and(direct_cleanup).and(dir_cleanup) {
        Ok(()) => report,
        Err(e) => {
            let detail = report.err().map(|error| format!("{error}。")).unwrap_or_default();
            Err(format!("{detail}测试目录清理失败，请检查 {}：{e}", scratch.display()))
        }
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
    if unbuffered { FILE_FLAG_NO_BUFFERING } else { 0 }
}

fn open_read(path: &Path, unbuffered: bool) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(read_flags(unbuffered)).open(path)
}

fn aligned_buffer(storage: &mut [u8]) -> &mut [u8] {
    // Align the address for unbuffered I/O. Both read sizes and offsets are
    // multiples of 4 KiB, the smallest request in this workload.
    let start = storage.as_ptr().align_offset(IO_BUFFER_ALIGNMENT);
    &mut storage[start..start + MIB]
}

fn remove_test_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn random_offsets(total_bytes: u64) -> Vec<u64> {
    let mut seed = 0x1234_5678_9abc_def0_u64;
    (0..400)
        .map(|_| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 16) % (total_bytes / 4096) * 4096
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
    let buf = aligned_buffer(&mut storage);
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
