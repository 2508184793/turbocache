using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Windows;
using System.Windows.Controls;
using TurboCache.Wpf.Models;

namespace TurboCache.Wpf.Windows
{
    public partial class TaskWizardWindow : Window
    {
        private readonly List<L2StorageVolume> _l2Volumes;
        private readonly CacheTaskConfig _editing;
        public CacheTaskConfig ResultConfig { get; private set; }

        public TaskWizardWindow(SystemInfo sysInfo, List<L2StorageVolume> l2Volumes, CacheTaskConfig editing)
        {
            InitializeComponent();
            _l2Volumes = l2Volumes ?? new List<L2StorageVolume>();
            _editing = editing;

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
                TxtTargetPath.IsEnabled = false;
            }
            else
            {
                TxtName.Text = $"高速缓存任务 #{DateTime.Now:HHmm}";
                TxtTargetPath.Text = Path.Combine(
                    Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                    "TurboCache", $"volume_{DateTime.Now:HHmmss}.img");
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
                var btype = (CmbBackendType.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "FileImage";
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
                    targetObj = new Dictionary<string, object>
                    {
                        ["WindowsVolume"] = new Dictionary<string, object>
                        {
                            ["volume_letter"] = TxtTargetPath.Text.Trim()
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
