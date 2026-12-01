using System;
using System.Collections.Generic;
using System.IO;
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
        public CacheTaskConfig ResultConfig { get; private set; }

        public TaskWizardWindow(ApiClient api, SystemInfo sysInfo, List<L2StorageVolume> l2Volumes, CacheTaskConfig editing)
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
                    var item = new ComboBoxItem
                    {
                        Content = label,
                        Tag = vol.letter,
                        IsEnabled = canPick || _editing != null
                    };
                    CmbVolumePicker.Items.Add(item);
                    if (canPick && firstSelectable < 0)
                    {
                        firstSelectable = CmbVolumePicker.Items.Count - 1;
                    }
                }
                CmbVolumePicker.SelectedIndex = firstSelectable >= 0 ? firstSelectable : 0;
            }
            else
            {
                CmbVolumePicker.Items.Add(new ComboBoxItem { Content = "F: (本地硬盘)", Tag = "F:" });
                CmbVolumePicker.SelectedIndex = 0;
            }

            LoadL2Volumes(l2Volumes, _editing?.l2_storage_path, _editing?.l2_size_mb.ToString());

            if (_editing != null)
            {
                Title = $"编辑缓存任务 — {_editing.name}";
                TxtName.Text = _editing.name;
                TxtL1Mb.Text = _editing.l1_size_mb.ToString();
                SelectByTag(CmbBlockSize, _editing.block_size);
                SelectByTag(CmbStrategy, _editing.strategy);
                ChkL2Enabled.IsChecked = _editing.l2_enabled;
                SelectByTag(CmbL2ReadRatio, _editing.l2_read_ratio_percent.ToString());
                SelectByTag(CmbGather, _editing.l2_gather_interval);
                ChkL2Trim.IsChecked = _editing.l2_trim_enabled;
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
                CmbVolumePicker.IsEnabled = false;
                TxtTargetPath.IsEnabled = false;
                BtnBrowseTarget.IsEnabled = false;
            }
            else
            {
                TxtName.Text = $"高速缓存任务 #{DateTime.Now:HHmm}";
            }

            _initialized = true;
            if (_editing?.target != null)
            {
                foreach (var target in _editing.target)
                {
                    SelectByTag(CmbBackendType, target.Key);
                    if (target.Value is Dictionary<string, object> fields)
                    {
                        if (fields.TryGetValue("volume_letter", out var letter))
                            SelectByTag(CmbVolumePicker, letter?.ToString());
                        if (fields.TryGetValue("path", out var image))
                            TxtTargetPath.Text = image?.ToString();
                        if (fields.TryGetValue("source_dir", out var folder))
                            TxtTargetPath.Text = folder?.ToString();
                    }
                }
            }
            UpdateTargetUiByMode();
            UpdateCacheOptions();
        }

        private L2StorageVolume SelectedL2 => (CmbL2Volume.SelectedItem as ComboBoxItem)?.Tag as L2StorageVolume;

        private void LoadL2Volumes(List<L2StorageVolume> volumes, string selectedPath, string capacity)
        {
            CmbL2Volume.Items.Clear();
            foreach (var volume in volumes)
            {
                var item = new ComboBoxItem
                {
                    Content = $"{volume.name} · {volume.size_mb} MB · {volume.path}",
                    ToolTip = volume.StatusLabel,
                    IsEnabled = string.IsNullOrEmpty(volume.used_by_task_id) || volume.used_by_task_id == _editing?.id,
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
                TxtL2Mb.Text = capacity;
        }

        private async void BtnManageL2_Click(object sender, RoutedEventArgs e)
        {
            var manager = new L2ManagerWindow(_api) { Owner = this };
            manager.ShowDialog();
            try
            {
                LoadL2Volumes(await _api.GetL2StoragesAsync(), SelectedL2?.path, TxtL2Mb.Text);
                UpdateCacheOptions();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "加载 L2 存储失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private void CmbL2Volume_SelectionChanged(object sender, SelectionChangedEventArgs e)
        {
            if (!_initialized) return;
            TxtL2Mb.Text = SelectedL2?.size_mb.ToString() ?? "";
            UpdateCacheOptions();
        }

        private void CacheOptions_Changed(object sender, RoutedEventArgs e)
        {
            if (_initialized) UpdateCacheOptions();
        }

        private int SelectedL2ReadRatio
        {
            get
            {
                var tag = (CmbL2ReadRatio.SelectedItem as ComboBoxItem)?.Tag?.ToString();
                return int.TryParse(tag, out int r) ? r : 100;
            }
        }

        private void UpdateCacheOptions()
        {
            TxtL1Mb.IsEnabled = true;
            CmbStrategy.IsEnabled = true;
            CmbBlockSize.IsEnabled = true;
            ChkL2Enabled.IsEnabled = true;
            var useL2 = ChkL2Enabled.IsChecked == true;
            CmbL2Volume.IsEnabled = useL2;
            CmbL2ReadRatio.IsEnabled = useL2;
            CmbGather.IsEnabled = ChkL2Trim.IsEnabled = useL2;
            TxtL2Mb.IsEnabled = useL2 && SelectedL2 != null;
            TxtL2CapacityHint.Text = !useL2 ? "" : SelectedL2 != null
                ? $"存储容量上限 {SelectedL2.size_mb} MB"
                : "选择可用存储，或先在「管理 L2」中创建。";
            var hasL1 = long.TryParse(TxtL1Mb.Text, out long mb) && mb > 0;
            var hasL2Write = useL2 && SelectedL2ReadRatio < 100;
            var strategy = (CmbStrategy.SelectedItem as ComboBoxItem)?.Tag?.ToString();
            bool canDefer = strategy != "ReadOnly"
                && ((hasL1 && _editing?.l1_read_ratio_percent != 100) || hasL2Write);
            bool wasDeferDisabled = !ChkDeferEnabled.IsEnabled;
            ChkDeferEnabled.IsEnabled = canDefer;
            if (canDefer && wasDeferDisabled && ChkDeferEnabled.IsChecked != true)
            {
                ChkDeferEnabled.IsChecked = true;
            }
            ChkPrefetch.IsEnabled = ChkLockCache.IsEnabled = hasL1;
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
            if (btype == "WindowsVolume")
            {
                LblTarget.Text = "选择硬盘分区：";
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
                    TxtTargetHint.Text = "免内核签名直接接管原盘符（如 F:），所有游戏/软件/快捷方式保持原路径访问并享受 L1+L2 加速；退出软件或删除任务时自动无损还原原盘符（L2 须位于其他分区）。";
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
            if (!long.TryParse(TxtLatencySecs.Text, out long latency) || latency < 1)
            {
                latency = 10;
            }

            var l2Enabled = ChkL2Enabled.IsChecked == true;
            L2StorageVolume chosenL2 = SelectedL2;
            if (l2Enabled && chosenL2 == null)
            {
                MessageBox.Show("请先在“L2 存储管理”创建一个 L2 二级缓存卷，或取消勾选启用 L2。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            long l2Mb = 0;
            if (l2Enabled && (!long.TryParse(TxtL2Mb.Text, out l2Mb) || l2Mb < 1 || l2Mb > chosenL2.size_mb))
            {
                MessageBox.Show($"L2 任务容量必须在 1 到 {chosenL2.size_mb} MB 之间。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            var strategy = (CmbStrategy.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "ReadWrite";
            int l2ReadRatio = l2Enabled ? SelectedL2ReadRatio : 100;
            if (l1Mb == 0 && !l2Enabled)
            {
                MessageBox.Show("L1 内存缓存和 L2 SSD 缓存不能同时关闭。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            if (l1Mb == 0 && strategy == "WriteOnly" && l2ReadRatio >= 100)
            {
                MessageBox.Show("纯 L2 仅写模式请将「L2 读写空间分配」设为包含写缓存（如 0% 读 / 100% 写 或 70% 读 / 30% 写）。", "校验失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }

            Dictionary<string, object> targetObj;
            if (_editing != null)
            {
                targetObj = _editing.target;
            }
            else
            {
                var btype = (CmbBackendType.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "WindowsVolume";
                if (btype == "DirectoryProxy")
                {
                    var mp = (CmbMountPoint.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "X:";
                    targetObj = new Dictionary<string, object>
                    {
                        ["DirectoryProxy"] = new Dictionary<string, object>
                        {
                            ["source_dir"] = TxtTargetPath.Text.Trim(),
                            ["mount_point"] = mp
                        }
                    };
                }
                else if (btype == "WindowsVolume")
                {
                    var selectedVolItem = CmbVolumePicker.SelectedItem as ComboBoxItem;
                    if (selectedVolItem == null || !selectedVolItem.IsEnabled)
                    {
                        MessageBox.Show("请选择一个非系统盘的本地硬盘分区（如机械硬盘数据/游戏盘）。", "无法接管该分区", MessageBoxButton.OK, MessageBoxImage.Warning);
                        return;
                    }
                    var volLetter = selectedVolItem.Tag?.ToString() ?? "F:";
                    targetObj = new Dictionary<string, object>
                    {
                        ["WindowsVolume"] = new Dictionary<string, object>
                        {
                            ["volume_letter"] = volLetter
                        }
                    };
                }
                else
                {
                    targetObj = new Dictionary<string, object>
                    {
                        ["FileImage"] = new Dictionary<string, object>
                        {
                            ["path"] = TxtTargetPath.Text.Trim(),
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
                l1_read_ratio_percent = _editing?.l1_read_ratio_percent,
                l2_enabled = l2Enabled,
                l2_storage_path = l2Enabled ? chosenL2.path : null,
                l2_size_mb = l2Mb,
                l2_read_ratio_percent = l2ReadRatio,
                l2_gather_interval = (CmbGather.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "Fast",
                l2_trim_enabled = ChkL2Trim.IsChecked == true,
                defer_write = new DeferWriteConfig
                {
                    enabled = ChkDeferEnabled.IsEnabled && ChkDeferEnabled.IsChecked == true,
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
