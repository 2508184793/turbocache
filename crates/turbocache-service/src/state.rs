use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use turbocache_core::{
    BlockBackend, CacheEngine, CacheTaskConfig, FileBlockBackend, MetricsSnapshot,
    TargetBackendConfig,
};

mod l2_auto;

const HISTORY_SECONDS: u64 = 3600;
const SUMMARY_SAMPLES: usize = 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThroughputSample {
    pub timestamp_sec: u64,
    pub read_mb_s: f64,
    pub write_mb_s: f64,
    pub hit_rate_percent: f64,
    pub read_bytes: u64,
    pub l1_bytes: u64,
    pub l2_bytes: u64,
    pub gather_bytes: u64,
    pub dirty_mb: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct L2StorageVolume {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    pub size_mb: u64,
    pub created_at_sec: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_by_task_id: Option<String>,
    #[serde(default)]
    pub shared: bool,
    #[serde(default)]
    pub used_by_task_ids: Vec<String>,
    #[serde(default)]
    pub allocated_mb: u64,
    #[serde(default)]
    pub auto_task_ids: Vec<String>,
    #[serde(default)]
    pub fixed_allocated_mb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSummary {
    pub config: CacheTaskConfig,
    pub metrics: MetricsSnapshot,
    pub history: Vec<ThroughputSample>,
    pub backend_mode: String,
    #[serde(default)]
    pub native_volume_active: bool,
    #[serde(default)]
    pub native_volume_paused: bool,
    #[serde(default)]
    pub takeover_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mounted_drive: Option<String>,
    #[serde(default)]
    pub mounted_drives: Vec<String>,
    #[cfg(windows)]
    #[serde(default)]
    pub volume_stats: HashMap<String, crate::winfsp::VolumeStats>,
    #[serde(default)]
    pub active_writers: u64,
    #[cfg(windows)]
    #[serde(default)]
    pub recent_writes: Vec<crate::winfsp::WriteActivityItem>,
    #[serde(default)]
    pub device_offline: bool,
    #[serde(default)]
    pub safely_detached: bool,
    #[serde(default)]
    pub disconnect_failed: bool,
    #[serde(default)]
    pub pending_offline_writes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_alert: Option<String>,
    #[serde(default)]
    pub device_event_seq: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedStore {
    tasks: Vec<CacheTaskConfig>,
    l2_storages: Vec<L2StorageVolume>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    detached_task_ids: BTreeSet<String>,
}

pub struct ManagedTask {
    pub engine: Arc<CacheEngine>,
    pub history: VecDeque<ThroughputSample>,
    pub last_read_bytes: u64,
    last_cached_bytes: u64,
    pub last_write_bytes: u64,
    last_sample_at: std::time::Instant,
    pub backend_mode: String,
    pub mounted_drive: Option<String>,
    pub device_offline: bool,
    pub safely_detached: bool,
    disconnect_failed: bool,
    pub device_alert: Option<String>,
    pub device_event_seq: u64,
    #[cfg(windows)]
    native: Option<crate::native_l2::NativeTask>,
    #[cfg(windows)]
    native_paused: bool,
    #[cfg(windows)]
    pub winfsp_mounts: Vec<crate::winfsp_fs::WinFspMountHandle>,
    #[cfg(windows)]
    pub volume_takeovers: Vec<crate::volume_takeover::VolumeTakeoverGuard>,
}

fn throughput_mib_s(bytes: u64, elapsed: std::time::Duration) -> f64 {
    let rate = bytes as f64 / 1_048_576.0 / elapsed.as_secs_f64().max(0.001);
    (rate * 100.0).round() / 100.0
}

fn record_sample(history: &mut VecDeque<ThroughputSample>, mut sample: ThroughputSample) {
    let now = sample.timestamp_sec;
    // 时钟回拨后重新计时，避免未来的记录挤占当前窗口。
    if history.back().is_some_and(|last| last.timestamp_sec > now) {
        history.clear();
    }
    if history.back().is_some_and(|last| last.timestamp_sec == now) {
        let previous = history.pop_back().unwrap();
        sample.read_bytes += previous.read_bytes;
        sample.l1_bytes += previous.l1_bytes;
        sample.l2_bytes += previous.l2_bytes;
        sample.gather_bytes += previous.gather_bytes;
    }
    let hits = sample.l1_bytes + sample.l2_bytes + sample.gather_bytes;
    sample.hit_rate_percent = if sample.read_bytes == 0 { 0.0 } else {
        100.0 * hits as f64 / sample.read_bytes as f64
    };
    let start = now.saturating_sub(HISTORY_SECONDS);
    while history.front().is_some_and(|first| first.timestamp_sec < start) {
        history.pop_front();
    }
    history.push_back(sample);
}

impl ManagedTask {
    #[cfg(windows)]
    fn guard_detach(&self) -> Result<Vec<crate::winfsp::DetachGuard>, String> {
        self.winfsp_mounts.iter().map(|mount| {
            mount.begin_detach().map_err(|err| format!("任务「{}」{err}", self.engine.config().name))
        }).collect()
    }

    pub fn push_device_alert(&mut self, msg: String) {
        self.device_alert = Some(msg);
        self.device_event_seq = self.device_event_seq.saturating_add(1);
    }
    #[cfg(windows)]
    pub fn is_kernel_native(&self) -> bool {
        self.native.is_some()
    }

    #[cfg(windows)]
    pub fn uses_native_controls(&self) -> bool {
        self.is_kernel_native() || self.native_paused
    }

    #[cfg(windows)]
    pub fn is_winfsp_takeover_active(&self) -> bool {
        !self.volume_takeovers.is_empty() && self.volume_takeovers.len() == self.winfsp_mounts.len()
    }

    fn mounted_drives(&self) -> Vec<String> {
        #[cfg(windows)]
        if !self.volume_takeovers.is_empty() {
            return self.volume_takeovers.iter().map(|guard| guard.record().drive_letter.clone()).collect();
        }
        self.mounted_drive.iter().cloned().collect()
    }

    #[cfg(windows)]
    fn start_native(&mut self, data_dir: &Path) -> Result<(), String> {
        self.native = None;
        let cfg = self.engine.config();
        let TargetBackendConfig::WindowsVolume { volume_letter } = &cfg.target else {
            return Err("该任务不是原盘缓存".into());
        };
        let result = (|| {
            if !cfg.l2_enabled || cfg.l1_size_mb != 0 ||
                cfg.strategy != turbocache_core::CacheStrategy::ReadOnly
            {
                return Err("请选择纯 L2 读取缓存，L1 设为 0".into());
            }
            let letter = crate::kernel_volume::normalize_letter(volume_letter)
                .ok_or("无效的源盘符")?;
            let path = cfg.l2_storage_path.as_deref().ok_or("请选择 L2 存储")?;
            crate::volume_takeover::verify_native_volume(data_dir, &cfg.id, volume_letter)?;
            let path = turbocache_core::l2::L2SsdCache::task_storage_path(path, &cfg.id);
            crate::native_l2::NativeTask::start(letter, &path, cfg.l2_size_mb)
                .map_err(|err| err.to_string())
        })();
        self.backend_mode = match &result {
            Ok(_) => format!("{volume_letter} 原盘 L2 读取缓存"),
            Err(err) => format!("{volume_letter} 原盘未接管：{err}"),
        };
        self.native = Some(result?);
        self.native_paused = false;
        self.reset_history();
        Ok(())
    }

    fn summary(&self) -> TaskSummary {
        self.summary_with_history(SUMMARY_SAMPLES)
    }

    pub(crate) fn summary_with_history(&self, sample_count: usize) -> TaskSummary {
        #[cfg(windows)]
        let takeover_active = self.is_winfsp_takeover_active();
        #[cfg(not(windows))]
        let takeover_active = false;

        #[cfg(windows)]
        let (active_writers, recent_writes) = {
            let drives = self.mounted_drives();
            let multi = self.winfsp_mounts.len() > 1;
            let active_writers = self.winfsp_mounts.iter().map(|m| m.active_writers()).sum();
            let mut items = Vec::new();
            for (idx, mount) in self.winfsp_mounts.iter().enumerate() {
                let prefix = if multi {
                    drives.get(idx).map(String::as_str)
                } else {
                    None
                };
                items.extend(mount.recent_writes(prefix, 6));
            }
            items.sort_by(|a, b| {
                b.active
                    .cmp(&a.active)
                    .then_with(|| b.last_write_sec.cmp(&a.last_write_sec))
                    .then_with(|| b.bytes_written.cmp(&a.bytes_written))
            });
            items.truncate(6);
            (active_writers, items)
        };
        #[cfg(not(windows))]
        let active_writers = 0u64;

        #[allow(unused_mut)]
        let mut summary = TaskSummary {
            config: self.engine.config(),
            metrics: self.engine.metrics_snapshot(),
            history: self.history.range(self.history.len().saturating_sub(sample_count)..).cloned().collect(),
            backend_mode: self.backend_mode.clone(),
            native_volume_active: false,
            native_volume_paused: false,
            takeover_active,
            mounted_drive: self.mounted_drive.clone(),
            mounted_drives: self.mounted_drives(),
            #[cfg(windows)]
            volume_stats: self.mounted_drives().into_iter().zip(self.winfsp_mounts.iter().map(|mount| mount.stats())).collect(),
            active_writers,
            #[cfg(windows)]
            recent_writes,
            device_offline: self.device_offline,
            safely_detached: self.safely_detached,
            disconnect_failed: self.disconnect_failed,
            pending_offline_writes: false,
            device_alert: self.device_alert.clone(),
            device_event_seq: self.device_event_seq,
        };
        #[cfg(windows)]
        if let Some(native) = &self.native {
            match native.status() {
                Ok(metrics) => {
                    summary.metrics = metrics;
                    summary.native_volume_active = true;
                }
                Err(err) => summary.backend_mode = format!("原盘 L2 已断开：{err}"),
            }
        } else if self.native_paused {
            summary.metrics.paused = true;
            summary.native_volume_paused = true;
        }
        if self.device_offline
            || self.disconnect_failed
            || (summary.config.l2_enabled && summary.metrics.l2_capacity_bytes == 0)
        {
            summary.pending_offline_writes = summary.metrics.l1_dirty_bytes != 0
                || summary.metrics.l2_dirty_bytes != 0
                || l2_has_pending_log(&summary.config).unwrap_or(true);
        }
        summary
    }

    fn current_metrics(&self) -> MetricsSnapshot {
        #[cfg(windows)]
        if let Some(metrics) = self.native.as_ref().and_then(|native| native.status().ok()) {
            return metrics;
        }
        self.engine.metrics_snapshot()
    }

    fn reset_history(&mut self) {
        self.last_sample_at = std::time::Instant::now();
        self.last_read_bytes = 0;
        self.last_cached_bytes = 0;
        self.engine.take_interval_reads();
        self.last_write_bytes = 0;
        self.history.clear();
    }

    pub fn reset_metrics(&mut self) {
        self.reset_history();
        self.engine.reset_metrics();
        #[cfg(windows)]
        for mount in &self.winfsp_mounts {
            mount.reset_stats();
        }
    }
}

pub struct AppState {
    pub data_dir: PathBuf,
    pub tasks: Mutex<HashMap<String, ManagedTask>>,
    pub l2_storages: Mutex<Vec<L2StorageVolume>>,
    pub last_cpu_busy: Mutex<f64>,
    config_change: Mutex<()>,
    #[cfg(windows)]
    benchmark_lock: Mutex<()>,
    l2_auto_written: Mutex<HashMap<String, (u64, bool)>>,
    skip_source_flush_on_exit: AtomicBool,
    shutting_down: AtomicBool,
}

struct InactiveVolume;

impl BlockBackend for InactiveVolume {
    fn is_available(&self) -> bool {
        false
    }

    fn total_bytes(&self) -> u64 {
        0
    }

    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> io::Result<()> {
        Err(io::ErrorKind::NotConnected.into())
    }

    fn write_at(&self, _offset: u64, _data: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::NotConnected.into())
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

impl AppState {
    pub fn init(data_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&data_dir);
        let state = Self {
            data_dir,
            tasks: Mutex::new(HashMap::new()),
            l2_storages: Mutex::new(Vec::new()),
            last_cpu_busy: Mutex::new(5.0),
            config_change: Mutex::new(()),
            #[cfg(windows)]
            benchmark_lock: Mutex::new(()),
            l2_auto_written: Mutex::new(HashMap::new()),
            skip_source_flush_on_exit: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
        };
        if state.store_path().exists() {
            state.load_from_disk();
        }
        #[cfg(windows)]
        {
            let active_drives = state.active_takeover_drives();
            let restored =
                crate::volume_takeover::restore_orphan_records(&state.data_dir, &active_drives);
            for drv in restored {
                println!("[TurboCache Service] 启动自愈：已自动还原残留原盘符 {}", drv);
            }
        }
        state
    }

    fn store_path(&self) -> PathBuf {
        self.data_dir.join("store.json")
    }

    pub fn save_to_disk(&self) {
        let _ = self.write_store(&self.persisted_store());
    }

    fn persisted_store(&self) -> PersistedStore {
        let mut store = PersistedStore::default();
        for task in self.tasks.lock().unwrap().values() {
            let cfg = task.engine.config();
            if task.safely_detached {
                store.detached_task_ids.insert(cfg.id.clone());
            }
            store.tasks.push(cfg);
        }
        store.l2_storages = self.l2_storages.lock().unwrap().clone();
        store
    }

    fn write_store(&self, store: &PersistedStore) -> io::Result<()> {
        use std::io::Write;
        let path = self.store_path();
        let staging = path.with_extension("json.tmp");
        let mut file = std::fs::File::create(&staging)?;
        file.write_all(&serde_json::to_vec_pretty(store)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(staging, path)
    }

    fn load_from_disk(&self) {
        let Ok(raw) = std::fs::read_to_string(self.store_path()) else {
            return;
        };
        let Ok(store) = serde_json::from_str::<PersistedStore>(&raw) else {
            return;
        };
        *self.l2_storages.lock().unwrap() = store.l2_storages;
        for cfg in store.tasks {
            let safely_detached = store.detached_task_ids.contains(&cfg.id);
            match self.create_task_internal(cfg, false, safely_detached) {
                Ok(task) => {
                    self.register_legacy_storage(&task.config);
                    if task.metrics.l2_capacity_bytes > 0 {
                        crate::log_util::log_info(&format!(
                            "[L2] {} 启动时恢复 {:.2} MiB，待刷 {:.2} MiB",
                            task.config.id,
                            task.metrics.l2_used_bytes as f64 / 1_048_576.0,
                            task.metrics.l2_dirty_bytes as f64 / 1_048_576.0,
                        ));
                    }
                }
                Err(err) => eprintln!("无法恢复缓存任务: {err}"),
            }
        }
    }

    fn register_legacy_storage(&self, cfg: &CacheTaskConfig) {
        let Some(path) = cfg.l2_storage_path.as_ref().filter(|_| cfg.l2_enabled) else {
            return;
        };
        if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("tcl2")) {
            return;
        }
        let mut volumes = self.l2_storages.lock().unwrap();
        if volumes.iter().any(|volume| same_path(&volume.path, path)) {
            return;
        }
        let file_size_mb = std::fs::metadata(path).map(|file| file.len() / 1_048_576).unwrap_or(0);
        volumes.push(L2StorageVolume {
            id: format!("l2-legacy-{}", cfg.id),
            name: format!("{} 的 L2 存储", cfg.name),
            path: path.clone(),
            size_mb: cfg.l2_size_mb.max(file_size_mb),
            created_at_sec: 0,
            used_by_task_id: None,
            shared: false,
            used_by_task_ids: Vec::new(),
            allocated_mb: 0,
            auto_task_ids: Vec::new(),
            fixed_allocated_mb: 0,
        });
    }

    fn ensure_not_shutting_down(&self) -> Result<(), String> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err("服务正在关闭，无法变更配置或执行操作".into());
        }
        Ok(())
    }

    fn task_is_unmounted(task: &ManagedTask) -> bool {
        let cfg = task.engine.config();
        let snap = task.engine.metrics_snapshot();
        let l2_unopened = cfg.l2_enabled && snap.l2_capacity_bytes == 0;
        if task.device_offline || task.safely_detached || task.disconnect_failed || l2_unopened {
            return true;
        }
        #[cfg(windows)]
        {
            match &cfg.target {
                TargetBackendConfig::DirectoryProxy { .. } => task.winfsp_mounts.is_empty(),
                TargetBackendConfig::WindowsVolume { .. }
                | TargetBackendConfig::WindowsVolumeGroup { .. } => {
                    !task.is_winfsp_takeover_active() && !task.is_kernel_native()
                }
                TargetBackendConfig::FileImage { .. } => false,
            }
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn default_prefetch_snapshot_path(&self, task_id: &str) -> PathBuf {
        self.data_dir.join(format!("prefetch_{task_id}.json"))
    }

    pub fn create_task(&self, mut cfg: CacheTaskConfig) -> Result<TaskSummary, String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        let volumes = match &mut cfg.target {
            TargetBackendConfig::WindowsVolume { volume_letter } => std::slice::from_mut(volume_letter),
            TargetBackendConfig::WindowsVolumeGroup { volume_letters } => volume_letters.as_mut_slice(),
            _ => &mut [],
        };
        for volume in volumes {
            let letter = crate::kernel_volume::normalize_letter(volume).ok_or("无效的源盘符")?;
            *volume = format!("{letter}:");
        }
        self.validate_volume_targets(&cfg, None)?;
        if cfg.id.trim().is_empty() {
            let tasks = self.tasks.lock().unwrap();
            let base = format!("task-{}", now_unix_secs());
            cfg.id = base.clone();
            let mut suffix = 1;
            while tasks.contains_key(&cfg.id) {
                cfg.id = format!("{base}-{suffix}");
                suffix += 1;
            }
        } else if !CacheTaskConfig::is_valid_task_id(&cfg.id) {
            return Err("任务 ID 仅允许 1~64 位字母、数字、下划线或连字符".into());
        }
        // 强制将预读快照固定在受控 data_dir 下，禁止外部传入任意路径导致路径穿越
        cfg.prefetch.snapshot_path = Some(self.default_prefetch_snapshot_path(&cfg.id));
        cfg.validate()?;
        if self.tasks.lock().unwrap().contains_key(&cfg.id) {
            return Err(format!("任务 ID {} 已存在", cfg.id));
        }
        let target_pool = cfg.l2_storage_path.clone().filter(|_| cfg.l2_enabled);
        self.prepare_shared_l2_for_task(&mut cfg, None)?;
        let res = (|| {
            self.check_l2_binding(&mut cfg, None, true)?;
            self.create_task_internal(cfg, true, false)
        })();
        if res.is_err() {
            self.rebalance_pool_if_shared(target_pool.as_deref());
        }
        res
    }

    fn validate_volume_targets(&self, cfg: &CacheTaskConfig, exclude: Option<&str>) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        if cfg.l2_enabled {
            if let Some(l2_path) = cfg.l2_storage_path.as_deref() {
                if !l2_path.is_absolute() {
                    return Err("L2 存储路径必须为绝对路径".into());
                }
            }
        }
        let tasks = self.tasks.lock().unwrap();
        let all_l2_paths: Vec<PathBuf> = self
            .l2_storages
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.path.clone())
            .collect();
        for volume in cfg.target.volume_letters() {
            let letter = crate::kernel_volume::normalize_letter(volume).ok_or("无效的源盘符")?;
            if !seen.insert(letter) {
                return Err(format!("{letter}: 在任务中重复选择"));
            }
            if tasks.values().any(|task| {
                let existing = task.engine.config();
                Some(existing.id.as_str()) != exclude && existing.target.is_windows_volume()
                    && existing.target.volume_letters().iter().chain(&task.mounted_drives())
                        .any(|v| crate::kernel_volume::normalize_letter(v) == Some(letter))
            }) {
                return Err(format!("{letter}: 已配置原盘缓存任务"));
            }
            #[cfg(windows)]
            {
                crate::volume_takeover::validate_takeover_hard_rules(
                    volume,
                    &self.data_dir,
                    cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled),
                )?;
                // 检查不能接管承载任何已注册 L2 存储（含跨任务共享池）的物理卷，防止 WinFsp 重入死锁
                for l2_path in &all_l2_paths {
                    crate::volume_takeover::validate_takeover_hard_rules(
                        volume,
                        &self.data_dir,
                        Some(l2_path.as_path()),
                    )?;
                }
            }
        }
        #[cfg(windows)]
        if let Some(task) = exclude.and_then(|id| tasks.get(id)) {
            for guard in &task.volume_takeovers {
                crate::volume_takeover::validate_takeover_hard_rules(
                    &guard.record().drive_letter,
                    &self.data_dir,
                    cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled),
                )?;
            }
        }
        Ok(())
    }

    fn create_task_internal(
        &self,
        mut cfg: CacheTaskConfig,
        persist: bool,
        safely_detached: bool,
    ) -> Result<TaskSummary, String> {
        if !CacheTaskConfig::is_valid_task_id(&cfg.id) {
            return Err("任务 ID 仅允许 1~64 位字母、数字、下划线或连字符".into());
        }
        cfg.prefetch.snapshot_path = Some(self.default_prefetch_snapshot_path(&cfg.id));
        cfg.validate()?;
        if self.tasks.lock().unwrap().contains_key(&cfg.id) {
            return Err(format!("任务 ID {} 已存在", cfg.id));
        }
        let volume_task = cfg.target.is_windows_volume();
        let binding = if safely_detached {
            Ok(())
        } else {
            self.check_l2_binding(&mut cfg, None, volume_task && persist)
        };
        if !volume_task {
            binding.as_ref().map_err(Clone::clone)?;
        }

        // 方案 1：WindowsVolume 优先通过 WinFsp 原盘符无缝接管（免签名、保留原路径如 F:\，完整支持 L1+L2/延迟写）
        #[cfg(windows)]
        if volume_task && !safely_detached {
            let letters = cfg.target.volume_letters();
            if let Ok(()) = binding {
                match start_winfsp_takeover(&self.data_dir, &cfg, letters) {
                    Ok((engine, mounts, guards, backend_mode, device_alert)) => {
                        let device_event_seq = u64::from(device_alert.is_some());
                        let task = ManagedTask {
                            engine,
                            history: VecDeque::with_capacity(SUMMARY_SAMPLES),
                            last_read_bytes: 0,
                            last_cached_bytes: 0,
                            last_write_bytes: 0,
                            last_sample_at: std::time::Instant::now(),
                            backend_mode,
                            mounted_drive: guards.first().map(|guard| guard.record().drive_letter.clone()),
                            device_offline: false,
                            safely_detached: false,
                            disconnect_failed: false,
                            device_alert,
                            device_event_seq,
                            native: None,
                            native_paused: false,
                            winfsp_mounts: mounts,
                            volume_takeovers: guards,
                        };
                        let summary = task.summary();
                        self.tasks.lock().unwrap().insert(cfg.id.clone(), task);
                        if persist {
                            self.save_to_disk();
                        }
                        return Ok(summary);
                    }
                    Err(takeover_err) => {
                        // 保存任务为“待接管”状态（例如尚未以管理员权限启动，提权重启后将自动接管）
                        let engine = Arc::new(
                            CacheEngine::new(cfg.clone(), Arc::new(InactiveVolume))
                                .map_err(|e| format!("初始化任务失败: {}", e))?,
                        );
                        let task = ManagedTask {
                            engine,
                            history: VecDeque::with_capacity(SUMMARY_SAMPLES),
                            last_read_bytes: 0,
                            last_cached_bytes: 0,
                            last_write_bytes: 0,
                            last_sample_at: std::time::Instant::now(),
                            backend_mode: format!("{} 原盘待接管：{takeover_err}", letters.join("、")),
                            mounted_drive: None,
                            device_offline: letters.iter().any(|letter| {
                                !crate::volume_takeover::is_drive_ready_for_takeover(&self.data_dir, &cfg.id, letter)
                            }),
                            safely_detached: false,
                            disconnect_failed: false,
                            device_alert: None,
                            device_event_seq: 0,
                            native: None,
                            native_paused: false,
                            winfsp_mounts: Vec::new(),
                            volume_takeovers: Vec::new(),
                        };
                        let summary = task.summary();
                        self.tasks.lock().unwrap().insert(cfg.id.clone(), task);
                        if persist {
                            self.save_to_disk();
                        }
                        return Ok(summary);
                    }
                }
            }
        }

        #[cfg(windows)]
        let mut mount_spec: Option<(
            PathBuf,
            String,
            String,
            Arc<crate::winfsp_fs::VirtualFileSpaceBackend>,
        )> = None;

        #[allow(unused_mut)]
        let mut device_offline = false;
        let (backend, mut backend_mode): (Arc<dyn BlockBackend>, String) = match &cfg.target {
            _ if safely_detached => (Arc::new(InactiveVolume), "已断开加速，等待手动恢复".into()),
            TargetBackendConfig::FileImage {
                path,
                size_mb,
                ..
            } => {
                let b = FileBlockBackend::open_or_create(path, *size_mb, 0)
                    .map_err(|e| format!("打开块镜像失败: {}", e))?;
                (Arc::new(b), "FileImage (用户态块加速引擎)".into())
            }
            // On startup a disconnected SMB share can block canonicalize for
            // tens of seconds. Let the bounded device monitor reconnect it.
            #[cfg(windows)]
            TargetBackendConfig::DirectoryProxy { source_dir, .. }
                if !persist && (is_unc_path(source_dir) || crate::volume_takeover::is_remote_drive_path(source_dir)) =>
            {
                device_offline = true;
                (Arc::new(InactiveVolume), "等待后台连接网络共享".into())
            }
            TargetBackendConfig::DirectoryProxy {
                source_dir,
                mount_point,
            } => {
                #[cfg(windows)]
                match self.resolve_directory_source(&cfg, source_dir) {
                 Ok((safe_source, _)) => {
                    let slot_table = self
                        .data_dir
                        .join(format!("file_slots_{}.json", cfg.id));
                    let vfs = Arc::new(crate::winfsp_fs::VirtualFileSpaceBackend::new(
                        safe_source.clone(),
                        slot_table,
                    ));
                    let mp = normalize_mount_point(mount_point.as_deref());
                    let label = source_dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| format!("{} (TurboCache)", s))
                        .unwrap_or_else(|| "TurboCache".into());
                    mount_spec = Some((safe_source, mp, label, Arc::clone(&vfs)));
                    (vfs as Arc<dyn BlockBackend>, format!("DirectoryProxy ({})", source_dir.display()))
                 }
                 Err(e) => {
                    device_offline = true;
                    (Arc::new(InactiveVolume), format!("源目录待恢复：{e}"))
                 }
                }
                #[cfg(not(windows))]
                {
                    if !source_dir.exists() {
                        let _ = std::fs::create_dir_all(source_dir);
                    }
                    let backing = self
                        .data_dir
                        .join(format!("dir_cache_backing_{}.img", cfg.id));
                    let b = FileBlockBackend::open_or_create(&backing, 64, 0)
                        .map_err(|e| format!("初始化目录缓存镜像失败: {}", e))?;
                    (Arc::new(b), format!("DirectoryProxy ({})", source_dir.display()))
                }
            }
            TargetBackendConfig::WindowsVolume { .. } | TargetBackendConfig::WindowsVolumeGroup { .. } => {
                let volume_letter = cfg.target.volume_letters().join("、");
                (
                    Arc::new(InactiveVolume),
                    match &binding {
                        Ok(()) => format!("{volume_letter} 原盘待接管"),
                        Err(err) => format!("{volume_letter} 原盘待接管：{err}"),
                    },
                )
            }
        };

        #[cfg(windows)]
        let startup = match &mount_spec {
            Some((_, _, _, vfs)) => open_file_cache(&cfg, vfs),
            None => CacheEngine::new(cfg.clone(), backend),
        };
        #[cfg(not(windows))]
        let startup = CacheEngine::new(cfg.clone(), backend);
        let engine = Arc::new(match startup {
            Ok(engine) => engine,
            #[cfg(windows)]
            Err(err) if !persist && mount_spec.is_some() => {
                // 保留恢复失败的任务及其存储绑定，避免下一次保存配置时遗失。
                mount_spec = None;
                device_offline = true;
                backend_mode = format!("目录缓存待恢复：{err}");
                crate::log_util::log_info(&format!("[Recovery] {} {backend_mode}", cfg.id));
                CacheEngine::new(cfg.clone(), Arc::new(InactiveVolume)).map_err(|e| e.to_string())?
            }
            Err(err) => return Err(format!("启动缓存引擎失败: {err}")),
        });

        let mut mounted_drive: Option<String> = None;
        #[allow(unused_mut)]
        let mut device_alert = None;
        #[cfg(windows)]
        let mut winfsp_mount: Option<crate::winfsp_fs::WinFspMountHandle> = None;

        #[cfg(windows)]
        if let Some((source_dir, mp, label, vfs)) = mount_spec {
            let mount = engine.quarantine_unmapped_l2_writes(
                &self.data_dir.join("recovery"),
                |offset| vfs.quarantinable_address(offset),
            ).map_err(|e| {
                engine.freeze_io();
                device_offline = true;
                format!("无法备份未知源文件的待写数据，原缓存已保留：{e}")
            }).and_then(|recovered| {
                if let Some((count, path)) = recovered {
                    let message = format!("已另存 {count} 个找不到源文件的 L2 待写块：{}", path.display());
                    crate::log_util::log_info(&format!("[Recovery] {} {message}", cfg.id));
                    device_alert = Some(message);
                }
                crate::winfsp_fs::WinFspMountHandle::mount(
                    source_dir.clone(), mp.clone(), label, vfs, Arc::clone(&engine), false,
                )
            });
            match mount {
                Ok(handle) => {
                    backend_mode = format!("WinFsp 加速盘 {} → {}", mp, source_dir.display());
                    mounted_drive = Some(mp);
                    winfsp_mount = Some(handle);
                }
                Err(err) => {
                    eprintln!("[TurboCache] WinFsp 挂载 {} 失败: {}", mp, err);
                    backend_mode = format!("{} | 未挂载：{}", source_dir.display(), err);
                }
            }
        }

        let device_event_seq = u64::from(device_alert.is_some());
        let task = ManagedTask {
            engine,
            history: VecDeque::with_capacity(SUMMARY_SAMPLES),
            last_read_bytes: 0,
            last_cached_bytes: 0,
            last_write_bytes: 0,
            last_sample_at: std::time::Instant::now(),
            backend_mode,
            mounted_drive,
            device_offline,
            safely_detached,
            disconnect_failed: false,
            device_alert,
            device_event_seq,
            #[cfg(windows)]
            native: None,
            #[cfg(windows)]
            native_paused: false,
            #[cfg(windows)]
            winfsp_mounts: winfsp_mount.into_iter().collect(),
            #[cfg(windows)]
            volume_takeovers: Vec::new(),
        };
        let summary = task.summary();
        self.tasks.lock().unwrap().insert(cfg.id.clone(), task);

        if persist {
            self.save_to_disk();
        }
        Ok(summary)
    }

    pub fn mounted_drives(&self) -> Vec<String> {
        self.tasks
            .lock()
            .unwrap()
            .values()
            .flat_map(ManagedTask::mounted_drives)
            .collect()
    }

    #[cfg(windows)]
    pub fn active_takeover_drives(&self) -> Vec<String> {
        self.tasks
            .lock()
            .unwrap()
            .values()
            .flat_map(|t| t.volume_takeovers.iter().map(|g| g.record().drive_letter.clone()))
            .collect()
    }

    #[cfg(windows)]
    pub fn active_takeover_records(&self) -> Vec<crate::volume_takeover::TakeoverRecord> {
        self.tasks
            .lock()
            .unwrap()
            .values()
            .flat_map(|t| t.volume_takeovers.iter().map(|g| g.record().clone()))
            .collect()
    }

    #[cfg(windows)]
    pub fn reattach_task(&self, id: &str) -> Result<TaskSummary, String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        let summary = self.reattach_task_locked(id, false)?;
        self.write_store(&self.persisted_store())
            .map_err(|e| format!("加速已恢复，但无法保存连接状态：{e}"))?;
        Ok(summary)
    }

    #[cfg(windows)]
    fn resolve_directory_source(&self, cfg: &CacheTaskConfig, source: &Path) -> Result<(PathBuf, Option<String>), String> {
        if crate::volume_takeover::local_drive_of_path(source).is_some()
            && crate::volume_takeover::directory_volume_guid(&self.data_dir, &cfg.id).is_none()
            && l2_has_pending_log(cfg).map_err(|e| e.to_string())?
        {
            return Err("旧任务没有原盘身份记录，但仍有 L2 待写日志。请先在原盘上用原版本完成恢复".into());
        }
        crate::volume_takeover::directory_source(&self.data_dir, &cfg.id, source)
    }

    #[cfg(windows)]
    fn reattach_task_locked(&self, id: &str, auto_recovered: bool) -> Result<TaskSummary, String> {
        let (mut cfg, old_engine, had_dirty_bytes, needs_volume_flush) = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or_else(|| format!("任务 {id} 不存在"))?;
            if task.is_winfsp_takeover_active()
                || (!task.engine.config().target.is_windows_volume()
                    && !task.winfsp_mounts.is_empty()
                    && !task.device_offline
                    && !task.safely_detached)
            {
                task.engine.resume();
                return Ok(task.summary());
            }
            let snap = task.engine.metrics_snapshot();
            let dirty = snap.l1_dirty_bytes.saturating_add(snap.l2_dirty_bytes);
            let needs_volume_flush = task.device_offline && task.engine.total_bytes() != 0;
            (task.engine.config(), Arc::clone(&task.engine), dirty, needs_volume_flush)
        };

        let mut verified_guids = Vec::new();
        let directory = match &cfg.target {
            TargetBackendConfig::DirectoryProxy { source_dir, .. } => {
                let (path, guid) = self.resolve_directory_source(&cfg, source_dir)?;
                verified_guids.extend(guid);
                Some(path)
            }
            target if target.is_windows_volume() => {
                for letter in target.volume_letters() {
                    if !crate::volume_takeover::is_drive_ready_for_takeover(&self.data_dir, id, letter) {
                        return Err(format!("{letter} 上的原卷未就绪，或该盘符已分配给另一卷"));
                    }
                    if needs_volume_flush {
                        verified_guids.push(crate::volume_takeover::bound_volume_guid(&self.data_dir, id, letter)?);
                    }
                }
                None
            }
            _ => None,
        };

        // Replay only after the bindings are verified. The live backend uses
        // volume GUID paths, so a reused drive letter cannot redirect writes.
        if old_engine.total_bytes() != 0 {
            old_engine.flush_all().map_err(|e| {
                format!("恢复接管前刷盘失败，原引擎已保留：{e}")
            })?;
            if needs_volume_flush {
                for guid in &verified_guids {
                    crate::volume_takeover::flush_volume(guid)
                        .map_err(|e| format!("原盘未确认完成卷刷盘，原引擎已保留：{e}"))?;
                }
            }
        }

        let old_cfg = cfg.clone();
        self.check_l2_binding(&mut cfg, Some(&old_cfg), true)?;

        if cfg.target.is_windows_volume() {
            self.validate_volume_targets(&cfg, Some(id))?;
            let letters = cfg.target.volume_letters();
            old_engine.shutdown().map_err(|e| format!("关闭旧缓存失败：{e}"))?;
            let prev_guards = {
                let mut tasks = self.tasks.lock().unwrap();
                tasks
                    .get_mut(id)
                    .map(|task| std::mem::take(&mut task.volume_takeovers))
                    .unwrap_or_default()
            };

            let result = start_winfsp_takeover(&self.data_dir, &cfg, letters);
            let mut tasks = self.tasks.lock().unwrap();
            let task = tasks.get_mut(id).ok_or_else(|| format!("任务 {id} 不存在"))?;
            match result {
                Ok((new_engine, mounts, guards, mode, recovery_alert)) => {
                    for mut guard in prev_guards {
                        guard.mark_detached_keep_journal();
                    }
                    let drives: Vec<_> = guards.iter().map(|guard| guard.record().drive_letter.clone()).collect();
                    let drives_label = drives.join("、");
                    task.engine = new_engine;
                    task.winfsp_mounts = mounts;
                    task.volume_takeovers = guards;
                    task.backend_mode = mode;
                    task.mounted_drive = drives.into_iter().next();
                    task.device_offline = false;
                    task.safely_detached = false;
                    task.disconnect_failed = false;
                    task.reset_history();
                    if let Some(alert) = recovery_alert {
                        task.push_device_alert(alert);
                    } else if auto_recovered {
                        let msg = if had_dirty_bytes > 0 {
                            format!(
                                "硬盘 {} 已重新接入，暂存的 {:.1} MB 未落盘数据已全部安全写入并恢复加速！",
                                drives_label,
                                had_dirty_bytes as f64 / 1_048_576.0
                            )
                        } else {
                            format!("检测到硬盘 {} 已重新接入，已自动恢复原盘缓存加速。", drives_label)
                        };
                        crate::log_util::log_info(&format!("[Device] 任务 {} {}", id, msg));
                        task.push_device_alert(msg);
                    } else {
                        task.device_alert = None;
                    }
                    Ok(task.summary())
                }
                Err(err) => {
                    // old_engine 已关闭，切回全新 InactiveVolume 占位引擎并保留旧 guards，避免残留已关闭引擎
                    task.volume_takeovers = prev_guards;
                    if let Ok(placeholder) = CacheEngine::new(cfg.clone(), Arc::new(InactiveVolume)) {
                        task.engine = Arc::new(placeholder);
                    }
                    task.device_offline = true;
                    if !auto_recovered {
                        task.backend_mode = format!("{} 原盘待接管：{err}", letters.join("、"));
                    }
                    Err(err)
                }
            }
        } else if let TargetBackendConfig::DirectoryProxy {
            ref source_dir,
            ref mount_point,
        } = cfg.target
        {
            let safe_source = directory.ok_or("原目录不可访问")?;
            old_engine.shutdown().map_err(|e| format!("关闭旧缓存失败：{e}"))?;

            let slot_table = self.data_dir.join(format!("file_slots_{}.json", cfg.id));
            let vfs = Arc::new(crate::winfsp_fs::VirtualFileSpaceBackend::new(
                safe_source.clone(),
                slot_table,
            ));
            let mp = normalize_mount_point(mount_point.as_deref());
            let label = source_dir
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .map(|s| format!("{} (TurboCache)", s))
                .unwrap_or_else(|| "TurboCache".into());
            let new_engine = match open_file_cache(&cfg, &vfs) {
                Ok(e) => Arc::new(e),
                Err(e) => {
                    if let Ok(placeholder) = CacheEngine::new(cfg.clone(), Arc::new(InactiveVolume)) {
                        if let Some(task) = self.tasks.lock().unwrap().get_mut(id) {
                            task.engine = Arc::new(placeholder);
                            task.device_offline = true;
                        }
                    }
                    return Err(format!("启动缓存引擎失败: {}", e));
                }
            };
            let mut recovery_alert = None;
            let mount_res = new_engine
                .quarantine_unmapped_l2_writes(&self.data_dir.join("recovery"), |offset| {
                    vfs.quarantinable_address(offset)
                })
                .map_err(|e| format!("无法备份未知源文件的待写数据，原缓存已保留：{e}"))
                .and_then(|recovered| {
                    if let Some((count, path)) = recovered {
                        let message = format!("已另存 {count} 个找不到源文件的 L2 待写块：{}", path.display());
                        crate::log_util::log_info(&format!("[Recovery] {} {message}", cfg.id));
                        recovery_alert = Some(message);
                    }
                    crate::winfsp_fs::WinFspMountHandle::mount(
                        safe_source,
                        mp.clone(),
                        label,
                        vfs,
                        Arc::clone(&new_engine),
                        false,
                    )
                });
            match mount_res {
                Ok(handle) => {
                    clear_unc_probe_cache(source_dir);
                    let mut tasks = self.tasks.lock().unwrap();
                    let task = tasks.get_mut(id).ok_or_else(|| format!("任务 {id} 不存在"))?;
                    task.engine = new_engine;
                    task.winfsp_mounts = vec![handle];
                    task.volume_takeovers.clear();
                    task.mounted_drive = Some(mp.clone());
                    task.backend_mode = format!("WinFsp 加速盘 {} → {}", mp, source_dir.display());
                    task.device_offline = false;
                    task.safely_detached = false;
                    task.disconnect_failed = false;
                    task.reset_history();
                    if let Some(alert) = recovery_alert {
                        task.push_device_alert(alert);
                    } else if auto_recovered {
                        let msg = if had_dirty_bytes > 0 {
                            format!(
                                "目标盘已重新接入，暂存的 {:.1} MB 未落盘数据已全部安全写入并重新挂载 {}！",
                                had_dirty_bytes as f64 / 1_048_576.0,
                                mp
                            )
                        } else {
                            format!("检测到目标目录所在硬盘已重新接入，已自动重新挂载加速盘 {}。", mp)
                        };
                        crate::log_util::log_info(&format!("[Device] 任务 {} {}", id, msg));
                        task.push_device_alert(msg);
                    } else {
                        task.device_alert = None;
                    }
                    Ok(task.summary())
                }
                Err(err) => {
                    let _ = new_engine.shutdown();
                    if let Ok(placeholder) = CacheEngine::new(cfg.clone(), Arc::new(InactiveVolume)) {
                        if let Some(task) = self.tasks.lock().unwrap().get_mut(id) {
                            task.engine = Arc::new(placeholder);
                            task.device_offline = true;
                        }
                    }
                    Err(err)
                }
            }
        } else {
            Err("该任务类型不支持重新挂载".into())
        }
    }

    /// 安全刷盘并卸载加速盘/还原原盘符，供用户在拔出或弹出移动硬盘前一键安全断开
    #[cfg(windows)]
    pub fn eject_task(&self, id: &str) -> Result<TaskSummary, String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        let _guards = self.guard_writers(Some(id))?;
        let (cfg, engine, drives_label, is_whole_vol, mut volume_guids) = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or_else(|| format!("任务 {id} 不存在"))?;
            if task.safely_detached {
                let summary = task.summary();
                drop(tasks);
                self.write_store(&self.persisted_store())
                    .map_err(|e| format!("加速已断开，但无法保存断开状态：{e}"))?;
                return Ok(summary);
            }
            let cfg = task.engine.config();
            if matches!(cfg.target, TargetBackendConfig::FileImage { .. }) {
                return Err("块镜像测试任务无需弹出硬盘".into());
            }
            if task.winfsp_mounts.is_empty() && task.volume_takeovers.is_empty() && !task.disconnect_failed {
                return Err("该任务当前未挂载任何加速盘".into());
            }
            let drives = task.mounted_drives();
            let label = if drives.is_empty() {
                match &cfg.target {
                    TargetBackendConfig::DirectoryProxy { mount_point, .. } => normalize_mount_point(mount_point.as_deref()),
                    target => target.volume_letters().join("、"),
                }
            } else {
                drives.join("、")
            };
            let is_vol = cfg.target.is_windows_volume();
            let mut guids = Vec::with_capacity(task.volume_takeovers.len());
            for guard in &task.volume_takeovers {
                let record = guard.record();
                if !crate::volume_takeover::is_volume_identity_online(&record.volume_guid, record.volume_serial) {
                    return Err(format!("{} 的原卷未就绪，请勿拔盘", record.drive_letter));
                }
                guids.push(record.volume_guid.clone());
            }
            (cfg, Arc::clone(&task.engine), label, is_vol, guids)
        };
        if let TargetBackendConfig::DirectoryProxy { source_dir, .. } = &cfg.target {
            if let Some(guid) = crate::volume_takeover::directory_source(&self.data_dir, id, source_dir)?.1 {
                volume_guids.push(guid);
            }
        }

        // Freeze before unmounting. The dispatcher may still have queued
        // operations, so make the final flush after all callbacks have ended.
        engine.freeze_io();

        // 2. 从任务对象取出挂载句柄与接管守卫（锁外执行卸载与盘符还原）
        let (mut mounts, mut guards) = {
            let mut tasks = self.tasks.lock().unwrap();
            let task = tasks.get_mut(id).ok_or_else(|| format!("任务 {id} 不存在"))?;
            (
                std::mem::take(&mut task.winfsp_mounts),
                std::mem::take(&mut task.volume_takeovers),
            )
        };

        for mount in &mut mounts {
            mount.unmount_now();
        }
        drop(mounts);

        let drain = (|| -> io::Result<()> {
            engine.flush_all()?;
            for guid in &volume_guids {
                crate::volume_takeover::flush_volume(guid)?;
            }
            engine.shutdown()
        })();

        let mut restore_warnings = Vec::new();
        if drain.is_ok() {
            for guard in &mut guards {
                if let Err(err) = guard.restore_now() {
                    restore_warnings.push(err);
                }
            }
        }
        if drain.is_err() || !restore_warnings.is_empty() {
            let error = match drain {
                Err(e) => format!("最终刷盘未确认，请勿拔盘。已保留引擎以便重试：{e}"),
                Ok(()) => format!("原盘符还原失败，请勿拔盘：{}", restore_warnings.join("；")),
            };
            let mut tasks = self.tasks.lock().unwrap();
            let task = tasks.get_mut(id).ok_or("任务不存在")?;
            task.volume_takeovers = guards;
            task.mounted_drive = None;
            task.device_offline = true;
            task.disconnect_failed = true;
            task.backend_mode = error.clone();
            task.push_device_alert(error.clone());
            return Err(error);
        }
        drop(guards);

        let placeholder = Arc::new(
            CacheEngine::new(cfg.clone(), Arc::new(InactiveVolume))
                .map_err(|e| format!("重置占位引擎失败: {e}"))?,
        );

        let mut tasks = self.tasks.lock().unwrap();
        let task = tasks.get_mut(id).ok_or_else(|| format!("任务 {id} 不存在"))?;
        task.engine = placeholder;
        task.mounted_drive = None;
        task.device_offline = false;
        task.safely_detached = true;
        task.disconnect_failed = false;
        task.reset_history();

        let alert = if is_whole_vol {
            format!("已刷盘、停止接管并还原原盘符 {drives_label}。拔盘前请在 Windows 托盘安全弹出，等待系统确认。")
        } else if !volume_guids.is_empty() {
            format!("已刷盘并关闭加速盘 {drives_label}。拔盘前请在 Windows 托盘安全弹出，等待系统确认。")
        } else {
            format!("已刷盘并关闭加速盘 {drives_label}。")
        };
        task.backend_mode = if is_whole_vol {
            format!("已停止接管 {drives_label}（原盘符已还原）")
        } else {
            format!("已关闭加速盘 {drives_label}")
        };
        task.push_device_alert(alert.clone());
        let summary = task.summary();
        drop(tasks);
        self.write_store(&self.persisted_store())
            .map_err(|e| format!("加速已断开，但无法保存断开状态：{e}"))?;
        crate::log_util::log_info(&format!("[Device] 任务 {} 安全弹出完成: {}", id, alert));
        Ok(summary)
    }

    /// 检测硬盘热拔出与重新接入（支持后台定时巡检和 Windows WM_DEVICECHANGE 即时触发）
    #[cfg(windows)]
    pub fn check_device_health(&self) -> usize {
        let Ok(_change) = self.config_change.try_lock() else {
            return 0;
        };
        if self.shutting_down.load(Ordering::Acquire) {
            return 0;
        }

        enum ActiveProbe {
            Takeover {
                id: String,
                drives: Vec<(String, String, u32)>,
            },
            LocalDir {
                id: String,
                mount_drive: String,
            },
            UncDir {
                id: String,
                source_dir: PathBuf,
                mount_drive: String,
            },
        }

        let active_probes: Vec<ActiveProbe> = {
            let tasks = self.tasks.lock().unwrap();
            tasks
                .iter()
                .filter_map(|(id, task)| {
                    if task.device_offline || task.safely_detached {
                        return None;
                    }
                    if !task.volume_takeovers.is_empty() {
                        let drives = task
                            .volume_takeovers
                            .iter()
                            .map(|g| {
                                (
                                    g.record().drive_letter.clone(),
                                    g.record().volume_guid.clone(),
                                    g.record().volume_serial,
                                )
                            })
                            .collect();
                        return Some(ActiveProbe::Takeover {
                            id: id.clone(),
                            drives,
                        });
                    }
                    if !task.winfsp_mounts.is_empty() {
                        if let TargetBackendConfig::DirectoryProxy { source_dir, .. } =
                            task.engine.config().target
                        {
                            let mount_drive = task
                                .mounted_drive
                                .clone()
                                .unwrap_or_else(|| "加速盘".into());
                            if crate::volume_takeover::directory_volume_guid(&self.data_dir, id).is_some() {
                                return Some(ActiveProbe::LocalDir {
                                    id: id.clone(),
                                    mount_drive,
                                });
                            } else if is_unc_path(&source_dir)
                                || crate::volume_takeover::is_remote_drive_path(&source_dir)
                            {
                                return Some(ActiveProbe::UncDir {
                                    id: id.clone(),
                                    source_dir,
                                    mount_drive,
                                });
                            }
                        }
                    }
                    None
                })
                .collect()
        };

        let mut events = 0usize;

        for probe in active_probes {
            let (task_id, missing_label, is_network_share) = match &probe {
                ActiveProbe::Takeover { id, drives } => {
                    let missing: Vec<&str> = drives
                        .iter()
                        .filter(|(_, guid, serial)| !crate::volume_takeover::is_volume_identity_online(guid, *serial))
                        .map(|(drv, _, _)| drv.as_str())
                        .collect();
                    if missing.is_empty() {
                        continue;
                    }
                    // 短暂复核 250ms，避免瞬间抖动误报
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    let still_missing: Vec<&str> = drives
                        .iter()
                        .filter(|(_, guid, serial)| !crate::volume_takeover::is_volume_identity_online(guid, *serial))
                        .map(|(drv, _, _)| drv.as_str())
                        .collect();
                    if still_missing.is_empty() {
                        continue;
                    }
                    (id.clone(), still_missing.join("、"), false)
                }
                ActiveProbe::LocalDir {
                    id,
                    mount_drive,
                } => {
                    if crate::volume_takeover::is_directory_volume_online(&self.data_dir, id) {
                        continue;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    if crate::volume_takeover::is_directory_volume_online(&self.data_dir, id) {
                        continue;
                    }
                    (id.clone(), mount_drive.clone(), false)
                }
                ActiveProbe::UncDir {
                    id,
                    source_dir,
                    mount_drive,
                } => {
                    if is_online_unc_dir_reachable(source_dir) {
                        continue;
                    }
                    (id.clone(), mount_drive.clone(), true)
                }
            };

            // Keep the original backend alive for retry and drain all callbacks
            // before measuring the outstanding writes.
            let extracted = {
                let mut tasks = self.tasks.lock().unwrap();
                tasks.get_mut(&task_id).map(|task| {
                    let old_engine = Arc::clone(&task.engine);
                    let mounts = std::mem::take(&mut task.winfsp_mounts);
                    let guards = std::mem::take(&mut task.volume_takeovers);
                    task.mounted_drive = None;
                    task.device_offline = true;
                    task.safely_detached = false;
                    task.disconnect_failed = false;
                    (old_engine, mounts, guards)
                })
            };

            let Some((old_engine, mut mounts, mut guards)) = extracted else {
                continue;
            };

            old_engine.freeze_io();
            for mount in &mut mounts {
                mount.unmount_now();
            }
            drop(mounts);
            for guard in &mut guards {
                if crate::volume_takeover::is_volume_identity_online(&guard.record().volume_guid, guard.record().volume_serial) {
                    if let Err(error) = guard.restore_now() {
                        crate::log_util::log_info(&format!("[Device] {error}"));
                    }
                }
                guard.mark_detached_keep_journal();
            }
            let snap = old_engine.metrics_snapshot();
            let dirty_bytes = snap.l1_dirty_bytes.saturating_add(snap.l2_dirty_bytes);

            let mut tasks = self.tasks.lock().unwrap();
            if let Some(task) = tasks.get_mut(&task_id) {
                let alert = if dirty_bytes > 0 {
                    let dirty_mb = dirty_bytes as f64 / 1_048_576.0;
                    if is_network_share {
                        task.backend_mode = format!(
                            "⚠ 网络共享已断开（{} 离线，{:.1} MB 脏数据等待网络恢复）",
                            missing_label, dirty_mb
                        );
                        format!(
                            "警告：检测到网络共享 {} 在仍有 {:.1} MB 未落盘数据时断开！已自动卸载加速盘并暂存未写数据，网络恢复后将自动重连并继续刷盘！",
                            missing_label, dirty_mb
                        )
                    } else {
                        task.backend_mode = format!(
                            "⚠ 硬件已拔出（{} 离线，{:.1} MB 脏数据等待重插恢复）",
                            missing_label, dirty_mb
                        );
                        format!(
                            "警告：检测到硬盘 {} 在仍有 {:.1} MB 未落盘数据时被拔出！已自动卸载加速盘并暂存未写数据，请尽快重新插回该硬盘以自动继续刷盘！",
                            missing_label, dirty_mb
                        )
                    }
                } else if is_network_share {
                    task.backend_mode = format!("网络共享已断开（{} 离线，等待网络恢复）", missing_label);
                    format!(
                        "检测到网络共享 {} 已断开，已自动卸载加速盘以避免无效读写；网络恢复后将自动重连。",
                        missing_label
                    )
                } else {
                    task.backend_mode = format!("硬件已拔出（{} 离线，等待重新插回）", missing_label);
                    format!(
                        "检测到硬盘 {} 已拔出或断开，已自动卸载加速盘以避免无效读写；重新插回硬盘后将自动恢复加速。",
                        missing_label
                    )
                };
                crate::log_util::log_info(&format!("[Device] 任务 {} {}", task_id, alert));
                task.push_device_alert(alert);
                events += 1;
            }
        }

        // 第二阶段：检查已离线的任务是否已重新插回硬盘，若在线则自动恢复接管与刷盘
        let offline_tasks: Vec<(String, TargetBackendConfig)> = {
            let tasks = self.tasks.lock().unwrap();
            tasks
                .iter()
                .filter_map(|(id, t)| {
                    if t.device_offline && !t.safely_detached && !t.disconnect_failed {
                        Some((id.clone(), t.engine.config().target))
                    } else {
                        None
                    }
                })
                .collect()
        };

        for (task_id, target) in offline_tasks {
            let ready = match &target {
                TargetBackendConfig::WindowsVolume { volume_letter } => {
                    crate::volume_takeover::is_drive_ready_for_takeover(
                        &self.data_dir,
                        &task_id,
                        volume_letter,
                    )
                }
                TargetBackendConfig::WindowsVolumeGroup { volume_letters } => {
                    !volume_letters.is_empty()
                        && volume_letters.iter().all(|l| {
                            crate::volume_takeover::is_drive_ready_for_takeover(&self.data_dir, &task_id, l)
                        })
                }
                TargetBackendConfig::DirectoryProxy { source_dir, .. } => {
                    is_directory_proxy_ready(&self.data_dir, &task_id, source_dir)
                }
                TargetBackendConfig::FileImage { .. } => false,
            };

            if ready {
                if self.reattach_task_locked(&task_id, true).is_ok() {
                    events += 1;
                }
            }
        }

        // 第三阶段：如果之前离线删除过任务（保留了孤儿恢复日志），原盘重插后顺带自动还原其原盘符！
        let protected_drives: Vec<String> = {
            let tasks = self.tasks.lock().unwrap();
            tasks
                .values()
                .flat_map(|t| {
                    let mut drives: Vec<String> = t
                        .volume_takeovers
                        .iter()
                        .map(|g| g.record().drive_letter.clone())
                        .collect();
                    if t.device_offline {
                        drives.extend(t.engine.config().target.volume_letters().iter().cloned());
                    }
                    drives
                })
                .collect()
        };
        let restored_orphans =
            crate::volume_takeover::restore_orphan_records(&self.data_dir, &protected_drives);
        for drv in restored_orphans {
            crate::log_util::log_info(&format!("[Device] 已自动还原残留原盘符 {}", drv));
            events += 1;
        }

        events
    }

    #[cfg(windows)]
    pub fn restore_orphan_takeovers(&self) -> Vec<String> {
        let _change = self.config_change.lock().unwrap();
        let protected: Vec<String> = {
            let tasks = self.tasks.lock().unwrap();
            tasks
                .values()
                .flat_map(|t| {
                    let mut drives: Vec<String> = t
                        .volume_takeovers
                        .iter()
                        .map(|g| g.record().drive_letter.clone())
                        .collect();
                    if t.device_offline {
                        drives.extend(t.engine.config().target.volume_letters().iter().cloned());
                    }
                    drives
                })
                .collect()
        };
        crate::volume_takeover::restore_orphan_records(&self.data_dir, &protected)
    }

    pub fn list_tasks(&self) -> Vec<TaskSummary> {
        let mut items: Vec<TaskSummary> = self
            .tasks
            .lock()
            .unwrap()
            .values()
            .map(ManagedTask::summary)
            .collect();
        items.sort_by(|a, b| a.config.id.cmp(&b.config.id));
        items
    }

    pub fn task_history(&self, id: &str) -> Option<Vec<ThroughputSample>> {
        let tasks = self.tasks.lock().unwrap();
        tasks.get(id).map(|task| task.history.iter().cloned().collect())
    }

    pub fn get_task_summary(&self, id: &str) -> Option<TaskSummary> {
        let g = self.tasks.lock().unwrap();
        g.get(id).map(ManagedTask::summary)
    }

    #[cfg(windows)]
    pub fn benchmark_task(
        &self,
        id: &str,
        request: &crate::benchmark::task::TaskBenchmarkRequest,
    ) -> Result<crate::benchmark::task::TaskBenchmarkReport, String> {
        let _bench = self
            .benchmark_lock
            .try_lock()
            .map_err(|_| "已有跑分任务正在运行，请等待完成")?;
        // 仅在短临界区内拍快照，跑分执行期间不阻塞设备巡检、安全断开与退出
        let (source, mount, engine, local_volume) = {
            let _change = self
                .config_change
                .try_lock()
                .map_err(|_| "任务配置正在变更，请稍后重试")?;
            self.ensure_not_shutting_down()?;
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or("任务不存在")?;
            if task.device_offline || task.safely_detached || task.disconnect_failed {
                return Err("所选任务当前离线或未连接，无法执行跑分".into());
            }
            let (source, local_volume, drive) = match task.engine.config().target {
                TargetBackendConfig::DirectoryProxy { source_dir, .. } => {
                    if task.winfsp_mounts.is_empty() {
                        return Err("请先挂载所选加速任务".into());
                    }
                    let (safe_source, local_guid) =
                        crate::volume_takeover::directory_source(&self.data_dir, id, &source_dir)?;
                    (safe_source, local_guid.is_some(), task.mounted_drive.as_deref().ok_or("请先挂载所选加速任务")?)
                }
                TargetBackendConfig::WindowsVolume { .. } | TargetBackendConfig::WindowsVolumeGroup { .. } => {
                    if !task.is_winfsp_takeover_active() {
                        return Err("原盘接管未完整就绪，无法执行跑分".into());
                    }
                    let guard = task.volume_takeovers.iter()
                        .find(|guard| request.volume_letter.as_deref().map_or(true, |letter| guard.record().drive_letter.eq_ignore_ascii_case(letter)))
                        .ok_or("当前原盘模式没有可用的直通测试路径")?;
                    (guard.source_root_path(), true, guard.record().drive_letter.as_str())
                }
                TargetBackendConfig::FileImage { .. } => {
                    return Err("文件镜像任务没有可用的加速文件路径".into());
                }
            };
            let mount = PathBuf::from(format!("{}\\", drive.trim_end_matches('\\')));
            (source, mount, Arc::clone(&task.engine), local_volume)
        };
        if engine.metrics_snapshot().paused {
            return Err("请先恢复所选任务的缓存".into());
        }
        crate::benchmark::task::run(
            &source,
            &mount,
            &engine,
            local_volume,
            request,
        )
    }

    pub fn delete_task(&self, id: &str) -> Result<(), String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        #[cfg(windows)]
        let _guards = self.guard_writers(Some(id))?;
        // 删除前先刷盘校验：若仍有脏数据或未挂载/离线待写日志，中止删除以保留重试机会，避免数据丢失！
        let (pre_engine, cfg) = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or_else(|| format!("任务 {} 不存在", id))?;
            #[cfg(windows)]
            let skip_flush = task.is_kernel_native();
            #[cfg(not(windows))]
            let skip_flush = false;
            let cfg = task.engine.config();
            let snap = task.engine.metrics_snapshot();
            let unmounted = Self::task_is_unmounted(task);
            if unmounted
                && (snap.l1_dirty_blocks > 0
                    || snap.l2_dirty_blocks > 0
                    || l2_has_pending_log(&cfg).map_err(|e| e.to_string())?)
            {
                return Err("请先插回原盘并完成恢复。离线或未挂载任务仍有未写入的数据".into());
            }
            let flush_eng = if !skip_flush && (snap.l1_dirty_blocks > 0 || snap.l2_dirty_blocks > 0) {
                Some(Arc::clone(&task.engine))
            } else {
                None
            };
            (flush_eng, cfg)
        };
        if let Some(eng) = pre_engine {
            eng.flush_all().map_err(|e| {
                format!("删除任务前刷盘失败（已保留任务以便重试，防止脏数据丢失）：{e}")
            })?;
        }

        // 先在任务留在表内的前提下冻结 I/O 并取出挂载/接管句柄（锁外卸载与删缓存，失败时保留任务可重试）
        #[cfg(windows)]
        let (engine, mut mounts, mut guards, native) = {
            let mut tasks = self.tasks.lock().unwrap();
            let task = tasks.get_mut(id).ok_or_else(|| format!("任务 {} 不存在", id))?;
            let engine = Arc::clone(&task.engine);
            let mounts = std::mem::take(&mut task.winfsp_mounts);
            let guards = std::mem::take(&mut task.volume_takeovers);
            let native = task.native.take();
            (engine, mounts, guards, native)
        };
        #[cfg(not(windows))]
        let engine = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or_else(|| format!("任务 {} 不存在", id))?;
            Arc::clone(&task.engine)
        };

        engine.freeze_io();
        #[cfg(windows)]
        {
            drop(native);
            for mount in &mut mounts {
                mount.unmount_now();
            }
            drop(mounts);
        }

        if let Err(err) = engine.remove_cache() {
            let message = format!("删除任务时刷盘/移除缓存失败，已保留任务以便重试：{err}");
            let mut tasks = self.tasks.lock().unwrap();
            if let Some(task) = tasks.get_mut(id) {
                #[cfg(windows)]
                {
                    task.volume_takeovers = guards;
                }
                task.mounted_drive = None;
                task.device_offline = true;
                task.disconnect_failed = true;
                task.backend_mode = message.clone();
                task.push_device_alert(message.clone());
            }
            return Err(message);
        }

        #[cfg(windows)]
        for guard in &mut guards {
            if let Err(err) = guard.restore_now() {
                eprintln!("[TurboCache] 删除任务时还原原盘符警告: {err}");
            }
        }
        #[cfg(windows)]
        drop(guards);

        {
            let mut tasks = self.tasks.lock().unwrap();
            tasks.remove(id);
        }
        #[cfg(windows)]
        crate::volume_takeover::cleanup_task_identity(&self.data_dir, id);
        let release_res = release_l2_allocation(&cfg, None).map_err(|e| e.to_string());
        self.save_to_disk();
        self.rebalance_pool_if_shared(cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled));
        release_res?;
        Ok(())
    }

    pub fn clear_task_cache(&self, id: &str, force: bool) -> Result<(), String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        let (engine, cfg, unmounted, has_dirty, dirty_bytes) = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or_else(|| format!("任务 {} 不存在", id))?;
            if task.disconnect_failed {
                return Err("断开未完成，请先处理断开重试后再清空缓存".into());
            }
            let cfg = task.engine.config();
            let snap = task.engine.metrics_snapshot();
            let unmounted = Self::task_is_unmounted(task);

            let dirty_bytes = snap.l1_dirty_bytes.saturating_add(snap.l2_dirty_bytes);
            let has_dirty = snap.l1_dirty_blocks > 0
                || snap.l2_dirty_blocks > 0
                || l2_has_pending_log(&cfg).map_err(|e| e.to_string())?;

            if unmounted && has_dirty && !force {
                return Err("原盘未连接且仍有待写数据，请确认放弃待写数据后再强制清空，或插回原盘完成恢复".into());
            }
            (Arc::clone(&task.engine), cfg, unmounted, has_dirty, dirty_bytes)
        };

        if unmounted && has_dirty && force {
            engine.force_clear_cache().map_err(|e| e.to_string())?;
        } else {
            engine.clear_cache().map_err(|e| e.to_string())?;
        }

        // 离线/已断开任务可能持有 InactiveVolume 占位引擎（未打开 L2），同步清除磁盘上的 L2 索引（强制模式同时清除 .dirty.wal）
        if unmounted {
            if let Some(path) = cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled) {
                let child = turbocache_core::l2::L2SsdCache::task_storage_path(path, &cfg.id);
                let suffixes: &[&str] = if force {
                    &[".dirty.wal", ".idx.bin", ".idx.json"]
                } else {
                    &[".idx.bin", ".idx.json"]
                };
                for suffix in suffixes {
                    match std::fs::remove_file(pool_sidecar(&child, suffix)) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("清理离线 L2 缓存文件失败：{e}")),
                    }
                }
            }
            if has_dirty && force {
                if let Some(task) = self.tasks.lock().unwrap().get_mut(id) {
                    if task.device_offline {
                        task.backend_mode = "等待原盘连接（已强制清空缓存与待写数据）".into();
                        task.device_alert = None;
                    }
                }
                crate::log_util::log_info(&format!(
                    "[Device] 任务 {} 用户已强制清空离线缓存与待写数据（约 {:.1} MB）",
                    id,
                    dirty_bytes as f64 / 1_048_576.0
                ));
            }
        }
        Ok(())
    }

    pub fn update_task(&self, id: &str, mut cfg: CacheTaskConfig) -> Result<CacheTaskConfig, String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        let (engine, old) = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or_else(|| format!("任务 {} 不存在", id))?;
            if task.disconnect_failed {
                return Err("断开未完成，请先处理断开重试后再编辑配置".into());
            }
            let old = task.engine.config();
            let snap = task.engine.metrics_snapshot();
            if Self::task_is_unmounted(task)
                && (snap.l1_dirty_blocks > 0
                    || snap.l2_dirty_blocks > 0
                    || l2_has_pending_log(&old).map_err(|e| e.to_string())?)
            {
                return Err("原盘离线或未挂载且仍有待写数据，请先插回原盘恢复后再编辑配置".into());
            }
            (Arc::clone(&task.engine), old)
        };
        cfg.id = old.id.clone();
        cfg.prefetch.snapshot_path = Some(self.default_prefetch_snapshot_path(&old.id));
        #[cfg(windows)]
        if old.target.is_windows_volume() && cfg.target.is_windows_volume()
            && old.target.volume_letters() != cfg.target.volume_letters()
        {
            return self.join_volume_targets(id, &old, cfg);
        }
        cfg.target = old.target.clone();
        cfg.validate()?;
        #[cfg(windows)]
        self.validate_volume_targets(&cfg, Some(id))?;
        let target_pool = cfg.l2_storage_path.clone().filter(|_| cfg.l2_enabled);
        self.prepare_shared_l2_for_task(&mut cfg, Some(&old))?;
        let apply = (|| {
            self.check_l2_binding(&mut cfg, Some(&old), true)?;
            if cfg.l2_auto_size
                && old.l2_enabled
                && cfg.block_size == old.block_size
                && cfg.l2_storage_path.as_ref().zip(old.l2_storage_path.as_ref())
                    .is_some_and(|(new, previous)| same_path(new, previous))
            {
                engine.update_config_preserving_l2(cfg)
            } else {
                engine.update_config(cfg)
            }.map_err(|e| e.to_string())
        })();
        if let Err(err) = apply {
            self.rebalance_pool_if_shared(target_pool.as_deref());
            return Err(err);
        }
        #[cfg(windows)]
        if old.target.is_windows_volume() {
            if let Some(task) = self.tasks.lock().unwrap().get_mut(id) {
                if task.is_kernel_native() && !task.native_paused {
                    let _ = task.start_native(&self.data_dir);
                }
            }
        }
        let current = engine.config();
        self.save_to_disk();
        release_l2_allocation(&old, Some(&current)).map_err(|e| e.to_string())?;
        // 如果任务离开了旧共享池，或缩小/切换了池内配额，自动把空出来的空间分给池内其他自动分配任务
        let old_pool = old.l2_storage_path.as_deref().filter(|_| old.l2_enabled);
        let cur_pool = current.l2_storage_path.as_deref().filter(|_| current.l2_enabled);
        if let Some(p) = old_pool {
            if cur_pool.map_or(true, |c| !same_path(p, c)) {
                self.rebalance_pool_if_shared(Some(p));
            }
        }
        self.rebalance_pool_if_shared(cur_pool);
        Ok(current)
    }

    #[cfg(windows)]
    fn join_volume_targets(
        &self,
        id: &str,
        old: &CacheTaskConfig,
        mut cfg: CacheTaskConfig,
    ) -> Result<CacheTaskConfig, String> {
        let TargetBackendConfig::WindowsVolumeGroup { volume_letters } = &mut cfg.target else {
            return Err("请保留原有盘符，再选择要加入的盘".into());
        };
        for letter in &mut *volume_letters {
            let normalized = crate::kernel_volume::normalize_letter(letter).ok_or("无效的源盘符")?;
            *letter = format!("{normalized}:");
        }
        if old.target.volume_letters().iter().any(|letter| !volume_letters.contains(letter)) {
            return Err("请保留原有盘符，再选择要加入的盘".into());
        }
        cfg.validate()?;
        self.validate_volume_targets(&cfg, Some(id))?;
        let _guards = self.guard_writers(Some(id))?;
        let current_engine = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or("任务不存在")?;
            if !task.is_winfsp_takeover_active() {
                return Err("请先完成原任务的原盘接管，再加入新盘".into());
            }
            Arc::clone(&task.engine)
        };
        let target_pool = cfg.l2_storage_path.clone().filter(|_| cfg.l2_enabled);
        self.prepare_shared_l2_for_task(&mut cfg, Some(old))?;
        let prep = (|| -> Result<(), String> {
            self.check_l2_binding(&mut cfg, Some(old), true)?;
            current_engine.pause().map_err(|e| format!("加入新盘前刷盘失败：{e}"))?;
            Ok(())
        })();
        if let Err(err) = prep {
            self.rebalance_pool_if_shared(target_pool.as_deref());
            return Err(err);
        }
        let (mut mounts, mut guards) = {
            let mut tasks = self.tasks.lock().unwrap();
            let task = tasks.get_mut(id).ok_or("任务不存在")?;
            task.mounted_drive = None;
            (
                std::mem::take(&mut task.winfsp_mounts),
                std::mem::take(&mut task.volume_takeovers),
            )
        };
        for mount in &mut mounts {
            mount.unmount_now();
        }
        drop(mounts);
        let shutdown_res = current_engine.shutdown().map_err(|e| format!("关闭旧缓存引擎失败：{e}"));
        for guard in &mut guards {
            if let Err(err) = guard.restore_now() {
                crate::log_util::log_info(&format!("[Device] 合并原盘前还原旧盘符警告：{err}"));
            }
        }
        drop(guards);

        let added_letters: Vec<String> = cfg
            .target
            .volume_letters()
            .iter()
            .filter(|l| !old.target.volume_letters().contains(l))
            .cloned()
            .collect();
        let updated = shutdown_res
            .and_then(|_| start_winfsp_takeover(&self.data_dir, &cfg, cfg.target.volume_letters()));
        let (desired, started) = match updated {
            Ok(started) => (Ok(cfg), Ok(started)),
            Err(error) => {
                for letter in &added_letters {
                    crate::volume_takeover::remove_device_binding_file(&self.data_dir, id, letter);
                }
                let restored = start_winfsp_takeover(&self.data_dir, old, old.target.volume_letters());
                (Err(error), restored)
            }
        };
        {
            let mut tasks = self.tasks.lock().unwrap();
            let task = tasks.get_mut(id).ok_or("任务不存在")?;
            match started {
                Ok((engine, mounts, guards, mode, recovery_alert)) => {
                    task.engine = engine;
                    task.mounted_drive = guards.first().map(|g| g.record().drive_letter.clone());
                    task.winfsp_mounts = mounts;
                    task.volume_takeovers = guards;
                    task.backend_mode = mode;
                    task.device_offline = false;
                    task.disconnect_failed = false;
                    task.reset_history();
                    if let Some(alert) = recovery_alert {
                        task.push_device_alert(alert);
                    }
                }
                Err(error) => {
                    if let Ok(placeholder) = CacheEngine::new(old.clone(), Arc::new(InactiveVolume)) {
                        task.engine = Arc::new(placeholder);
                    }
                    task.device_offline = true;
                    task.backend_mode = format!("原任务待重新接管：{error}");
                }
            }
        }
        self.save_to_disk();
        let cfg = match desired {
            Ok(cfg) => cfg,
            Err(err) => {
                self.rebalance_pool_if_shared(target_pool.as_deref());
                return Err(err);
            }
        };
        release_l2_allocation(old, Some(&cfg)).map_err(|e| e.to_string())?;
        let old_pool = old.l2_storage_path.as_deref().filter(|_| old.l2_enabled);
        let cur_pool = cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled);
        if let Some(p) = old_pool {
            if cur_pool.map_or(true, |c| !same_path(p, c)) {
                self.rebalance_pool_if_shared(Some(p));
            }
        }
        self.rebalance_pool_if_shared(cur_pool);
        Ok(cfg)
    }

    #[cfg(windows)]
    pub fn control_native(&self, id: &str, action: &str) -> Result<(), String> {
        let _change = self.config_change.lock().unwrap();
        if matches!(action, "resume" | "clear") {
            let saved = self.tasks.lock().unwrap().get(id)
                .ok_or("任务不存在")?.engine.config();
            let mut cfg = saved.clone();
            self.check_l2_binding(&mut cfg, Some(&saved), true)?;
        }
        let mut tasks = self.tasks.lock().unwrap();
        let task = tasks.get_mut(id).ok_or("任务不存在")?;
        match action {
            "pause" if task.native.is_some() => {
                task.native = None;
                task.native_paused = true;
                task.backend_mode = "原盘 L2 已暂停".into();
                Ok(())
            }
            "resume" => task.start_native(&self.data_dir),
            "clear" if task.summary().native_volume_active => task.start_native(&self.data_dir),
            "flush" => Err("原盘 L2 仅读取，写入直接由 Windows 处理".into()),
            _ => Err("原盘 L2 当前无法执行此操作".into()),
        }
    }

    fn check_l2_binding(
        &self, cfg: &mut CacheTaskConfig, previous: Option<&CacheTaskConfig>, require_registered: bool,
    ) -> Result<(), String> {
        let storages = self.l2_storages.lock().unwrap();
        if let TargetBackendConfig::FileImage { path: target, .. } = &cfg.target {
            if storages.iter().any(|storage| same_path(&storage.path, target)) {
                return Err("L2 存储文件不能作为加速目标".into());
            }
        }
        if !cfg.l2_enabled {
            return Ok(());
        }
        let path = cfg.l2_storage_path.as_ref().ok_or("请选择 L2 存储")?;
        let existing = previous.and_then(|old| old.l2_storage_path.as_ref());
        if require_registered && !existing.is_some_and(|old| same_path(old, path))
            && l2_has_pending_log(cfg).map_err(|e| e.to_string())?
        {
            return Err("L2 存储仍有待恢复的写入，请用原任务和原盘完成恢复后再绑定".into());
        }
        if let Some(storage) = storages.iter().find(|item| same_path(&item.path, path)) {
            if cfg.l2_size_mb > storage.size_mb {
                return Err(format!("任务的 L2 容量不能超过存储容量 {} MB", storage.size_mb));
            }
            if storage.shared {
                if !storage.path.is_dir() || cfg.id.len() > 100 {
                    return Err("共享 L2 存储目录不存在，或任务 ID 过长".into());
                }
                let task_file = turbocache_core::l2::L2SsdCache::task_storage_path(&storage.path, &cfg.id);
                let allocated = self.pool_reservations(&storage.path, Some(&cfg.id)).map_err(|e| e.to_string())?;
                let free = storage.size_mb.saturating_sub(allocated);
                if cfg.l2_size_mb > free {
                    return Err(format!("共享 L2 存储只剩 {free} MiB 可分配"));
                }
                if task_file.exists() && !task_file.symlink_metadata().is_ok_and(|m| m.file_type().is_file()) {
                    return Err("任务缓存分配不是普通文件".into());
                }
                cfg.l2_storage_path = Some(storage.path.clone());
                return Ok(());
            }
            if !storage.path.is_file() {
                return Err(format!("找不到 L2 存储文件：{}", storage.path.display()));
            }
            cfg.l2_storage_path = Some(storage.path.clone());
        } else if path.is_dir() || (require_registered && !existing.is_some_and(|old| same_path(old, path))) {
            return Err("请先在 L2 存储管理中创建存储".into());
        } else if require_registered && !path.is_file() {
            return Err(format!("找不到 L2 存储文件：{}", path.display()));
        }
        let path = cfg.l2_storage_path.as_ref().unwrap();
        if matches!(&cfg.target, TargetBackendConfig::FileImage { path: target, .. } if same_path(target, path)) {
            return Err("缓存文件和目标镜像必须使用不同的路径".into());
        }
        if let Some(task_id) = self.l2_owner(path, previous.map(|old| old.id.as_str())) {
            return Err(format!("该 L2 存储已分配给任务 {task_id}"));
        }
        Ok(())
    }

    fn l2_owner(&self, path: &Path, exclude: Option<&str>) -> Option<String> {
        self.l2_owners(path, exclude).into_iter().next()
    }

    fn l2_owners(&self, path: &Path, exclude: Option<&str>) -> Vec<String> {
        let mut owners: Vec<_> = self.tasks.lock().unwrap().values().filter_map(|task| {
            let cfg = task.engine.config();
            (exclude != Some(cfg.id.as_str())
                && cfg.l2_enabled
                && cfg.l2_storage_path.as_ref().is_some_and(|other| same_path(other, path)))
                .then_some(cfg.id)
        }).collect();
        owners.sort();
        owners
    }

    fn pool_reservations(&self, path: &Path, exclude: Option<&str>) -> io::Result<u64> {
        use turbocache_core::l2::L2SsdCache;
        let excluded_file = exclude.map(|id| L2SsdCache::task_storage_path(path, id));
        let mut total = pool_allocated_mb(path, excluded_file.as_deref())?;
        for task in self.tasks.lock().unwrap().values() {
            let cfg = task.engine.config();
            if Some(cfg.id.as_str()) == exclude || !cfg.l2_enabled || !cfg.l2_storage_path.as_ref()
                .is_some_and(|active| same_path(active, path))
            {
                continue;
            }
            let child = L2SsdCache::task_storage_path(path, &cfg.id);
            let stored = std::fs::metadata(child).map(|m| m.len().div_ceil(1_048_576)).unwrap_or(0);
            total = total.saturating_add(cfg.l2_size_mb.saturating_sub(stored));
        }
        Ok(total)
    }

    fn shared_pool_size(&self, path: &Path) -> Option<(PathBuf, u64)> {
        self.l2_storages
            .lock()
            .unwrap()
            .iter()
            .find(|v| v.shared && same_path(&v.path, path))
            .map(|v| (v.path.clone(), v.size_mb))
    }

    fn is_task_auto_flexible(task: &ManagedTask) -> bool {
        let cfg = task.engine.config();
        if !cfg.l2_enabled || !cfg.l2_auto_size || task.disconnect_failed {
            return false;
        }
        #[cfg(windows)]
        if task.is_kernel_native() {
            return false;
        }
        if Self::task_is_unmounted(task) {
            let snap = task.engine.metrics_snapshot();
            if snap.l1_dirty_blocks > 0
                || snap.l2_dirty_blocks > 0
                || l2_has_pending_log(&cfg).unwrap_or(true)
            {
                return false;
            }
        }
        true
    }

    /// 统计共享 L2 池中的自动分配任务列表与固定占用容量（MiB）
    fn shared_pool_breakdown(&self, pool_path: &Path, exclude: Option<&str>) -> Result<(Vec<String>, u64), String> {
        use turbocache_core::l2::L2SsdCache;
        let mut auto_ids: Vec<String> = Vec::new();
        let mut excluded_files: Vec<PathBuf> = Vec::new();
        if let Some(ex) = exclude {
            excluded_files.push(L2SsdCache::task_storage_path(pool_path, ex));
        }

        let mut fixed_pending_delta: u64 = 0;
        {
            let tasks = self.tasks.lock().unwrap();
            for task in tasks.values() {
                let cfg = task.engine.config();
                if Some(cfg.id.as_str()) == exclude
                    || !cfg.l2_enabled
                    || !cfg.l2_storage_path.as_ref().is_some_and(|p| same_path(p, pool_path))
                {
                    continue;
                }
                if Self::is_task_auto_flexible(task) {
                    auto_ids.push(cfg.id.clone());
                    excluded_files.push(L2SsdCache::task_storage_path(pool_path, &cfg.id));
                } else {
                    let child = L2SsdCache::task_storage_path(pool_path, &cfg.id);
                    let stored = std::fs::metadata(child)
                        .map(|m| m.len().div_ceil(1_048_576))
                        .unwrap_or(0);
                    fixed_pending_delta =
                        fixed_pending_delta.saturating_add(cfg.l2_size_mb.saturating_sub(stored));
                }
            }
        }
        auto_ids.sort();
        let disk_fixed = pool_allocated_mb_excluding(pool_path, &excluded_files)
            .map_err(|e| e.to_string())?;
        Ok((auto_ids, disk_fixed.saturating_add(fixed_pending_delta)))
    }

    /// 在新增或更新任务前，校验并自动再平衡共享 L2 池中的自动分配任务容量
    fn prepare_shared_l2_for_task(
        &self,
        cfg: &mut CacheTaskConfig,
        previous: Option<&CacheTaskConfig>,
    ) -> Result<(), String> {
        if !cfg.l2_enabled {
            cfg.l2_auto_size = false;
            return Ok(());
        }
        let Some(path) = cfg.l2_storage_path.as_deref() else {
            return Ok(());
        };
        let Some((pool_path, pool_size_mb)) = self.shared_pool_size(path) else {
            // 独占 L2 卷不支持共享池自动均分
            cfg.l2_auto_size = false;
            return Ok(());
        };
        if !pool_path.is_dir() {
            return Err("共享 L2 存储目录不存在".into());
        }
        let exclude = previous.map(|p| p.id.as_str()).or(Some(cfg.id.as_str()));
        let assigned = self.rebalance_shared_pool_for_change(
            &pool_path,
            pool_size_mb,
            Some((&cfg.id, cfg.l2_auto_size, cfg.l2_size_mb)),
            exclude,
            true,
        )?;
        if cfg.l2_auto_size {
            if let Some(mb) = assigned {
                cfg.l2_size_mb = mb;
            }
        }
        Ok(())
    }

    fn rebalance_pool_if_shared(&self, path: Option<&Path>) {
        let Some(p) = path else {
            return;
        };
        let Some((pool_path, pool_size_mb)) = self.shared_pool_size(p) else {
            return;
        };
        if self
            .rebalance_shared_pool_for_change(&pool_path, pool_size_mb, None, None, true)
            .is_ok()
        {
            self.save_to_disk();
        }
    }

    fn rebalance_shared_pool_for_change(
        &self,
        pool_path: &Path,
        pool_size_mb: u64,
        incoming: Option<(&str, bool, u64)>,
        exclude_id: Option<&str>,
        preserve_read_cache: bool,
    ) -> Result<Option<u64>, String> {
        let (existing_auto_ids, mut fixed_mb) = self.shared_pool_breakdown(pool_path, exclude_id)?;
        let mut all_auto_ids = existing_auto_ids.clone();
        if let Some((inc_id, inc_auto, inc_mb)) = incoming {
            if inc_auto {
                if !all_auto_ids.iter().any(|x| x == inc_id) {
                    all_auto_ids.push(inc_id.to_string());
                }
            } else {
                fixed_mb = fixed_mb.saturating_add(inc_mb);
            }
        }
        all_auto_ids.sort();

        if fixed_mb > pool_size_mb {
            let free = pool_size_mb.saturating_sub(fixed_mb.saturating_sub(incoming.map_or(0, |(_, a, m)| if a { 0 } else { m })));
            return Err(format!("共享 L2 存储仅剩 {free} MiB 可用于固定分配"));
        }
        let elastic_mb = pool_size_mb - fixed_mb;
        if all_auto_ids.is_empty() {
            return Ok(incoming.map(|(_, _, mb)| mb));
        }
        let n = all_auto_ids.len() as u64;
        if elastic_mb < n {
            return Err(format!(
                "共享 L2 剩余 {elastic_mb} MiB，不足以为 {n} 个自动分配任务各分配至少 1 MiB"
            ));
        }

        let engines: HashMap<_, _> = if preserve_read_cache {
            let tasks = self.tasks.lock().unwrap();
            all_auto_ids.iter().filter_map(|id| {
                let task = tasks.get(id)?;
                let cfg = task.engine.config();
                cfg.l2_storage_path.as_deref()
                    .filter(|path| cfg.l2_enabled && same_path(path, pool_path))?;
                Some((id.clone(), Arc::clone(&task.engine)))
            }).collect()
        } else {
            HashMap::new()
        };
        let mut floors = Vec::with_capacity(all_auto_ids.len());
        for id in all_auto_ids {
            let occupied = engines.get(&id).map_or(Ok(0), |engine| engine.retained_l2_mb())
                .map_err(|error| format!("无法确认任务「{id}」的 L2 已用空间：{error}"))?;
            floors.push((id, occupied.max(1)));
        }
        let protected_mb = floors.iter().fold(0u64, |sum, (_, floor)| sum.saturating_add(*floor));
        if protected_mb > elastic_mb {
            return Err(format!(
                "共享 L2 剩余 {elastic_mb} MiB，保留已有缓存并分配任务至少需要 {protected_mb} MiB"
            ));
        }
        // Reserve the cache tails that exceed an even share, then split only
        // the remaining space. Slot offsets can be far beyond the used bytes.
        floors.sort_by(|(id_a, a), (id_b, b)| b.cmp(a).then_with(|| id_a.cmp(id_b)));
        let mut remaining = elastic_mb;
        let mut targets = Vec::with_capacity(floors.len());
        let mut held = 0;
        for (_, floor) in &floors {
            let split = (floors.len() - held) as u64;
            if *floor <= remaining / split {
                break;
            }
            remaining -= *floor;
            held += 1;
        }
        let mut shareable = floors.split_off(held);
        targets.extend(floors);
        if !shareable.is_empty() {
            shareable.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
            let split = shareable.len() as u64;
            targets.extend(shareable.into_iter().enumerate().map(|(i, (id, _))| {
                (id, remaining / split + u64::from((i as u64) < remaining % split))
            }));
        }

        let incoming_id = incoming.map(|(id, _, _)| id);
        let incoming_share = incoming_id
            .and_then(|iid| targets.iter().find(|(tid, _)| tid == iid).map(|(_, mb)| *mb));

        // 取出需要调整的已有自动任务：先缩容、再扩容，保证磁盘占用峰值始终不超共享池总容量
        let mut updates: Vec<(String, Arc<CacheEngine>, CacheTaskConfig, u64)> = Vec::new();
        {
            let tasks = self.tasks.lock().unwrap();
            for (tid, new_mb) in targets.drain(..) {
                if Some(tid.as_str()) == incoming_id {
                    continue;
                }
                if let Some(task) = tasks.get(&tid) {
                    let cur_cfg = task.engine.config();
                    if cur_cfg.l2_size_mb != new_mb {
                        updates.push((tid, Arc::clone(&task.engine), cur_cfg, new_mb));
                    }
                }
            }
        }
        updates.sort_by_key(|(_, _, old_cfg, new_mb)| if *new_mb < old_cfg.l2_size_mb { 0u8 } else { 1u8 });

        let mut applied: Vec<(Arc<CacheEngine>, CacheTaskConfig, CacheTaskConfig)> = Vec::new();
        for (_tid, engine, old_cfg, new_mb) in updates {
            let mut new_cfg = old_cfg.clone();
            new_cfg.l2_size_mb = new_mb;
            let step = (|| -> Result<(), String> {
                let update = if preserve_read_cache {
                    engine.update_config_preserving_l2(new_cfg.clone())
                } else {
                    engine.update_config(new_cfg.clone())
                };
                update.map_err(|e| format!("自动调整任务「{}」L2 容量失败：{e}", old_cfg.name))?;
                release_l2_allocation(&old_cfg, Some(&new_cfg)).map_err(|e| e.to_string())
            })();
            if let Err(err) = step {
                // 中途失败立即按逆序回滚所有已调整任务，防止内存配额与 store.json 分叉！
                let _ = engine.update_config(old_cfg.clone());
                let _ = release_l2_allocation(&new_cfg, Some(&old_cfg));
                for (prev_engine, prev_old, prev_new) in applied.into_iter().rev() {
                    let _ = prev_engine.update_config(prev_old.clone());
                    let _ = release_l2_allocation(&prev_new, Some(&prev_old));
                }
                return Err(err);
            }
            applied.push((engine, old_cfg, new_cfg));
        }

        Ok(incoming_share)
    }

    /// 供用户测试对某个任务发起真实读写负载，观察实时命中率与延迟写入曲线
    pub fn simulate_workload(&self, id: &str, ops: usize) -> Result<MetricsSnapshot, String> {
        let engine = {
            let g = self.tasks.lock().unwrap();
            let task = g.get(id).ok_or_else(|| format!("任务 {} 不存在", id))?;
            if !matches!(task.engine.config().target, TargetBackendConfig::FileImage { .. }) {
                return Err("演示负载只用于测试镜像。请通过加速盘读取真实文件".into());
            }
            Arc::clone(&task.engine)
        };
        let ops = ops.clamp(10, 5000);
        let max_bytes = engine.total_bytes();
        let max_blocks = (max_bytes / 4096).max(1);
        let mut read_buf = vec![0u8; 4096];
        let write_buf = vec![0x7Eu8; 4096];
        let mut seed = now_unix_secs() ^ 0x9E37_79B9_7F4A_7C15;

        for i in 0..ops {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            // 热点集中分布，真实体现缓存加速
            let blk = if (seed & 0xFF) < 210 {
                (seed >> 16) % (max_blocks / 8).max(1)
            } else {
                (seed >> 16) % max_blocks
            };
            let off = blk * 4096;
            if i % 3 == 0 {
                engine.write(off, &write_buf).map_err(|e| e.to_string())?;
            } else {
                engine.read(off, &mut read_buf).map_err(|e| e.to_string())?;
            }
        }
        Ok(engine.metrics_snapshot())
    }

    pub fn create_l2_storage(
        &self,
        name: String,
        path: PathBuf,
        size_mb: u64,
    ) -> Result<L2StorageVolume, String> {
        self.create_l2_storage_with_mode(name, path, size_mb, false)
    }

    pub fn create_l2_storage_with_mode(
        &self,
        name: String,
        path: PathBuf,
        size_mb: u64,
        shared: bool,
    ) -> Result<L2StorageVolume, String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err("请输入 L2 存储名称".into());
        }
        if size_mb < 16 {
            return Err("L2 二级缓存卷至少需要 16 MB".into());
        }
        if !path.is_absolute() {
            return Err("L2 存储路径必须为绝对路径".into());
        }
        let bytes = size_mb.checked_mul(1_048_576).ok_or("L2 容量超出支持范围")?;
        if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("tcl2")) {
            return Err("L2 存储文件名须以 .tcl2 结尾".into());
        }
        #[cfg(windows)]
        {
            // 禁止在任何已接管/已配置为原盘加速的分区上创建 L2 存储（防止跨任务 WinFsp 重入死锁）
            let l2_guid = crate::volume_takeover::path_volume_guid(&path);
            let tasks = self.tasks.lock().unwrap();
            for task in tasks.values() {
                for guard in &task.volume_takeovers {
                    let rec = guard.record();
                    if l2_guid
                        .as_deref()
                        .is_some_and(|g| g.eq_ignore_ascii_case(&rec.volume_guid))
                    {
                        return Err(format!(
                            "L2 存储不能放在正被原盘接管的分区 {} 上，请改用其他本地 SSD 分区",
                            rec.drive_letter
                        ));
                    }
                    crate::volume_takeover::validate_takeover_hard_rules(
                        &rec.drive_letter,
                        &self.data_dir,
                        Some(&path),
                    )?;
                }
                let cfg = task.engine.config();
                for letter in cfg.target.volume_letters() {
                    if let (Some(lg), Some(vg)) = (
                        l2_guid.as_deref(),
                        crate::volume_takeover::drive_volume_guid(letter),
                    ) {
                        if lg.eq_ignore_ascii_case(&vg) {
                            return Err(format!(
                                "L2 存储不能放在已配置为原盘缓存的分区 {} 上，请改用其他本地 SSD 分区",
                                letter
                            ));
                        }
                    }
                    crate::volume_takeover::validate_takeover_hard_rules(
                        letter,
                        &self.data_dir,
                        Some(&path),
                    )?;
                }
            }
        }
        let storages = self.l2_storages.lock().unwrap();
        if storages.iter().any(|volume| same_path(&volume.path, &path)) || self.l2_owner(&path, None).is_some() {
            return Err("该路径已用于 L2 存储".into());
        }
        let created_at_sec = now_unix_secs();
        let mut suffix = 1;
        let mut id = format!("l2-{created_at_sec}");
        while storages.iter().any(|volume| volume.id == id) {
            id = format!("l2-{created_at_sec}-{suffix}");
            suffix += 1;
        }
        drop(storages);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        if shared {
            std::fs::create_dir(&path).map_err(|e| format!("创建共享 L2 目录失败：{e}"))?;
        } else {
            let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("创建 L2 存储文件失败: {}", e))?;
            if let Err(err) = file.set_len(bytes) {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return Err(format!("预分配 L2 空间失败: {err}"));
            }
        }

        let vol = L2StorageVolume {
            id,
            name,
            path,
            size_mb,
            created_at_sec,
            used_by_task_id: None,
            shared,
            used_by_task_ids: Vec::new(),
            allocated_mb: 0,
            auto_task_ids: Vec::new(),
            fixed_allocated_mb: 0,
        };
        self.l2_storages.lock().unwrap().push(vol.clone());
        self.save_to_disk();
        Ok(vol)
    }

    pub fn list_l2_storages(&self) -> Vec<L2StorageVolume> {
        let mut volumes = self.l2_storages.lock().unwrap().clone();
        for vol in &mut volumes {
            vol.used_by_task_ids = self.l2_owners(&vol.path, None);
            vol.used_by_task_id = vol.used_by_task_ids.first().cloned();
            if vol.shared {
                vol.allocated_mb = self.pool_reservations(&vol.path, None).unwrap_or(vol.size_mb);
                if let Ok((auto_ids, fixed_mb)) = self.shared_pool_breakdown(&vol.path, None) {
                    vol.auto_task_ids = auto_ids;
                    vol.fixed_allocated_mb = fixed_mb;
                }
            }
        }
        volumes
    }

    pub fn delete_l2_storage(&self, id: &str) -> Result<(), String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        let mut g = self.l2_storages.lock().unwrap();
        let Some(pos) = g.iter().position(|x| x.id == id) else {
            return Err(format!("L2 存储卷 {} 不存在", id));
        };
        let removed = &g[pos];
        if let Some(task_id) = self.l2_owner(&removed.path, None) {
            return Err(format!("该 L2 存储正由任务 {task_id} 使用，请先解绑"));
        }
        if removed.shared {
            remove_empty_pool(&removed.path).map_err(|e| e.to_string())?;
            g.remove(pos);
            drop(g);
            self.save_to_disk();
            return Ok(());
        }
        let wal = pool_sidecar(&removed.path, ".dirty.wal");
        ensure_no_pending_pool_writes(&wal).map_err(|e| e.to_string())?;
        for path in [
            wal,
            pool_sidecar(&removed.path, ".idx.bin"),
            pool_sidecar(&removed.path, ".idx.json"),
            removed.path.clone(),
        ] {
            if let Err(err) = std::fs::remove_file(&path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!("删除 L2 存储文件失败：{err}"));
                }
            }
        }
        g.remove(pos);
        drop(g);
        self.save_to_disk();
        Ok(())
    }

    /// 修改 L2 存储名称与容量（无需删除重建，已分配给任务时也会自动安全同步生效）
    pub fn update_l2_storage(
        &self,
        id: &str,
        name: String,
        size_mb: u64,
    ) -> Result<L2StorageVolume, String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err("请输入 L2 存储名称".into());
        }
        if size_mb < 16 {
            return Err("L2 二级缓存卷至少需要 16 MB".into());
        }
        let new_bytes = size_mb.checked_mul(1_048_576).ok_or("L2 容量超出支持范围")?;

        let (path, old_size_mb, shared) = {
            let g = self.l2_storages.lock().unwrap();
            let vol = g
                .iter()
                .find(|x| x.id == id)
                .ok_or_else(|| format!("L2 存储卷 {} 不存在", id))?;
            (vol.path.clone(), vol.size_mb, vol.shared)
        };

        let owner_id = self.l2_owner(&path, None);

        if shared {
            let (auto_ids, fixed_mb) = self.shared_pool_breakdown(&path, None)?;
            let min_needed = fixed_mb.saturating_add(auto_ids.len() as u64);
            if size_mb < min_needed {
                return Err(format!(
                    "共享 L2 固定占用 {fixed_mb} MiB（另有 {} 个自动分配任务），容量至少需要 {min_needed} MiB",
                    auto_ids.len()
                ));
            }
            if size_mb != old_size_mb && !auto_ids.is_empty() {
                if let Err(err) = self.rebalance_shared_pool_for_change(&path, size_mb, None, None, size_mb >= old_size_mb) {
                    let _ = self.rebalance_shared_pool_for_change(&path, old_size_mb, None, None, true);
                    return Err(err);
                }
            }
        } else if size_mb != old_size_mb {
            #[cfg(windows)]
            if owner_id.as_ref().is_some_and(|id| {
                self.tasks.lock().unwrap().get(id).is_some_and(|task| task.native.is_some())
            }) {
                return Err("请先暂停原盘 L2 任务，再调整存储容量".into());
            }
            let offline_or_unassigned = owner_id.as_ref().is_none_or(|id| {
                self.tasks
                    .lock()
                    .unwrap()
                    .get(id)
                    .is_none_or(Self::task_is_unmounted)
            });
            if offline_or_unassigned {
                ensure_no_pending_pool_writes(&pool_sidecar(&path, ".dirty.wal"))
                    .map_err(|e| e.to_string())?;
            }
            if size_mb > old_size_mb {
                if offline_or_unassigned {
                    turbocache_core::l2::L2SsdCache::truncate_storage_file(&path, new_bytes)
                        .map_err(|e| format!("校验扩容前的 L2 索引失败: {e}"))?;
                }
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .map_err(|e| format!("打开 L2 存储文件失败: {e}"))?;
                file.set_len(new_bytes)
                    .map_err(|e| format!("扩容 L2 文件失败: {e}"))?;
            }

            if let Some(ref tid) = owner_id {
                let engine = self
                    .tasks
                    .lock()
                    .unwrap()
                    .get(tid)
                    .map(|t| Arc::clone(&t.engine));
                if let Some(eng) = engine {
                    let mut cfg = eng.config();
                    // 若原先使用满容或超出新容量，则同步更新为新容量
                    if cfg.l2_size_mb == old_size_mb || cfg.l2_size_mb > size_mb {
                        cfg.l2_size_mb = size_mb;
                        eng.update_config(cfg).map_err(|e| e.to_string())?;
                    }
                }
            } else {
                // 未绑定任务时清理旧索引，确保新容量生效
                for suffix in [".idx.bin", ".idx.json"] {
                    let _ = std::fs::remove_file(pool_sidecar(&path, suffix));
                }
            }

            if size_mb < old_size_mb {
                turbocache_core::l2::L2SsdCache::truncate_storage_file(&path, new_bytes)
                    .map_err(|e| format!("调整 L2 文件容量失败: {e}"))?;
            }
        }

        let updated = {
            let mut g = self.l2_storages.lock().unwrap();
            let vol = g
                .iter_mut()
                .find(|x| x.id == id)
                .ok_or_else(|| format!("L2 存储卷 {} 不存在", id))?;
            vol.name = name;
            vol.size_mb = size_mb;
            let mut out = vol.clone();
            out.used_by_task_id = owner_id;
            if shared {
                out.used_by_task_ids = self.l2_owners(&path, None);
                out.allocated_mb = self.pool_reservations(&path, None).unwrap_or(size_mb);
                if let Ok((auto_ids, fixed_mb)) = self.shared_pool_breakdown(&path, None) {
                    out.auto_task_ids = auto_ids;
                    out.fixed_allocated_mb = fixed_mb;
                }
            }
            out
        };

        self.save_to_disk();
        Ok(updated)
    }

    /// 清空 L2 存储缓存内容（保留存储卷与绑定关系）
    pub fn clear_l2_storage(&self, id: &str) -> Result<(), String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        let path = {
            let g = self.l2_storages.lock().unwrap();
            g.iter()
                .find(|x| x.id == id)
                .map(|x| x.path.clone())
                .ok_or_else(|| format!("L2 存储卷 {} 不存在", id))?
        };

        let owners = self.l2_owners(&path, None);
        for tid in &owners {
            #[cfg(windows)]
            {
                let mut tasks = self.tasks.lock().unwrap();
                if let Some(task) = tasks.get_mut(tid) {
                    if task.summary().native_volume_active {
                        task.start_native(&self.data_dir)?;
                        continue;
                    }
                }
            }
            let (engine, cfg, unmounted) = {
                let tasks = self.tasks.lock().unwrap();
                let Some(task) = tasks.get(tid) else {
                    continue;
                };
                if task.disconnect_failed {
                    return Err("断开未完成，请先处理断开重试后再清空 L2 缓存".into());
                }
                (Arc::clone(&task.engine), task.engine.config(), Self::task_is_unmounted(task))
            };
            if unmounted {
                let snap = engine.metrics_snapshot();
                if snap.l1_dirty_blocks > 0
                    || snap.l2_dirty_blocks > 0
                    || l2_has_pending_log(&cfg).map_err(|e| e.to_string())?
                {
                    return Err(format!("任务「{}」未连接且仍有待写数据，不能直接清空 L2 存储", cfg.name));
                }
                let child = turbocache_core::l2::L2SsdCache::task_storage_path(&path, &cfg.id);
                for suffix in [".idx.bin", ".idx.json"] {
                    let _ = std::fs::remove_file(pool_sidecar(&child, suffix));
                }
            }
            engine.clear_cache().map_err(|e| e.to_string())?;
        }
        if path.is_dir() {
            return Ok(());
        }
        if owners.is_empty() {
            ensure_no_pending_pool_writes(&pool_sidecar(&path, ".dirty.wal"))
                .map_err(|e| e.to_string())?;
            for suffix in [".idx.bin", ".idx.json"] {
                let _ = std::fs::remove_file(pool_sidecar(&path, suffix));
            }
        }
        Ok(())
    }

    /// 一键解除 L2 存储与当前任务的绑定（要求任务已启用 L1，否则提示用户）
    pub fn unbind_l2_storage(&self, id: &str) -> Result<String, String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        let path = {
            let g = self.l2_storages.lock().unwrap();
            g.iter()
                .find(|x| x.id == id)
                .map(|x| x.path.clone())
                .ok_or_else(|| format!("L2 存储卷 {} 不存在", id))?
        };

        let owners = self.l2_owners(&path, None);
        if owners.len() > 1 {
            return Err("多个任务正使用该存储，请在对应任务配置中关闭 L2 或更换存储".into());
        }
        let Some(tid) = owners.into_iter().next() else {
            return Err("该 L2 存储当前未绑定任何任务".into());
        };

        let (engine, old) = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks
                .get(&tid)
                .ok_or_else(|| format!("关联任务 {tid} 不存在"))?;
            if task.disconnect_failed {
                return Err("断开未完成，请先处理断开重试后再解绑 L2".into());
            }
            let old = task.engine.config();
            if Self::task_is_unmounted(task) {
                let snap = task.engine.metrics_snapshot();
                if snap.l1_dirty_blocks > 0
                    || snap.l2_dirty_blocks > 0
                    || l2_has_pending_log(&old).map_err(|e| e.to_string())?
                {
                    return Err("原盘离线或未挂载且仍有待写数据，不能解绑 L2 存储".into());
                }
            }
            (Arc::clone(&task.engine), old)
        };

        let mut cfg = old.clone();
        if cfg.l1_size_mb == 0 {
            return Err(format!(
                "任务「{}」未开启 L1 内存缓存（纯 L2 模式），无法直接解绑。请先编辑该任务开启 L1，或删除该任务。",
                cfg.name
            ));
        }

        cfg.l2_enabled = false;
        cfg.l2_storage_path = None;
        cfg.l2_size_mb = 0;
        cfg.l2_auto_size = false;
        engine.update_config(cfg).map_err(|e| e.to_string())?;
        if let Err(err) = release_l2_allocation(&old, None) {
            let _ = engine.update_config(old);
            return Err(err.to_string());
        }
        self.save_to_disk();
        Ok(tid)
    }

    /// 每秒采样一次吞吐量曲线并同步系统忙闲状态到所有任务引擎
    pub fn tick_sample(&self, cpu_busy: f64) {
        *self.last_cpu_busy.lock().unwrap() = cpu_busy;
        let idle = cpu_busy < 20.0;
        let budget = crate::sysinfo::gather_memory_budget();

        let mut g = self.tasks.lock().unwrap();
        let active = g.values().filter(|task| !task.safely_detached && !task.device_offline).count();
        let per_task = (budget / active.max(1)).max(4 << 20);
        for task in g.values_mut() {
            if task.safely_detached {
                continue;
            }
            task.engine.set_system_idle(idle);
            task.engine.sample_gather(per_task);
            let snap = task.current_metrics();
            let sampled_at = std::time::Instant::now();
            let elapsed = sampled_at.duration_since(task.last_sample_at);
            task.last_sample_at = sampled_at;
            let reads = task.engine.take_interval_reads();
            #[cfg(windows)]
            let reads = if task.is_kernel_native() {
                let total = snap.total_read_bytes.saturating_sub(task.last_read_bytes);
                let hits = snap.cached_read_bytes.saturating_sub(task.last_cached_bytes);
                (total, 0, hits.min(total), 0)
            } else {
                reads
            };
            let (d_read, l1_bytes, l2_bytes, gather_bytes) = reads;
            task.last_cached_bytes = snap.cached_read_bytes;
            let d_write = snap.total_write_bytes.saturating_sub(task.last_write_bytes);
            task.last_read_bytes = snap.total_read_bytes;
            task.last_write_bytes = snap.total_write_bytes;

            let sample = ThroughputSample {
                timestamp_sec: now_unix_secs(),
                read_mb_s: throughput_mib_s(d_read, elapsed),
                write_mb_s: throughput_mib_s(d_write, elapsed),
                hit_rate_percent: 0.0,
                read_bytes: d_read,
                l1_bytes,
                l2_bytes,
                gather_bytes,
                dirty_mb: (((snap.l1_dirty_bytes + snap.l2_dirty_bytes) as f64 / 1_048_576.0)
                    * 100.0)
                    .round()
                    / 100.0,
            };
            record_sample(&mut task.history, sample);
        }
    }

    pub fn dirty_summary(&self) -> (u64, u64, u64, usize) {
        let g = self.tasks.lock().unwrap();
        let mut l1_total = 0u64;
        let mut l2_total = 0u64;
        let mut dirty_tasks = 0usize;
        for task in g.values() {
            let m = task.current_metrics();
            l1_total = l1_total.saturating_add(m.l1_dirty_bytes);
            let mut task_l2_dirty = m.l2_dirty_bytes;
            if task_l2_dirty == 0 && Self::task_is_unmounted(task) {
                let cfg = task.engine.config();
                if l2_has_pending_log(&cfg).unwrap_or(true) {
                    let wal_len = cfg
                        .l2_storage_path
                        .as_deref()
                        .map(|p| {
                            let child = turbocache_core::l2::L2SsdCache::task_storage_path(p, &cfg.id);
                            std::fs::metadata(pool_sidecar(&child, ".dirty.wal"))
                                .map(|meta| meta.len())
                                .unwrap_or(4096)
                        })
                        .unwrap_or(4096);
                    task_l2_dirty = wal_len.max(4096);
                }
            }
            l2_total = l2_total.saturating_add(task_l2_dirty);
            if m.l1_dirty_bytes > 0 || task_l2_dirty > 0 {
                dirty_tasks += 1;
            }
        }
        (l1_total.saturating_add(l2_total), l1_total, l2_total, dirty_tasks)
    }

    /// 一次性将所有缓存任务（或仅启用了睡眠刷盘的任务）脏数据安全刷回物理盘
    pub fn flush_all_tasks(&self, sleep_only: bool) -> Result<usize, String> {
        let targets: Vec<(String, Arc<CacheEngine>, bool, CacheTaskConfig)> = {
            let g = self.tasks.lock().unwrap();
            g.iter()
                .filter_map(|(id, t)| {
                    #[cfg(windows)]
                    if t.is_kernel_native() {
                        return None;
                    }
                    let cfg = t.engine.config();
                    if sleep_only && !cfg.defer_write.flush_on_sleep {
                        return None;
                    }
                    Some((id.clone(), Arc::clone(&t.engine), Self::task_is_unmounted(t), cfg))
                })
                .collect()
        };
        let mut total_flushed = 0usize;
        let mut errors = Vec::new();
        for (id, engine, unmounted, cfg) in targets {
            if unmounted {
                let pending = engine.metrics_snapshot();
                if pending.l1_dirty_blocks > 0
                    || pending.l2_dirty_blocks > 0
                    || l2_has_pending_log(&cfg).unwrap_or(true)
                {
                    errors.push(format!("{id}: 原盘离线或未挂载，请插回原盘并恢复任务"));
                }
                continue;
            }
            match engine.flush_all() {
                Ok(n) => total_flushed += n,
                Err(e) => errors.push(format!("{id}: {e}")),
            }
        }
        if errors.is_empty() {
            Ok(total_flushed)
        } else {
            Err(errors.join("; "))
        }
    }

    #[cfg(windows)]
    fn guard_writers(&self, only: Option<&str>) -> Result<Vec<crate::winfsp::DetachGuard>, String> {
        let tasks = self.tasks.lock().unwrap();
        let mut guards = Vec::new();
        for (id, task) in tasks.iter() {
            if only.is_none_or(|selected| selected == id) {
                guards.extend(task.guard_detach()?);
            }
        }
        Ok(guards)
    }

    pub fn prepare_manual_shutdown(&self) -> Result<(), (bool, String)> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down().map_err(|e| (false, e))?;
        #[cfg(windows)]
        let guards = self.guard_writers(None).map_err(|e| (false, e))?;
        if self.tasks.lock().unwrap().values().any(|task| {
            if !Self::task_is_unmounted(task) {
                return false;
            }
            let pending = task.engine.metrics_snapshot();
            pending.l1_dirty_blocks > 0
                || pending.l2_dirty_blocks > 0
                || l2_has_pending_log(&task.engine.config()).unwrap_or(true)
        }) {
            return Err((true, "有离线任务仍包含待写数据，请插回原盘并恢复后再退出服务".into()));
        }
        #[cfg(windows)]
        for guard in guards {
            guard.commit();
        }
        self.shutting_down.store(true, Ordering::Release);
        Ok(())
    }

    pub fn prepare_update(&self, deadline: std::time::Instant) -> Result<(), String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        #[cfg(windows)]
        let guards = self.guard_writers(None)?;
        let engines: Vec<_> = self.tasks.lock().unwrap().values()
            .map(|task| Arc::clone(&task.engine)).collect();
        let previously_frozen: Vec<_> = engines.iter().map(|e| e.freeze_io()).collect();
        let result = self.flush_all_tasks(false).and_then(|_| {
            if std::time::Instant::now() >= deadline {
                return Err("更新刷盘超时，请稍后重试".into());
            }
            for engine in &engines {
                let stats = engine.metrics_snapshot();
                if stats.l1_dirty_blocks > 0 || stats.l2_dirty_blocks > 0 {
                    return Err("仍有待写数据，已取消更新".into());
                }
            }
            Ok(())
        });
        if let Err(error) = result {
            for (engine, frozen) in engines.iter().zip(previously_frozen) {
                if !frozen {
                    engine.thaw_io();
                }
            }
            return Err(error);
        }
        #[cfg(windows)]
        for guard in guards {
            guard.commit();
        }
        self.shutting_down.store(true, Ordering::Release);
        Ok(())
    }

    pub fn shutdown_all(&self) -> bool {
        let mut clean = true;
        let _change = self.config_change.lock().unwrap();
        self.shutting_down.store(true, Ordering::Release);
        let skip_source_flush = self.skip_source_flush_on_exit.load(Ordering::Acquire);
        let mut g = self.tasks.lock().unwrap();
        for (id, task) in g.iter_mut() {
            #[cfg(windows)]
            { task.native = None; }
            #[cfg(windows)]
            for mount in &mut task.winfsp_mounts {
                mount.unmount_now();
            }
            let save_local = if skip_source_flush {
                true
            } else if let Err(error) = task.engine.shutdown() {
                clean = false;
                crate::log_util::log_info(&format!("[Shutdown] {id} 正常关闭失败，尝试保留本地 L2：{error}"));
                true
            } else {
                false
            };
            if save_local {
                if let Err(error) = task.engine.shutdown_without_source_flush() {
                    clean = false;
                    crate::log_util::log_info(&format!("[Shutdown] {id} 保存本地 L2 失败：{error}"));
                }
            }
            #[cfg(windows)]
            for guard in &mut task.volume_takeovers {
                if let Err(err) = guard.restore_now() {
                    clean = false;
                    eprintln!("[TurboCache] 退出时还原原盘符警告: {err}");
                }
            }
        }
        drop(g);
        self.save_to_disk();
        clean
    }

    pub fn prepare_exit_without_source_flush(&self) -> Result<(), String> {
        let _change = self.config_change.lock().unwrap();
        self.ensure_not_shutting_down()?;
        let engines: Vec<_> = self.tasks.lock().unwrap().iter()
            .map(|(id, task)| (id.clone(), Arc::clone(&task.engine))).collect();
        let frozen: Vec<_> = engines.iter().map(|(_, engine)| engine.freeze_io()).collect();
        let thaw_all = || {
            for ((_, engine), &was_frozen) in engines.iter().zip(frozen.iter()) {
                if !was_frozen {
                    engine.thaw_io();
                }
            }
        };
        for (id, engine) in &engines {
            let snap = engine.metrics_snapshot();
            if snap.l1_dirty_blocks > 0 || snap.l1_dirty_bytes > 0 {
                thaw_all();
                return Err(format!(
                    "任务 {id} 仍有 {:.1} MiB 仅存于 L1 内存的未落盘数据，不能跳过刷盘直接退出，请先完成刷盘",
                    snap.l1_dirty_bytes as f64 / 1_048_576.0
                ));
            }
            if let Err(error) = engine.sync_l2_wal() {
                thaw_all();
                return Err(format!("无法保存 {id} 的本地 L2 待写日志，服务仍在运行：{error}"));
            }
        }
        self.skip_source_flush_on_exit.store(true, Ordering::Release);
        self.shutting_down.store(true, Ordering::Release);
        Ok(())
    }

    pub fn exits_without_source_flush(&self) -> bool {
        self.skip_source_flush_on_exit.load(Ordering::Acquire)
    }
}

#[cfg(windows)]
fn open_file_cache(
    cfg: &CacheTaskConfig,
    vfs: &Arc<crate::winfsp_fs::VirtualFileSpaceBackend>,
) -> io::Result<CacheEngine> {
    // 虚拟块地址依赖文件槽位，必须在预热和后台刷盘线程启动之前验证。
    if !vfs.has_verified_slot_table() {
        if let Some(pool) = cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled) {
            let data = turbocache_core::l2::L2SsdCache::task_storage_path(pool, &cfg.id);
            ensure_no_pending_pool_writes(&pool_sidecar(&data, ".dirty.wal")).map_err(|err| {
                io::Error::new(err.kind(), format!("文件槽位表缺失或损坏，无法安全恢复待写数据，已保留原缓存和日志：{err}"))
            })?;
            // 先移除旧格式，保证中断后不会重新加载之前的 JSON 索引。
            for suffix in [".idx.json", ".idx.bin"] {
                match std::fs::remove_file(pool_sidecar(&data, suffix)) {
                    Ok(()) => crate::log_util::log_info(&format!(
                        "[Recovery] {} 文件槽位表不可用，已重置无对应文件的 L2 读索引 {suffix}", cfg.id
                    )),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
        }
    }
    CacheEngine::new(cfg.clone(), Arc::clone(vfs) as Arc<dyn BlockBackend>)
}

#[cfg(windows)]
fn start_winfsp_takeover(
    data_dir: &Path,
    cfg: &CacheTaskConfig,
    volume_letters: &[String],
) -> Result<
    (
        Arc<CacheEngine>,
        Vec<crate::winfsp_fs::WinFspMountHandle>,
        Vec<crate::volume_takeover::VolumeTakeoverGuard>,
        String,
        Option<String>,
    ),
    String,
> {
    let l2_path = cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled);
    let group = volume_letters.len() > 1;
    if let Some(path) = l2_path.filter(|_| group) {
        let child = turbocache_core::l2::L2SsdCache::task_storage_path(path, &cfg.id);
        let mut wal = child.as_os_str().to_os_string();
        wal.push(".dirty.wal");
        match std::fs::metadata(Path::new(&wal)) {
            Ok(meta) if meta.len() != 0 => return Err("该 L2 存储还有待恢复的写入，请先用原任务刷盘".into()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("无法检查 L2 写入日志：{e}")),
        }
    }
    // 接管任何盘符前先做物理 Volume GUID 去重，避免多盘符指向同卷导致先删盘符后日志冲突
    if group {
        let mut pre_guids = std::collections::HashSet::new();
        for letter in volume_letters {
            if let Some(guid) = crate::volume_takeover::drive_volume_guid(letter) {
                if !pre_guids.insert(guid.to_ascii_lowercase()) {
                    return Err("多个盘符指向同一个物理卷".into());
                }
            }
        }
    }
    let mut guards = Vec::with_capacity(volume_letters.len());
    let mut roots = HashMap::new();
    let mut namespaces = Vec::with_capacity(volume_letters.len());
    for letter in volume_letters {
        let guard = crate::volume_takeover::VolumeTakeoverGuard::acquire(data_dir, &cfg.id, letter, l2_path)?;
        let rec = guard.record();
        let guid = rec.volume_guid.trim_end_matches('\\').rsplit('\\').next().ok_or("无法识别卷身份")?;
        let namespace = format!("{}-{:08x}", guid.to_ascii_lowercase(), rec.volume_serial);
        if roots.insert(namespace.clone(), guard.source_root_path()).is_some() {
            return Err("多个盘符指向同一个物理卷".into());
        }
        namespaces.push(namespace);
        guards.push(guard);
    }

    use crate::winfsp_fs::{VirtualFileSpaceBackend, WinFspMountHandle};
    let vfs = Arc::new(if group {
        let table = data_dir.join(format!("group_file_slots_{}.bin", cfg.id));
        VirtualFileSpaceBackend::new_group(&roots, table).map_err(|e| e.to_string())?
    } else {
        let table = data_dir.join(format!("file_slots_{}.json", cfg.id));
        VirtualFileSpaceBackend::new(guards[0].source_root_path(), table)
    });
    let engine = Arc::new(open_file_cache(cfg, &vfs)
        .map_err(|e| format!("启动缓存引擎失败：{e}"))?);
    let mut recovery_alert = None;
    match engine.quarantine_unmapped_l2_writes(&data_dir.join("recovery"), |offset| {
        vfs.quarantinable_address(offset)
    }) {
        Ok(Some((count, path))) => {
            let message = format!("已另存 {count} 个找不到源文件的 L2 待写块：{}", path.display());
            crate::log_util::log_info(&format!("[Recovery] {} {message}", cfg.id));
            recovery_alert = Some(message);
        }
        Ok(None) => {}
        Err(e) => {
            let _ = engine.shutdown_without_source_flush();
            return Err(format!("无法备份未知源文件的待写数据，原缓存已保留：{e}"));
        }
    }
    let mut mounts = Vec::with_capacity(guards.len());
    for (guard, namespace) in guards.iter().zip(namespaces) {
        let rec = guard.record();
        match WinFspMountHandle::mount_with_options(
            guard.source_root_path(), rec.drive_letter.clone(), rec.volume_label.clone(),
            Arc::clone(&vfs), Arc::clone(&engine), false, Some(rec.volume_serial),
            Some(&rec.fs_name), group.then_some(namespace),
        ) {
            Ok(mount) => mounts.push(mount),
            Err(err) => {
                drop(mounts);
                let _ = engine.shutdown();
                return Err(err);
            }
        }
    }
    let drives: Vec<_> = guards.iter().map(|guard| guard.record().drive_letter.as_str()).collect();
    let mode = if group {
        format!("{} 共用 L1 / L2（原盘符接管）", drives.join("、"))
    } else {
        format!("原盘接管 {} (WinFsp 实时加速)", drives[0])
    };
    Ok((engine, mounts, guards, mode, recovery_alert))
}

#[cfg(windows)]
fn normalize_mount_point(raw: Option<&str>) -> String {
    let s = raw.unwrap_or("X:").trim();
    if s.is_empty() {
        return "X:".into();
    }
    let ch = s.chars().next().unwrap_or('X').to_ascii_uppercase();
    if ch.is_ascii_alphabetic() && s.len() <= 3 {
        format!("{ch}:")
    } else {
        s.to_string()
    }
}

fn is_pool_data_name(name: &str) -> bool {
    name.strip_prefix("task-").and_then(|name| name.strip_suffix(".tcl2"))
        .is_some_and(|id| !id.is_empty() && id.len() % 2 == 0 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn pool_allocated_mb(path: &Path, exclude: Option<&Path>) -> io::Result<u64> {
    let excluded: Vec<PathBuf> = exclude.map(|p| p.to_path_buf()).into_iter().collect();
    pool_allocated_mb_excluding(path, &excluded)
}

fn pool_allocated_mb_excluding(path: &Path, excluded: &[PathBuf]) -> io::Result<u64> {
    let mut allocated: u64 = 0;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(is_pool_data_name) {
            if !entry.file_type()?.is_file() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "共享存储含有非普通分配文件"));
            }
            let child = entry.path();
            if !excluded.iter().any(|ex| same_path(ex, &child)) {
                allocated = allocated.saturating_add(entry.metadata()?.len().div_ceil(1_048_576));
            }
        }
    }
    Ok(allocated)
}

fn l2_has_pending_log(cfg: &CacheTaskConfig) -> io::Result<bool> {
    let Some(path) = cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled) else {
        return Ok(false);
    };
    let child = turbocache_core::l2::L2SsdCache::task_storage_path(path, &cfg.id);
    match std::fs::metadata(pool_sidecar(&child, ".dirty.wal")) {
        Ok(meta) => Ok(meta.len() != 0),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn pool_sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn ensure_no_pending_pool_writes(wal: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(wal) {
        Ok(meta) if meta.file_type().is_file() && meta.len() == 0 => Ok(()),
        Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "共享缓存还有待恢复的写入日志")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn release_l2_allocation(old: &CacheTaskConfig, current: Option<&CacheTaskConfig>) -> io::Result<()> {
    let Some(pool) = old.l2_storage_path.as_deref().filter(|p| old.l2_enabled && p.is_dir()) else {
        return Ok(());
    };
    let file = turbocache_core::l2::L2SsdCache::task_storage_path(pool, &old.id);
    if let Some(cfg) = current.filter(|cfg| cfg.l2_enabled && cfg.l2_storage_path.as_ref().is_some_and(|p| same_path(pool, p))) {
        if cfg.l2_size_mb < old.l2_size_mb && file.is_file() {
            ensure_no_pending_pool_writes(&pool_sidecar(&file, ".dirty.wal"))?;
            turbocache_core::l2::L2SsdCache::truncate_storage_file(&file, cfg.l2_size_mb * 1_048_576)?;
        }
        return Ok(());
    }
    ensure_no_pending_pool_writes(&pool_sidecar(&file, ".dirty.wal"))?;
    for path in [pool_sidecar(&file, ".dirty.wal"), pool_sidecar(&file, ".idx.bin"),
                 pool_sidecar(&file, ".idx.json"), file] {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn remove_empty_pool(path: &Path) -> io::Result<()> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().unwrap_or_default();
        let owned = is_pool_data_name(name) ||
            [".dirty.wal", ".idx.bin", ".idx.json"].iter()
                .any(|suffix| name.strip_suffix(suffix).is_some_and(is_pool_data_name));
        if !owned || !entry.file_type()?.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "存储目录含有额外文件，请检查后再删除"));
        }
        let file = entry.path();
        if name.ends_with(".dirty.wal") {
            ensure_no_pending_pool_writes(&file)?;
        }
        files.push(file);
    }
    for file in files {
        std::fs::remove_file(file)?;
    }
    std::fs::remove_dir(path)
}

#[cfg(windows)]
fn is_unc_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with(r"\\?\unc\") || lower.starts_with(r"\\.\unc\") {
        return true;
    }
    if raw.starts_with(r"\\?\") || raw.starts_with(r"\\.\") {
        return false;
    }
    raw.starts_with(r"\\") || raw.starts_with("//")
}

#[cfg(windows)]
fn unc_in_flight_map() -> &'static Mutex<HashMap<PathBuf, (std::sync::mpsc::Receiver<bool>, std::time::Instant)>> {
    use std::sync::OnceLock;
    static IN_FLIGHT: OnceLock<Mutex<HashMap<PathBuf, (std::sync::mpsc::Receiver<bool>, std::time::Instant)>>> =
        OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(windows)]
fn clear_unc_probe_cache(path: &Path) {
    let key = PathBuf::from(path.to_string_lossy().to_ascii_lowercase());
    unc_in_flight_map().lock().unwrap().remove(&key);
}

#[cfg(windows)]
fn probe_with_timeout<F>(
    key: PathBuf,
    timeout: std::time::Duration,
    wait_in_flight: bool,
    probe_fn: F,
) -> bool
where
    F: FnOnce() -> bool + Send + 'static,
{
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const MAX_STALE_RESULT: Duration = Duration::from_secs(5);
    let map = unc_in_flight_map();

    // 先检查上一次超时的探测是否已完成，避免离线 SMB 每次巡检堆积后台线程；丢弃过期旧结果
    let existing_rx = {
        let mut guard = map.lock().unwrap();
        if let Some((rx, started_at)) = guard.get(&key) {
            let stale = started_at.elapsed() > MAX_STALE_RESULT;
            match rx.try_recv() {
                Ok(ready) => {
                    guard.remove(&key);
                    if !stale {
                        return ready;
                    }
                    None
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if wait_in_flight {
                        guard.remove(&key)
                    } else {
                        return false;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    guard.remove(&key);
                    None
                }
            }
        } else {
            None
        }
    };

    if let Some((rx, started_at)) = existing_rx {
        return match rx.recv_timeout(timeout) {
            Ok(ready) => ready,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                map.lock().unwrap().insert(key, (rx, started_at));
                false
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => false,
        };
    }

    let (tx, rx) = mpsc::channel();
    let started_at = Instant::now();
    if std::thread::Builder::new()
        .name("turbocache-unc-probe".into())
        .spawn(move || {
            let ready = probe_fn();
            let _ = tx.send(ready);
        })
        .is_err()
    {
        return false;
    }

    match rx.recv_timeout(timeout) {
        Ok(ready) => ready,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            map.lock().unwrap().insert(key, (rx, started_at));
            false
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => false,
    }
}

#[cfg(windows)]
fn probe_dir_with_timeout(path: &Path, timeout: std::time::Duration) -> bool {
    let key = PathBuf::from(path.to_string_lossy().to_ascii_lowercase());
    let probe_path = path.to_path_buf();
    probe_with_timeout(key, timeout, false, move || probe_path.is_dir())
}

#[cfg(windows)]
fn confirm_unc_online_with<F>(
    key: PathBuf,
    first_timeout: std::time::Duration,
    recheck_delay: std::time::Duration,
    recheck_timeout: std::time::Duration,
    mut make_probe: F,
) -> bool
where
    F: FnMut() -> Box<dyn FnOnce() -> bool + Send>,
{
    let p1 = make_probe();
    if probe_with_timeout(key.clone(), first_timeout, false, move || p1()) {
        return true;
    }
    std::thread::sleep(recheck_delay);
    let p2 = make_probe();
    probe_with_timeout(key, recheck_timeout, true, move || p2())
}

#[cfg(windows)]
fn is_online_unc_dir_reachable(path: &Path) -> bool {
    let key = PathBuf::from(path.to_string_lossy().to_ascii_lowercase());
    confirm_unc_online_with(
        key,
        std::time::Duration::from_millis(800),
        std::time::Duration::from_millis(250),
        std::time::Duration::from_millis(800),
        || {
            let probe_path = path.to_path_buf();
            Box::new(move || probe_path.is_dir())
        },
    )
}

#[cfg(windows)]
fn is_directory_proxy_ready(data_dir: &Path, task_id: &str, source_dir: &Path) -> bool {
    if crate::volume_takeover::is_directory_volume_online(data_dir, task_id) {
        return true;
    }
    if crate::volume_takeover::directory_volume_guid(data_dir, task_id).is_some() {
        return false;
    }
    if is_unc_path(source_dir) || crate::volume_takeover::is_remote_drive_path(source_dir) {
        return probe_dir_with_timeout(source_dir, std::time::Duration::from_millis(800));
    }
    crate::volume_takeover::local_drive_of_path(source_dir).is_some() && source_dir.is_dir()
}

fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    if let (Ok(l), Ok(r)) = (left.canonicalize(), right.canonicalize()) {
        return l == r;
    }
    #[cfg(windows)]
    {
        let normalize = |p: &Path| -> String {
            let mut s = p.to_string_lossy().replace('/', "\\");
            while s.len() > 3 && s.ends_with('\\') {
                s.pop();
            }
            s.to_ascii_lowercase()
        };
        normalize(left) == normalize(right)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use turbocache_core::{
        BlockSize, CacheStrategy, DeferWriteConfig, DeferWriteMode, GatherInterval, PrefetchConfig,
    };

    #[test]
    fn l2_only_binding_can_be_changed_and_restored() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("turbocache-l2-{unique}"));
        let state = AppState::init(dir.clone());
        assert!(state.list_tasks().is_empty());

        let orig_path = dir.join("orig.tcl2");
        let original = state
            .create_l2_storage("Initial SSD".into(), orig_path.clone(), 16)
            .unwrap();
        let demo = state
            .create_task(CacheTaskConfig {
                id: "task-test".into(),
                name: "Test L2 Task".into(),
                target: TargetBackendConfig::FileImage {
                    path: dir.join("disk.img"),
                    size_mb: 16,
                    simulated_hdd_latency_us: 0,
                },
                block_size: BlockSize::Kb16,
                strategy: CacheStrategy::ReadWrite,
                l1_size_mb: 16,
                l1_read_ratio_percent: None,
                l2_enabled: true,
                l2_storage_path: Some(orig_path),
                l2_size_mb: 16, l2_auto_size: false,
                l2_read_ratio_percent: Some(100),
                l2_gather_interval: GatherInterval::Fast,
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
                    prefetch_last_cache: true,
                    lock_cache_content: false,
                    snapshot_path: None,
                },
            })
            .unwrap()
            .config;
        let original = state
            .list_l2_storages()
            .into_iter()
            .find(|s| s.id == original.id)
            .unwrap();
        assert_eq!(original.used_by_task_id.as_deref(), Some(demo.id.as_str()));
        assert!(state.delete_l2_storage(&original.id).is_err());

        let path = dir.join("test.tcl2");
        let storage = state.create_l2_storage("Test SSD".into(), path.clone(), 16).unwrap();
        assert!(state.create_l2_storage("Duplicate".into(), path.clone(), 32).is_err());
        let mut cfg = demo.clone();
        cfg.l1_size_mb = 0;
        cfg.l2_storage_path = Some(path.clone());
        cfg.l2_size_mb = 8;
        cfg.l2_gather_interval = GatherInterval::Instant;
        let updated = state.update_task(&demo.id, cfg).unwrap();
        assert!(!updated.defer_write.enabled);
        assert!(!updated.prefetch.prefetch_last_cache);
        let mut competitor = updated.clone();
        competitor.id = "competing-task".into();
        assert!(state.create_task(competitor).is_err());
        state.delete_l2_storage(&original.id).unwrap();

        let engine = Arc::clone(&state.tasks.lock().unwrap()[&demo.id].engine);
        let mut block = vec![0; updated.block_size.bytes()];
        engine.read(0, &mut block).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let metrics = engine.metrics_snapshot();
            if metrics.l2_used_bytes > 0 {
                assert_eq!(metrics.l1_capacity_bytes, 0);
                assert_eq!(metrics.l2_capacity_bytes, 8 * 1_048_576);
                break;
            }
            assert!(Instant::now() < deadline, "L2 gather did not run");
            std::thread::sleep(Duration::from_millis(20));
        }
        engine.read(0, &mut block).unwrap();
        assert!(engine.metrics_snapshot().l2_read_bytes > 0);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 16 * 1_048_576);

        block.fill(0xA5);
        engine.write(0, &block).unwrap();
        let mut actual = vec![0; block.len()];
        engine.read(0, &mut actual).unwrap();
        assert_eq!(actual, block);
        assert_eq!(engine.metrics_snapshot().deferred_write_bytes, 0);
        drop(engine);
        state.shutdown_all();
        let store_path = state.store_path();
        drop(state);

        // Older stores can contain a working L2 task and an empty storage list.
        let mut store: PersistedStore = serde_json::from_slice(&std::fs::read(&store_path).unwrap()).unwrap();
        store.l2_storages.clear();
        std::fs::write(&store_path, serde_json::to_vec(&store).unwrap()).unwrap();
        let restored = AppState::init(dir.clone());
        let task = restored.get_task_summary(&demo.id).unwrap();
        assert_eq!(task.config.l2_storage_path, Some(path.clone()));
        assert_eq!(task.metrics.l2_capacity_bytes, 8 * 1_048_576);
        let recovered = restored.list_l2_storages().pop().unwrap();
        assert_eq!(recovered.size_mb, storage.size_mb);
        assert_eq!(recovered.used_by_task_id.as_deref(), Some(demo.id.as_str()));
        restored.delete_task(&demo.id).unwrap();
        restored.delete_l2_storage(&recovered.id).unwrap();
        assert!(!path.exists());
        drop(restored);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn lost_slot_table_never_reuses_another_files_bytes_or_replays_unmapped_writes() {
        use crate::winfsp_fs::VirtualFileSpaceBackend;
        let root = std::env::temp_dir().join(format!("tc-slot-recovery-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let table = root.join("slots.bin");
        let data = root.join("cache.tcl2");
        let cfg = CacheTaskConfig {
            id: "slot-recovery".into(),
            name: "slot recovery".into(),
            target: TargetBackendConfig::DirectoryProxy {
                source_dir: root.clone(),
                mount_point: None,
            },
            block_size: BlockSize::Kb4,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(data.clone()),
            l2_size_mb: 1,
            l2_auto_size: false,
            l2_read_ratio_percent: Some(100),
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        };
        let open = || Arc::new(VirtualFileSpaceBackend::new(root.clone(), table.clone()));
        let read_first_slot = |name: &str, byte: u8| {
            let path = root.join(name);
            std::fs::write(&path, [byte; 4096]).unwrap();
            let vfs = open();
            let engine = open_file_cache(&cfg, &vfs).unwrap();
            let id = vfs.resolve_slot(name, &path, 4096, 1);
            assert_eq!(id, 1);
            let mut buf = [0; 4096];
            engine.read(VirtualFileSpaceBackend::virtual_offset(id, 0), &mut buf).unwrap();
            assert_eq!(buf, [byte; 4096]);
            engine.shutdown().unwrap();
        };
        read_first_slot("a.bin", 0xaa);
        {
            let engine = open_file_cache(&cfg, &open()).unwrap();
            assert_eq!(engine.metrics_snapshot().l2_used_bytes, 4096);
            engine.shutdown().unwrap();
        }
        std::fs::remove_file(&table).unwrap();
        let wal = pool_sidecar(&data, ".dirty.wal");
        let index = pool_sidecar(&data, ".idx.bin");
        let before = std::fs::read(&index).unwrap();
        std::fs::write(&wal, b"unmapped").unwrap();
        assert!(open_file_cache(&cfg, &open()).is_err());
        assert_eq!(std::fs::read(&wal).unwrap(), b"unmapped");
        assert_eq!(std::fs::read(&index).unwrap(), before);
        std::fs::remove_file(&wal).unwrap();
        read_first_slot("b.bin", 0xbb);
        std::fs::write(&table, b"damaged").unwrap();
        read_first_slot("c.bin", 0xcc);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interval_hits_include_all_tiers_and_merge_same_second() {
        let mut history = VecDeque::new();
        let sample = ThroughputSample {
            timestamp_sec: 1, read_mb_s: 0.0, write_mb_s: 0.0, dirty_mb: 0.0,
            read_bytes: 100, l1_bytes: 10, l2_bytes: 20, gather_bytes: 10, hit_rate_percent: 0.0,
        };
        record_sample(&mut history, sample.clone());
        assert_eq!(history[0].hit_rate_percent, 40.0);
        record_sample(&mut history, ThroughputSample { read_bytes: 300, ..sample.clone() });
        assert_eq!(history[0].hit_rate_percent, 20.0);
        record_sample(&mut history, ThroughputSample { timestamp_sec: 2, ..sample });
        assert_eq!(history[1].hit_rate_percent, 40.0);
    }

    #[test]
    fn chart_speed_includes_time_spent_in_device_checks() {
        assert_eq!(throughput_mib_s(10 << 20, Duration::from_millis(2500)), 4.0);
        assert_eq!(throughput_mib_s(0, Duration::ZERO), 0.0);
    }

    #[test]
    fn chart_retains_one_hour_by_timestamp() {
        let mut history = VecDeque::new();
        let sample = |timestamp_sec| ThroughputSample {
            read_bytes: 0, l1_bytes: 0, l2_bytes: 0, gather_bytes: 0,
            timestamp_sec, read_mb_s: 1.0, write_mb_s: 0.0, hit_rate_percent: 0.0, dirty_mb: 0.0,
        };
        for second in 0..=4000 {
            record_sample(&mut history, sample(second));
        }
        assert_eq!(history.front().unwrap().timestamp_sec, 400);
        assert_eq!(history.len(), 3601);
        record_sample(&mut history, sample(4000));
        assert_eq!(history.len(), 3601);
        record_sample(&mut history, sample(8000));
        assert_eq!(history.len(), 1);
        record_sample(&mut history, sample(7000));
        assert_eq!(history.len(), 1);
        assert_eq!(history.back().unwrap().timestamp_sec, 7000);
    }

    #[test]
    fn shared_storage_reserves_capacity_for_each_task_and_releases_it() {
        let dir = std::env::temp_dir().join(format!("turbocache-l2-pool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = dir.join("shared.tcl2");
        let state = AppState::init(dir.join("state"));
        let storage = state.create_l2_storage_with_mode("Shared".into(), pool.clone(), 20, true).unwrap();
        let config = |id: &str, size| CacheTaskConfig {
            id: id.into(), name: id.into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join(format!("{id}.img")), size_mb: 1, simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb4, strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0, l1_read_ratio_percent: None,
            l2_enabled: true, l2_storage_path: Some(pool.clone()), l2_size_mb: size, l2_auto_size: false,
            l2_read_ratio_percent: Some(100), l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true, defer_write: DeferWriteConfig { enabled: false, ..DeferWriteConfig::default() },
            prefetch: PrefetchConfig::default(),
        };
        state.create_task(config("first", 12)).unwrap();
        state.create_task(config("second", 8)).unwrap();
        assert!(state.create_task(config("third", 1)).unwrap_err().contains("0 MiB"));
        assert!(state.update_l2_storage(&storage.id, "Shared".into(), 19).is_err());
        let listed = state.list_l2_storages().pop().unwrap();
        assert_eq!(listed.used_by_task_ids, ["first", "second"]);
        assert_eq!(listed.allocated_mb, 20);
        assert_eq!(pool_allocated_mb(&pool, None).unwrap(), 20);
        state.shutdown_all();
        drop(state);

        let state = AppState::init(dir.join("state"));
        assert_eq!(state.list_l2_storages()[0].allocated_mb, 20);
        state.update_task("first", config("first", 10)).unwrap();
        assert_eq!(pool_allocated_mb(&pool, None).unwrap(), 18);
        state.delete_task("second").unwrap();
        state.create_task(config("third", 10)).unwrap();
        assert_eq!(state.list_l2_storages()[0].allocated_mb, 20);
        assert!(state.delete_l2_storage(&storage.id).is_err());
        state.delete_task("first").unwrap();
        state.delete_task("third").unwrap();
        state.delete_l2_storage(&storage.id).unwrap();
        assert!(!pool.exists());
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn offline_task_allows_clean_edit_and_clear_but_blocks_when_dirty_wal_exists() {
        let dir = std::env::temp_dir().join(format!("turbocache-offline-edit-clear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let l2_file = dir.join("disk.tcl2");
        let state = AppState::init(dir.join("state"));
        let _storage = state.create_l2_storage("DiskL2".into(), l2_file.clone(), 16).unwrap();

        let unused_letter = ('M'..='Z')
            .rev()
            .map(|c| format!("{c}:"))
            .find(|l| !Path::new(&format!("{l}\\")).exists())
            .expect("at least one unused drive letter");

        let mut cfg = CacheTaskConfig {
            id: "offline-task".into(),
            name: "离线原盘".into(),
            target: TargetBackendConfig::WindowsVolume {
                volume_letter: unused_letter,
            },
            block_size: BlockSize::Kb64,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(l2_file.clone()),
            l2_size_mb: 16, l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Fast,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        };

        let created = state.create_task(cfg.clone()).unwrap();
        assert!(created.device_offline);

        // 模拟磁盘上存在旧的干净 L2 索引文件
        let idx_bin = pool_sidecar(&l2_file, ".idx.bin");
        std::fs::write(&idx_bin, b"dummy-index").unwrap();

        // 干净离线状态：允许清空缓存（且会删掉磁盘索引）和编辑配置
        state.clear_task_cache("offline-task", false).unwrap();
        assert!(!idx_bin.exists());

        cfg.name = "改名后的离线原盘".into();
        cfg.l1_size_mb = 128;
        let updated = state.update_task("offline-task", cfg.clone()).unwrap();
        assert_eq!(updated.name, "改名后的离线原盘");
        assert_eq!(updated.l1_size_mb, 128);

        // 若存在非空 .dirty.wal，普通清空与离线编辑均须拦截；用户明确确认 force=true 强制清空后可丢弃脏日志并解锁编辑/删除
        let wal = pool_sidecar(&l2_file, ".dirty.wal");
        std::fs::write(&wal, b"pending-dirty-wal").unwrap();
        assert!(state.clear_task_cache("offline-task", false).is_err());
        assert!(state.update_task("offline-task", cfg.clone()).is_err());

        state.clear_task_cache("offline-task", true).unwrap();
        assert!(!wal.exists());
        cfg.name = "强制清空后可编辑".into();
        assert_eq!(state.update_task("offline-task", cfg).unwrap().name, "强制清空后可编辑");

        state.delete_task("offline-task").unwrap();
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn adding_shared_l2_task_keeps_offline_cache_at_high_slots() {
        const MIB: u64 = 1_048_576;
        let dir = std::env::temp_dir().join(format!("turbocache-l2-protected-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = dir.join("shared.tcl2");
        let state = AppState::init(dir.join("state"));
        let storage = state.create_l2_storage_with_mode("Shared".into(), pool.clone(), 24, true).unwrap();
        let config = |id: &str| CacheTaskConfig {
            id: id.into(),
            name: id.into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join(format!("{id}.img")),
                size_mb: 18,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(pool.clone()),
            l2_size_mb: 0,
            l2_auto_size: true,
            l2_read_ratio_percent: Some(100),
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        };
        state.create_task(config("existing")).unwrap();
        let engine = Arc::clone(&state.tasks.lock().unwrap()["existing"].engine);
        engine.write(17 * MIB, &[0x5a; 16 * 1024]).unwrap();
        let mut buffer = vec![0; MIB as usize];
        for i in 0..18 {
            engine.read(i * MIB, &mut buffer).unwrap();
            for _ in 0..200 {
                if engine.metrics_snapshot().l2_used_bytes >= (i + 1) * MIB {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(engine.metrics_snapshot().l2_used_bytes >= (i + 1) * MIB);
        }
        engine.trim(0, 17 * MIB).unwrap();
        assert_eq!(engine.metrics_snapshot().l2_used_bytes, MIB);
        assert_eq!(engine.retained_l2_mb().unwrap(), 18);
        engine.shutdown().unwrap();
        {
            let mut tasks = state.tasks.lock().unwrap();
            let task = tasks.get_mut("existing").unwrap();
            task.engine = Arc::new(CacheEngine::new(engine.config(), Arc::new(InactiveVolume)).unwrap());
            task.device_offline = true;
        }
        drop(engine);

        let mut fixed = config("fixed");
        fixed.l2_auto_size = false;
        fixed.l2_size_mb = 8;
        assert!(state.create_task(fixed).is_err());
        assert_eq!(state.get_task_summary("existing").unwrap().config.l2_size_mb, 24);
        let added = state.create_task(config("new")).unwrap();
        assert_eq!(added.config.l2_size_mb, 6);
        let existing = state.get_task_summary("existing").unwrap().config;
        assert_eq!(existing.l2_size_mb, 18);
        let source = Arc::new(FileBlockBackend::open_or_create(dir.join("existing.img"), 18, 0).unwrap());
        let reopened = CacheEngine::new(existing, source).unwrap();
        let read = reopened.read_with_breakdown(17 * MIB, &mut buffer).unwrap();
        assert_eq!(read.l2_bytes, MIB);
        assert_eq!(&buffer[..16 * 1024], &[0x5a; 16 * 1024]);
        reopened.shutdown().unwrap();
        drop(reopened);
        state.delete_task("existing").unwrap();
        state.delete_task("new").unwrap();
        state.delete_l2_storage(&storage.id).unwrap();
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shared_pool_auto_allocation_rebalances_on_create_update_delete_and_resize() {
        let dir = std::env::temp_dir().join(format!("turbocache-l2-auto-pool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pool = dir.join("auto_shared.tcl2");
        let state = AppState::init(dir.join("state"));
        let storage = state
            .create_l2_storage_with_mode("AutoPool".into(), pool.clone(), 24, true)
            .unwrap();

        let make_cfg = |id: &str, auto: bool, size: u64| CacheTaskConfig {
            id: id.into(),
            name: id.into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join(format!("{id}.img")),
                size_mb: 24,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(pool.clone()),
            l2_size_mb: size,
            l2_auto_size: auto,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        };

        // 1. 第 1 个自动任务自动独占全部 24 MiB，并预热写入 L2 验证再平衡不会清掉热缓存
        let a = state.create_task(make_cfg("task-a", true, 0)).unwrap();
        assert_eq!(a.config.l2_size_mb, 24);
        assert!(a.config.l2_auto_size);
        {
            let eng_a = Arc::clone(&state.tasks.lock().unwrap().get("task-a").unwrap().engine);
            let mut buf = vec![0u8; 16 * 1024];
            eng_a.read(0, &mut buf).unwrap();
            for _ in 0..30 {
                if eng_a.metrics_snapshot().l2_used_bytes > 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            assert!(eng_a.metrics_snapshot().l2_used_bytes > 0);
        }

        // 1b. 若后续建任务失败（例如把已有目录当 .img），已有自动任务必须自动回滚恢复满额 24 MiB
        let bad_dir = dir.join("not_a_file_dir");
        std::fs::create_dir(&bad_dir).unwrap();
        let mut bad_cfg = make_cfg("task-bad", true, 0);
        bad_cfg.target = TargetBackendConfig::FileImage {
            path: bad_dir,
            size_mb: 1,
            simulated_hdd_latency_us: 0,
        };
        assert!(state.create_task(bad_cfg).is_err());
        assert_eq!(state.get_task_summary("task-a").unwrap().config.l2_size_mb, 24);

        // 2. 加入第 2 个自动任务 -> 两者自动平分 12 + 12 MiB，且 task-a 热缓存索引仍保留
        let mut cfg_b = make_cfg("task-b", true, 0);
        cfg_b.defer_write.enabled = true;
        cfg_b.defer_write.latency_secs = 3600;
        cfg_b.defer_write.mode = turbocache_core::DeferWriteMode::Native;
        let b = state.create_task(cfg_b).unwrap();
        assert_eq!(b.config.l2_size_mb, 12);
        let a_after = state.get_task_summary("task-a").unwrap();
        assert_eq!(a_after.config.l2_size_mb, 12);
        assert!(a_after.metrics.l2_used_bytes > 0, "auto-rebalance should preserve warm L2 cache index");

        // 3. 加入 1 个固定 4 MiB 的任务 -> 自动任务自动让出空间平分剩余 20 MiB（10 + 10）
        let c = state.create_task(make_cfg("task-c", false, 4)).unwrap();
        assert_eq!(c.config.l2_size_mb, 4);
        assert_eq!(state.get_task_summary("task-a").unwrap().config.l2_size_mb, 10);
        assert_eq!(state.get_task_summary("task-b").unwrap().config.l2_size_mb, 10);

        let listed = state.list_l2_storages().pop().unwrap();
        assert_eq!(listed.auto_task_ids, ["task-a", "task-b"]);
        assert_eq!(listed.fixed_allocated_mb, 4);

        // Fill one cache, then verify the idle task lends space and can take its
        // share back when it starts filling. The fixed allocation stays reserved.
        let warm_cache = |id: &str, mb: u64| {
            let engine = Arc::clone(&state.tasks.lock().unwrap()[id].engine);
            let mut buffer = vec![0; 1_048_576];
            for offset in (0..mb).rev() {
                engine.read(offset * 1_048_576, &mut buffer).unwrap();
            }
            for _ in 0..200 {
                if engine.metrics_snapshot().l2_used_bytes >= mb * 1_048_576 {
                    engine.flush_all().unwrap();
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("L2 cache did not fill for {id}");
        };
        let check_shares = |a, b| {
            assert_eq!(state.get_task_summary("task-a").unwrap().config.l2_size_mb, a);
            assert_eq!(state.get_task_summary("task-b").unwrap().config.l2_size_mb, b);
            assert_eq!(state.pool_reservations(&pool, None).unwrap(), 24);
            let saved: PersistedStore =
                serde_json::from_slice(&std::fs::read(state.store_path()).unwrap()).unwrap();
            assert_eq!(saved.tasks.iter().find(|cfg| cfg.id == "task-a").unwrap().l2_size_mb, a);
            assert_eq!(saved.tasks.iter().find(|cfg| cfg.id == "task-b").unwrap().l2_size_mb, b);
            assert_eq!(saved.tasks.iter().find(|cfg| cfg.id == "task-c").unwrap().l2_size_mb, 4);
        };

        warm_cache("task-a", 9);
        state.redistribute_shared_l2();
        check_shares(19, 1);

        let engine_b = Arc::clone(&state.tasks.lock().unwrap()["task-b"].engine);
        engine_b.write(0, &[0x5A; 16 * 1024]).unwrap();
        assert_eq!(engine_b.metrics_snapshot().l2_dirty_blocks, 1);
        assert_eq!(engine_b.try_resize_shared_l2(2, None).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(engine_b.metrics_snapshot().l2_dirty_blocks, 1);
        check_shares(19, 1);
        engine_b.flush_all().unwrap();

        warm_cache("task-a", 18);
        warm_cache("task-b", 1);
        state.redistribute_shared_l2();
        check_shares(10, 10);

        // Lend from a closed cache without touching its indexed data or its pending writes.
        warm_cache("task-b", 4);
        let cfg_b = engine_b.config();
        engine_b.shutdown().unwrap();
        let child_b = turbocache_core::l2::L2SsdCache::task_storage_path(&pool, "task-b");
        let wal = pool_sidecar(&child_b, ".dirty.wal");
        {
            let mut tasks = state.tasks.lock().unwrap();
            let task = tasks.get_mut("task-b").unwrap();
            task.engine = Arc::new(CacheEngine::new(cfg_b.clone(), Arc::new(InactiveVolume)).unwrap());
            task.device_offline = true;
        }
        warm_cache("task-a", 9);
        std::fs::write(&wal, b"pending journal").unwrap();
        state.redistribute_shared_l2();
        check_shares(10, 10);
        std::fs::remove_file(wal).unwrap();
        {
            let mut tasks = state.tasks.lock().unwrap();
            let task = tasks.get_mut("task-b").unwrap();
            task.device_offline = false;
            task.safely_detached = true;
        }
        state.redistribute_shared_l2();
        check_shares(16, 4);
        assert_eq!(std::fs::metadata(&child_b).unwrap().len(), 4 * 1_048_576);
        state.redistribute_shared_l2();
        check_shares(16, 4);

        // Renewed demand later reclaims one increment of read cache.
        warm_cache("task-a", 16);
        state.redistribute_shared_l2();
        check_shares(17, 3);
        assert_eq!(std::fs::metadata(&child_b).unwrap().len(), 3 * 1_048_576);
        {
            let mut tasks = state.tasks.lock().unwrap();
            let task = tasks.get_mut("task-b").unwrap();
            task.safely_detached = false;
            let backend = FileBlockBackend::open_or_create(&dir.join("task-b.img"), 24, 0).unwrap();
            task.engine = Arc::new(CacheEngine::new(task.engine.config(), Arc::new(backend)).unwrap());
        }
        let restarted = Arc::clone(&state.tasks.lock().unwrap()["task-b"].engine);
        let mut buffer = vec![0; 1_048_576];
        restarted.read(0, &mut buffer).unwrap();
        assert_eq!(restarted.metrics_snapshot().l2_read_bytes, 1_048_576);
        restarted.read(12 * 1_048_576, &mut buffer).unwrap();
        for _ in 0..200 {
            if restarted.metrics_snapshot().l2_written_bytes > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(restarted.metrics_snapshot().l2_written_bytes > 0);
        restarted.flush_all().unwrap();
        state.redistribute_shared_l2();
        check_shares(10, 10);

        // 4. 扩容共享池 24 -> 44 MiB：固定任务不变，自动任务自动涨到 20 + 20 MiB
        state.update_l2_storage(&storage.id, "AutoPool".into(), 44).unwrap();
        assert_eq!(state.get_task_summary("task-a").unwrap().config.l2_size_mb, 20);
        assert_eq!(state.get_task_summary("task-b").unwrap().config.l2_size_mb, 20);
        assert_eq!(state.get_task_summary("task-c").unwrap().config.l2_size_mb, 4);

        // 5. 缩容共享池 44 -> 16 MiB：自动任务自动缩到 6 + 6 MiB
        state.update_l2_storage(&storage.id, "AutoPool".into(), 16).unwrap();
        assert_eq!(state.get_task_summary("task-a").unwrap().config.l2_size_mb, 6);
        assert_eq!(state.get_task_summary("task-b").unwrap().config.l2_size_mb, 6);
        assert_eq!(state.get_task_summary("task-c").unwrap().config.l2_size_mb, 4);

        // 6. 删除 task-b -> task-a 自动回收空间涨回 12 MiB (16 - 4)
        state.delete_task("task-b").unwrap();
        assert_eq!(state.get_task_summary("task-a").unwrap().config.l2_size_mb, 12);

        state.delete_task("task-a").unwrap();
        state.delete_task("task-c").unwrap();
        state.delete_l2_storage(&storage.id).unwrap();
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn shared_pool_auto_allocation_edge_cases_dirty_lock_and_persistence() {
        let dir = std::env::temp_dir().join(format!(
            "turbocache-l2-auto-edge-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pool = dir.join("edge_shared.tcl2");
        let state_dir = dir.join("state");
        let state = AppState::init(state_dir.clone());
        let storage = state
            .create_l2_storage_with_mode("EdgePool".into(), pool.clone(), 25, true)
            .unwrap();

        let make_img_cfg = |id: &str, l1: u64, l2_on: bool, auto: bool, size: u64| CacheTaskConfig {
            id: id.into(),
            name: id.into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join(format!("{id}.img")),
                size_mb: 1,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: l1,
            l1_read_ratio_percent: None,
            l2_enabled: l2_on,
            l2_storage_path: l2_on.then(|| pool.clone()),
            l2_size_mb: size,
            l2_auto_size: auto,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        };

        // 1. 非整除池容量 25 MiB 分给 3 个自动任务 -> 9 + 8 + 8 = 25（零浪费）
        state.create_task(make_img_cfg("t1", 0, true, true, 0)).unwrap();
        state.create_task(make_img_cfg("t2", 0, true, true, 0)).unwrap();
        state.create_task(make_img_cfg("t3", 0, true, true, 0)).unwrap();
        let s1 = state.get_task_summary("t1").unwrap().config.l2_size_mb;
        let s2 = state.get_task_summary("t2").unwrap().config.l2_size_mb;
        let s3 = state.get_task_summary("t3").unwrap().config.l2_size_mb;
        assert_eq!((s1, s2, s3), (9, 8, 8));
        assert_eq!(s1 + s2 + s3, 25);

        // 2. 运行中把 t2 从自动切换为固定 15 MiB -> t1/t3 自动调整为 5 + 5
        state.update_task("t2", make_img_cfg("t2", 0, true, false, 15)).unwrap();
        assert_eq!(state.get_task_summary("t2").unwrap().config.l2_size_mb, 15);
        assert!(!state.get_task_summary("t2").unwrap().config.l2_auto_size);
        assert_eq!(state.get_task_summary("t1").unwrap().config.l2_size_mb, 5);
        assert_eq!(state.get_task_summary("t3").unwrap().config.l2_size_mb, 5);

        // 3. 超额固定申请 & 过度缩池必须被拦截，且不得破坏已有自动配额
        assert!(state.create_task(make_img_cfg("t-overflow", 0, true, false, 10)).is_err());
        assert!(state.update_l2_storage(&storage.id, "EdgePool".into(), 16).is_err()); // 15 fixed + 2 auto >= 17
        assert_eq!(state.get_task_summary("t1").unwrap().config.l2_size_mb, 5);
        assert_eq!(state.get_task_summary("t3").unwrap().config.l2_size_mb, 5);

        // 4. t2 切回自动 -> 恢复 9 + 8 + 8
        state.update_task("t2", make_img_cfg("t2", 0, true, true, 0)).unwrap();
        assert_eq!(state.get_task_summary("t1").unwrap().config.l2_size_mb, 9);
        assert_eq!(state.get_task_summary("t2").unwrap().config.l2_size_mb, 8);
        assert_eq!(state.get_task_summary("t3").unwrap().config.l2_size_mb, 8);

        // 5. t3 关闭 L2 改用 L1 -> t1/t2 自动回收空间变为 13 + 12
        state.update_task("t3", make_img_cfg("t3", 16, false, false, 0)).unwrap();
        assert_eq!(state.get_task_summary("t1").unwrap().config.l2_size_mb, 13);
        assert_eq!(state.get_task_summary("t2").unwrap().config.l2_size_mb, 12);

        // 6. 加入离线原盘自动任务并制造未落盘 .dirty.wal -> 离线脏任务配额必须被锁定不缩容！
        let unused_letter = ('M'..='Z')
            .rev()
            .map(|c| format!("{c}:"))
            .find(|l| !Path::new(&format!("{l}\\")).exists())
            .expect("at least one unused drive letter");
        let off_cfg = CacheTaskConfig {
            id: "t-offline".into(),
            name: "离线自动任务".into(),
            target: TargetBackendConfig::WindowsVolume {
                volume_letter: unused_letter,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(pool.clone()),
            l2_size_mb: 0,
            l2_auto_size: true,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        };
        let off_created = state.create_task(off_cfg).unwrap();
        assert!(off_created.device_offline);
        // 字典序 "t-offline" < "t1" < "t2"，因此 25 MiB 平分给 3 个任务时 t-offline 分得 9 MiB（9 + 8 + 8 = 25）
        let locked_mb = off_created.config.l2_size_mb;
        assert_eq!(locked_mb, 9);

        // 写入非空 .dirty.wal 模拟离线待写数据
        let off_child = turbocache_core::l2::L2SsdCache::task_storage_path(&pool, "t-offline");
        let off_wal = pool_sidecar(&off_child, ".dirty.wal");
        std::fs::write(&off_wal, b"dirty-wal-bytes").unwrap();

        let snap_vol = state.list_l2_storages().pop().unwrap();
        assert!(!snap_vol.auto_task_ids.contains(&"t-offline".to_string()));
        assert_eq!(snap_vol.fixed_allocated_mb, locked_mb);

        // 删除 t2 后，t1 吃下 t2 的空间（25 - 8 = 17），而带脏数据的 t-offline 必须保持 8 MiB 不动！
        state.delete_task("t2").unwrap();
        assert_eq!(state.get_task_summary("t-offline").unwrap().config.l2_size_mb, locked_mb);
        assert_eq!(state.get_task_summary("t1").unwrap().config.l2_size_mb, 25 - locked_mb);

        // 强制清空 t-offline 脏数据 -> 解锁后再次触发再平衡可正常参与弹性平分
        state.clear_task_cache("t-offline", true).unwrap();
        assert!(!off_wal.exists());
        let snap_unlocked = state.list_l2_storages().pop().unwrap();
        assert!(snap_unlocked.auto_task_ids.contains(&"t-offline".to_string()));

        // 7. 重启持久化校验：l2_auto_size 与各任务配额完整保留
        state.shutdown_all();
        drop(state);

        let restored = AppState::init(state_dir);
        let r_t1 = restored.get_task_summary("t1").unwrap().config;
        let r_off = restored.get_task_summary("t-offline").unwrap().config;
        assert!(r_t1.l2_auto_size);
        assert!(r_off.l2_auto_size);
        assert_eq!(r_t1.l2_size_mb + r_off.l2_size_mb, 25);

        restored.delete_task("t1").unwrap();
        restored.delete_task("t3").unwrap();
        restored.delete_task("t-offline").unwrap();
        restored.delete_l2_storage(&storage.id).unwrap();
        drop(restored);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn shared_pool_rebalance_rolls_back_all_tasks_when_second_task_fails() {
        let dir = std::env::temp_dir().join(format!(
            "turbocache-l2-auto-rollback-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pool = dir.join("rollback_shared.tcl2");
        let state = AppState::init(dir.join("state"));
        let storage = state
            .create_l2_storage_with_mode("RollbackPool".into(), pool.clone(), 20, true)
            .unwrap();

        let make_cfg = |id: &str| CacheTaskConfig {
            id: id.into(),
            name: id.into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join(format!("{id}.img")),
                size_mb: 1,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(pool.clone()),
            l2_size_mb: 0,
            l2_auto_size: true,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        };

        // 1. 两个自动任务平分 20 MiB -> 各 10 MiB
        state.create_task(make_cfg("task-1")).unwrap();
        state.create_task(make_cfg("task-2")).unwrap();
        assert_eq!(state.get_task_summary("task-1").unwrap().config.l2_size_mb, 10);
        assert_eq!(state.get_task_summary("task-2").unwrap().config.l2_size_mb, 10);

        // 2. 给 task-2 的 L2 文件设为只读，精准复现第 1 个任务缩容成功但第 2 个任务缩容失败的场景
        let t2_file = turbocache_core::l2::L2SsdCache::task_storage_path(&pool, "task-2");
        let mut perms = std::fs::metadata(&t2_file).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&t2_file, perms).unwrap();

        // 3. 新增第 3 个任务必须失败，且 task-1 必须从 7 MiB 完整回滚回 10 MiB（与持久化配置一致）
        let err = state.create_task(make_cfg("task-3")).unwrap_err();
        assert!(!err.is_empty());
        assert_eq!(
            state.get_task_summary("task-1").unwrap().config.l2_size_mb,
            10,
            "第 2 个任务调整失败后，第 1 个任务必须回滚回 10 MiB"
        );
        assert_eq!(state.get_task_summary("task-2").unwrap().config.l2_size_mb, 10);

        // 恢复只读权限并清理
        let mut perms = std::fs::metadata(&t2_file).unwrap().permissions();
        perms.set_readonly(false);
        std::fs::set_permissions(&t2_file, perms).unwrap();

        state.delete_task("task-1").unwrap();
        state.delete_task("task-2").unwrap();
        state.delete_l2_storage(&storage.id).unwrap();
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn join_volume_targets_failure_preserves_other_shared_l2_quotas() {
        let dir = std::env::temp_dir().join(format!(
            "turbocache-join-l2-rollback-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pool = dir.join("join_shared.tcl2");
        let state = AppState::init(dir.join("state"));
        let storage = state
            .create_l2_storage_with_mode("JoinPool".into(), pool.clone(), 20, true)
            .unwrap();

        let task_a = CacheTaskConfig {
            id: "task-a".into(),
            name: "task-a".into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join("task-a.img"),
                size_mb: 1,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(pool.clone()),
            l2_size_mb: 0,
            l2_auto_size: true,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        };
        let task_b = CacheTaskConfig {
            id: "task-b".into(),
            name: "task-b".into(),
            target: TargetBackendConfig::WindowsVolume {
                volume_letter: "Z:".into(),
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 0,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(pool.clone()),
            l2_size_mb: 0,
            l2_auto_size: true,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Instant,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig::default(),
        };

        state.create_task(task_a).unwrap();
        state.create_task(task_b.clone()).unwrap();
        assert_eq!(state.get_task_summary("task-a").unwrap().config.l2_size_mb, 10);
        assert_eq!(state.get_task_summary("task-b").unwrap().config.l2_size_mb, 10);

        // 离线/未接管任务尝试加盘并同时申请 18 MiB 固定 L2：必须先被未接管校验拦截，不得把 task-a 缩成 2 MiB
        let mut join_cfg = task_b;
        join_cfg.target = TargetBackendConfig::WindowsVolumeGroup {
            volume_letters: vec!["Z:".into(), "Y:".into()],
        };
        join_cfg.l2_auto_size = false;
        join_cfg.l2_size_mb = 18;
        let err = state.update_task("task-b", join_cfg).unwrap_err();
        assert!(err.contains("原盘接管"), "unexpected error: {err}");
        assert_eq!(
            state.get_task_summary("task-a").unwrap().config.l2_size_mb,
            10,
            "加盘失败不得缩减其他共享池任务的 L2 配额"
        );
        assert_eq!(state.get_task_summary("task-b").unwrap().config.l2_size_mb, 10);

        state.delete_task("task-a").unwrap();
        state.delete_task("task-b").unwrap();
        state.delete_l2_storage(&storage.id).unwrap();
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn unc_path_detection_and_bounded_timeout_probe() {
        use std::sync::atomic::AtomicUsize;

        assert!(is_unc_path(Path::new(r"\\192.168.1.10\media")));
        assert!(is_unc_path(Path::new(r"\\nas\share\movies")));
        assert!(is_unc_path(Path::new("//nas/share")));
        assert!(is_unc_path(Path::new(r"\\?\UNC\nas\share")));
        assert!(!is_unc_path(Path::new(r"\\?\Volume{12345678-1234-1234-1234-1234567890ab}\")));
        assert!(!is_unc_path(Path::new(r"\\?\C:\data")));
        assert!(!is_unc_path(Path::new(r"D:\data")));

        // 慢速探测超时后立刻返回 false，二次调用不堆积新线程，探测完成后下一次调用立刻收获 true
        let key = PathBuf::from(format!("__test_unc_probe_{}__", std::process::id()));
        let spawn_count = Arc::new(AtomicUsize::new(0));

        let c1 = Arc::clone(&spawn_count);
        let t0 = Instant::now();
        let r1 = probe_with_timeout(key.clone(), Duration::from_millis(40), false, move || {
            c1.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(120));
            true
        });
        assert!(!r1, "超过超时阈值时必须尽快返回 false");
        assert!(t0.elapsed() < Duration::from_millis(110));

        // 仍在探测中时再次调用：不得启动第二个探测线程
        let c2 = Arc::clone(&spawn_count);
        let r2 = probe_with_timeout(key.clone(), Duration::from_millis(40), false, move || {
            c2.fetch_add(1, Ordering::SeqCst);
            false
        });
        assert!(!r2);
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1, "未完成前不得重复拉起探测线程");

        // 等待首次探测完成后，下一次轮询应直接收获 true
        std::thread::sleep(Duration::from_millis(140));
        let c3 = Arc::clone(&spawn_count);
        let r3 = probe_with_timeout(key, Duration::from_millis(40), false, move || {
            c3.fetch_add(1, Ordering::SeqCst);
            false
        });
        assert!(r3, "后台探测返回 true 后应立刻识别为恢复在线");
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
    }

    #[cfg(windows)]
    #[test]
    fn online_unc_probe_handles_transient_jitter_and_confirms_disconnect() {
        use std::sync::atomic::AtomicUsize;

        // 1. 瞬时抖动（首次 false，复核 true）不应误判掉线
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let online = confirm_unc_online_with(
            PathBuf::from(format!("__test_online_jitter_{}__", std::process::id())),
            Duration::from_millis(40),
            Duration::from_millis(20),
            Duration::from_millis(40),
            move || {
                let n = calls_ref.fetch_add(1, Ordering::SeqCst);
                Box::new(move || n >= 1)
            },
        );
        assert!(online, "复核恢复时应维持在线状态");
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 2. 慢响应 NAS 在复核窗口内返回 true：复用在途探测不重复开线程，且维持在线
        let slow_spawns = Arc::new(AtomicUsize::new(0));
        let slow_ref = Arc::clone(&slow_spawns);
        let slow_ok = confirm_unc_online_with(
            PathBuf::from(format!("__test_online_slow_{}__", std::process::id())),
            Duration::from_millis(35),
            Duration::from_millis(20),
            Duration::from_millis(120),
            move || {
                let r = Arc::clone(&slow_ref);
                Box::new(move || {
                    r.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(80));
                    true
                })
            },
        );
        assert!(slow_ok, "慢响应在复核窗口内恢复应维持在线");
        assert_eq!(slow_spawns.load(Ordering::SeqCst), 1, "复核应等待在途探测，不重复拉起线程");

        // 3. 连续失败/断网：在有界时间内确认掉线，触发后续卸载与自动重连流程
        let t0 = Instant::now();
        let offline = confirm_unc_online_with(
            PathBuf::from(format!("__test_online_down_{}__", std::process::id())),
            Duration::from_millis(35),
            Duration::from_millis(20),
            Duration::from_millis(35),
            || Box::new(|| false),
        );
        assert!(!offline, "两次探测均失败时应确认 NAS 已断线");
        assert!(t0.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn hardening_rejects_traversal_relative_l2_and_l1_dirty_skip_flush() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("turbocache-harden-{unique}"));
        let state = AppState::init(dir.join("state"));

        // 1. 相对路径 L2 必须被拒绝
        assert!(state
            .create_l2_storage("RelL2".into(), PathBuf::from("relative.tcl2"), 16)
            .is_err());

        // 2. 非法任务 ID（含路径穿越）必须被拒绝
        let mut bad_id_cfg = CacheTaskConfig {
            id: "../escape".into(),
            name: "Bad".into(),
            target: TargetBackendConfig::FileImage {
                path: dir.join("bad.img"),
                size_mb: 1,
                simulated_hdd_latency_us: 0,
            },
            block_size: BlockSize::Kb4,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 8,
            l1_read_ratio_percent: None,
            l2_enabled: false,
            l2_storage_path: None,
            l2_size_mb: 0,
            l2_auto_size: false,
            l2_read_ratio_percent: None,
            l2_gather_interval: GatherInterval::Fast,
            adaptive_write_pacing: true,
            l2_trim_enabled: true,
            defer_write: DeferWriteConfig::default(),
            prefetch: PrefetchConfig {
                prefetch_last_cache: true,
                lock_cache_content: false,
                snapshot_path: Some(dir.join("arbitrary_outside.json")),
            },
        };
        assert!(state.create_task(bad_id_cfg.clone()).is_err());

        // 3. 合法任务 ID 创建时强制重写 prefetch.snapshot_path 到受控 data_dir
        bad_id_cfg.id = "safe_task-1".into();
        bad_id_cfg.defer_write.enabled = true;
        bad_id_cfg.defer_write.latency_secs = 3600;
        bad_id_cfg.defer_write.mode = DeferWriteMode::Native;
        let created = state.create_task(bad_id_cfg).unwrap();
        assert_eq!(
            created.config.prefetch.snapshot_path,
            Some(dir.join("state").join("prefetch_safe_task-1.json"))
        );

        // 4. L1 存在未落盘脏块时，prepare_exit_without_source_flush 必须拒绝且解冻 I/O
        let engine = Arc::clone(&state.tasks.lock().unwrap()["safe_task-1"].engine);
        engine.write(0, &[0xCC; 4096]).unwrap();
        assert!(engine.metrics_snapshot().l1_dirty_blocks > 0);
        let err = state.prepare_exit_without_source_flush().unwrap_err();
        assert!(err.contains("L1"), "unexpected error: {err}");
        // A timed-out update must resume I/O and leave the service running.
        assert!(state.prepare_update(std::time::Instant::now()).is_err());
        assert!(!engine.io_is_frozen());
        assert!(state.ensure_not_shutting_down().is_ok());
        assert_eq!(engine.metrics_snapshot().l1_dirty_blocks, 0);
        engine.write(4096, &[0xDD; 4096]).unwrap();
        engine.flush_all().unwrap();
        assert_eq!(engine.metrics_snapshot().l1_dirty_blocks, 0);
        state.prepare_exit_without_source_flush().unwrap();

        drop(engine);
        state.shutdown_all();
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }
}
