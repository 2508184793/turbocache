use super::BenchmarkMetricPair;
use crate::winfsp::ffi::SLOT_OFFSET_MASK;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use turbocache_core::CacheEngine;

const MIB: usize = 1024 * 1024;
static NEXT_RUN: AtomicU64 = AtomicU64::new(0);

#[derive(Deserialize)]
pub struct TaskBenchmarkRequest {
    pub data_size_mb: u64,
}

#[derive(Serialize)]
pub struct TaskBenchmarkReport {
    data_size_mb: u64,
    direct_path: String,
    cached_path: String,
    results: Vec<BenchmarkMetricPair>,
    l1_read_bytes: u64,
    l2_read_bytes: u64,
    elapsed_total_ms: u64,
}

pub fn run(
    source: &Path,
    mount: &Path,
    engine: &CacheEngine,
    data_size_mb: u64,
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
        let seed = vec![0x57; MIB];
        for path in [&direct_file, &cached_backing] {
            let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
            for _ in 0..data_size_mb {
                file.write_all(&seed)?;
            }
            file.sync_all()?;
        }

        let offsets = random_offsets(total_bytes);
        let (direct_reads, direct_writes) = {
            let mut file = OpenOptions::new().read(true).write(true).open(&direct_file)?;
            (
                measure_reads(&mut file, data_size_mb, &offsets)?,
                measure_writes(&mut file, data_size_mb, &offsets)?,
            )
        };
        let mut file = OpenOptions::new().read(true).write(true).open(&cached_file)?;
        cached_opened = true;
        let before = engine.metrics_snapshot();
        let cached_reads = measure_reads(&mut file, data_size_mb, &offsets)?;
        let after = engine.metrics_snapshot();
        let cached_writes = measure_writes(&mut file, data_size_mb, &offsets)?;
        let pair = BenchmarkMetricPair::new;
        Ok(TaskBenchmarkReport {
            data_size_mb,
            direct_path: source.display().to_string(),
            cached_path: mount.display().to_string(),
            results: vec![
                pair("顺序首读", "MiB/s", direct_reads[0], cached_reads[0]),
                pair("顺序复读", "MiB/s", direct_reads[1], cached_reads[1]),
                pair("随机 4 KiB 读取", "IOPS", direct_reads[2], cached_reads[2]),
                pair("顺序写入（含刷盘调用）", "MiB/s", direct_writes[0], cached_writes[0]),
                pair("随机 4 KiB 写入（末尾刷盘）", "IOPS", direct_writes[1], cached_writes[1]),
            ],
            l1_read_bytes: after.l1_read_bytes.saturating_sub(before.l1_read_bytes),
            l2_read_bytes: after.l2_read_bytes.saturating_sub(before.l2_read_bytes),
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

fn measure_reads(file: &mut File, size_mb: u64, offsets: &[u64]) -> io::Result<[f64; 3]> {
    let mut buf = vec![0; MIB];
    let mut seq = [0.0; 2];
    for rate in &mut seq {
        file.rewind()?;
        let start = Instant::now();
        for _ in 0..size_mb {
            file.read_exact(&mut buf)?;
        }
        *rate = size_mb as f64 / start.elapsed().as_secs_f64().max(1e-6);
    }
    let start = Instant::now();
    for &offset in offsets {
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut buf[..4096])?;
    }
    Ok([seq[0], seq[1], offsets.len() as f64 / start.elapsed().as_secs_f64().max(1e-6)])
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
