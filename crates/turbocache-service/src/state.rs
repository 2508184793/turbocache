use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use turbocache_core::{
    BlockBackend, CacheEngine, CacheTaskConfig, FileBlockBackend, MetricsSnapshot,
    TargetBackendConfig,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThroughputSample {
    pub timestamp_sec: u64,
    pub read_mb_s: f64,
    pub write_mb_s: f64,
    pub hit_rate_percent: f64,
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
}

pub struct ManagedTask {
    pub engine: Arc<CacheEngine>,
    pub history: VecDeque<ThroughputSample>,
    pub last_read_bytes: u64,
    pub last_write_bytes: u64,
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

impl ManagedTask {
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
        self.last_read_bytes = 0;
        self.last_write_bytes = 0;
        self.history.clear();
        Ok(())
    }

    fn summary(&self) -> TaskSummary {
        #[cfg(windows)]
        let takeover_active = self.is_winfsp_takeover_active();
        #[cfg(not(windows))]
        let takeover_active = false;

        #[allow(unused_mut)]
        let mut summary = TaskSummary {
            config: self.engine.config(),
            metrics: self.engine.metrics_snapshot(),
            history: self.history.iter().cloned().collect(),
            backend_mode: self.backend_mode.clone(),
            native_volume_active: false,
            native_volume_paused: false,
            takeover_active,
            mounted_drive: self.mounted_drive.clone(),
            mounted_drives: self.mounted_drives(),
            #[cfg(windows)]
            volume_stats: self.mounted_drives().into_iter().zip(self.winfsp_mounts.iter().map(|mount| mount.stats())).collect(),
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
        if self.device_offline {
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

    pub fn reset_metrics(&self) {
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
    skip_source_flush_on_exit: AtomicBool,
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
            skip_source_flush_on_exit: AtomicBool::new(false),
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
        let tasks_cfg: Vec<CacheTaskConfig> = self
            .tasks
            .lock()
            .unwrap()
            .values()
            .map(|t| t.engine.config())
            .collect();
        let l2 = self.l2_storages.lock().unwrap().clone();
        let store = PersistedStore {
            tasks: tasks_cfg,
            l2_storages: l2,
        };
        if let Ok(json) = serde_json::to_string_pretty(&store) {
            let _ = std::fs::write(self.store_path(), json);
        }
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
            match self.create_task_internal(cfg, false) {
                Ok(task) => self.register_legacy_storage(&task.config),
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
        });
    }

    pub fn create_task(&self, mut cfg: CacheTaskConfig) -> Result<TaskSummary, String> {
        let _change = self.config_change.lock().unwrap();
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
        }
        if cfg.prefetch.snapshot_path.is_none() {
            cfg.prefetch.snapshot_path =
                Some(self.data_dir.join(format!("prefetch_{}.json", cfg.id)));
        }
        self.check_l2_binding(&mut cfg, None, true)?;
        self.create_task_internal(cfg, true)
    }

    fn validate_volume_targets(&self, cfg: &CacheTaskConfig, exclude: Option<&str>) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        let tasks = self.tasks.lock().unwrap();
        for volume in cfg.target.volume_letters() {
            let letter = crate::kernel_volume::normalize_letter(volume).ok_or("无效的源盘符")?;
            if !seen.insert(letter) {
                return Err(format!("{letter}: 在任务中重复选择"));
            }
            if tasks.values().any(|task| {
                let existing = task.engine.config();
                Some(existing.id.as_str()) != exclude && existing.target.volume_letters().iter()
                    .any(|v| crate::kernel_volume::normalize_letter(v) == Some(letter))
            }) {
                return Err(format!("{letter}: 已配置原盘缓存任务"));
            }
            #[cfg(windows)]
            crate::volume_takeover::validate_takeover_hard_rules(
                volume,
                &self.data_dir,
                cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled),
            )?;
        }
        Ok(())
    }

    fn create_task_internal(&self, mut cfg: CacheTaskConfig, persist: bool) -> Result<TaskSummary, String> {
        cfg.validate()?;
        let volume_task = cfg.target.is_windows_volume();
        let binding = self.check_l2_binding(&mut cfg, None, volume_task && persist);
        if !volume_task {
            binding.as_ref().map_err(Clone::clone)?;
        }
        if self.tasks.lock().unwrap().contains_key(&cfg.id) {
            return Err(format!("任务 ID {} 已存在", cfg.id));
        }

        // 方案 1：WindowsVolume 优先通过 WinFsp 原盘符无缝接管（免签名、保留原路径如 F:\，完整支持 L1+L2/延迟写）
        #[cfg(windows)]
        if volume_task {
            let letters = cfg.target.volume_letters();
            if let Ok(()) = binding {
                match start_winfsp_takeover(&self.data_dir, &cfg, letters) {
                    Ok((engine, mounts, guards, backend_mode)) => {
                        let task = ManagedTask {
                            engine,
                            history: VecDeque::with_capacity(60),
                            last_read_bytes: 0,
                            last_write_bytes: 0,
                            backend_mode,
                            mounted_drive: letters.first().cloned(),
                            device_offline: false,
                            safely_detached: false,
                            disconnect_failed: false,
                            device_alert: None,
                            device_event_seq: 0,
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
                            history: VecDeque::with_capacity(60),
                            last_read_bytes: 0,
                            last_write_bytes: 0,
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
            TargetBackendConfig::FileImage {
                path,
                size_mb,
                ..
            } => {
                let b = FileBlockBackend::open_or_create(path, *size_mb, 0)
                    .map_err(|e| format!("打开块镜像失败: {}", e))?;
                (Arc::new(b), "FileImage (用户态块加速引擎)".into())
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

        let engine = Arc::new(
            CacheEngine::new(cfg.clone(), backend).map_err(|e| format!("启动缓存引擎失败: {}", e))?,
        );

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
            history: VecDeque::with_capacity(60),
            last_read_bytes: 0,
            last_write_bytes: 0,
            backend_mode,
            mounted_drive,
            device_offline,
            safely_detached: false,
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
        self.reattach_task_locked(id, false)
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
            if let Some(task) = self.tasks.lock().unwrap().get_mut(id) {
                for guard in &mut task.volume_takeovers {
                    guard.mark_detached_keep_journal();
                }
                task.volume_takeovers.clear();
            }

            let result = start_winfsp_takeover(&self.data_dir, &cfg, letters);
            let mut tasks = self.tasks.lock().unwrap();
            let task = tasks.get_mut(id).ok_or_else(|| format!("任务 {id} 不存在"))?;
            match result {
                Ok((new_engine, mounts, guards, mode)) => {
                    let drives_label = letters.join("、");
                    task.engine = new_engine;
                    task.winfsp_mounts = mounts;
                    task.volume_takeovers = guards;
                    task.backend_mode = mode;
                    task.mounted_drive = letters.first().cloned();
                    task.device_offline = false;
                    task.safely_detached = false;
                    task.disconnect_failed = false;
                    task.last_read_bytes = 0;
                    task.last_write_bytes = 0;
                    task.history.clear();
                    if auto_recovered {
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
            let new_engine = Arc::new(
                CacheEngine::new(cfg.clone(), Arc::clone(&vfs) as Arc<dyn BlockBackend>)
                    .map_err(|e| format!("启动缓存引擎失败: {}", e))?,
            );
            let mount_res = crate::winfsp_fs::WinFspMountHandle::mount(
                safe_source,
                mp.clone(),
                label,
                vfs,
                Arc::clone(&new_engine),
                false,
            );
            match mount_res {
                Ok(handle) => {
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
                    task.last_read_bytes = 0;
                    task.last_write_bytes = 0;
                    task.history.clear();
                    if auto_recovered {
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
        let (cfg, engine, drives_label, is_whole_vol, mut volume_guids) = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or_else(|| format!("任务 {id} 不存在"))?;
            if task.safely_detached {
                return Ok(task.summary());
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
        crate::log_util::log_info(&format!("[Device] 任务 {} 安全弹出完成: {}", id, alert));
        Ok(task.summary())
    }

    /// 检测硬盘热拔出与重新接入（支持后台定时巡检和 Windows WM_DEVICECHANGE 即时触发）
    #[cfg(windows)]
    pub fn check_device_health(&self) -> usize {
        let Ok(_change) = self.config_change.try_lock() else {
            return 0;
        };

        enum ActiveProbe {
            Takeover {
                id: String,
                drives: Vec<(String, String, u32)>,
            },
            LocalDir {
                id: String,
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
                        if let TargetBackendConfig::DirectoryProxy { .. } =
                            task.engine.config().target
                        {
                            if crate::volume_takeover::directory_volume_guid(&self.data_dir, id).is_some() {
                                return Some(ActiveProbe::LocalDir {
                                    id: id.clone(),
                                    mount_drive: task
                                        .mounted_drive
                                        .clone()
                                        .unwrap_or_else(|| "加速盘".into()),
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
            let (task_id, missing_label) = match &probe {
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
                    (id.clone(), still_missing.join("、"))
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
                    (id.clone(), mount_drive.clone())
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
                    task.backend_mode = format!(
                        "⚠ 硬件已拔出（{} 离线，{:.1} MB 脏数据等待重插恢复）",
                        missing_label, dirty_mb
                    );
                    format!(
                        "警告：检测到硬盘 {} 在仍有 {:.1} MB 未落盘数据时被拔出！已自动卸载加速盘并暂存未写数据，请尽快重新插回该硬盘以自动继续刷盘！",
                        missing_label, dirty_mb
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
                    if t.device_offline && !t.disconnect_failed {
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
                    crate::volume_takeover::is_directory_volume_online(&self.data_dir, &task_id)
                        || (crate::volume_takeover::directory_volume_guid(&self.data_dir, &task_id).is_none()
                            && crate::volume_takeover::local_drive_of_path(source_dir).is_some()
                            && source_dir.is_dir())
                }
                TargetBackendConfig::FileImage { .. } => false,
            };

            if ready {
                if self.reattach_task_locked(&task_id, true).is_ok() {
                    events += 1;
                }
            }
        }

        events
    }

    #[cfg(windows)]
    pub fn restore_orphan_takeovers(&self) -> Vec<String> {
        let active = self.active_takeover_drives();
        crate::volume_takeover::restore_orphan_records(&self.data_dir, &active)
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

    pub fn get_task_summary(&self, id: &str) -> Option<TaskSummary> {
        let g = self.tasks.lock().unwrap();
        g.get(id).map(ManagedTask::summary)
    }

    #[cfg(windows)]
    pub fn benchmark_task(
        &self,
        id: &str,
        size_mb: u64,
        volume_letter: Option<&str>,
    ) -> Result<crate::benchmark::task::TaskBenchmarkReport, String> {
        let _change = self
            .config_change
            .try_lock()
            .map_err(|_| "任务配置正在变更或已有跑分在运行")?;
        let (source, mount, engine, local_volume) = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or("任务不存在")?;
            let (source, local_volume, drive) = match task.engine.config().target {
                TargetBackendConfig::DirectoryProxy { source_dir, .. } => {
                    let (safe_source, local_guid) =
                        crate::volume_takeover::directory_source(&self.data_dir, id, &source_dir)?;
                    (safe_source, local_guid.is_some(), task.mounted_drive.as_deref().ok_or("请先挂载所选加速任务")?)
                }
                TargetBackendConfig::WindowsVolume { .. } | TargetBackendConfig::WindowsVolumeGroup { .. } => {
                    let guard = task.volume_takeovers.iter()
                        .find(|guard| volume_letter.map_or(true, |letter| guard.record().drive_letter.eq_ignore_ascii_case(letter)))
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
        crate::benchmark::task::run(&source, &mount, &engine, size_mb, local_volume)
    }

    pub fn delete_task(&self, id: &str) -> Result<(), String> {
        let _change = self.config_change.lock().unwrap();
        // 删除前先刷盘校验：若仍有脏数据且目标盘/NAS 刷盘失败，中止删除以保留重试机会，避免数据丢失！
        let pre_engine = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or_else(|| format!("任务 {} 不存在", id))?;
            #[cfg(windows)]
            let skip_flush = task.is_kernel_native();
            #[cfg(not(windows))]
            let skip_flush = false;
            let snap = task.engine.metrics_snapshot();
            if task.device_offline && (snap.l1_dirty_blocks > 0 || snap.l2_dirty_blocks > 0
                || l2_has_pending_log(&task.engine.config()).map_err(|e| e.to_string())?)
            {
                return Err("请先插回原盘并完成恢复。离线任务仍有未写入的数据".into());
            }
            if !skip_flush && (snap.l1_dirty_blocks > 0 || snap.l2_dirty_blocks > 0) {
                Some(Arc::clone(&task.engine))
            } else {
                None
            }
        };
        if let Some(eng) = pre_engine {
            eng.flush_all().map_err(|e| {
                format!("删除任务前刷盘失败（已保留任务以便重试，防止脏数据丢失）：{e}")
            })?;
        }

        let mut tasks = self.tasks.lock().unwrap();
        let Some(mut task) = tasks.remove(id) else {
            return Err(format!("任务 {} 不存在", id));
        };
        // 严格按顺序安全卸载：1. 卸载 WinFsp 停写 → 2. 刷盘并释放缓存 → 3. 还原物理盘原盘符
        #[cfg(windows)]
        for mount in &mut task.winfsp_mounts {
            mount.unmount_now();
        }
        let res = task.engine.remove_cache().map_err(|e| e.to_string());
        #[cfg(windows)]
        for guard in &mut task.volume_takeovers {
            if let Err(err) = guard.restore_now() {
                eprintln!("[TurboCache] 删除任务时还原原盘符警告: {err}");
            }
        }
        let cfg = task.engine.config();
        drop(task);
        drop(tasks);
        self.save_to_disk();
        res?;
        release_l2_allocation(&cfg, None).map_err(|e| e.to_string())
    }

    pub fn update_task(&self, id: &str, mut cfg: CacheTaskConfig) -> Result<CacheTaskConfig, String> {
        let _change = self.config_change.lock().unwrap();
        let engine = self.tasks.lock().unwrap().get(id).map(|t| Arc::clone(&t.engine))
            .ok_or_else(|| format!("任务 {} 不存在", id))?;
        let old = engine.config();
        cfg.id = old.id.clone();
        #[cfg(windows)]
        if old.target.is_windows_volume() && cfg.target.is_windows_volume()
            && old.target.volume_letters() != cfg.target.volume_letters()
        {
            return self.join_volume_targets(id, &old, cfg);
        }
        cfg.target = old.target.clone();
        #[cfg(windows)]
        self.validate_volume_targets(&cfg, Some(id))?;
        self.check_l2_binding(&mut cfg, Some(&old), true)?;
        engine.update_config(cfg).map_err(|e| e.to_string())?;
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
        self.check_l2_binding(&mut cfg, Some(old), true)?;
        let current_engine = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or("任务不存在")?;
            if !task.is_winfsp_takeover_active() {
                return Err("请先完成原任务的原盘接管，再加入新盘".into());
            }
            Arc::clone(&task.engine)
        };
        current_engine.pause().map_err(|e| format!("加入新盘前刷盘失败：{e}"))?;
        {
            let mut tasks = self.tasks.lock().unwrap();
            let task = tasks.get_mut(id).ok_or("任务不存在")?;
            task.winfsp_mounts.clear();
            task.volume_takeovers.clear();
            task.mounted_drive = None;
        }
        let updated = current_engine.shutdown().map_err(|e| format!("关闭旧缓存引擎失败：{e}"))
            .and_then(|_| start_winfsp_takeover(&self.data_dir, &cfg, cfg.target.volume_letters()));
        let (desired, started) = match updated {
            Ok(started) => (Ok(cfg), Ok(started)),
            Err(error) => {
                let restored = start_winfsp_takeover(&self.data_dir, old, old.target.volume_letters());
                (Err(error), restored)
            }
        };
        {
            let mut tasks = self.tasks.lock().unwrap();
            let task = tasks.get_mut(id).ok_or("任务不存在")?;
            match started {
                Ok((engine, mounts, guards, mode)) => {
                    task.engine = engine;
                    task.mounted_drive = guards.first().map(|g| g.record().drive_letter.clone());
                    task.winfsp_mounts = mounts;
                    task.volume_takeovers = guards;
                    task.backend_mode = mode;
                    task.history.clear();
                    task.last_read_bytes = 0;
                    task.last_write_bytes = 0;
                }
                Err(error) => task.backend_mode = format!("原任务待重新接管：{error}"),
            }
        }
        self.save_to_disk();
        let cfg = desired?;
        release_l2_allocation(old, Some(&cfg)).map_err(|e| e.to_string())?;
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
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err("请输入 L2 存储名称".into());
        }
        if size_mb < 16 {
            return Err("L2 二级缓存卷至少需要 16 MB".into());
        }
        let bytes = size_mb.checked_mul(1_048_576).ok_or("L2 容量超出支持范围")?;
        if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("tcl2")) {
            return Err("L2 存储文件名须以 .tcl2 结尾".into());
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
            }
        }
        volumes
    }

    pub fn delete_l2_storage(&self, id: &str) -> Result<(), String> {
        let _change = self.config_change.lock().unwrap();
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
        let mut idx = removed.path.as_os_str().to_os_string();
        idx.push(".idx.json");
        for path in [Path::new(&idx), removed.path.as_path()] {
            if let Err(err) = std::fs::remove_file(path) {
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
            let allocated = self.pool_reservations(&path, None).map_err(|e| e.to_string())?;
            if size_mb < allocated {
                return Err(format!("共享 L2 已分配 {allocated} MiB，请先减少任务容量"));
            }
        } else if size_mb != old_size_mb {
            #[cfg(windows)]
            if owner_id.as_ref().is_some_and(|id| {
                self.tasks.lock().unwrap().get(id).is_some_and(|task| task.native.is_some())
            }) {
                return Err("请先暂停原盘 L2 任务，再调整存储容量".into());
            }
            if size_mb > old_size_mb {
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
                let mut idx = path.as_os_str().to_os_string();
                idx.push(".idx.json");
                let _ = std::fs::remove_file(Path::new(&idx));
            }

            if size_mb < old_size_mb {
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .map_err(|e| format!("打开 L2 存储文件失败: {e}"))?;
                file.set_len(new_bytes)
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
            }
            out
        };

        self.save_to_disk();
        Ok(updated)
    }

    /// 清空 L2 存储缓存内容（保留存储卷与绑定关系）
    pub fn clear_l2_storage(&self, id: &str) -> Result<(), String> {
        let _change = self.config_change.lock().unwrap();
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
            let engine = self
                .tasks
                .lock()
                .unwrap()
                .get(tid)
                .map(|t| Arc::clone(&t.engine));
            if let Some(eng) = engine {
                eng.clear_cache().map_err(|e| e.to_string())?;
            }
        }
        if path.is_dir() {
            return Ok(());
        }

        let mut idx = path.as_os_str().to_os_string();
        idx.push(".idx.json");
        let _ = std::fs::remove_file(Path::new(&idx));
        Ok(())
    }

    /// 一键解除 L2 存储与当前任务的绑定（要求任务已启用 L1，否则提示用户）
    pub fn unbind_l2_storage(&self, id: &str) -> Result<String, String> {
        let _change = self.config_change.lock().unwrap();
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

        let engine = self
            .tasks
            .lock()
            .unwrap()
            .get(&tid)
            .map(|t| Arc::clone(&t.engine))
            .ok_or_else(|| format!("关联任务 {tid} 不存在"))?;

        let mut cfg = engine.config();
        if cfg.l1_size_mb == 0 {
            return Err(format!(
                "任务「{}」未开启 L1 内存缓存（纯 L2 模式），无法直接解绑。请先编辑该任务开启 L1，或删除该任务。",
                cfg.name
            ));
        }

        let old = cfg.clone();
        cfg.l2_enabled = false;
        cfg.l2_storage_path = None;
        cfg.l2_size_mb = 0;
        engine.update_config(cfg).map_err(|e| e.to_string())?;
        self.save_to_disk();
        release_l2_allocation(&old, None).map_err(|e| e.to_string())?;
        Ok(tid)
    }

    /// 每秒采样一次吞吐量曲线并同步系统忙闲状态到所有任务引擎
    pub fn tick_sample(&self, cpu_busy: f64) {
        *self.last_cpu_busy.lock().unwrap() = cpu_busy;
        let idle = cpu_busy < 20.0;
        let ts = now_unix_secs();

        let mut g = self.tasks.lock().unwrap();
        for task in g.values_mut() {
            task.engine.set_system_idle(idle);
            let snap = task.current_metrics();
            let d_read = snap.total_read_bytes.saturating_sub(task.last_read_bytes);
            let d_write = snap.total_write_bytes.saturating_sub(task.last_write_bytes);
            task.last_read_bytes = snap.total_read_bytes;
            task.last_write_bytes = snap.total_write_bytes;

            let sample = ThroughputSample {
                timestamp_sec: ts,
                read_mb_s: ((d_read as f64 / 1_048_576.0) * 100.0).round() / 100.0,
                write_mb_s: ((d_write as f64 / 1_048_576.0) * 100.0).round() / 100.0,
                hit_rate_percent: snap.cache_hit_rate_percent,
                dirty_mb: (((snap.l1_dirty_bytes + snap.l2_dirty_bytes) as f64 / 1_048_576.0)
                    * 100.0)
                    .round()
                    / 100.0,
            };
            if task.history.len() >= 60 {
                task.history.pop_front();
            }
            task.history.push_back(sample);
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
            l2_total = l2_total.saturating_add(m.l2_dirty_bytes);
            if m.l1_dirty_bytes > 0 || m.l2_dirty_bytes > 0 {
                dirty_tasks += 1;
            }
        }
        (l1_total.saturating_add(l2_total), l1_total, l2_total, dirty_tasks)
    }

    /// 一次性将所有缓存任务（或仅启用了睡眠刷盘的任务）脏数据安全刷回物理盘
    pub fn flush_all_tasks(&self, sleep_only: bool) -> Result<usize, String> {
        let targets: Vec<(String, Arc<CacheEngine>, bool)> = {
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
                    Some((id.clone(), Arc::clone(&t.engine), t.device_offline))
                })
                .collect()
        };
        let mut total_flushed = 0usize;
        let mut errors = Vec::new();
        for (id, engine, offline) in targets {
            if offline {
                let pending = engine.metrics_snapshot();
                if pending.l1_dirty_blocks > 0 || pending.l2_dirty_blocks > 0 {
                    errors.push(format!("{id}: 原盘离线，请插回原盘并恢复任务"));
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

    pub fn can_shutdown_with_offline_devices(&self) -> bool {
        !self.tasks.lock().unwrap().values().any(|task| {
            if !task.device_offline { return false; }
            let pending = task.engine.metrics_snapshot();
            pending.l1_dirty_blocks > 0 || pending.l2_dirty_blocks > 0
        })
    }

    pub fn shutdown_all(&self) {
        let _change = self.config_change.lock().unwrap();
        let skip_source_flush = self.skip_source_flush_on_exit.load(Ordering::Acquire);
        let mut g = self.tasks.lock().unwrap();
        for task in g.values_mut() {
            #[cfg(windows)]
            { task.native = None; }
            #[cfg(windows)]
            for mount in &mut task.winfsp_mounts {
                mount.unmount_now();
            }
            if skip_source_flush {
                task.engine.shutdown_without_source_flush();
            } else {
                let _ = task.engine.shutdown();
            }
            #[cfg(windows)]
            for guard in &mut task.volume_takeovers {
                if let Err(err) = guard.restore_now() {
                    eprintln!("[TurboCache] 退出时还原原盘符警告: {err}");
                }
            }
        }
        drop(g);
        self.save_to_disk();
    }

    pub fn prepare_exit_without_source_flush(&self) -> Result<(), String> {
        let _change = self.config_change.lock().unwrap();
        let engines: Vec<_> = self.tasks.lock().unwrap().iter()
            .map(|(id, task)| (id.clone(), Arc::clone(&task.engine))).collect();
        let frozen: Vec<_> = engines.iter().map(|(_, engine)| engine.freeze_io()).collect();
        for (id, engine) in &engines {
            if let Err(error) = engine.sync_l2_wal() {
                for ((_, engine), was_frozen) in engines.iter().zip(frozen) {
                    if !was_frozen {
                        engine.thaw_io();
                    }
                }
                return Err(format!("无法保存 {id} 的本地 L2 待写日志，服务仍在运行：{error}"));
            }
        }
        self.skip_source_flush_on_exit.store(true, Ordering::Release);
        Ok(())
    }

    pub fn exits_without_source_flush(&self) -> bool {
        self.skip_source_flush_on_exit.load(Ordering::Acquire)
    }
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
        if !table.exists() && !table.with_extension("json").exists() {
            if let Some(path) = l2_path {
                let child = turbocache_core::l2::L2SsdCache::task_storage_path(path, &cfg.id);
                // A lost slot table makes any old cache addresses meaningless.
                for suffix in [".idx.bin", ".idx.json"] {
                    match std::fs::remove_file(pool_sidecar(&child, suffix)) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("无法重置旧的 L2 索引：{e}")),
                    }
                }
            }
        }
        VirtualFileSpaceBackend::new_group(&roots, table).map_err(|e| e.to_string())?
    } else {
        let table = data_dir.join(format!("file_slots_{}.json", cfg.id));
        VirtualFileSpaceBackend::new(guards[0].source_root_path(), table)
    });
    let engine = Arc::new(CacheEngine::new(cfg.clone(), Arc::clone(&vfs) as Arc<dyn BlockBackend>)
        .map_err(|e| format!("启动缓存引擎失败：{e}"))?);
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
    let mode = if group {
        format!("{} 共用 L1 / L2（原盘符接管）", volume_letters.join("、"))
    } else {
        format!("原盘接管 {} (WinFsp 实时加速)", volume_letters[0])
    };
    Ok((engine, mounts, guards, mode))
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
    let mut allocated: u64 = 0;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(is_pool_data_name) {
            if !entry.file_type()?.is_file() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "共享存储含有非普通分配文件"));
            }
            let child = entry.path();
            if exclude != Some(child.as_path()) {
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
            OpenOptions::new().write(true).open(&file)?.set_len(cfg.l2_size_mb * 1_048_576)?;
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

fn same_path(left: &Path, right: &Path) -> bool {
    left == right || match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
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
                l2_size_mb: 16,
                l2_read_ratio_percent: Some(100),
                l2_gather_interval: GatherInterval::Fast,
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
            l2_enabled: true, l2_storage_path: Some(pool.clone()), l2_size_mb: size,
            l2_read_ratio_percent: Some(100), l2_gather_interval: GatherInterval::Instant,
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
}
