use crate::kernel_volume;
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use turbocache_core::l2::L2SsdCache;
use turbocache_core::GatherInterval;
use turbocache_core::MetricsSnapshot;

const VERSION: u32 = 1;
const SSD_BROKER: u32 = 4;
const BLOCK_BYTES: u64 = 4096;
const MAX_BYTES: usize = 256 * 1024;
const FILL: u32 = 1;
const LOOKUP: u32 = 2;
const OK: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Session {
    version: u32,
    reserved: u32,
    token: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Header {
    version: u32,
    kind: u32,
    token: u64,
    ticket: u64,
    generation: u64,
    offset: u64,
    length: u32,
    result: u32,
}

#[repr(C)]
struct Packet {
    header: Header,
    bytes: [u8; MAX_BYTES],
}

const _: () = assert!(std::mem::size_of::<Session>() == 16);
const _: () = assert!(std::mem::size_of::<Header>() == 48);
const _: () = assert!(std::mem::size_of::<Packet>() == 48 + MAX_BYTES);

struct Cache {
    file: L2SsdCache,
    generation: Option<u64>,
}

impl Cache {
    fn open_registered(path: &Path, size_mb: u64) -> io::Result<Self> {
        let mut file = L2SsdCache::open_or_create(
            "native-volume-broker",
            path,
            size_mb,
            BLOCK_BYTES as usize,
            Some(100),
            GatherInterval::Instant,
            false,
        )?;
        // The source may have changed while the filter or service was unavailable.
        file.clear()?;
        Ok(Self { file, generation: None })
    }

    fn new(path: &Path, size_mb: u64) -> io::Result<Self> {
        let sidecar = |suffix: &str| {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            PathBuf::from(name)
        };
        let index = sidecar(".idx.bin");
        let wal = sidecar(".dirty.wal");
        let reservation = OpenOptions::new().write(true).create_new(true).open(path)?;
        if let Err(error) = OpenOptions::new().write(true).create_new(true).open(&index) {
            drop(reservation);
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        if let Err(error) = OpenOptions::new().write(true).create_new(true).open(&wal) {
            drop(reservation);
            let _ = std::fs::remove_file(&index);
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        drop(reservation);

        let cache = match Self::open_registered(path, size_mb) {
            Ok(cache) => cache,
            Err(error) => {
                let _ = std::fs::remove_file(&wal);
                let _ = std::fs::remove_file(&index);
                let _ = std::fs::remove_file(path);
                return Err(error);
            }
        };
        Ok(cache)
    }

    fn handle(&mut self, header: Header, bytes: &mut [u8]) -> io::Result<bool> {
        if header.version != VERSION || header.ticket == 0 || bytes.is_empty() ||
            bytes.len() != header.length as usize || bytes.len() > MAX_BYTES
        {
            return Ok(false);
        }
        let Some(end) = header.offset.checked_add(bytes.len() as u64) else {
            return Ok(false);
        };
        if self.generation.is_some_and(|last| header.generation < last) {
            return Ok(false);
        }
        if self.generation != Some(header.generation) {
            if self.generation.is_some() {
                self.file.clear()?;
            }
            self.generation = Some(header.generation);
        }
        match header.kind {
            FILL => {
                let Some(start) = header.offset.checked_add(
                    (BLOCK_BYTES - header.offset % BLOCK_BYTES) % BLOCK_BYTES,
                ) else {
                    return Ok(false);
                };
                let mut pos = start;
                while end.saturating_sub(pos) >= BLOCK_BYTES {
                    let from = (pos - header.offset) as usize;
                    self.file.write_block_now(pos / BLOCK_BYTES, &bytes[from..from + BLOCK_BYTES as usize])?;
                    pos += BLOCK_BYTES;
                }
                Ok(self.has_range(header.offset, end))
            }
            LOOKUP => {
                if !self.has_range(header.offset, end) {
                    return Ok(false);
                }
                let mut pos = header.offset;
                let mut written = 0;
                while pos < end {
                    let within = pos % BLOCK_BYTES;
                    let count = (end - pos).min(BLOCK_BYTES - within) as usize;
                    if !self.file.read_block_slice(pos / BLOCK_BYTES, within as usize, &mut bytes[written..written + count])? {
                        return Ok(false);
                    }
                    pos += count as u64;
                    written += count;
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn has_range(&self, start: u64, end: u64) -> bool {
        (start / BLOCK_BYTES..=(end - 1) / BLOCK_BYTES).all(|block| self.file.contains_block(block))
    }
}

pub fn run(args: &[String]) -> io::Result<()> {
    let [source, path, size] = args else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            "用法：--native-l2-broker F: <新建的 .tcl2 文件> <容量 MB>"));
    };
    let drive = kernel_volume::normalize_letter(source)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "请输入源盘符（例如 F:）"))?;
    let size_mb = size.parse::<u64>().ok().filter(|&amount| (1..=32768).contains(&amount))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "实验缓存容量应为 1 到 32768 MB"))?;
    let requested = Path::new(path);
    let name = requested.file_name()
        .filter(|_| requested.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("tcl2")))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "缓存文件名须以 .tcl2 结尾"))?;
    let parent = requested.parent().filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new(".")).canonicalize()?;
    let path = parent.join(name);

    if kernel_volume::query(drive)?.capabilities & SSD_BROKER == 0 {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "该卷上的驱动尚不支持 SSD L2"));
    }
    kernel_volume::ensure_separate_disks(drive, &parent)?;

    let volume = kernel_volume::open(drive, true)?;
    let cache = Cache::new(&path, size_mb)?;
    let broker = Broker::attach(volume)?;
    eprintln!("实验 SSD L2 已连接到 {drive}:，缓存文件 {}", path.display());
    serve(&broker, cache, &AtomicBool::new(false), |_, _| Ok(()))
}

fn serve(
    broker: &Broker,
    mut cache: Cache,
    stop: &AtomicBool,
    mut sample: impl FnMut(&Broker, &Cache) -> io::Result<()>,
) -> io::Result<()> {
    let mut sampled = Instant::now();

    let mut packet = Box::new(Packet { header: Header::default(), bytes: [0; MAX_BYTES] });
    while !stop.load(Ordering::Relaxed) {
        if sampled.elapsed() >= Duration::from_millis(250) {
            sample(broker, &cache)?;
            sampled = Instant::now();
        }
        let received = broker.poll(&mut packet)?;
        let header = packet.header;
        if header.version != VERSION || header.token != broker.session.token ||
            received < std::mem::size_of::<Header>()
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "无效的驱动响应"));
        }
        if header.kind == 0 {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        let length = header.length as usize;
        if length == 0 || length > MAX_BYTES || !matches!(header.kind, FILL | LOOKUP) ||
            (header.kind == FILL && received != std::mem::size_of::<Header>() + length)
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "无效的缓存消息"));
        }

        let ok = match cache.handle(header, &mut packet.bytes[..length]) {
            Ok(ok) => ok,
            Err(error) => {
                packet.header.result = 0;
                let _ = broker.reply(&packet);
                return Err(error);
            }
        };
        packet.header.result = if ok { OK } else { 0 };
        broker.reply(&packet)?;
    }
    Ok(())
}

pub struct NativeTask {
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<Result<MetricsSnapshot, String>>>,
    worker: Option<JoinHandle<()>>,
}

impl NativeTask {
    pub fn start(letter: char, path: &Path, size_mb: u64) -> io::Result<Self> {
        if !(1..=32768).contains(&size_mb) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "原盘 L2 容量应为 1 到 32768 MB"));
        }
        let volume = kernel_volume::open(letter, true).map_err(|err| {
            let detail = if err.kind() == io::ErrorKind::PermissionDenied { "，需管理员权限" } else { "" };
            io::Error::new(err.kind(), format!("无法打开原盘设备 {letter}:{detail}（{err}）"))
        })?;
        let info = kernel_volume::query_handle(letter, &volume)?;
        if info.capabilities & SSD_BROKER == 0 {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "卷过滤驱动未提供原盘 L2"));
        }
        let path = path.canonicalize()?;
        if !path.is_file() || std::fs::metadata(&path)?.len() < size_mb * 1_048_576 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "已登记的 L2 文件缺失或容量不足"));
        }
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        kernel_volume::ensure_separate_disks(letter, parent)?;

        let cache = Cache::open_registered(&path, size_mb)?;
        let broker = Broker::attach(volume)?;
        let baseline = kernel_volume::query_handle(letter, &broker.volume)?;
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(Ok(volume_metrics(baseline, baseline, &cache))));
        let stop_worker = Arc::clone(&stop);
        let worker_status = Arc::clone(&status);
        let worker = std::thread::Builder::new().name(format!("volume-l2-{letter}")).spawn(move || {
            let result = serve(&broker, cache, &stop_worker, |broker, cache| {
                let now = kernel_volume::query_handle(letter, &broker.volume)?;
                *worker_status.lock().unwrap() = Ok(volume_metrics(now, baseline, cache));
                Ok(())
            });
            drop(broker);
            if let Err(error) = result {
                *worker_status.lock().unwrap() = Err(error.to_string());
            }
        })?;
        Ok(Self { stop, status, worker: Some(worker) })
    }

    pub fn status(&self) -> Result<MetricsSnapshot, String> {
        self.status.lock().unwrap().clone()
    }
}

impl Drop for NativeTask {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn volume_metrics(
    now: kernel_volume::VolumeObservation,
    baseline: kernel_volume::VolumeObservation,
    cache: &Cache,
) -> MetricsSnapshot {
    let total_read = now.read_bytes.saturating_sub(baseline.read_bytes);
    let hits = now.l2_hit_bytes.saturating_sub(baseline.l2_hit_bytes);
    let writes = now.write_bytes.saturating_sub(baseline.write_bytes);
    let capacity = cache.file.capacity_bytes();
    let used = if cache.generation == Some(now.generation) { cache.file.used_bytes() } else { 0 };
    MetricsSnapshot {
        total_read_bytes: total_read,
        cached_read_bytes: hits,
        l2_read_bytes: hits,
        total_write_bytes: writes,
        normal_flushed_bytes: writes,
        read_ops: now.read_ops.saturating_sub(baseline.read_ops),
        read_hits: now.l2_hit_ops.saturating_sub(baseline.l2_hit_ops),
        write_ops: now.write_ops.saturating_sub(baseline.write_ops),
        actual_disk_write_bytes: writes,
        l2_written_bytes: now.l2_fill_bytes.saturating_sub(baseline.l2_fill_bytes),
        l2_capacity_bytes: capacity,
        l2_used_bytes: used,
        l2_free_bytes: capacity.saturating_sub(used),
        cache_hit_rate_percent: if total_read == 0 { 0.0 } else {
            (hits as f64 / total_read as f64 * 100.0).min(100.0)
        },
        ..MetricsSnapshot::default()
    }
}

struct Broker {
    volume: std::fs::File,
    session: Session,
}

impl Broker {
    fn attach(volume: std::fs::File) -> io::Result<Self> {
        let requested = Session { version: VERSION, ..Session::default() };
        let mut session = Session::default();
        let length = kernel_volume::ioctl(&volume, code(0x807), bytes_of(&requested), bytes_of_mut(&mut session))?;
        if length != std::mem::size_of::<Session>() || session.version != VERSION || session.token == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "SSD L2 会话协议不匹配"));
        }
        Ok(Self { volume, session })
    }

    fn poll(&self, packet: &mut Packet) -> io::Result<usize> {
        // METHOD_OUT_DIRECT keeps the large packet out of the I/O manager's buffered pool.
        kernel_volume::ioctl(&self.volume, code(0x808) | 2, bytes_of(&self.session), bytes_of_mut(packet))
    }

    fn reply(&self, packet: &Packet) -> io::Result<()> {
        let payload = if packet.header.kind == LOOKUP && packet.header.result == OK {
            packet.header.length as usize
        } else {
            0
        };
        let length = std::mem::size_of::<Header>() + payload;
        kernel_volume::ioctl(&self.volume, code(0x809), &bytes_of(packet)[..length], &mut []).map(|_| ())
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = kernel_volume::ioctl(&self.volume, code(0x80a), bytes_of(&self.session), &mut []);
    }
}

const fn code(function: u32) -> u32 {
    (0x8099 << 16) | (2 << 14) | (function << 2)
}

// All protocol types above are repr(C), contain only initialized integers and
// byte arrays, and have their exact sizes checked against the C ABI.
fn bytes_of<T>(value: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts((value as *const T).cast(), std::mem::size_of::<T>()) }
}

fn bytes_of_mut<T>(value: &mut T) -> &mut [u8] {
    unsafe { std::slice::from_raw_parts_mut((value as *mut T).cast(), std::mem::size_of::<T>()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_cache_fills_hits_and_rejects_pre_write_data() {
        let run = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("turbocache-native-l2-{run}"));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("native.tcl2");
        let mut cache = Cache::new(&path, 1).unwrap();

        let size = 8192;
        let mut incoming = vec![0; size];
        incoming[..4096].fill(0x1a);
        incoming[4096..].fill(0x3e);
        let message = Header {
            version: VERSION, kind: FILL, ticket: 1, generation: 8,
            offset: 16384, length: size as u32, ..Header::default()
        };
        let lookup = Header { kind: LOOKUP, ticket: 2, ..message };
        let mut output = vec![0; size];
        assert!(!cache.handle(lookup, &mut output).unwrap());
        assert!(cache.handle(message, &mut incoming).unwrap());
        let saved = std::fs::read(&path).unwrap();
        assert!(saved.windows(size).any(|window| window == incoming));
        assert!(cache.handle(lookup, &mut output).unwrap());
        assert_eq!(output, incoming);
        let now = kernel_volume::VolumeObservation {
            generation: 8,
            read_bytes: (size * 2) as u64,
            l2_fill_bytes: size as u64,
            l2_hit_bytes: size as u64,
            read_ops: 2,
            l2_hit_ops: 1,
            ..kernel_volume::VolumeObservation::default()
        };
        let stats = volume_metrics(now, kernel_volume::VolumeObservation::default(), &cache);
        assert_eq!((stats.l2_used_bytes, stats.l2_read_bytes, stats.read_ops), (size as u64, size as u64, 2));
        assert_eq!(stats.cache_hit_rate_percent, 50.0);
        let invalidated = kernel_volume::VolumeObservation { generation: 9, ..now };
        assert_eq!(volume_metrics(invalidated, now, &cache).l2_used_bytes, 0);

        let after_write = Header { generation: 9, ..lookup };
        assert!(!cache.handle(after_write, &mut output).unwrap());
        assert!(!cache.handle(message, &mut incoming).unwrap());
        incoming.fill(0x93);
        let replacement = Header { generation: 9, ticket: 3, ..message };
        assert!(cache.handle(replacement, &mut incoming).unwrap());
        assert!(cache.handle(after_write, &mut output).unwrap());
        assert_eq!(output, incoming);
        assert!(Cache::new(&path, 1).is_err());
        drop(cache);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
