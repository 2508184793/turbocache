using System;
using System.Collections.Generic;
using System.ComponentModel;

namespace TurboCache.Wpf.Models
{
    public class VolumeInfo
    {
        public string letter { get; set; }
        public string drive_type { get; set; }
        public long total_bytes { get; set; }
        public long free_bytes { get; set; }

        public string DriveTypeZh
        {
            get
            {
                switch (drive_type)
                {
                    case "Fixed": return "本地硬盘";
                    case "Takeover": return "本地硬盘 · 原盘加速中";
                    case "Removable": return "可移动磁盘";
                    case "RAMDisk": return "内存盘";
                    case "Network": return "网络磁盘";
                    default: return "本地卷";
                }
            }
        }

        public string DisplayLabel =>
            $"{letter} ({DriveTypeZh}) - 可用 {FormatGb(free_bytes)} / {FormatGb(total_bytes)}";

        public double UsedPercent =>
            total_bytes > 0 ? Math.Min(100.0, (double)(total_bytes - free_bytes) / total_bytes * 100.0) : 0;

        public static string FormatGb(long bytes) => $"{bytes / 1073741824.0:F1} GB";
    }

    public class SystemInfo
    {
        public long total_ram_bytes { get; set; }
        public long available_ram_bytes { get; set; }
        public int ram_load_percent { get; set; }
        public double cpu_busy_percent { get; set; }
        public bool system_idle { get; set; }
        public List<VolumeInfo> volumes { get; set; } = new List<VolumeInfo>();
        public bool winfsp_installed { get; set; }
        public string winfsp_dll_path { get; set; }
        public bool kernel_driver_loaded { get; set; }
        public bool is_admin { get; set; }
    }

    public class DeferWriteConfig
    {
        public bool enabled { get; set; } = false;
        public long latency_secs { get; set; } = 10;
        public string mode { get; set; } = "Intelligent";
        public bool ignore_busy { get; set; }
        public bool free_cache_on_written { get; set; }
        public bool flush_on_sleep { get; set; } = true;
        public bool skip_flush_on_shutdown { get; set; }
    }

    public class PrefetchConfig
    {
        public bool prefetch_last_cache { get; set; } = true;
        public bool lock_cache_content { get; set; }
        public string snapshot_path { get; set; }
    }

    public class CacheTaskConfig
    {
        public string id { get; set; } = "";
        public string name { get; set; } = "";
        public Dictionary<string, object> target { get; set; } = new Dictionary<string, object>();
        public string block_size { get; set; } = "Kb16";
        public string strategy { get; set; } = "ReadWrite";
        public long l1_size_mb { get; set; } = 64;
        public int? l1_read_ratio_percent { get; set; }
        public bool l2_enabled { get; set; }
        public string l2_storage_path { get; set; }
        public long l2_size_mb { get; set; } = 128;
        public bool l2_auto_size { get; set; }
        public int? l2_read_ratio_percent { get; set; } = null;
        public string l2_gather_interval { get; set; } = "Fast";
        public bool adaptive_write_pacing { get; set; } = true;
        public bool l2_trim_enabled { get; set; } = true;
        public DeferWriteConfig defer_write { get; set; } = new DeferWriteConfig();
        public PrefetchConfig prefetch { get; set; } = new PrefetchConfig();
    }

    public class MetricsSnapshot
    {
        public long total_read_bytes { get; set; }
        public long cached_read_bytes { get; set; }
        public long l1_read_bytes { get; set; }
        public long l2_read_bytes { get; set; }
        public long read_ops { get; set; }
        public long read_hits { get; set; }
        public double cache_hit_rate_percent { get; set; }

        public long total_write_bytes { get; set; }
        public long deferred_write_bytes { get; set; }
        public long normal_flushed_bytes { get; set; }
        public long urgent_flushed_bytes { get; set; }
        public long trimmed_write_bytes { get; set; }
        public long actual_disk_write_bytes { get; set; }
        public double write_reduction_percent { get; set; }
        public long write_ops { get; set; }

        public long l2_written_bytes { get; set; }
        public long prefetched_blocks { get; set; }
        public long readahead_blocks { get; set; }
        public long trim_discarded_blocks { get; set; }
        public long flush_error_count { get; set; }
        public string last_flush_error { get; set; }

        public long l1_capacity_bytes { get; set; }
        public long l1_used_bytes { get; set; }
        public long l1_free_bytes { get; set; }
        public long l1_dirty_bytes { get; set; }
        public int l1_dirty_blocks { get; set; }

        public long l2_capacity_bytes { get; set; }
        public long l2_used_bytes { get; set; }
        public long l2_free_bytes { get; set; }
        public long l2_dirty_bytes { get; set; }
        public int l2_dirty_blocks { get; set; }
        public int l2_pending_gather_blocks { get; set; }
        public long l2_pending_gather_bytes { get; set; }
        public long l2_gather_hit_bytes { get; set; }
        public long l2_zero_fill_bytes { get; set; }
        public long l2_zero_hit_bytes { get; set; }
        public long l2_gather_dropped_bytes { get; set; }
        public long l2_gather_failed_bytes { get; set; }
        public double l2_gather_mib_s { get; set; }

        public bool paused { get; set; }
        public bool system_idle { get; set; }
    }

    public class ThroughputSample
    {
        public long read_bytes { get; set; }
        public long l1_bytes { get; set; }
        public long l2_bytes { get; set; }
        public long gather_bytes { get; set; }

        // Samples represent completed intervals. Exclude the one ending at the left edge.
        internal static ThroughputSample WindowTotals(List<ThroughputSample> samples, int seconds)
        {
            var sum = new ThroughputSample();
            if (samples == null || samples.Count == 0) return sum;
            long cutoff = samples[samples.Count - 1].timestamp_sec - seconds;
            for (int i = samples.Count - 1; i >= 0 && samples[i].timestamp_sec > cutoff; i--)
            {
                var s = samples[i];
                sum.read_bytes += s.read_bytes;
                sum.l1_bytes += s.l1_bytes;
                sum.l2_bytes += s.l2_bytes;
                sum.gather_bytes += s.gather_bytes;
            }
            if (sum.read_bytes > 0)
                sum.hit_rate_percent = 100.0 * (sum.l1_bytes + sum.l2_bytes + sum.gather_bytes) / sum.read_bytes;
            return sum;
        }

        public long timestamp_sec { get; set; }
        public double read_mb_s { get; set; }
        public double write_mb_s { get; set; }
        public double hit_rate_percent { get; set; }
        public double dirty_mb { get; set; }
    }

    public enum TaskConnectionState
    {
        Connected,
        AwaitingMount,
        Offline,
        Detached,
        DisconnectFailed
    }

    public class WriteActivityItem
    {
        public string path { get; set; }
        public long bytes_written { get; set; }
        public bool active { get; set; }
        public long last_write_sec { get; set; }
    }

    public class TaskSummary
    {
        public CacheTaskConfig config { get; set; }
        public MetricsSnapshot metrics { get; set; }
        public List<ThroughputSample> history { get; set; } = new List<ThroughputSample>();
        public string backend_mode { get; set; }
        public bool native_volume_active { get; set; }
        public bool native_volume_paused { get; set; }
        public bool takeover_active { get; set; }
        public string mounted_drive { get; set; }
        public List<string> mounted_drives { get; set; } = new List<string>();
        public Dictionary<string, VolumeStats> volume_stats { get; set; } = new Dictionary<string, VolumeStats>();
        public long active_writers { get; set; }
        public List<WriteActivityItem> recent_writes { get; set; } = new List<WriteActivityItem>();
        public bool device_offline { get; set; }
        public bool safely_detached { get; set; }
        public bool disconnect_failed { get; set; }
        public bool pending_offline_writes { get; set; }
        public string device_alert { get; set; }
        public long device_event_seq { get; set; }

        public bool IsWholeVolumeActive => takeover_active || native_volume_active;
        public TaskConnectionState ConnectionState => disconnect_failed ? TaskConnectionState.DisconnectFailed
            : device_offline ? TaskConnectionState.Offline
            : safely_detached ? TaskConnectionState.Detached
            : IsImageTask || IsWholeVolumeActive || native_volume_paused || !string.IsNullOrEmpty(mounted_drive)
            ? TaskConnectionState.Connected : TaskConnectionState.AwaitingMount;
        public bool NeedsConnection => ConnectionState != TaskConnectionState.Connected;
        public bool CanOpenDrive => !NeedsConnection && !string.IsNullOrEmpty(mounted_drive)
            && (!IsWholeVolume || takeover_active);
        public bool CanEject => CanOpenDrive || disconnect_failed;
        public bool CanBenchmark => CanOpenDrive && metrics?.paused != true;
        public bool CanControlCache => !NeedsConnection && !native_volume_active && !native_volume_paused;
        public bool CanEdit => !disconnect_failed && !pending_offline_writes && (!device_offline || DirtyBytes == 0);
        public bool CanClearCache => !disconnect_failed && (CanControlCache || native_volume_active || NeedsConnection);
        public bool CanDelete => !disconnect_failed && !pending_offline_writes && (!device_offline || DirtyBytes == 0);
        public long DirtyBytes => (metrics?.l1_dirty_bytes ?? 0) + (metrics?.l2_dirty_bytes ?? 0);
        public string DriveDisplay => mounted_drives?.Count > 1 ? string.Join("、", mounted_drives) : mounted_drive;

        public string TitleText => takeover_active && !string.IsNullOrEmpty(mounted_drive)
            ? $"[{DriveDisplay} 原盘] {config?.name ?? "(未命名任务)"}"
            : IsWholeVolume || string.IsNullOrEmpty(mounted_drive)
            ? (config?.name ?? "(未命名任务)")
            : $"[{mounted_drive}] {config?.name ?? "(未命名任务)"}";
        public string SubText => disconnect_failed ? "断开未完成，请检查原盘连接"
            : device_offline ? (pending_offline_writes ? "待写数据保留，等待原盘" : "等待原盘连接")
            : safely_detached
            ? "已断开加速，可手动重新接管"
            : $"L1 {(config?.l1_size_mb > 0 ? FormatCacheMiB(config.l1_size_mb) : "关闭")} · 命中 {metrics?.cache_hit_rate_percent ?? 0:F1}%";
        public bool UsesL2 => config?.l2_enabled == true;
        public bool HasL2Usage => UsesL2 && !NeedsConnection && metrics?.l2_capacity_bytes > 0;
        public string L2Mode => config?.l2_auto_size == true ? "按需" : "固定";
        public bool DeferWriteActive => config != null && config.strategy != "ReadOnly" && config.defer_write?.enabled == true;
        public string CacheAccessBadge
        {
            get
            {
                if (config == null) return "";
                if (config.strategy == "ReadOnly") return "仅读";
                if (!DeferWriteActive)
                    return config.strategy == "WriteOnly" ? "仅写 · 直写" : "读缓存 · 直写";
                if (config.strategy == "WriteOnly") return "仅写 · 延迟写";
                var read = UsesL2 ? config.l2_read_ratio_percent : config.l1_read_ratio_percent;
                if (read == 100) return "仅读";
                if (read == 0) return "仅写 · 延迟写";
                return read.HasValue ? $"读 {read}% · 写 {100 - read.Value}%" : "读写 · 延迟写";
            }
        }
        public string L2Quota => FormatCacheMiB(config?.l2_size_mb ?? 0);
        public string L2Used => FormatCacheMiB((metrics?.l2_used_bytes ?? 0) / 1048576.0);
        public string L2ListText => HasL2Usage ? $"L2 {L2Used} / {L2Quota}" : $"L2 配额 {L2Quota}";

        internal static string FormatCacheMiB(double mib) =>
            mib >= 1024 ? $"{mib / 1024:0.##} GiB" : $"{mib:0.##} MiB";
        public bool IsImageTask => config?.target?.ContainsKey("FileImage") == true;
        public bool IsNetworkSource
        {
            get
            {
                return config?.target != null && config.target.TryGetValue("DirectoryProxy", out var target)
                    && target is Dictionary<string, object> fields && fields.TryGetValue("source_dir", out var source)
                    && source is string path && (path.StartsWith(@"\\") || path.StartsWith("//"));
            }
        }
        public bool IsWholeVolume => config?.target?.ContainsKey("WindowsVolume") == true
            || config?.target?.ContainsKey("WindowsVolumeGroup") == true;
        public string StatusBadge => disconnect_failed ? "断开失败"
            : device_offline ? (IsNetworkSource ? "等待网络共享" : "等待原盘")
            : safely_detached
            ? "已断开"
            : IsWholeVolume
            ? (takeover_active
                ? (metrics?.paused == true ? "已暂停" : $"原盘加速 {DriveDisplay}")
                : (native_volume_active ? "原盘 L2 运行中" : (metrics?.paused == true ? "已暂停" : "原盘待接管")))
            : !IsImageTask && string.IsNullOrEmpty(mounted_drive)
            ? "未挂载"
            : (metrics?.paused == true ? "已暂停" : (IsImageTask ? "镜像测试" : $"已挂载 {mounted_drive}"));

        public string StatusBadgeBg => (device_offline || disconnect_failed)
            ? "#FDE8E8"
            : (NeedsConnection || metrics?.paused == true)
            ? "#FEF3C7"
            : "#E6F4EA";

        public string StatusBadgeFg => (device_offline || disconnect_failed)
            ? "#C42B1C"
            : (NeedsConnection || metrics?.paused == true)
            ? "#B45309"
            : "#10893E";
    }

    public class VolumeStats
    {
        public long read_bytes { get; set; }
        public long write_bytes { get; set; }
        public long l1_read_bytes { get; set; }
        public long l2_read_bytes { get; set; }
    }

    public class TaskListResponse
    {
        public List<TaskSummary> tasks { get; set; } = new List<TaskSummary>();
        public List<L2StorageVolume> shared_l2_pools { get; set; } = new List<L2StorageVolume>();
    }

    public class DirtySummary
    {
        public long total_dirty_bytes { get; set; }
        public long l1_dirty_bytes { get; set; }
        public long l2_dirty_bytes { get; set; }
        public int dirty_tasks { get; set; }
    }

    public class L2StorageVolume
    {
        public string used_by_task_id { get; set; }
        public bool shared { get; set; }
        public List<string> used_by_task_ids { get; set; } = new List<string>();
        public long allocated_mb { get; set; }
        public List<string> auto_task_ids { get; set; } = new List<string>();
        public long fixed_allocated_mb { get; set; }
        public string StatusLabel => shared
            ? (auto_task_ids?.Count > 0
                ? $"共享 · {used_by_task_ids.Count} 任务 ({auto_task_ids.Count} 自动) · 固定 {fixed_allocated_mb} / {size_mb} MiB"
                : $"共享 · {used_by_task_ids.Count} 个任务 · 剩 {Math.Max(0, size_mb - allocated_mb)} MiB")
            : string.IsNullOrEmpty(used_by_task_id) ? "可用" : $"已分配 · {used_by_task_id}";
        public string id { get; set; }
        public string name { get; set; }
        public string path { get; set; }
        public long size_mb { get; set; }
        public long created_at_sec { get; set; }
    }

    public class L2ListResponse
    {
        public List<L2StorageVolume> storages { get; set; } = new List<L2StorageVolume>();
    }

    public class BenchmarkMetricPair
    {
        public string category { get; set; }
        public string name { get; set; }
        public string unit { get; set; }
        public double direct_value { get; set; }
        public double cached_value { get; set; }
        public double speedup_factor { get; set; }
        public bool lower_is_better { get; set; }

        public string CategoryDisplay => string.IsNullOrEmpty(category) ? "单文件" : category;
        public string DirectDisplay => FormatValue(direct_value);
        public string CachedDisplay => FormatValue(cached_value);
        public string SpeedupDisplay => $"{speedup_factor:F2}x";
        public string SpeedupHint => lower_is_better ? "耗时越低越好，倍率＝直通耗时 ÷ 加速耗时" : "数值越高越好，倍率＝加速路径 ÷ 直通路径";

        private string FormatValue(double value) => lower_is_better ? $"{value:F3} {unit}" : $"{value:F2} {unit}";

        public string CategoryBgHex => CategoryDisplay == "多文件" ? "#E6F6F2"
            : CategoryDisplay == "并发混合" ? "#F3ECFA"
            : "#E8F1FB";
        public string CategoryFgHex => CategoryDisplay == "多文件" ? "#0F766E"
            : CategoryDisplay == "并发混合" ? "#6D28D9"
            : "#0F6CBD";

        public string SpeedupBgHex => speedup_factor >= 1.5 ? "#E6F6EC"
            : speedup_factor >= 1.0 ? "#EAF2FB"
            : "#FEF3E6";
        public string SpeedupFgHex => speedup_factor >= 1.5 ? "#10893E"
            : speedup_factor >= 1.0 ? "#0F6CBD"
            : "#B45309";
        public string SpeedupBarHex => speedup_factor >= 1.5 ? "#10893E"
            : speedup_factor >= 1.0 ? "#0F6CBD"
            : "#D97706";
        public double SpeedupBarWidth => Math.Min(86.0, Math.Max(6.0, Math.Log10(Math.Max(0.1, speedup_factor) + 1.0) * 72.0));
    }

    public class BenchmarkReport
    {
        public string suite { get; set; }
        public long data_size_mb { get; set; }
        public long multi_file_count { get; set; }
        public int multi_file_kb { get; set; }
        public bool multi_file_random { get; set; }
        public long multi_file_bytes { get; set; }
        public string direct_path { get; set; }
        public string cached_path { get; set; }
        public bool unbuffered_reads { get; set; }
        public bool defer_write_enabled { get; set; }
        public long l1_size_mb { get; set; }
        public long l2_size_mb { get; set; }
        public long expected_first_read_bytes { get; set; }
        public List<BenchmarkMetricPair> results { get; set; } = new List<BenchmarkMetricPair>();
        public List<string> notes { get; set; } = new List<string>();
        public long l1_read_bytes { get; set; }
        public long l2_read_bytes { get; set; }
        public long first_read_task_bytes { get; set; }
        public long first_read_origin_bytes { get; set; }
        public long first_read_readahead_bytes { get; set; }
        public long gather_read_bytes { get; set; }
        public long first_read_gather_bytes { get; set; }
        public long first_read_l1_bytes { get; set; }
        public long first_read_l2_bytes { get; set; }
        public long elapsed_total_ms { get; set; }
    }

    public class StatRow : INotifyPropertyChanged
    {
        public event PropertyChangedEventHandler PropertyChanged;
        internal void Update(StatRow next)
        {
            if (MetricValue != next.MetricValue)
            {
                MetricValue = next.MetricValue;
                PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(MetricValue)));
            }
            if (Description != next.Description)
            {
                Description = next.Description;
                PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(Description)));
            }
        }

        public string MetricName { get; set; }
        public string MetricValue { get; set; }
        public string Description { get; set; }
    }
}
