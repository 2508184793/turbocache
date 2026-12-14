use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 缓存块大小（4KB ~ 512KB，与 PrimoCache 一致）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockSize {
    Kb4 = 4 * 1024,
    Kb8 = 8 * 1024,
    Kb16 = 16 * 1024,
    Kb32 = 32 * 1024,
    Kb64 = 64 * 1024,
    Kb128 = 128 * 1024,
    Kb256 = 256 * 1024,
    Kb512 = 512 * 1024,
}

impl BlockSize {
    pub fn bytes(self) -> usize {
        self as usize
    }

    pub fn from_kb(kb: usize) -> Option<Self> {
        match kb {
            4 => Some(Self::Kb4),
            8 => Some(Self::Kb8),
            16 => Some(Self::Kb16),
            32 => Some(Self::Kb32),
            64 => Some(Self::Kb64),
            128 => Some(Self::Kb128),
            256 => Some(Self::Kb256),
            512 => Some(Self::Kb512),
            _ => None,
        }
    }

    pub fn as_kb(self) -> usize {
        self.bytes() / 1024
    }
}

impl Default for BlockSize {
    fn default() -> Self {
        Self::Kb16
    }
}

/// 缓存策略：读写缓存 / 仅读缓存 / 仅写缓存
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheStrategy {
    ReadWrite,
    ReadOnly,
    WriteOnly,
}

impl Default for CacheStrategy {
    fn default() -> Self {
        Self::ReadWrite
    }
}

/// 延迟写入模式（完整对应 PrimoCache 5 种模式）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeferWriteMode {
    /// 原生：按固定延迟时间异步刷盘
    Native,
    /// 智能：延迟刷盘 + 脏块达 90% 且系统空闲时提前刷出 15%
    Intelligent,
    /// 空闲刷盘：系统空闲时立即刷出全部脏块
    IdleFlush,
    /// 缓冲：脏块达 40% 即后台刷盘，保证高吞吐连续写缓冲
    Buffer,
    /// 均衡：按滑动窗口平滑刷盘速率
    Average,
}

impl Default for DeferWriteMode {
    fn default() -> Self {
        Self::Intelligent
    }
}

/// 二级缓存数据收集间隔（Gather Interval）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GatherInterval {
    Slow,     // 60s
    Normal,   // 30s
    Fast,     // 10s
    Fastest,  // 1s
    Instant,  // 0s（忽略系统忙闲，立即写入 L2）
}

impl GatherInterval {
    pub fn as_millis(self) -> u64 {
        match self {
            Self::Slow => 60_000,
            Self::Normal => 30_000,
            Self::Fast => 10_000,
            Self::Fastest => 1_000,
            Self::Instant => 0,
        }
    }

    pub fn ignore_busy(self) -> bool {
        matches!(self, Self::Instant)
    }
}

impl Default for GatherInterval {
    fn default() -> Self {
        Self::Fast
    }
}

/// 延迟写入详细配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeferWriteConfig {
    pub enabled: bool,
    /// 延迟写入时间（秒），如 10s / 30s / 60s
    pub latency_secs: u64,
    pub mode: DeferWriteMode,
    /// 忽略 Windows 系统忙闲判断
    pub ignore_busy: bool,
    /// 写入物理盘后立即释放缓存块（Free Cache on Written）
    pub free_cache_on_written: bool,
    /// 睡眠/休眠前自动刷盘
    pub flush_on_sleep: bool,
    /// 关机时是否跳过刷盘（默认 false，强烈建议刷盘）
    pub skip_flush_on_shutdown: bool,
}

impl Default for DeferWriteConfig {
    fn default() -> Self {
        Self {
            // 默认关闭延迟写入以优先保障原盘强落盘一致性；用户可按需开启（L2 延迟写已配备崩溃 WAL 恢复）
            enabled: false,
            latency_secs: 10,
            mode: DeferWriteMode::Intelligent,
            ignore_busy: false,
            free_cache_on_written: false,
            flush_on_sleep: true,
            skip_flush_on_shutdown: false,
        }
    }
}

/// 预取配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrefetchConfig {
    /// 启动/开机时自动预取上次缓存热点块
    pub prefetch_last_cache: bool,
    /// 锁定缓存内容（防止热块被轻易驱逐）
    pub lock_cache_content: bool,
    /// 热点快照文件路径
    pub snapshot_path: Option<PathBuf>,
}

impl Default for PrefetchConfig {
    fn default() -> Self {
        Self {
            prefetch_last_cache: true,
            lock_cache_content: false,
            snapshot_path: None,
        }
    }
}

/// 后端存储类型
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TargetBackendConfig {
    /// 基于文件/磁盘镜像的块设备（可直接用于真实读写测试与虚拟盘）
    FileImage {
        path: PathBuf,
        size_mb: u64,
        /// 可选模拟慢速机械硬盘延迟（微秒，0 表示真实磁盘直通）
        simulated_hdd_latency_us: u64,
    },
    /// 透明目录加速后端（配合 WinFsp 挂载盘符）
    DirectoryProxy {
        source_dir: PathBuf,
        mount_point: Option<String>,
    },
    /// 原盘符上的 Windows 分区，由整盘过滤后端接管。
    WindowsVolume {
        volume_letter: String,
    },
    /// Multiple original volumes using the same task-level L1 and L2.
    WindowsVolumeGroup {
        volume_letters: Vec<String>,
    },
}

impl TargetBackendConfig {
    pub fn volume_letters(&self) -> &[String] {
        match self {
            Self::WindowsVolume { volume_letter } => std::slice::from_ref(volume_letter),
            Self::WindowsVolumeGroup { volume_letters } => volume_letters,
            _ => &[],
        }
    }

    pub fn is_windows_volume(&self) -> bool {
        matches!(self, Self::WindowsVolume { .. } | Self::WindowsVolumeGroup { .. })
    }
}

fn default_l2_read_ratio() -> Option<u8> {
    Some(100)
}

/// 单个缓存任务配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheTaskConfig {
    pub id: String,
    pub name: String,
    pub target: TargetBackendConfig,
    pub block_size: BlockSize,
    pub strategy: CacheStrategy,

    /// L1 内存缓存大小（MB），0 表示关闭 L1
    pub l1_size_mb: u64,
    /// L1 读写空间比例（0..=100 表示读占比；None 表示自动动态共享读写空间）
    #[serde(default)]
    pub l1_read_ratio_percent: Option<u8>,

    /// L2 SSD 缓存配置
    pub l2_enabled: bool,
    pub l2_storage_path: Option<PathBuf>,
    pub l2_size_mb: u64,
    /// 共享 L2 存储池时是否启用自动分配容量（与池内其他自动任务平分剩余空间）
    #[serde(default)]
    pub l2_auto_size: bool,
    /// L2 读写空间比例（0..=100 表示读占比；None 表示自动动态共享读写空间）
    #[serde(default = "default_l2_read_ratio")]
    pub l2_read_ratio_percent: Option<u8>,
    pub l2_gather_interval: GatherInterval,
    pub l2_trim_enabled: bool,

    /// 本地卷直写与慢速读取争用时允许大块写入短暂让路。
    #[serde(default = "default_adaptive_write_pacing")]
    pub adaptive_write_pacing: bool,

    pub defer_write: DeferWriteConfig,
    pub prefetch: PrefetchConfig,
}

fn default_adaptive_write_pacing() -> bool {
    true
}

impl CacheTaskConfig {
    pub(crate) fn cache_identity(&self) -> String {
        if matches!(self.target, TargetBackendConfig::WindowsVolumeGroup { .. }) {
            format!("volume-group:{}", self.id)
        } else {
            self.id.clone()
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if let TargetBackendConfig::WindowsVolumeGroup { volume_letters } = &self.target {
            if volume_letters.len() < 2 {
                return Err("共享缓存任务至少需要两个盘符".into());
            }
            if self.defer_write.enabled {
                return Err("共享原盘任务当前使用直写，请关闭延迟写入".into());
            }
        }
        if self.name.trim().is_empty() {
            return Err("任务名称不能为空".into());
        }
        if !self.id.is_empty() && !Self::is_valid_task_id(&self.id) {
            return Err("任务 ID 仅允许 1~64 位字母、数字、下划线或连字符".into());
        }
        if self.l1_size_mb == 0 && (!self.l2_enabled || (!self.l2_auto_size && self.l2_size_mb == 0)) {
            return Err("L1 内存缓存与 L2 SSD 缓存不能同时为 0".into());
        }
        if let Some(ratio) = self.l1_read_ratio_percent {
            if ratio > 100 {
                return Err("L1 读缓存占比必须在 0~100 之间".into());
            }
        }
        if let Some(ratio) = self.l2_read_ratio_percent {
            if ratio > 100 {
                return Err("L2 读缓存占比必须在 0~100 之间".into());
            }
        }
        if self.l2_enabled && self.l2_storage_path.is_none() {
            return Err("启用 L2 缓存时必须指定 L2 存储路径".into());
        }
        if self.l2_enabled && !self.l2_auto_size && self.l2_size_mb == 0 {
            return Err("启用 L2 缓存时容量必须大于 0".into());
        }
        if [self.l1_size_mb, self.l2_size_mb]
            .iter()
            .any(|mb| *mb > (usize::MAX as u64) / 1_048_576)
        {
            return Err("缓存容量超出支持范围".into());
        }
        let can_l2_write = self.l2_write_capable();
        if self.l1_size_mb == 0 && self.strategy == CacheStrategy::WriteOnly && !can_l2_write {
            return Err("仅 L2 且仅写模式需要将 L2 设为「自动共享」或读占比小于 100%（以分配 L2 写缓存空间）".into());
        }
        Ok(())
    }

    pub fn is_valid_task_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }

    pub fn l1_write_capable(&self) -> bool {
        self.l1_size_mb > 0 && self.l1_read_ratio_percent != Some(100)
    }

    pub fn l2_write_capable(&self) -> bool {
        self.l2_enabled
            && (self.l2_size_mb > 0 || self.l2_auto_size)
            && self.l2_read_ratio_percent != Some(100)
    }

    pub(crate) fn normalize(&mut self) {
        if !self.l2_enabled {
            self.l2_auto_size = false;
        }
        if self.l1_size_mb == 0 {
            self.prefetch.prefetch_last_cache = false;
            self.prefetch.lock_cache_content = false;
        }
        if self.strategy == CacheStrategy::ReadOnly
            || (!self.l1_write_capable() && !self.l2_write_capable())
        {
            self.defer_write.enabled = false;
        }
    }


    pub fn l1_block_capacity(&self) -> usize {
        if self.l1_size_mb == 0 {
            return 0;
        }
        ((self.l1_size_mb * 1024 * 1024) as usize / self.block_size.bytes()).max(1)
    }

    pub fn l2_block_capacity(&self) -> usize {
        if !self.l2_enabled || self.l2_size_mb == 0 {
            return 0;
        }
        ((self.l2_size_mb * 1024 * 1024) as usize / self.block_size.bytes()).max(1)
    }
}
