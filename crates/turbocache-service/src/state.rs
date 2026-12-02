use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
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
    pub takeover_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mounted_drive: Option<String>,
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
    #[cfg(windows)]
    native: Option<crate::native_l2::NativeTask>,
    #[cfg(windows)]
    native_paused: bool,
    #[cfg(windows)]
    pub winfsp_mount: Option<crate::winfsp_fs::WinFspMountHandle>,
    #[cfg(windows)]
    pub volume_takeover: Option<crate::volume_takeover::VolumeTakeoverGuard>,
}

impl ManagedTask {
    #[cfg(windows)]
    pub fn is_kernel_native(&self) -> bool {
        self.native.is_some()
    }

    #[cfg(windows)]
    pub fn is_winfsp_takeover_active(&self) -> bool {
        self.volume_takeover.is_some() && self.winfsp_mount.is_some()
    }

    #[cfg(windows)]
    fn start_native(&mut self) -> Result<(), String> {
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
            crate::native_l2::NativeTask::start(letter, path, cfg.l2_size_mb)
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
            takeover_active,
            mounted_drive: self.mounted_drive.clone(),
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
}

pub struct AppState {
    pub data_dir: PathBuf,
    pub tasks: Mutex<HashMap<String, ManagedTask>>,
    pub l2_storages: Mutex<Vec<L2StorageVolume>>,
    pub last_cpu_busy: Mutex<f64>,
    config_change: Mutex<()>,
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
        });
    }

    pub fn create_task(&self, mut cfg: CacheTaskConfig) -> Result<TaskSummary, String> {
        let _change = self.config_change.lock().unwrap();
        if let TargetBackendConfig::WindowsVolume { volume_letter } = &mut cfg.target {
            let letter = crate::kernel_volume::normalize_letter(volume_letter).ok_or("无效的源盘符")?;
            *volume_letter = format!("{letter}:");
            if self.tasks.lock().unwrap().values().any(|task| {
                matches!(task.engine.config().target, TargetBackendConfig::WindowsVolume { volume_letter: existing }
                    if crate::kernel_volume::normalize_letter(&existing) == Some(letter))
            }) {
                return Err(format!("{letter}: 已配置原盘缓存任务"));
            }
            #[cfg(windows)]
            crate::volume_takeover::validate_takeover_hard_rules(
                volume_letter,
                &self.data_dir,
                cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled),
            )?;
        }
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

    fn create_task_internal(&self, mut cfg: CacheTaskConfig, persist: bool) -> Result<TaskSummary, String> {
        cfg.validate()?;
        let volume_task = matches!(cfg.target, TargetBackendConfig::WindowsVolume { .. });
        let binding = self.check_l2_binding(&mut cfg, None, volume_task && persist);
        if !volume_task {
            binding.as_ref().map_err(Clone::clone)?;
        }
        if self.tasks.lock().unwrap().contains_key(&cfg.id) {
            return Err(format!("任务 ID {} 已存在", cfg.id));
        }

        // 方案 1：WindowsVolume 优先通过 WinFsp 原盘符无缝接管（免签名、保留原路径如 F:\，完整支持 L1+L2/延迟写）
        #[cfg(windows)]
        if let TargetBackendConfig::WindowsVolume { ref volume_letter } = cfg.target {
            if let Ok(()) = binding {
                match start_winfsp_takeover(&self.data_dir, &cfg, volume_letter) {
                    Ok((engine, handle, guard, backend_mode, mounted)) => {
                        let task = ManagedTask {
                            engine,
                            history: VecDeque::with_capacity(60),
                            last_read_bytes: 0,
                            last_write_bytes: 0,
                            backend_mode,
                            mounted_drive: Some(mounted),
                            native: None,
                            native_paused: false,
                            winfsp_mount: Some(handle),
                            volume_takeover: Some(guard),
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
                            backend_mode: format!("{volume_letter} 原盘待接管：{takeover_err}"),
                            mounted_drive: None,
                            native: None,
                            native_paused: false,
                            winfsp_mount: None,
                            volume_takeover: None,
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
                if !source_dir.exists() {
                    let _ = std::fs::create_dir_all(source_dir);
                }
                #[cfg(windows)]
                {
                    let slot_table = self
                        .data_dir
                        .join(format!("file_slots_{}.json", cfg.id));
                    let vfs = Arc::new(crate::winfsp_fs::VirtualFileSpaceBackend::new(
                        source_dir.clone(),
                        slot_table,
                    ));
                    let mp = normalize_mount_point(mount_point.as_deref());
                    let label = source_dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| format!("{} (TurboCache)", s))
                        .unwrap_or_else(|| "TurboCache".into());
                    mount_spec = Some((source_dir.clone(), mp, label, Arc::clone(&vfs)));
                    (vfs as Arc<dyn BlockBackend>, format!("DirectoryProxy ({})", source_dir.display()))
                }
                #[cfg(not(windows))]
                {
                    let backing = self
                        .data_dir
                        .join(format!("dir_cache_backing_{}.img", cfg.id));
                    let b = FileBlockBackend::open_or_create(&backing, 64, 0)
                        .map_err(|e| format!("初始化目录缓存镜像失败: {}", e))?;
                    (Arc::new(b), format!("DirectoryProxy ({})", source_dir.display()))
                }
            }
            TargetBackendConfig::WindowsVolume { volume_letter } => {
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
        #[cfg(windows)]
        let mut winfsp_mount: Option<crate::winfsp_fs::WinFspMountHandle> = None;

        #[cfg(windows)]
        if let Some((source_dir, mp, label, vfs)) = mount_spec {
            match crate::winfsp_fs::WinFspMountHandle::mount(
                source_dir.clone(),
                mp.clone(),
                label,
                vfs,
                Arc::clone(&engine),
                false,
            ) {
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

        let task = ManagedTask {
            engine,
            history: VecDeque::with_capacity(60),
            last_read_bytes: 0,
            last_write_bytes: 0,
            backend_mode,
            mounted_drive,
            #[cfg(windows)]
            native: None,
            #[cfg(windows)]
            native_paused: false,
            #[cfg(windows)]
            winfsp_mount,
            #[cfg(windows)]
            volume_takeover: None,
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
            .filter_map(|t| t.mounted_drive.clone())
            .collect()
    }

    #[cfg(windows)]
    pub fn active_takeover_drives(&self) -> Vec<String> {
        self.tasks
            .lock()
            .unwrap()
            .values()
            .filter_map(|t| t.volume_takeover.as_ref().map(|g| g.record().drive_letter.clone()))
            .collect()
    }

    #[cfg(windows)]
    pub fn active_takeover_records(&self) -> Vec<crate::volume_takeover::TakeoverRecord> {
        self.tasks
            .lock()
            .unwrap()
            .values()
            .filter_map(|t| t.volume_takeover.as_ref().map(|g| g.record().clone()))
            .collect()
    }

    #[cfg(windows)]
    pub fn retry_volume_takeover(&self, id: &str) -> Result<TaskSummary, String> {
        let _change = self.config_change.lock().unwrap();
        let mut cfg = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or_else(|| format!("任务 {id} 不存在"))?;
            if task.is_winfsp_takeover_active() {
                task.engine.resume();
                return Ok(task.summary());
            }
            task.engine.config()
        };
        let TargetBackendConfig::WindowsVolume { ref volume_letter } = cfg.target else {
            return Err("该任务不是原盘符接管任务".into());
        };
        let vol_letter = volume_letter.clone();
        let old_cfg = cfg.clone();
        self.check_l2_binding(&mut cfg, Some(&old_cfg), true)?;
        crate::volume_takeover::validate_takeover_hard_rules(
            &vol_letter,
            &self.data_dir,
            cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled),
        )?;

        // 先释放占位 InactiveVolume 引擎，避免占用 L2 句柄
        if let Some(task) = self.tasks.lock().unwrap().get(id) {
            let _ = task.engine.shutdown();
        }

        let result = start_winfsp_takeover(&self.data_dir, &cfg, &vol_letter);
        let mut tasks = self.tasks.lock().unwrap();
        let task = tasks.get_mut(id).ok_or_else(|| format!("任务 {id} 不存在"))?;
        match result {
            Ok((new_engine, handle, guard, mode, mounted)) => {
                task.engine = new_engine;
                task.winfsp_mount = Some(handle);
                task.volume_takeover = Some(guard);
                task.backend_mode = mode;
                task.mounted_drive = Some(mounted);
                task.last_read_bytes = 0;
                task.last_write_bytes = 0;
                task.history.clear();
                Ok(task.summary())
            }
            Err(err) => {
                task.backend_mode = format!("{vol_letter} 原盘待接管：{err}");
                Err(err)
            }
        }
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
    ) -> Result<crate::benchmark::task::TaskBenchmarkReport, String> {
        let _change = self
            .config_change
            .try_lock()
            .map_err(|_| "任务配置正在变更或已有跑分在运行")?;
        let (source, mount, engine) = {
            let tasks = self.tasks.lock().unwrap();
            let task = tasks.get(id).ok_or("任务不存在")?;
            let source = match task.engine.config().target {
                TargetBackendConfig::DirectoryProxy { source_dir, .. } => source_dir,
                TargetBackendConfig::WindowsVolume { .. } => task
                    .volume_takeover
                    .as_ref()
                    .map(|guard| guard.source_root_path())
                    .ok_or("当前原盘模式没有可用的直通测试路径")?,
                TargetBackendConfig::FileImage { .. } => {
                    return Err("文件镜像任务没有可用的加速文件路径".into());
                }
            };
            let drive = task
                .mounted_drive
                .as_deref()
                .filter(|_| task.winfsp_mount.is_some())
                .ok_or("请先挂载所选加速任务")?;
            let mount = PathBuf::from(format!("{}\\", drive.trim_end_matches('\\')));
            (source, mount, Arc::clone(&task.engine))
        };
        if engine.metrics_snapshot().paused {
            return Err("请先恢复所选任务的缓存".into());
        }
        crate::benchmark::task::run(&source, &mount, &engine, size_mb)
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
        if let Some(ref mut mount) = task.winfsp_mount {
            mount.unmount_now();
        }
        let res = task.engine.remove_cache().map_err(|e| e.to_string());
        #[cfg(windows)]
        if let Some(ref mut guard) = task.volume_takeover {
            if let Err(err) = guard.restore_now() {
                eprintln!("[TurboCache] 删除任务时还原原盘符警告: {err}");
            }
        }
        drop(task);
        drop(tasks);
        self.save_to_disk();
        res
    }

    pub fn update_task(&self, id: &str, mut cfg: CacheTaskConfig) -> Result<CacheTaskConfig, String> {
        let _change = self.config_change.lock().unwrap();
        let engine = self.tasks.lock().unwrap().get(id).map(|t| Arc::clone(&t.engine))
            .ok_or_else(|| format!("任务 {} 不存在", id))?;
        let old = engine.config();
        cfg.id = old.id.clone();
        cfg.target = old.target.clone();
        #[cfg(windows)]
        if let TargetBackendConfig::WindowsVolume { ref volume_letter } = cfg.target {
            crate::volume_takeover::validate_takeover_hard_rules(
                volume_letter,
                &self.data_dir,
                cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled),
            )?;
        }
        self.check_l2_binding(&mut cfg, Some(&old), true)?;
        engine.update_config(cfg).map_err(|e| e.to_string())?;
        #[cfg(windows)]
        if matches!(old.target, TargetBackendConfig::WindowsVolume { .. }) {
            if let Some(task) = self.tasks.lock().unwrap().get_mut(id) {
                if task.is_kernel_native() && !task.native_paused {
                    let _ = task.start_native();
                }
            }
        }
        self.save_to_disk();
        Ok(engine.config())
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
            "resume" => task.start_native(),
            "clear" if task.summary().native_volume_active => task.start_native(),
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
        if let Some(storage) = storages.iter().find(|item| same_path(&item.path, path)) {
            if cfg.l2_size_mb > storage.size_mb {
                return Err(format!("任务的 L2 容量不能超过存储容量 {} MB", storage.size_mb));
            }
            if !storage.path.is_file() {
                return Err(format!("找不到 L2 存储文件：{}", storage.path.display()));
            }
            cfg.l2_storage_path = Some(storage.path.clone());
        } else if require_registered && !existing.is_some_and(|old| same_path(old, path)) {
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
        self.tasks.lock().unwrap().values().find_map(|task| {
            let cfg = task.engine.config();
            (exclude != Some(cfg.id.as_str())
                && cfg.l2_enabled
                && cfg.l2_storage_path.as_ref().is_some_and(|other| same_path(other, path)))
                .then_some(cfg.id)
        })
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

        let vol = L2StorageVolume {
            id,
            name,
            path,
            size_mb,
            created_at_sec,
            used_by_task_id: None,
        };
        self.l2_storages.lock().unwrap().push(vol.clone());
        self.save_to_disk();
        Ok(vol)
    }

    pub fn list_l2_storages(&self) -> Vec<L2StorageVolume> {
        let mut volumes = self.l2_storages.lock().unwrap().clone();
        for vol in &mut volumes {
            vol.used_by_task_id = self.l2_owner(&vol.path, None);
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

        let (path, old_size_mb) = {
            let g = self.l2_storages.lock().unwrap();
            let vol = g
                .iter()
                .find(|x| x.id == id)
                .ok_or_else(|| format!("L2 存储卷 {} 不存在", id))?;
            (vol.path.clone(), vol.size_mb)
        };

        let owner_id = self.l2_owner(&path, None);

        if size_mb != old_size_mb {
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

        if let Some(tid) = self.l2_owner(&path, None) {
            #[cfg(windows)]
            {
                let mut tasks = self.tasks.lock().unwrap();
                if let Some(task) = tasks.get_mut(&tid) {
                    if task.summary().native_volume_active {
                        return task.start_native();
                    }
                }
            }
            let engine = self
                .tasks
                .lock()
                .unwrap()
                .get(&tid)
                .map(|t| Arc::clone(&t.engine));
            if let Some(eng) = engine {
                eng.clear_cache().map_err(|e| e.to_string())?;
                return Ok(());
            }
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

        let Some(tid) = self.l2_owner(&path, None) else {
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

        cfg.l2_enabled = false;
        cfg.l2_storage_path = None;
        cfg.l2_size_mb = 0;
        engine.update_config(cfg).map_err(|e| e.to_string())?;
        self.save_to_disk();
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
        let targets: Vec<(String, Arc<CacheEngine>)> = {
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
                    Some((id.clone(), Arc::clone(&t.engine)))
                })
                .collect()
        };
        let mut total_flushed = 0usize;
        let mut errors = Vec::new();
        for (id, engine) in targets {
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

    pub fn shutdown_all(&self) {
        let _change = self.config_change.lock().unwrap();
        let mut g = self.tasks.lock().unwrap();
        for task in g.values_mut() {
            #[cfg(windows)]
            { task.native = None; }
            #[cfg(windows)]
            if let Some(ref mut mount) = task.winfsp_mount {
                mount.unmount_now();
            }
            let _ = task.engine.shutdown();
            #[cfg(windows)]
            if let Some(ref mut guard) = task.volume_takeover {
                if let Err(err) = guard.restore_now() {
                    eprintln!("[TurboCache] 退出时还原原盘符警告: {err}");
                }
            }
        }
        drop(g);
        self.save_to_disk();
    }
}

#[cfg(windows)]
fn start_winfsp_takeover(
    data_dir: &Path,
    cfg: &CacheTaskConfig,
    volume_letter: &str,
) -> Result<
    (
        Arc<CacheEngine>,
        crate::winfsp_fs::WinFspMountHandle,
        crate::volume_takeover::VolumeTakeoverGuard,
        String,
        String,
    ),
    String,
> {
    let l2_path = cfg.l2_storage_path.as_deref().filter(|_| cfg.l2_enabled);
    let mut guard =
        crate::volume_takeover::VolumeTakeoverGuard::acquire(data_dir, &cfg.id, volume_letter, l2_path)?;
    let rec = guard.record().clone();
    let source_root = guard.source_root_path();
    let slot_table = data_dir.join(format!("file_slots_{}.json", cfg.id));
    let vfs = Arc::new(crate::winfsp_fs::VirtualFileSpaceBackend::new(
        source_root.clone(),
        slot_table,
    ));

    let engine = match CacheEngine::new(cfg.clone(), Arc::clone(&vfs) as Arc<dyn BlockBackend>) {
        Ok(e) => Arc::new(e),
        Err(err) => {
            let _ = guard.restore_now();
            return Err(format!("启动缓存引擎失败: {err}"));
        }
    };

    let handle = match crate::winfsp_fs::WinFspMountHandle::mount_with_options(
        source_root,
        rec.drive_letter.clone(),
        rec.volume_label.clone(),
        vfs,
        Arc::clone(&engine),
        false,
        Some(rec.volume_serial),
        Some(&rec.fs_name),
    ) {
        Ok(h) => h,
        Err(err) => {
            let _ = engine.shutdown();
            let _ = guard.restore_now();
            return Err(err);
        }
    };

    let mode = format!("原盘接管 {} (WinFsp 实时加速)", rec.drive_letter);
    Ok((engine, handle, guard, mode, rec.drive_letter))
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
}
