use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 可插拔的底层块存储接口
/// 支持：真实文件/磁盘镜像、以及未来桥接物理卷/WinFsp
pub trait BlockBackend: Send + Sync {
    fn is_available(&self) -> bool {
        true
    }
    fn total_bytes(&self) -> u64;
    /// Whether the engine should issue speculative reads in addition to foreground reads.
    fn supports_background_readahead(&self) -> bool {
        true
    }
    /// 返回包含 `offset` 的当前文件/卷的有效可读末尾偏移（避免顺序预读越过小文件 EOF 缓存无效零块）
    fn readable_end_for_offset(&self, _offset: u64) -> u64 {
        self.total_bytes()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()>;
    /// Backends with a handle pool must keep these writes addressable until sync.
    fn write_back_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.write_at(offset, data)
    }
    fn flush(&self) -> io::Result<()>;
    /// Make data durable before clearing dirty generations. Other files may
    /// still be waiting for data, so don't finalize their attributes here.
    fn sync_writebacks(&self) -> io::Result<()> {
        self.flush()
    }
    /// Complete an explicit flush after all dirty batches have been committed.
    fn finish_flush(&self, data_synced: bool) -> io::Result<()> {
        if data_synced { Ok(()) } else { self.flush() }
    }
    /// Persist local metadata needed to interpret cached blocks after reopening.
    fn sync_cache_metadata(&self) -> io::Result<()> {
        Ok(())
    }
    /// Sync a batch of pending metadata. Return whether more may be ready.
    fn sync_pending_metadata(&self) -> io::Result<bool> {
        Ok(false)
    }
    /// Best-effort local checkpoints must not hold the source write gate.
    fn checkpoint_if_due(&self) {}
    fn trim(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
}

/// 基于真实文件的块设备后端（纯真实磁盘直通读写，不加任何人工延迟）
pub struct FileBlockBackend {
    path: PathBuf,
    size_bytes: u64,
    file: Mutex<File>,
}

impl FileBlockBackend {
    pub fn open_or_create(
        path: impl AsRef<Path>,
        size_mb: u64,
        _simulated_latency_us: u64,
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
            file: Mutex::new(file),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl BlockBackend for FileBlockBackend {
    fn total_bytes(&self) -> u64 {
        self.size_bytes
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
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
