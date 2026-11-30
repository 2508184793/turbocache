use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

/// 可插拔的底层块存储接口
/// 支持：真实文件/磁盘镜像、慢速机械硬盘延迟模拟、以及未来桥接物理卷/WinFsp
pub trait BlockBackend: Send + Sync {
    fn total_bytes(&self) -> u64;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()>;
    fn flush(&self) -> io::Result<()>;
    fn trim(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
}

/// 基于真实文件的块设备后端（可选模拟机械硬盘寻道延迟用于效果演示/基准对比）
pub struct FileBlockBackend {
    path: PathBuf,
    size_bytes: u64,
    simulated_latency_us: u64,
    file: Mutex<File>,
}

impl FileBlockBackend {
    pub fn open_or_create(
        path: impl AsRef<Path>,
        size_mb: u64,
        simulated_latency_us: u64,
    ) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let target_bytes = size_mb.max(1) * 1024 * 1024;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)?;

        let current_len = file.metadata()?.len();
        let final_size = if current_len < target_bytes {
            file.set_len(target_bytes)?;
            target_bytes
        } else {
            current_len
        };

        Ok(Self {
            path,
            size_bytes: final_size,
            simulated_latency_us,
            file: Mutex::new(file),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn maybe_sleep(&self) {
        if self.simulated_latency_us > 0 {
            thread::sleep(Duration::from_micros(self.simulated_latency_us));
        }
    }
}

impl BlockBackend for FileBlockBackend {
    fn total_bytes(&self) -> u64 {
        self.size_bytes
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.maybe_sleep();
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(offset))?;
        let mut read_total = 0;
        while read_total < buf.len() {
            let n = f.read(&mut buf[read_total..])?;
            if n == 0 {
                // 超出文件末尾部分补零
                buf[read_total..].fill(0);
                break;
            }
            read_total += n;
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.maybe_sleep();
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(data)?;
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        let f = self.file.lock().unwrap();
        f.sync_data()
    }
}
