use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use turbocache_core::{
    BlockBackend, BlockSize, CacheEngine, CacheStrategy, CacheTaskConfig, DeferWriteConfig,
    DeferWriteMode, FileBlockBackend, GatherInterval, MetricsSnapshot, PrefetchConfig,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSummary {
    pub config: CacheTaskConfig,
    pub metrics: MetricsSnapshot,
    pub history: Vec<ThroughputSample>,
    pub backend_mode: String,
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
}

pub struct AppState {
    pub data_dir: PathBuf,
    pub tasks: Mutex<HashMap<String, ManagedTask>>,
    pub l2_storages: Mutex<Vec<L2StorageVolume>>,
    pub last_cpu_busy: Mutex<f64>,
}

impl AppState {
    pub fn init(data_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&data_dir);
        let state = Self {
            data_dir,
            tasks: Mutex::new(HashMap::new()),
            l2_storages: Mutex::new(Vec::new()),
            last_cpu_busy: Mutex::new(5.0),
        };
        state.load_from_disk();
        state.ensure_default_demo_task();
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
            let _ = self.create_task_internal(cfg, false);
        }
    }

    /// 首次启动自动创建一个可直接体验的示例缓存任务（含 L1 内存 + L2 SSD 缓存 + 延迟写入）
    fn ensure_default_demo_task(&self) {
        if !self.tasks.lock().unwrap().is_empty() {
            return;
        }
        let default_l2_path = self.data_dir.join("l2_pool_default.tcl2");
        let default_img_path = self.data_dir.join("demo_hdd_volume.img");
        let default_snap_path = self.data_dir.join("prefetch_demo.json");

        let _ = self.create_l2_storage("默认 SSD 二级缓存卷".into(), default_l2_path.clone(), 128);

        let demo_cfg = CacheTaskConfig {
            id: "task-1".into(),
            name: "机械盘 D: 模拟加速任务 (L1+L2)".into(),
            target: TargetBackendConfig::FileImage {
                path: default_img_path,
                size_mb: 64,
                simulated_hdd_latency_us: 200,
            },
            block_size: BlockSize::Kb16,
            strategy: CacheStrategy::ReadWrite,
            l1_size_mb: 64,
            l1_read_ratio_percent: None,
            l2_enabled: true,
            l2_storage_path: Some(default_l2_path),
            l2_size_mb: 128,
            l2_read_ratio_percent: 100,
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
                snapshot_path: Some(default_snap_path),
            },
        };
        let _ = self.create_task_internal(demo_cfg, true);
    }

    pub fn create_task(&self, mut cfg: CacheTaskConfig) -> Result<TaskSummary, String> {
        if cfg.id.trim().is_empty() {
            let next_id = format!("task-{}", now_unix_secs() % 100_000);
            cfg.id = next_id;
        }
        if cfg.prefetch.snapshot_path.is_none() {
            cfg.prefetch.snapshot_path =
                Some(self.data_dir.join(format!("prefetch_{}.json", cfg.id)));
        }
        self.create_task_internal(cfg, true)
    }

    fn create_task_internal(&self, cfg: CacheTaskConfig, persist: bool) -> Result<TaskSummary, String> {
        cfg.validate()?;
        if self.tasks.lock().unwrap().contains_key(&cfg.id) {
            return Err(format!("任务 ID {} 已存在", cfg.id));
        }

        let (backend, backend_mode): (Arc<dyn BlockBackend>, String) = match &cfg.target {
            TargetBackendConfig::FileImage {
                path,
                size_mb,
                simulated_hdd_latency_us,
            } => {
                let b = FileBlockBackend::open_or_create(path, *size_mb, *simulated_hdd_latency_us)
                    .map_err(|e| format!("打开块镜像失败: {}", e))?;
                (Arc::new(b), "FileImage (用户态块加速引擎)".into())
            }
            TargetBackendConfig::DirectoryProxy { source_dir, .. } => {
                let _ = std::fs::create_dir_all(source_dir);
                let backing = self
                    .data_dir
                    .join(format!("dir_cache_backing_{}.img", cfg.id));
                let b = FileBlockBackend::open_or_create(&backing, 64, 0)
                    .map_err(|e| format!("初始化目录缓存镜像失败: {}", e))?;
                (Arc::new(b), "DirectoryProxy (WinFsp 透明代理)".into())
            }
            TargetBackendConfig::WindowsVolume { volume_letter } => {
                let backing = self
                    .data_dir
                    .join(format!("vol_shadow_{}.img", volume_letter.replace(':', "")));
                let b = FileBlockBackend::open_or_create(&backing, 64, 150)
                    .map_err(|e| format!("初始化卷缓存代理失败: {}", e))?;
                (
                    Arc::new(b),
                    format!("WindowsVolume {} (待内核驱动接管/当前为仿真代理)", volume_letter),
                )
            }
        };

        let engine = Arc::new(
            CacheEngine::new(cfg.clone(), backend).map_err(|e| format!("启动缓存引擎失败: {}", e))?,
        );
        let summary = TaskSummary {
            config: cfg.clone(),
            metrics: engine.metrics_snapshot(),
            history: Vec::new(),
            backend_mode: backend_mode.clone(),
        };

        self.tasks.lock().unwrap().insert(
            cfg.id.clone(),
            ManagedTask {
                engine,
                history: VecDeque::with_capacity(60),
                last_read_bytes: 0,
                last_write_bytes: 0,
                backend_mode,
            },
        );

        if persist {
            self.save_to_disk();
        }
        Ok(summary)
    }

    pub fn list_tasks(&self) -> Vec<TaskSummary> {
        let mut items: Vec<TaskSummary> = self
            .tasks
            .lock()
            .unwrap()
            .values()
            .map(|t| TaskSummary {
                config: t.engine.config(),
                metrics: t.engine.metrics_snapshot(),
                history: t.history.iter().cloned().collect(),
                backend_mode: t.backend_mode.clone(),
            })
            .collect();
        items.sort_by(|a, b| a.config.id.cmp(&b.config.id));
        items
    }

    pub fn get_task_summary(&self, id: &str) -> Option<TaskSummary> {
        let g = self.tasks.lock().unwrap();
        g.get(id).map(|t| TaskSummary {
            config: t.engine.config(),
            metrics: t.engine.metrics_snapshot(),
            history: t.history.iter().cloned().collect(),
            backend_mode: t.backend_mode.clone(),
        })
    }

    pub fn delete_task(&self, id: &str) -> Result<(), String> {
        let removed = self.tasks.lock().unwrap().remove(id);
        match removed {
            Some(t) => {
                let _ = t.engine.shutdown();
                self.save_to_disk();
                Ok(())
            }
            None => Err(format!("任务 {} 不存在", id)),
        }
    }

    /// 供用户测试对某个任务发起真实读写负载，观察实时命中率与延迟写入曲线
    pub fn simulate_workload(&self, id: &str, ops: usize) -> Result<MetricsSnapshot, String> {
        let engine = {
            let g = self.tasks.lock().unwrap();
            g.get(id)
                .map(|t| Arc::clone(&t.engine))
                .ok_or_else(|| format!("任务 {} 不存在", id))?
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
        if size_mb < 16 {
            return Err("L2 二级缓存卷至少需要 16 MB".into());
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)
            .map_err(|e| format!("创建 L2 存储文件失败: {}", e))?;
        file.set_len(size_mb * 1024 * 1024)
            .map_err(|e| format!("预分配 L2 空间失败: {}", e))?;

        let vol = L2StorageVolume {
            id: format!("l2-{}", now_unix_secs() % 100_000),
            name,
            path,
            size_mb,
            created_at_sec: now_unix_secs(),
        };
        self.l2_storages.lock().unwrap().push(vol.clone());
        self.save_to_disk();
        Ok(vol)
    }

    pub fn list_l2_storages(&self) -> Vec<L2StorageVolume> {
        self.l2_storages.lock().unwrap().clone()
    }

    pub fn delete_l2_storage(&self, id: &str) -> Result<(), String> {
        let mut g = self.l2_storages.lock().unwrap();
        let Some(pos) = g.iter().position(|x| x.id == id) else {
            return Err(format!("L2 存储卷 {} 不存在", id));
        };
        let removed = g.remove(pos);
        let _ = std::fs::remove_file(&removed.path);
        let mut idx = removed.path.as_os_str().to_os_string();
        idx.push(".idx.json");
        let _ = std::fs::remove_file(Path::new(&idx));
        drop(g);
        self.save_to_disk();
        Ok(())
    }

    /// 每秒采样一次吞吐量曲线并同步系统忙闲状态到所有任务引擎
    pub fn tick_sample(&self, cpu_busy: f64) {
        *self.last_cpu_busy.lock().unwrap() = cpu_busy;
        let idle = cpu_busy < 20.0;
        let ts = now_unix_secs();

        let mut g = self.tasks.lock().unwrap();
        for task in g.values_mut() {
            task.engine.set_system_idle(idle);
            let snap = task.engine.metrics_snapshot();
            let d_read = snap.total_read_bytes.saturating_sub(task.last_read_bytes);
            let d_write = snap.total_write_bytes.saturating_sub(task.last_write_bytes);
            task.last_read_bytes = snap.total_read_bytes;
            task.last_write_bytes = snap.total_write_bytes;

            let sample = ThroughputSample {
                timestamp_sec: ts,
                read_mb_s: ((d_read as f64 / 1_048_576.0) * 100.0).round() / 100.0,
                write_mb_s: ((d_write as f64 / 1_048_576.0) * 100.0).round() / 100.0,
                hit_rate_percent: snap.cache_hit_rate_percent,
                dirty_mb: ((snap.l1_dirty_bytes as f64 / 1_048_576.0) * 100.0).round() / 100.0,
            };
            if task.history.len() >= 60 {
                task.history.pop_front();
            }
            task.history.push_back(sample);
        }
    }

    pub fn shutdown_all(&self) {
        let g = self.tasks.lock().unwrap();
        for task in g.values() {
            let _ = task.engine.shutdown();
        }
        drop(g);
        self.save_to_disk();
    }
}

pub fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
