using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Collections;
using System.Windows;
using System.Windows.Controls;
using TurboCache.Wpf.Models;
using TurboCache.Wpf.Services;
using Forms = System.Windows.Forms;

namespace TurboCache.Wpf.Windows
{
    public partial class TaskWizardWindow : Window
    {
        private readonly ApiClient _api;
        private readonly SystemInfo _sysInfo;
        private readonly CacheTaskConfig _editing;
        private readonly bool _initialized;
        private bool _syncingRatio;
        private string[] _bindingKeys = Array.Empty<string>();
        private string[] _displayLetters = Array.Empty<string>();
        public CacheTaskConfig ResultConfig { get; private set; }

        public TaskWizardWindow(ApiClient api, SystemInfo sysInfo, List<L2StorageVolume> l2Volumes, CacheTaskConfig editing, bool allowEditVolumes = true, IList<string> mountedDrives = null)
        {
            InitializeComponent();
            _api = api;
            _sysInfo = sysInfo;
            _editing = editing;

            var sysDrive = (Environment.GetEnvironmentVariable("SystemDrive") ?? "C:").TrimEnd('\\');
            int firstSelectable = -1;

            // 填充本机 Windows 逻辑卷列表（整盘原位接管，系统盘与网络盘标记不可选）
            if (sysInfo?.volumes != null && sysInfo.volumes.Count > 0)
            {
                foreach (var vol in sysInfo.volumes)
                {
                    bool isSys = string.Equals(vol.letter, sysDrive, StringComparison.OrdinalIgnoreCase);
                    bool isNet = string.Equals(vol.drive_type, "Network", StringComparison.OrdinalIgnoreCase);
                    bool canPick = !isSys && !isNet;
                    string label = isSys
                        ? $"{vol.DisplayLabel} [系统盘不可接管]"
                        : isNet
                        ? $"{vol.DisplayLabel} [请选文件夹模式]"
                        : vol.DisplayLabel;
                    var item = new ListBoxItem
                    {
                        Content = label,
                        Tag = vol.letter,
                        IsEnabled = canPick
                    };
                    CmbVolumePicker.Items.Add(item);
                    if (canPick && firstSelectable < 0)
                    {
                        firstSelectable = CmbVolumePicker.Items.Count - 1;
                    }
                }
                CmbVolumePicker.SelectedIndex = firstSelectable;
                if (CmbVolumePicker.SelectedItem != null)
                {
                    CmbVolumePicker.ScrollIntoView(CmbVolumePicker.SelectedItem);
                }
            }
            else
            {
                CmbVolumePicker.Items.Add(new ListBoxItem { Content = "F: (本地硬盘)", Tag = "F:" });
                CmbVolumePicker.SelectedIndex = 0;
            }

            ChkL2AutoSize.IsChecked = _editing?.l2_auto_size == true;
            LoadL2Volumes(l2Volumes, _editing?.l2_storage_path, _editing?.l2_size_mb.ToString());

            if (_editing != null)
            {
                Title = $"编辑缓存任务 — {_editing.name}";
                TxtName.Text = _editing.name;
                TxtL1Mb.Text = _editing.l1_size_mb.ToString();
                SelectByTag(CmbBlockSize, _editing.block_size);
                SelectByTag(CmbStrategy, _editing.strategy);
                ChkL2Enabled.IsChecked = _editing.l2_enabled;
                ApplyL1RatioUi(_editing.l1_read_ratio_percent);
                ApplyL2RatioUi(_editing.l2_read_ratio_percent);
                SelectByTag(CmbGather, _editing.l2_gather_interval);
                ChkL2Trim.IsChecked = _editing.l2_trim_enabled;
                ChkWritePacing.IsChecked = _editing.adaptive_write_pacing;
                if (_editing.defer_write != null)
                {
                    ChkDeferEnabled.IsChecked = _editing.defer_write.enabled;
                    SelectByTag(CmbDeferMode, _editing.defer_write.mode);
                    TxtLatencySecs.Text = _editing.defer_write.latency_secs.ToString();
                    ChkFreeOnWritten.IsChecked = _editing.defer_write.free_cache_on_written;
                    ChkIgnoreBusy.IsChecked = _editing.defer_write.ignore_busy;
                    ChkFlushSleep.IsChecked = _editing.defer_write.flush_on_sleep;
                }
                if (_editing.prefetch != null)
                {
                    ChkPrefetch.IsChecked = _editing.prefetch.prefetch_last_cache;
                    ChkLockCache.IsChecked = _editing.prefetch.lock_cache_content;
                }
                CmbBackendType.IsEnabled = false;
                CmbVolumePicker.IsEnabled = allowEditVolumes && (_editing.target?.ContainsKey("WindowsVolume") == true
                    || _editing.target?.ContainsKey("WindowsVolumeGroup") == true);
                TxtTargetPath.IsEnabled = false;
                BtnBrowseTarget.IsEnabled = false;
                CmbMountPoint.IsEnabled = false;
                PanelPresets.Visibility = Visibility.Collapsed;
            }
            else
            {
                TxtName.Text = $"高速缓存任务 #{DateTime.Now:HHmm}";
                ApplyL1RatioUi(null);
                ApplyL2RatioUi(null);
            }

            _initialized = true;
            if (_editing?.target != null)
            {
                foreach (var target in _editing.target)
                {
                    SelectByTag(CmbBackendType, target.Key == "WindowsVolumeGroup" ? "WindowsVolume" : target.Key);
                    if (target.Value is Dictionary<string, object> fields)
                    {
                        if (fields.TryGetValue("volume_letter", out var letter))
                            SelectVolumes(new[] { letter }, mountedDrives);
                        if (fields.TryGetValue("volume_letters", out var letters) && letters is IEnumerable values)
                            SelectVolumes(values, mountedDrives);
                        if (fields.TryGetValue("path", out var image))
                            TxtTargetPath.Text = image?.ToString();
                        if (fields.TryGetValue("source_dir", out var folder))
                            TxtTargetPath.Text = folder?.ToString();
                        if (fields.TryGetValue("mount_point", out var mountPoint) && mountPoint != null)
                            SelectOrAddMountPoint(mountPoint.ToString());
                    }
                }
            }
            UpdateTargetUiByMode();
            UpdateCacheOptions();
        }

        private L2StorageVolume SelectedL2 => (CmbL2Volume.SelectedItem as ComboBoxItem)?.Tag as L2StorageVolume;

        private (long elasticMb, int otherAutoCount) SharedPoolElasticInfo(L2StorageVolume volume)
        {
            bool editingSame = _editing != null
                && _editing.l2_enabled
                && string.Equals(_editing.l2_storage_path, volume.path, StringComparison.OrdinalIgnoreCase);
            bool editingWasAuto = editingSame && volume.auto_task_ids != null
                && volume.auto_task_ids.Any(id => string.Equals(id, _editing.id, StringComparison.Ordinal));
            long ownFixed = (editingSame && !editingWasAuto) ? _editing.l2_size_mb : 0;
            long otherFixed = Math.Max(0, volume.fixed_allocated_mb - ownFixed);
            int otherAuto = volume.auto_task_ids == null
                ? 0
                : volume.auto_task_ids.Count(id => !string.Equals(id, _editing?.id, StringComparison.Ordinal));
            long elastic = Math.Max(0, volume.size_mb - otherFixed);
            return (elastic, otherAuto);
        }

        private long PredictedAutoL2Mb(L2StorageVolume volume)
        {
            if (volume == null || !volume.shared) return volume?.size_mb ?? 0;
            var (elastic, otherAuto) = SharedPoolElasticInfo(volume);
            long n = otherAuto + 1;
            return elastic >= n ? elastic / n : 0;
        }

        private long AvailableL2Mb(L2StorageVolume volume)
        {
            if (volume == null) return 0;
            if (!volume.shared) return volume.size_mb;
            var (elastic, otherAuto) = SharedPoolElasticInfo(volume);
            return Math.Max(0, elastic - otherAuto);
        }

        private void LoadL2Volumes(List<L2StorageVolume> volumes, string selectedPath, string capacity)
        {
            bool prevSync = _syncingRatio;
            bool userAutoSize = ChkL2AutoSize.IsChecked == true;
            _syncingRatio = true;
            try
            {
                CmbL2Volume.Items.Clear();
                foreach (var volume in volumes)
                {
                    long avail = AvailableL2Mb(volume);
                    long predAuto = PredictedAutoL2Mb(volume);
                    bool canSelect = volume.shared
                        ? predAuto >= 1
                        : string.IsNullOrEmpty(volume.used_by_task_id) || volume.used_by_task_id == _editing?.id;
                    string label = volume.shared
                        ? $"{volume.name} · 共享池 {volume.size_mb} MiB（自动起始约 {predAuto} MiB）· {volume.path}"
                        : $"{volume.name} · 可分配 {avail} MiB · {volume.path}";
                    var item = new ComboBoxItem
                    {
                        Content = label,
                        ToolTip = volume.StatusLabel,
                        IsEnabled = canSelect,
                        Tag = volume
                    };
                    CmbL2Volume.Items.Add(item);
                    if (item.IsEnabled && string.Equals(volume.path, selectedPath, StringComparison.OrdinalIgnoreCase))
                        CmbL2Volume.SelectedItem = item;
                }
                if (SelectedL2 == null && !string.IsNullOrWhiteSpace(selectedPath)
                    && string.Equals(_editing?.l2_storage_path, selectedPath, StringComparison.OrdinalIgnoreCase)
                    && !volumes.Exists(v => string.Equals(v.path, selectedPath, StringComparison.OrdinalIgnoreCase)))
                {
                    var item = new ComboBoxItem
                    {
                        Content = $"现有缓存文件 · {selectedPath}",
                        Tag = new L2StorageVolume { path = selectedPath, size_mb = _editing.l2_size_mb }
                    };
                    CmbL2Volume.Items.Add(item);
                    CmbL2Volume.SelectedItem = item;
                }
                if (SelectedL2 != null)
                {
                    ChkL2AutoSize.IsChecked = SelectedL2.shared && userAutoSize;
                    if (SelectedL2.shared && ChkL2AutoSize.IsChecked == true)
                    {
                        TxtL2Mb.Text = PredictedAutoL2Mb(SelectedL2).ToString();
                    }
                    else
                    {
                        long avail = AvailableL2Mb(SelectedL2);
                        if (long.TryParse(capacity, out long cap) && cap >= 1)
                        {
                            TxtL2Mb.Text = Math.Min(cap, Math.Max(1, avail)).ToString();
                        }
                        else
                        {
                            TxtL2Mb.Text = avail > 0 ? avail.ToString() : capacity;
                        }
                    }
                }
            }
            finally
            {
                _syncingRatio = prevSync;
            }
        }

        private async void BtnManageL2_Click(object sender, RoutedEventArgs e)
        {
            string prevPath = SelectedL2?.path;
            string prevCap = TxtL2Mb.Text;
            var manager = new L2ManagerWindow(_api) { Owner = this };
            manager.ShowDialog();
            try
            {
                LoadL2Volumes(await _api.GetL2StoragesAsync(), prevPath, prevCap);
                UpdateCacheOptions();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "加载 L2 存储失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private void CmbL2Volume_SelectionChanged(object sender, SelectionChangedEventArgs e)
        {
            if (!_initialized || _syncingRatio) return;
            _syncingRatio = true;
            try
            {
                if (SelectedL2 == null)
                {
                    ChkL2AutoSize.IsChecked = false;
                    TxtL2Mb.Text = "";
                }
                else if (SelectedL2.shared)
                {
                    bool keepEditingFixed = _editing != null
                        && !_editing.l2_auto_size
                        && string.Equals(_editing.l2_storage_path, SelectedL2.path, StringComparison.OrdinalIgnoreCase);
                    ChkL2AutoSize.IsChecked = !keepEditingFixed;
                    TxtL2Mb.Text = ChkL2AutoSize.IsChecked == true
                        ? PredictedAutoL2Mb(SelectedL2).ToString()
                        : AvailableL2Mb(SelectedL2).ToString();
                }
                else
                {
                    ChkL2AutoSize.IsChecked = false;
                    TxtL2Mb.Text = AvailableL2Mb(SelectedL2).ToString();
                }
            }
            finally
            {
                _syncingRatio = false;
            }
            UpdateCacheOptions();
        }

        private void ChkL2AutoSize_Changed(object sender, RoutedEventArgs e)
        {
            if (!_initialized || _syncingRatio) return;
            if (SelectedL2 != null && SelectedL2.shared)
            {
                TxtL2Mb.Text = ChkL2AutoSize.IsChecked == true
                    ? PredictedAutoL2Mb(SelectedL2).ToString()
                    : AvailableL2Mb(SelectedL2).ToString();
            }
            UpdateCacheOptions();
        }

        private void CacheOptions_Changed(object sender, RoutedEventArgs e)
        {
            if (!_initialized) return;
            if (sender == ChkL2Enabled && ChkL2Enabled.IsChecked == true && SelectedL2 == null)
            {
                SelectFirstAvailableL2();
            }
            UpdateCacheOptions();
        }

        private int? SelectedL1ReadRatio
        {
            get
            {
                if (ChkL1AutoRatio.IsChecked == true) return null;
                return Math.Max(0, Math.Min(100, (int)Math.Round(SldL1ReadRatio.Value)));
            }
        }

        private int? SelectedL2ReadRatio
        {
            get
            {
                if (ChkL2AutoRatio.IsChecked == true) return null;
                return Math.Max(0, Math.Min(100, (int)Math.Round(SldL2ReadRatio.Value)));
            }
        }

        private void ApplyL1RatioUi(int? readRatio)
        {
            _syncingRatio = true;
            try
            {
                bool isAuto = !readRatio.HasValue;
                ChkL1AutoRatio.IsChecked = isAuto;
                int r = Math.Max(0, Math.Min(100, readRatio ?? 70));
                SldL1ReadRatio.Value = r;
                TxtL1ReadPct.Text = r.ToString();
                TxtL1WritePct.Text = (100 - r).ToString();
            }
            finally
            {
                _syncingRatio = false;
            }
        }

        private void ApplyL2RatioUi(int? readRatio)
        {
            _syncingRatio = true;
            try
            {
                bool isAuto = !readRatio.HasValue;
                ChkL2AutoRatio.IsChecked = isAuto;
                int r = Math.Max(0, Math.Min(100, readRatio ?? 70));
                SldL2ReadRatio.Value = r;
                TxtL2ReadPct.Text = r.ToString();
                TxtL2WritePct.Text = (100 - r).ToString();
            }
            finally
            {
                _syncingRatio = false;
            }
        }

        private void L1RatioMode_Changed(object sender, RoutedEventArgs e)
        {
            if (!_initialized || _syncingRatio) return;
            UpdateCacheOptions();
        }

        private void L2RatioMode_Changed(object sender, RoutedEventArgs e)
        {
            if (!_initialized || _syncingRatio) return;
            UpdateCacheOptions();
        }

        private void SldL1ReadRatio_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e)
        {
            if (!_initialized || _syncingRatio) return;
            _syncingRatio = true;
            try
            {
                int r = Math.Max(0, Math.Min(100, (int)Math.Round(SldL1ReadRatio.Value)));
                TxtL1ReadPct.Text = r.ToString();
                TxtL1WritePct.Text = (100 - r).ToString();
            }
            finally
            {
                _syncingRatio = false;
            }
            UpdateCacheOptions();
        }

        private void TxtL1ReadPct_TextChanged(object sender, TextChangedEventArgs e)
        {
            if (!_initialized || _syncingRatio) return;
            if (int.TryParse(TxtL1ReadPct.Text.Trim(), out int r))
            {
                r = Math.Max(0, Math.Min(100, r));
                _syncingRatio = true;
                try
                {
                    SldL1ReadRatio.Value = r;
                    TxtL1WritePct.Text = (100 - r).ToString();
                }
                finally
                {
                    _syncingRatio = false;
                }
                UpdateCacheOptions();
            }
        }

        private void TxtL1WritePct_TextChanged(object sender, TextChangedEventArgs e)
        {
            if (!_initialized || _syncingRatio) return;
            if (int.TryParse(TxtL1WritePct.Text.Trim(), out int w))
            {
                w = Math.Max(0, Math.Min(100, w));
                int r = 100 - w;
                _syncingRatio = true;
                try
                {
                    SldL1ReadRatio.Value = r;
                    TxtL1ReadPct.Text = r.ToString();
                }
                finally
                {
                    _syncingRatio = false;
                }
                UpdateCacheOptions();
            }
        }

        private void SldL2ReadRatio_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e)
        {
            if (!_initialized || _syncingRatio) return;
            _syncingRatio = true;
            try
            {
                int r = Math.Max(0, Math.Min(100, (int)Math.Round(SldL2ReadRatio.Value)));
                TxtL2ReadPct.Text = r.ToString();
                TxtL2WritePct.Text = (100 - r).ToString();
            }
            finally
            {
                _syncingRatio = false;
            }
            UpdateCacheOptions();
        }

        private void TxtL2ReadPct_TextChanged(object sender, TextChangedEventArgs e)
        {
            if (!_initialized || _syncingRatio) return;
            if (int.TryParse(TxtL2ReadPct.Text.Trim(), out int r))
            {
                r = Math.Max(0, Math.Min(100, r));
                _syncingRatio = true;
                try
                {
                    SldL2ReadRatio.Value = r;
                    TxtL2WritePct.Text = (100 - r).ToString();
                }
                finally
                {
                    _syncingRatio = false;
                }
                UpdateCacheOptions();
            }
        }

        private void TxtL2WritePct_TextChanged(object sender, TextChangedEventArgs e)
        {
            if (!_initialized || _syncingRatio) return;
            if (int.TryParse(TxtL2WritePct.Text.Trim(), out int w))
            {
                w = Math.Max(0, Math.Min(100, w));
                int r = 100 - w;
                _syncingRatio = true;
                try
                {
                    SldL2ReadRatio.Value = r;
                    TxtL2ReadPct.Text = r.ToString();
                }
                finally
                {
                    _syncingRatio = false;
                }
                UpdateCacheOptions();
            }
        }

        private void RatioTextBox_LostFocus(object sender, RoutedEventArgs e)
        {
            if (!_initialized || _syncingRatio) return;
            _syncingRatio = true;
            try
            {
                if (sender == TxtL1ReadPct || sender == TxtL1WritePct)
                {
                    int r = Math.Max(0, Math.Min(100, (int)Math.Round(SldL1ReadRatio.Value)));
                    TxtL1ReadPct.Text = r.ToString();
                    TxtL1WritePct.Text = (100 - r).ToString();
                }
                else if (sender == TxtL2ReadPct || sender == TxtL2WritePct)
                {
                    int r = Math.Max(0, Math.Min(100, (int)Math.Round(SldL2ReadRatio.Value)));
                    TxtL2ReadPct.Text = r.ToString();
                    TxtL2WritePct.Text = (100 - r).ToString();
                }
            }
            finally
            {
                _syncingRatio = false;
            }
        }

        private void BtnL2RatioPreset_Click(object sender, RoutedEventArgs e)
        {
            var tag = (sender as Button)?.Tag?.ToString();
            if (string.Equals(tag, "Auto", StringComparison.OrdinalIgnoreCase))
            {
                ApplyL2RatioUi(null);
            }
            else if (int.TryParse(tag, out int r))
            {
                ApplyL2RatioUi(r);
            }
            UpdateCacheOptions();
        }

        private void UpdateCacheOptions()
        {
            TxtL1Mb.IsEnabled = true;
            CmbStrategy.IsEnabled = true;
            CmbBlockSize.IsEnabled = true;
            ChkL2Enabled.IsEnabled = true;
            var useL2 = ChkL2Enabled.IsChecked == true;
            CmbL2Volume.IsEnabled = useL2;
            CmbGather.IsEnabled = ChkL2Trim.IsEnabled = useL2;
            bool isSharedL2 = useL2 && SelectedL2 != null && SelectedL2.shared;
            ChkL2AutoSize.Visibility = isSharedL2 ? Visibility.Visible : Visibility.Collapsed;
            ChkL2AutoSize.IsEnabled = isSharedL2;
            bool l2AutoSize = isSharedL2 && ChkL2AutoSize.IsChecked == true;
            TxtL2Mb.IsEnabled = useL2 && SelectedL2 != null && !l2AutoSize;
            LblL2Mb.Visibility = TxtL2Mb.Visibility = l2AutoSize ? Visibility.Collapsed : Visibility.Visible;
            if (l2AutoSize)
            {
                bool existing = _editing?.l2_auto_size == true
                    && string.Equals(_editing.l2_storage_path, SelectedL2.path, StringComparison.OrdinalIgnoreCase);
                var poolSize = TaskSummary.FormatCacheMiB(SelectedL2.size_mb);
                TxtL2CapacityHint.Text = existing
                    ? $"当前配额 {TaskSummary.FormatCacheMiB(_editing.l2_size_mb)} · 共享池 {poolSize}，保存时重新均分。"
                    : $"起始配额约 {TaskSummary.FormatCacheMiB(PredictedAutoL2Mb(SelectedL2))} · 共享池 {poolSize}，运行中按需调整。";
            }
            else
            {
                TxtL2CapacityHint.Text = !useL2 ? "" : SelectedL2 == null
                    ? "选择可用存储，或先在「管理 L2」中创建。"
                    : $"此任务可分配最多 {TaskSummary.FormatCacheMiB(AvailableL2Mb(SelectedL2))}";
            }

            long l1Mb = long.TryParse(TxtL1Mb.Text, out long mb1) && mb1 > 0 ? mb1 : 0;
            long l2Mb = useL2 && long.TryParse(TxtL2Mb.Text, out long mb2) && mb2 > 0 ? mb2 : 0;
            bool hasL1 = l1Mb > 0;

            // L1 读写分配区域状态
            BoxL1Ratio.IsEnabled = hasL1;
            BoxL1Ratio.Opacity = hasL1 ? 1.0 : 0.55;
            bool l1Auto = ChkL1AutoRatio.IsChecked == true;
            PanelL1CustomRatio.Visibility = (hasL1 && !l1Auto) ? Visibility.Visible : Visibility.Collapsed;
            if (!hasL1)
            {
                TxtL1RatioSummary.Text = "L1 已关闭";
            }
            else if (l1Auto)
            {
                TxtL1RatioSummary.Text = $"动态共享 {l1Mb:N0} MiB";
            }
            else
            {
                int r1 = SelectedL1ReadRatio ?? 70;
                long r1Mb = (l1Mb * r1) / 100;
                long w1Mb = l1Mb - r1Mb;
                TxtL1RatioSummary.Text = $"读 {r1Mb:N0} MiB ({r1}%) / 写 {w1Mb:N0} MiB ({100 - r1}%)";
            }

            // L2 读写分配区域状态
            BoxL2Ratio.IsEnabled = useL2;
            BoxL2Ratio.Opacity = useL2 ? 1.0 : 0.55;
            bool l2Auto = ChkL2AutoRatio.IsChecked == true;
            PanelL2CustomRatio.IsEnabled = useL2 && !l2Auto;
            PanelL2CustomRatio.Opacity = (useL2 && !l2Auto) ? 1.0 : 0.5;
            if (!useL2)
            {
                TxtL2RatioSummary.Text = "L2 已关闭";
            }
            else if (l2Auto)
            {
                TxtL2RatioSummary.Text = l2Mb > 0
                    ? $"读写动态共享全部 {l2Mb:N0} MiB"
                    : "读写动态共享全部 L2";
            }
            else
            {
                int r2 = SelectedL2ReadRatio ?? 70;
                long r2Mb = (l2Mb * r2) / 100;
                long w2Mb = l2Mb - r2Mb;
                TxtL2RatioSummary.Text = l2Mb > 0
                    ? $"读 {r2Mb:N0} MiB ({r2}%) / 写 {w2Mb:N0} MiB ({100 - r2}%)"
                    : $"读 {r2}% / 写 {100 - r2}%";
            }

            var hasL1Write = hasL1 && SelectedL1ReadRatio != 100;
            var hasL2Write = useL2 && SelectedL2ReadRatio != 100;
            var strategy = (CmbStrategy.SelectedItem as ComboBoxItem)?.Tag?.ToString();
            bool canDefer = !IsVolumeGroup && strategy != "ReadOnly" && (hasL1Write || hasL2Write);
            ChkDeferEnabled.IsEnabled = canDefer;
            if (!canDefer)
            {
                ChkDeferEnabled.IsChecked = false;
            }
            ChkPrefetch.IsEnabled = ChkLockCache.IsEnabled = hasL1;
            UpdateMetaRamHint();
        }

        private int SelectedBlockSizeKb()
        {
            var tag = (CmbBlockSize.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "Kb16";
            switch (tag)
            {
                case "Kb4": return 4;
                case "Kb8": return 8;
                case "Kb16": return 16;
                case "Kb32": return 32;
                case "Kb64": return 64;
                case "Kb128": return 128;
                case "Kb256": return 256;
                case "Kb512": return 512;
                default: return 16;
            }
        }

        private void UpdateMetaRamHint()
        {
            if (TxtMetaRamHint == null) return;
            long l1Mb = long.TryParse(TxtL1Mb.Text, out long v1) && v1 > 0 ? v1 : 0;
            bool useL2 = ChkL2Enabled.IsChecked == true;
            long l2Mb = useL2 && long.TryParse(TxtL2Mb.Text, out long v2) && v2 > 0 ? v2 : 0;
            int blkKb = SelectedBlockSizeKb();
            double totalBlocks = (((double)l1Mb + l2Mb) * 1024.0) / Math.Max(4, blkKb);
            // u32 槽位索引 + SLRU 节点估算约 64 字节/块
            double metaMb = (totalBlocks * 64.0) / (1024.0 * 1024.0);

            if (useL2 && l2Mb >= 16384 && blkKb <= 8)
            {
                TxtMetaRamHint.Foreground = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(180, 83, 9));
                TxtMetaRamHint.Text = $"⚠ 当前配置将产生约 {totalBlocks / 10000.0:F1} 万条索引（预计元数据内存 ~{metaMb:F0} MiB）。大容量 L2 建议改用 32 KB ~ 64 KB 块，可大幅降低内存占用并提升顺序读写速度！";
            }
            else if (totalBlocks > 0)
            {
                TxtMetaRamHint.Foreground = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(16, 137, 62));
                TxtMetaRamHint.Text = $"预计索引条目：{totalBlocks:N0} 块，元数据内存开销约 {metaMb:F1} MiB（已启用紧凑 u32 索引优化）。";
            }
            else
            {
                TxtMetaRamHint.Foreground = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(90, 107, 130));
                TxtMetaRamHint.Text = "";
            }
        }

        private void SelectFirstAvailableL2()
        {
            if (SelectedL2 != null) return;
            foreach (ComboBoxItem item in CmbL2Volume.Items)
            {
                if (item.IsEnabled && item.Tag is L2StorageVolume)
                {
                    CmbL2Volume.SelectedItem = item;
                    break;
                }
            }
        }

        private void BtnPresetNas_Click(object sender, RoutedEventArgs e)
        {
            TxtName.Text = "NAS 共享目录加速";
            SelectByTag(CmbBackendType, "DirectoryProxy");
            TxtL1Mb.Text = "0";
            SelectByTag(CmbBlockSize, "Kb64");
            SelectByTag(CmbStrategy, "ReadWrite");
            ChkL2Enabled.IsChecked = true;
            SelectFirstAvailableL2();
            ApplyL1RatioUi(null);
            ApplyL2RatioUi(null);
            SelectByTag(CmbGather, "Fastest");
            ChkL2Trim.IsChecked = true;
            ChkDeferEnabled.IsChecked = true;
            SelectByTag(CmbDeferMode, "Intelligent");
            TxtLatencySecs.Text = "10";
            ChkFlushSleep.IsChecked = true;
            UpdateTargetUiByMode();
            UpdateCacheOptions();
        }

        private void BtnPresetGame_Click(object sender, RoutedEventArgs e)
        {
            TxtName.Text = "机械盘游戏原盘加速";
            SelectByTag(CmbBackendType, "WindowsVolume");
            long recL1 = (_sysInfo != null && _sysInfo.total_ram_bytes >= 16L * 1073741824L) ? 512 : 256;
            TxtL1Mb.Text = recL1.ToString();
            SelectByTag(CmbBlockSize, "Kb64");
            SelectByTag(CmbStrategy, "ReadWrite");
            ChkL2Enabled.IsChecked = true;
            SelectFirstAvailableL2();
            ApplyL1RatioUi(null);
            ApplyL2RatioUi(null);
            SelectByTag(CmbGather, "Fast");
            ChkL2Trim.IsChecked = true;
            ChkDeferEnabled.IsChecked = true;
            SelectByTag(CmbDeferMode, "Intelligent");
            TxtLatencySecs.Text = "10";
            ChkPrefetch.IsChecked = true;
            ChkFlushSleep.IsChecked = true;
            UpdateTargetUiByMode();
            UpdateCacheOptions();
        }

        private void BtnPresetWrite_Click(object sender, RoutedEventArgs e)
        {
            TxtName.Text = "高频写入工作盘";
            TxtL1Mb.Text = "256";
            SelectByTag(CmbBlockSize, "Kb32");
            SelectByTag(CmbStrategy, "ReadWrite");
            ChkL2Enabled.IsChecked = true;
            SelectFirstAvailableL2();
            ApplyL1RatioUi(50);
            ApplyL2RatioUi(50);
            SelectByTag(CmbGather, "Instant");
            ChkL2Trim.IsChecked = true;
            ChkDeferEnabled.IsChecked = true;
            SelectByTag(CmbDeferMode, "Buffer");
            TxtLatencySecs.Text = "15";
            ChkFlushSleep.IsChecked = true;
            UpdateTargetUiByMode();
            UpdateCacheOptions();
        }

        private void CmbBackendType_SelectionChanged(object sender, SelectionChangedEventArgs e)
        {
            if (!_initialized) return;
            UpdateTargetUiByMode();
            UpdateCacheOptions();
        }

        private void UpdateTargetUiByMode()
        {
            var btype = (CmbBackendType.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "WindowsVolume";
            PanelWritePacing.Visibility = btype == "WindowsVolume" ? Visibility.Visible : Visibility.Collapsed;
            if (btype == "WindowsVolume")
            {
                LblTarget.Text = "硬盘分区（可多选）";
                CmbVolumePicker.Visibility = Visibility.Visible;
                PanelPathPicker.Visibility = Visibility.Collapsed;
                LblMountPoint.Visibility = Visibility.Collapsed;
                CmbMountPoint.Visibility = Visibility.Collapsed;
                if (_sysInfo != null && !_sysInfo.is_admin)
                {
                    TxtTargetHint.Text = "免内核签名直接接管原盘符（如 F:），所有游戏/软件保持原路径访问。提示：原盘符接管需管理员权限，点击「保存并启动」后将自动提示提权重启并生效（L2 须位于其他分区）。";
                }
                else
                {
                    TxtTargetHint.Text = _editing == null
                        ? "选中的分区共用一份 L1 和 L2。L2 须放在目标分区之外，多盘任务使用直写。拔盘前请先「刷盘并断开」，再在 Windows 托盘安全弹出。"
                        : "可保留原有分区并加入新盘，共用一份 L1 与 L2。保存时会短暂重新接管这些盘符。";
                }
            }
            else if (btype == "DirectoryProxy")
            {
                LblTarget.Text = "选择文件夹：";
                CmbVolumePicker.Visibility = Visibility.Collapsed;
                PanelPathPicker.Visibility = Visibility.Visible;
                LblMountPoint.Visibility = Visibility.Visible;
                CmbMountPoint.Visibility = Visibility.Visible;
                BtnBrowseTarget.Content = "选择文件夹...";
                if (string.IsNullOrWhiteSpace(TxtTargetPath.Text) || TxtTargetPath.Text.EndsWith(".img", StringComparison.OrdinalIgnoreCase))
                {
                    TxtTargetPath.Text = @"D:\";
                }
                TxtTargetHint.Text = "选择任意本地或 NAS 共享目录，启动后自动通过 WinFsp 挂载为上方所选盘符；从该加速盘访问文件即可实时享受 L1/L2 加速！";
            }
            else
            {
                LblTarget.Text = "块镜像文件：";
                CmbVolumePicker.Visibility = Visibility.Collapsed;
                PanelPathPicker.Visibility = Visibility.Visible;
                LblMountPoint.Visibility = Visibility.Collapsed;
                CmbMountPoint.Visibility = Visibility.Collapsed;
                BtnBrowseTarget.Content = "选择文件...";
                if (string.IsNullOrWhiteSpace(TxtTargetPath.Text) || !TxtTargetPath.Text.EndsWith(".img", StringComparison.OrdinalIgnoreCase))
                {
                    TxtTargetPath.Text = Path.Combine(
                        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                        "TurboCache", $"volume_{DateTime.Now:HHmmss}.img");
                }
                TxtTargetHint.Text = "创建或指定一个本地 .img 块镜像文件，免安装任何驱动即可立即实测 L1+L2 读写加速与延迟写入效果。";
            }
        }

        private bool IsVolumeGroup =>
            (CmbBackendType.SelectedItem as ComboBoxItem)?.Tag?.ToString() == "WindowsVolume"
            && CmbVolumePicker.SelectedItems.Count > 1;

        private void VolumeSelectionChanged(object sender, SelectionChangedEventArgs e)
        {
            if (_initialized) UpdateCacheOptions();
        }

        // 后台按配置顺序返回已验证的接管盘符。旧盘符是持久化设备绑定的键。
        internal static string[] DisplayLetters(string[] keys, IList<string> mounted)
        {
            if (mounted == null || mounted.Count != keys.Length ||
                mounted.Any(s => string.IsNullOrWhiteSpace(s)) ||
                mounted.Distinct(StringComparer.OrdinalIgnoreCase).Count() != keys.Length)
                return keys;
            return mounted.ToArray();
        }

        internal static string[] BindingLetters(string[] keys, string[] displayed, string[] selected)
        {
            var comparer = StringComparer.OrdinalIgnoreCase;
            if (!displayed.All(letter => selected.Contains(letter, comparer))) return null;
            var additions = selected.Except(displayed, comparer).ToArray();
            if (additions.Intersect(keys, comparer).Any()) return null;
            return keys.Concat(additions).ToArray();
        }

        private void SelectVolumes(IEnumerable letters, IList<string> mounted)
        {
            _bindingKeys = letters.Cast<object>().Select(value => value.ToString()).ToArray();
            _displayLetters = DisplayLetters(_bindingKeys, mounted);
            var selected = new HashSet<string>(_displayLetters, StringComparer.OrdinalIgnoreCase);
            CmbVolumePicker.SelectedItems.Clear();
            foreach (var item in CmbVolumePicker.Items.OfType<ListBoxItem>())
            {
                item.IsSelected = selected.Contains(item.Tag?.ToString());
                selected.Remove(item.Tag?.ToString());
                if (!item.IsSelected && _bindingKeys.Contains(item.Tag?.ToString(), StringComparer.OrdinalIgnoreCase))
                {
                    item.IsEnabled = false;
                    item.ToolTip = "此盘符仍用于识别原任务，其他硬盘请另建任务。";
                }
            }
            foreach (var letter in selected)
                CmbVolumePicker.Items.Add(new ListBoxItem { Content = letter, Tag = letter, IsSelected = true });
            if (CmbVolumePicker.SelectedItem != null)
                CmbVolumePicker.ScrollIntoView(CmbVolumePicker.SelectedItem);
        }

        private void BtnBrowseTarget_Click(object sender, RoutedEventArgs e)
        {
            var btype = (CmbBackendType.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "FileImage";
            if (btype == "DirectoryProxy")
            {
                var picked = Services.ModernFolderPicker.PickFolder(
                    this,
                    "选择要加速的目标文件夹（支持本地目录、网络位置及 \\\\服务器\\共享）",
                    Directory.Exists(TxtTargetPath.Text) ? TxtTargetPath.Text : null);
                if (!string.IsNullOrWhiteSpace(picked))
                {
                    TxtTargetPath.Text = picked;
                }
            }
            else
            {
                using (var dlg = new Forms.SaveFileDialog())
                {
                    dlg.Title = "选择或创建虚拟块镜像文件 (.img)";
                    dlg.Filter = "块镜像文件 (*.img)|*.img|所有文件 (*.*)|*.*";
                    dlg.FileName = $"volume_{DateTime.Now:HHmmss}.img";
                    if (dlg.ShowDialog() == Forms.DialogResult.OK)
                    {
                        TxtTargetPath.Text = dlg.FileName;
                    }
                }
            }
        }

        private void SelectOrAddMountPoint(string raw)
        {
            if (string.IsNullOrWhiteSpace(raw)) return;
            var norm = raw.Trim().TrimEnd('\\').ToUpperInvariant();
            if (norm.Length == 1 && char.IsLetter(norm[0])) norm += ":";
            foreach (ComboBoxItem item in CmbMountPoint.Items)
            {
                if (string.Equals(item.Tag?.ToString(), norm, StringComparison.OrdinalIgnoreCase))
                {
                    CmbMountPoint.SelectedItem = item;
                    return;
                }
            }
            var added = new ComboBoxItem { Content = norm, Tag = norm };
            CmbMountPoint.Items.Add(added);
            CmbMountPoint.SelectedItem = added;
        }

        private void SelectByTag(ComboBox cb, string tag)
        {
            foreach (ComboBoxItem item in cb.Items)
            {
                if (string.Equals(item.Tag?.ToString(), tag, StringComparison.OrdinalIgnoreCase))
                {
                    cb.SelectedItem = item;
                    break;
                }
            }
        }

        private void BtnCancel_Click(object sender, RoutedEventArgs e)
        {
            DialogResult = false;
        }

        private void BtnOk_Click(object sender, RoutedEventArgs e)
        {
            if (string.IsNullOrWhiteSpace(TxtName.Text))
            {
                MessageBox.Show("请输入任务名称。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            if (!long.TryParse(TxtL1Mb.Text, out long l1Mb) || l1Mb < 0)
            {
                MessageBox.Show("L1 内存大小必须为非负整数。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            bool deferEnabled = !IsVolumeGroup && ChkDeferEnabled.IsEnabled && ChkDeferEnabled.IsChecked == true;
            if (!long.TryParse(TxtLatencySecs.Text, out long latency) || latency < 1 || latency > 86400)
            {
                if (deferEnabled)
                {
                    MessageBox.Show("延迟写秒数必须为 1 到 86400 之间的整数。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                    return;
                }
                latency = 10;
            }

            var l2Enabled = ChkL2Enabled.IsChecked == true;
            L2StorageVolume chosenL2 = SelectedL2;
            if (l2Enabled && chosenL2 == null)
            {
                MessageBox.Show("请先在“L2 存储管理”创建一个 L2 二级缓存卷，或取消勾选启用 L2。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            bool l2AutoSize = l2Enabled && chosenL2.shared && ChkL2AutoSize.IsChecked == true;
            long l2Mb = 0;
            if (l2Enabled)
            {
                if (l2AutoSize)
                {
                    l2Mb = PredictedAutoL2Mb(chosenL2);
                    if (l2Mb < 1)
                    {
                        MessageBox.Show("该共享 L2 存储池当前没有足够的剩余空间供自动分配，请增大池容量或减少固定任务配额。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                        return;
                    }
                }
                else if (!long.TryParse(TxtL2Mb.Text, out l2Mb) || l2Mb < 1 || l2Mb > AvailableL2Mb(chosenL2))
                {
                    MessageBox.Show($"L2 任务容量必须在 1 到 {AvailableL2Mb(chosenL2)} MiB 之间。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                    return;
                }
            }
            var strategy = (CmbStrategy.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "ReadWrite";
            int? l1ReadRatio = l1Mb > 0 ? SelectedL1ReadRatio : null;
            int? l2ReadRatio = l2Enabled ? SelectedL2ReadRatio : 100;
            if (l1Mb == 0 && !l2Enabled)
            {
                MessageBox.Show("L1 内存缓存和 L2 SSD 缓存不能同时关闭。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            if (l1Mb == 0 && strategy == "WriteOnly" && l2ReadRatio == 100)
            {
                MessageBox.Show("纯 L2 仅写模式请将「L2 读写空间分配」设为「自动动态共享」或读占比小于 100%。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }

            Dictionary<string, object> targetObj;
            if (_editing != null && !CmbVolumePicker.IsEnabled)
            {
                targetObj = _editing.target;
            }
            else
            {
                var btype = (CmbBackendType.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "WindowsVolume";
                if (btype == "DirectoryProxy")
                {
                    var sourcePath = TxtTargetPath.Text.Trim();
                    if (string.IsNullOrWhiteSpace(sourcePath))
                    {
                        MessageBox.Show("请输入或选择要加速的目标文件夹路径。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                        return;
                    }
                    var mp = (CmbMountPoint.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "X:";
                    targetObj = new Dictionary<string, object>
                    {
                        ["DirectoryProxy"] = new Dictionary<string, object>
                        {
                            ["source_dir"] = sourcePath,
                            ["mount_point"] = mp
                        }
                    };
                }
                else if (btype == "WindowsVolume")
                {
                    var letters = CmbVolumePicker.SelectedItems.OfType<ListBoxItem>()
                        .Where(item => item.IsEnabled)
                        .Select(item => item.Tag.ToString()).ToArray();
                    letters = BindingLetters(_bindingKeys, _displayLetters, letters);
                    if (letters == null)
                    {
                        MessageBox.Show("请保留原任务的所有分区。更换硬盘请另建缓存任务。", "无法更换绑定分区", MessageBoxButton.OK, MessageBoxImage.Warning);
                        return;
                    }
                    if (letters.Length == 0)
                    {
                        MessageBox.Show("请选择一个非系统盘的本地硬盘分区（如机械硬盘数据/游戏盘）。", "无法接管该分区", MessageBoxButton.OK, MessageBoxImage.Warning);
                        return;
                    }
                    targetObj = new Dictionary<string, object>
                    {
                        [letters.Length == 1 ? "WindowsVolume" : "WindowsVolumeGroup"] = letters.Length == 1
                            ? new Dictionary<string, object> { ["volume_letter"] = letters[0] }
                            : new Dictionary<string, object> { ["volume_letters"] = letters }
                    };
                }
                else
                {
                    var imgPath = TxtTargetPath.Text.Trim();
                    if (string.IsNullOrWhiteSpace(imgPath))
                    {
                        MessageBox.Show("请输入或选择虚拟块镜像文件路径（.img）。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                        return;
                    }
                    targetObj = new Dictionary<string, object>
                    {
                        ["FileImage"] = new Dictionary<string, object>
                        {
                            ["path"] = imgPath,
                            ["size_mb"] = 64,
                            ["simulated_hdd_latency_us"] = 0
                        }
                    };
                }
            }

            ResultConfig = new CacheTaskConfig
            {
                id = _editing?.id ?? "",
                name = TxtName.Text.Trim(),
                target = targetObj,
                block_size = (CmbBlockSize.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "Kb16",
                strategy = strategy,
                l1_size_mb = l1Mb,
                l1_read_ratio_percent = l1ReadRatio,
                l2_enabled = l2Enabled,
                l2_storage_path = l2Enabled ? chosenL2.path : null,
                l2_size_mb = l2Mb,
                l2_auto_size = l2AutoSize,
                l2_read_ratio_percent = l2ReadRatio,
                l2_gather_interval = (CmbGather.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "Fast",
                l2_trim_enabled = ChkL2Trim.IsChecked == true,
                adaptive_write_pacing = ChkWritePacing.IsChecked == true,
                defer_write = new DeferWriteConfig
                {
                    enabled = !IsVolumeGroup && ChkDeferEnabled.IsEnabled && ChkDeferEnabled.IsChecked == true,
                    latency_secs = latency,
                    mode = (CmbDeferMode.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "Intelligent",
                    ignore_busy = ChkIgnoreBusy.IsChecked == true,
                    free_cache_on_written = ChkFreeOnWritten.IsChecked == true,
                    flush_on_sleep = ChkFlushSleep.IsChecked == true,
                    skip_flush_on_shutdown = _editing?.defer_write?.skip_flush_on_shutdown ?? false
                },
                prefetch = new PrefetchConfig
                {
                    prefetch_last_cache = ChkPrefetch.IsEnabled && ChkPrefetch.IsChecked == true,
                    lock_cache_content = ChkLockCache.IsEnabled && ChkLockCache.IsChecked == true,
                    snapshot_path = _editing?.prefetch?.snapshot_path
                }
            };

            DialogResult = true;
        }
    }
}
