using System;
using System.Collections.Generic;
using System.IO;
using System.Windows;
using System.Windows.Controls;
using TurboCache.Wpf.Models;
using Forms = System.Windows.Forms;

namespace TurboCache.Wpf.Windows
{
    public partial class TaskWizardWindow : Window
    {
        private readonly List<L2StorageVolume> _l2Volumes;
        private readonly CacheTaskConfig _editing;
        private readonly bool _initialized;
        public CacheTaskConfig ResultConfig { get; private set; }

        public TaskWizardWindow(SystemInfo sysInfo, List<L2StorageVolume> l2Volumes, CacheTaskConfig editing)
        {
            InitializeComponent();
            _l2Volumes = l2Volumes ?? new List<L2StorageVolume>();
            _editing = editing;

            // 填充本机 Windows 逻辑卷列表（整盘点选）
            if (sysInfo?.volumes != null && sysInfo.volumes.Count > 0)
            {
                foreach (var vol in sysInfo.volumes)
                {
                    CmbVolumePicker.Items.Add(new ComboBoxItem
                    {
                        Content = vol.DisplayLabel,
                        Tag = vol.letter
                    });
                }
                CmbVolumePicker.SelectedIndex = CmbVolumePicker.Items.Count > 1 ? 1 : 0; // 默认选非系统盘如 D:
            }
            else
            {
                CmbVolumePicker.Items.Add(new ComboBoxItem { Content = "D: (本地硬盘)", Tag = "D:" });
                CmbVolumePicker.SelectedIndex = 0;
            }

            foreach (var v in _l2Volumes)
            {
                CmbL2Volume.Items.Add(new ComboBoxItem
                {
                    Content = $"{v.name} ({v.size_mb} MB) - {v.path}",
                    Tag = v
                });
            }
            if (CmbL2Volume.Items.Count > 0) CmbL2Volume.SelectedIndex = 0;

            if (_editing != null)
            {
                Title = $"编辑缓存任务 — {_editing.name}";
                TxtName.Text = _editing.name;
                TxtL1Mb.Text = _editing.l1_size_mb.ToString();
                SelectByTag(CmbBlockSize, _editing.block_size);
                SelectByTag(CmbStrategy, _editing.strategy);
                ChkL2Enabled.IsChecked = _editing.l2_enabled;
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
            UpdateTargetUiByMode();
        }

        private void CmbBackendType_SelectionChanged(object sender, SelectionChangedEventArgs e)
        {
            if (!_initialized) return;
            UpdateTargetUiByMode();
        }

        private void UpdateTargetUiByMode()
        {
            var btype = (CmbBackendType.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "WindowsVolume";
            if (btype == "WindowsVolume")
            {
                LblTarget.Text = "选择硬盘分区：";
                CmbVolumePicker.Visibility = Visibility.Visible;
                PanelPathPicker.Visibility = Visibility.Collapsed;
                TxtTargetHint.Text = "点选整块本地硬盘分区（如 D:）。当前用户态下自动启用安全仿真代理；后续安装 kernel-driver 驱动后自动接管物理卷。";
            }
            else if (btype == "DirectoryProxy")
            {
                LblTarget.Text = "选择文件夹：";
                CmbVolumePicker.Visibility = Visibility.Collapsed;
                PanelPathPicker.Visibility = Visibility.Visible;
                BtnBrowseTarget.Content = "选择文件夹...";
                if (string.IsNullOrWhiteSpace(TxtTargetPath.Text) || TxtTargetPath.Text.EndsWith(".img", StringComparison.OrdinalIgnoreCase))
                {
                    TxtTargetPath.Text = @"D:\";
                }
                TxtTargetHint.Text = "点击右侧「选择文件夹...」挑选任意目录（例如游戏或素材目录），配合 WinFsp 可映射为独立加速盘符。";
            }
            else
            {
                LblTarget.Text = "块镜像文件：";
                CmbVolumePicker.Visibility = Visibility.Collapsed;
                PanelPathPicker.Visibility = Visibility.Visible;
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
                using (var dlg = new Forms.FolderBrowserDialog())
                {
                    dlg.Description = "选择要进行缓存加速的目标文件夹";
                    if (Directory.Exists(TxtTargetPath.Text))
                        dlg.SelectedPath = TxtTargetPath.Text;
                    if (dlg.ShowDialog() == Forms.DialogResult.OK)
                    {
                        TxtTargetPath.Text = dlg.SelectedPath;
                    }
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
            L2StorageVolume chosenL2 = (CmbL2Volume.SelectedItem as ComboBoxItem)?.Tag as L2StorageVolume;
            if (l2Enabled && chosenL2 == null)
            {
                MessageBox.Show("请先在“L2 存储管理”创建一个 L2 二级缓存卷，或取消勾选启用 L2。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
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
                    targetObj = new Dictionary<string, object>
                    {
                        ["DirectoryProxy"] = new Dictionary<string, object>
                        {
                            ["source_dir"] = TxtTargetPath.Text.Trim(),
                            ["mount_point"] = "X:"
                        }
                    };
                }
                else if (btype == "WindowsVolume")
                {
                    var volLetter = (CmbVolumePicker.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "D:";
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
                            ["simulated_hdd_latency_us"] = 200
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
                strategy = (CmbStrategy.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "ReadWrite",
                l1_size_mb = l1Mb,
                l1_read_ratio_percent = null,
                l2_enabled = l2Enabled,
                l2_storage_path = l2Enabled ? chosenL2.path : null,
                l2_size_mb = l2Enabled ? chosenL2.size_mb : 0,
                l2_read_ratio_percent = 100,
                l2_gather_interval = (CmbGather.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "Fast",
                l2_trim_enabled = ChkL2Trim.IsChecked == true,
                defer_write = new DeferWriteConfig
                {
                    enabled = ChkDeferEnabled.IsChecked == true,
                    latency_secs = latency,
                    mode = (CmbDeferMode.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "Intelligent",
                    ignore_busy = ChkIgnoreBusy.IsChecked == true,
                    free_cache_on_written = ChkFreeOnWritten.IsChecked == true,
                    flush_on_sleep = ChkFlushSleep.IsChecked == true,
                    skip_flush_on_shutdown = false
                },
                prefetch = new PrefetchConfig
                {
                    prefetch_last_cache = ChkPrefetch.IsChecked == true,
                    lock_cache_content = ChkLockCache.IsChecked == true,
                    snapshot_path = _editing?.prefetch?.snapshot_path
                }
            };

            DialogResult = true;
        }
    }
}
