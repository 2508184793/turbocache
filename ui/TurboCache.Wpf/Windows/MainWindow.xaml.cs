using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Drawing.Drawing2D;
using System.Linq;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Media;
using System.Windows.Threading;
using TurboCache.Wpf.Models;
using TurboCache.Wpf.Services;
using Drawing = System.Drawing;
using Forms = System.Windows.Forms;

namespace TurboCache.Wpf.Windows
{
    public partial class MainWindow : Window
    {
        private readonly ApiClient _api = new ApiClient();
        private readonly DispatcherTimer _timer = new DispatcherTimer();
        private List<TaskSummary> _tasks = new List<TaskSummary>();
        private SystemInfo _sysInfo;
        private string _selectedTaskId;
        private bool _refreshing;

        private Forms.NotifyIcon _trayIcon;
        private bool _forceExit;
        private bool _trayHintShown;

        public MainWindow()
        {
            InitializeComponent();
            InitTrayIcon();
            Loaded += MainWindow_Loaded;
            Closing += MainWindow_Closing;
            _timer.Interval = TimeSpan.FromSeconds(1);
            _timer.Tick += async (_, __) => await RefreshAllAsync();
        }

        private void InitTrayIcon()
        {
            var menu = new Forms.ContextMenuStrip();
            var itemOpen = new Forms.ToolStripMenuItem("显示 TurboCache 主窗口");
            itemOpen.Font = new Drawing.Font(itemOpen.Font, Drawing.FontStyle.Bold);
            itemOpen.Click += (_, __) => Dispatcher.Invoke(RestoreFromTray);

            var itemFlush = new Forms.ToolStripMenuItem("立即全部刷盘 (Flush)");
            itemFlush.Click += async (_, __) =>
            {
                foreach (var t in _tasks.ToList())
                {
                    try { await _api.TaskActionAsync(t.config.id, "flush"); } catch { }
                }
                _trayIcon?.ShowBalloonTip(1500, "TurboCache", "已将所有缓存任务脏数据安全刷回磁盘。", Forms.ToolTipIcon.Info);
            };

            var itemExit = new Forms.ToolStripMenuItem("退出 TurboCache（安全刷盘）");
            itemExit.Click += async (_, __) => await ExitApplicationSafelyAsync();

            menu.Items.Add(itemOpen);
            menu.Items.Add(itemFlush);
            menu.Items.Add(new Forms.ToolStripSeparator());
            menu.Items.Add(itemExit);

            _trayIcon = new Forms.NotifyIcon
            {
                Text = "TurboCache — 硬盘缓存加速运行中",
                Icon = CreateAppTrayIcon(),
                ContextMenuStrip = menu,
                Visible = true
            };
            _trayIcon.DoubleClick += (_, __) => Dispatcher.Invoke(RestoreFromTray);
        }

        private static Drawing.Icon CreateAppTrayIcon()
        {
            try
            {
                var asm = System.Reflection.Assembly.GetExecutingAssembly();
                using (var s = asm.GetManifestResourceStream("app.ico"))
                {
                    if (s != null) return new Drawing.Icon(s, new Drawing.Size(32, 32));
                }
            }
            catch { }

            using (var bmp = new Drawing.Bitmap(32, 32))
            using (var g = Drawing.Graphics.FromImage(bmp))
            {
                g.SmoothingMode = SmoothingMode.AntiAlias;
                g.Clear(Drawing.Color.Transparent);
                using (var bg = new Drawing.SolidBrush(Drawing.Color.FromArgb(15, 108, 189)))
                {
                    g.FillEllipse(bg, 2, 2, 28, 28);
                }
                return Drawing.Icon.FromHandle(bmp.GetHicon());
            }
        }

        public void RestoreFromTray()
        {
            Show();
            if (WindowState == WindowState.Minimized)
            {
                WindowState = WindowState.Normal;
            }
            Activate();
            Topmost = true;
            Topmost = false;
            Focus();
        }

        private void MainWindow_Closing(object sender, CancelEventArgs e)
        {
            if (!_forceExit)
            {
                e.Cancel = true;
                Hide();
                if (!_trayHintShown)
                {
                    _trayHintShown = true;
                    _trayIcon?.ShowBalloonTip(
                        2000,
                        "TurboCache 已最小化到系统托盘",
                        "后台硬盘缓存加速仍在运行，双击右下角托盘图标可随时打开主界面，右键可彻底退出。",
                        Forms.ToolTipIcon.Info);
                }
            }
        }

        private async Task ExitApplicationSafelyAsync()
        {
            _forceExit = true;
            _timer.Stop();
            await _api.ShutdownServiceAsync();
            if (_trayIcon != null)
            {
                _trayIcon.Visible = false;
                _trayIcon.Dispose();
                _trayIcon = null;
            }
            Dispatcher.Invoke(() => Application.Current.Shutdown());
        }

        private async void MainWindow_Loaded(object sender, RoutedEventArgs e)
        {
            TxtStatus.Text = "正在启动并连接 TurboCache Rust 核心服务...";
            bool ok = await _api.EnsureServiceRunningAsync();
            if (!ok)
            {
                TxtStatus.Text = "未检测到后台服务，请先运行 turbocache-service.exe";
                MessageBox.Show(
                    "无法连接到 TurboCache 后台服务 (127.0.0.1:17890)。\n请先运行 scripts/run-app.ps1 或手动启动 turbocache-service.exe。",
                    "服务未启动", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            TxtStatus.Text = "已连接到 TurboCache 核心引擎，正在实时监控";
            await RefreshAllAsync();
            _timer.Start();
        }

        private async Task RefreshAllAsync()
        {
            if (_refreshing) return;
            _refreshing = true;
            try
            {
                _sysInfo = await _api.GetSystemInfoAsync();
                _tasks = await _api.GetTasksAsync();
                UpdateSystemUi();
                UpdateTaskListUi();
                UpdateDetailUi();
            }
            catch (Exception ex)
            {
                TxtStatus.Text = $"通信异常: {ex.Message}";
            }
            finally
            {
                _refreshing = false;
            }
        }

        private void UpdateSystemUi()
        {
            if (_sysInfo == null) return;
            double totalGb = _sysInfo.total_ram_bytes / 1073741824.0;
            double availGb = _sysInfo.available_ram_bytes / 1073741824.0;
            TxtRamSummary.Text = $"物理内存: 总计 {totalGb:F1} GB | 可用 {availGb:F1} GB ({_sysInfo.ram_load_percent}%)";
            BarRam.Value = _sysInfo.ram_load_percent;
            TxtCpuSummary.Text = $"CPU 占用: {_sysInfo.cpu_busy_percent:F1}% | 状态: {(_sysInfo.system_idle ? "空闲 (适合刷盘/L2收集)" : "繁忙")}";

            if (_sysInfo.winfsp_installed)
            {
                BadgeWinFsp.Background = new SolidColorBrush(Color.FromRgb(230, 244, 234));
                TxtWinFspBadge.Text = "WinFsp: 已就绪";
                TxtWinFspBadge.Foreground = new SolidColorBrush(Color.FromRgb(16, 137, 62));
            }
            else
            {
                BadgeWinFsp.Background = new SolidColorBrush(Color.FromRgb(254, 243, 199));
                TxtWinFspBadge.Text = "WinFsp: 未安装";
                TxtWinFspBadge.Foreground = new SolidColorBrush(Color.FromRgb(180, 83, 9));
            }

            if (_sysInfo.kernel_driver_loaded)
            {
                BadgeKernel.Background = new SolidColorBrush(Color.FromRgb(230, 244, 234));
                TxtKernelBadge.Text = "内核驱动: 已加载";
                TxtKernelBadge.Foreground = new SolidColorBrush(Color.FromRgb(16, 137, 62));
            }
            else
            {
                BadgeKernel.Background = new SolidColorBrush(Color.FromRgb(238, 242, 247));
                TxtKernelBadge.Text = "内核驱动: 未加载(用户态模式)";
                TxtKernelBadge.Foreground = new SolidColorBrush(Color.FromRgb(74, 85, 104));
            }

            LstVolumes.ItemsSource = _sysInfo.volumes;
        }

        private void UpdateTaskListUi()
        {
            if (string.IsNullOrEmpty(_selectedTaskId) && _tasks.Count > 0)
            {
                _selectedTaskId = _tasks[0].config.id;
            }
            LstTasks.ItemsSource = null;
            LstTasks.ItemsSource = _tasks;
            var sel = _tasks.FirstOrDefault(t => t.config.id == _selectedTaskId);
            if (sel != null)
            {
                LstTasks.SelectedItem = sel;
            }
        }

        private TaskSummary CurrentTask => _tasks.FirstOrDefault(t => t.config.id == _selectedTaskId);

        private void UpdateDetailUi()
        {
            var t = CurrentTask;
            bool hasTask = t != null;
            bool cacheAvailable = hasTask && !t.IsWholeVolume;
            BtnEditTask.IsEnabled = hasTask;
            BtnPauseResume.IsEnabled = hasTask;
            BtnFlush.IsEnabled = cacheAvailable;
            BtnClear.IsEnabled = cacheAvailable || t?.native_volume_active == true;
            BtnReset.IsEnabled = cacheAvailable;
            BtnDelete.IsEnabled = hasTask;
            BtnWorkload.IsEnabled = t?.IsImageTask == true;

            if (!hasTask)
            {
                BtnOpenDrive.Visibility = Visibility.Collapsed;
                TxtSelectedTaskHeader.Text = "尚未创建缓存任务 — 点击左上角「+ 新建缓存任务」添加加速目标";
                KpiHitRate.Text = "0.00%";
                KpiHitSub.Text = "L1: 0.0 MB | L2: 0.0 MB";
                KpiL1Usage.Text = "0.0 / 0.0 MB";
                KpiDirtySub.Text = "延迟写脏数据: 0.00 MB";
                KpiL2Usage.Text = "0.0 / 0.0 MB";
                KpiL2Sub.Text = "待收集队列: 0 块";
                KpiWriteReduce.Text = "0.00%";
                KpiWriteSub.Text = "重复写修剪: 0.00 MB";
                LiveChart.SetSamples(null);
                GridStats.ItemsSource = null;
                return;
            }

            var m = t.metrics;
            var c = t.config;
            BtnPauseResume.Content = m.paused ? "恢复缓存"
                : (t.IsWholeVolume && !t.native_volume_active ? "重试接管" : "暂停缓存");
            if (!t.IsWholeVolume && !string.IsNullOrEmpty(t.mounted_drive))
            {
                BtnOpenDrive.Content = $"打开 {t.mounted_drive} 加速盘";
                BtnOpenDrive.Visibility = Visibility.Visible;
            }
            else
            {
                BtnOpenDrive.Visibility = Visibility.Collapsed;
            }
            TxtSelectedTaskHeader.Text = $"实时趋势 — {c.name} [{t.backend_mode}]";

            KpiHitRate.Text = $"{m.cache_hit_rate_percent:F2}%";
            KpiHitSub.Text = $"L1: {FmtMbNum(m.l1_read_bytes)} MB | L2: {FmtMbNum(m.l2_read_bytes)} MB";

            KpiL1Usage.Text = m.l1_capacity_bytes == 0 ? "已关闭" : $"{FmtMbNum(m.l1_used_bytes)} / {FmtMbNum(m.l1_capacity_bytes)} MB";
            KpiDirtySub.Text = $"延迟写脏数据: {FmtMb(m.l1_dirty_bytes)} ({m.l1_dirty_blocks} 块)";

            KpiL2Usage.Text = t.IsWholeVolume && !t.native_volume_active ? "未运行"
                : (m.l2_capacity_bytes == 0 ? "已关闭" : $"{FmtMbNum(m.l2_used_bytes)} / {FmtMbNum(m.l2_capacity_bytes)} MB");
            KpiL2Sub.Text = t.IsWholeVolume
                ? (t.native_volume_active ? "从原盘符读取 · 写入直通"
                    : (c.l2_enabled ? $"已配置 {c.l2_size_mb} MB" : "需要配置 L2 存储"))
                : $"Gather 待收集: {m.l2_pending_gather_blocks} 块 | 间隔: {c.l2_gather_interval}";

            KpiWriteReduce.Text = $"{m.write_reduction_percent:F2}%";
            KpiWriteSub.Text = $"重复写修剪: {FmtMb(m.trimmed_write_bytes)}";

            LiveChart.SetSamples(t.history);

            var rows = new List<StatRow>
            {
                new StatRow { MetricName = "任务状态 / 策略", MetricValue = $"{t.StatusBadge} | {c.strategy}", Description = t.IsWholeVolume
                    ? t.backend_mode : "文件夹任务通过加速盘访问" },
                new StatRow { MetricName = "块大小 (Block Size)", MetricValue = c.block_size, Description = "4KB ~ 512KB 可配置缓存粒度" },
                new StatRow { MetricName = "总读取 (Total Read)", MetricValue = $"{FmtMb(m.total_read_bytes)} ({m.read_ops} ops)", Description = "应用层发出的全部读取请求" },
                new StatRow { MetricName = "缓存命中读取 (Cached Read)", MetricValue = $"{FmtMb(m.cached_read_bytes)} ({m.cache_hit_rate_percent:F2}%)", Description = "由 L1 内存或 L2 SSD 直接返回的读取量" },
                new StatRow { MetricName = "L1 内存读取 / L2 SSD 读取", MetricValue = $"{FmtMb(m.l1_read_bytes)} / {FmtMb(m.l2_read_bytes)}", Description = "一级物理内存与二级持久化 SSD 分层命中统计" },
                new StatRow { MetricName = "总写入 (Total Write)", MetricValue = $"{FmtMb(m.total_write_bytes)} ({m.write_ops} ops)", Description = "应用层发出的全部写入请求" },
                new StatRow { MetricName = "延迟写入量 (Deferred Write)", MetricValue = FmtMb(m.deferred_write_bytes), Description = $"模式: {c.defer_write?.mode} | 延迟: {c.defer_write?.latency_secs}s | 开启: {c.defer_write?.enabled}" },
                new StatRow { MetricName = "实际落盘写入 (Normal / Urgent)", MetricValue = $"{FmtMb(m.normal_flushed_bytes)} / {FmtMb(m.urgent_flushed_bytes)}", Description = "正常异步顺序聚合刷盘 vs 缓存满紧急刷盘" },
                new StatRow { MetricName = "合并修剪写入 (Trimmed Write)", MetricValue = $"{FmtMb(m.trimmed_write_bytes)} ({m.write_reduction_percent:F2}%)", Description = "延迟写窗口内重复覆盖同一块减少的物理写入量" },
                new StatRow { MetricName = "L2 累计写入量", MetricValue = FmtMb(m.l2_written_bytes), Description = $"L2 TRIM: {(c.l2_trim_enabled ? "启用" : "关闭")} | 收集间隔: {c.l2_gather_interval}" },
                new StatRow { MetricName = "预取热块 / TRIM 回收块", MetricValue = $"{m.prefetched_blocks} 块 / {m.trim_discarded_blocks} 块", Description = $"开机预取: {(c.prefetch?.prefetch_last_cache == true ? "启用" : "关闭")} | 锁定热块: {(c.prefetch?.lock_cache_content == true ? "启用" : "关闭")}" },
            };
            GridStats.ItemsSource = rows;
        }

        private void LstTasks_SelectionChanged(object sender, System.Windows.Controls.SelectionChangedEventArgs e)
        {
            if (LstTasks.SelectedItem is TaskSummary ts && ts.config != null)
            {
                _selectedTaskId = ts.config.id;
                UpdateDetailUi();
            }
        }

        private async void BtnNewTask_Click(object sender, RoutedEventArgs e)
        {
            try
            {
                var l2s = await _api.GetL2StoragesAsync();
                var win = new TaskWizardWindow(_api, _sysInfo, l2s, null) { Owner = this };
                if (win.ShowDialog() == true && win.ResultConfig != null)
                {
                    var created = await _api.CreateTaskAsync(win.ResultConfig);
                    _selectedTaskId = created.config.id;
                    TxtStatus.Text = created.IsWholeVolume
                        ? created.backend_mode
                        : $"已创建缓存任务: {created.config.name}";
                    await RefreshAllAsync();
                }
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "创建任务失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private async void BtnEditTask_Click(object sender, RoutedEventArgs e)
        {
            var editing = CurrentTask?.config;
            if (editing == null) return;
            try
            {
                var l2s = await _api.GetL2StoragesAsync();
                var win = new TaskWizardWindow(_api, _sysInfo, l2s, editing) { Owner = this };
                if (win.ShowDialog() == true && win.ResultConfig != null)
                {
                    await _api.UpdateTaskAsync(editing.id, win.ResultConfig);
                    TxtStatus.Text = $"已更新任务配置: {win.ResultConfig.name}";
                    await RefreshAllAsync();
                }
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "更新失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private async void BtnPauseResume_Click(object sender, RoutedEventArgs e)
        {
            var task = CurrentTask;
            if (task == null) return;
            bool pause = task.IsWholeVolume ? task.native_volume_active : !task.metrics.paused;
            try
            {
                await _api.TaskActionAsync(task.config.id, pause ? "pause" : "resume");
                TxtStatus.Text = task.IsWholeVolume
                    ? (pause ? "已暂停原盘 L2" : "原盘 L2 已接管")
                    : (pause ? "已安全刷盘并暂停缓存" : "已恢复缓存加速");
                await RefreshAllAsync();
            }
            catch (Exception ex)
            {
                if (task.IsWholeVolume) await RefreshAllAsync();
                MessageBox.Show(ex.Message, "操作失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private async void BtnFlush_Click(object sender, RoutedEventArgs e)
        {
            if (CurrentTask == null) return;
            try
            {
                await _api.TaskActionAsync(CurrentTask.config.id, "flush");
                TxtStatus.Text = "已将所有延迟写入脏数据安全刷回磁盘";
                await RefreshAllAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "刷盘失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private async void BtnClear_Click(object sender, RoutedEventArgs e)
        {
            if (CurrentTask == null) return;
            try
            {
                await _api.TaskActionAsync(CurrentTask.config.id, "clear");
                TxtStatus.Text = "已刷盘并清空任务缓存内容";
                await RefreshAllAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "清空失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private async void BtnReset_Click(object sender, RoutedEventArgs e)
        {
            if (CurrentTask == null) return;
            try
            {
                await _api.TaskActionAsync(CurrentTask.config.id, "reset");
                TxtStatus.Text = "已重置统计计数";
                await RefreshAllAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "重置失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private async void BtnDelete_Click(object sender, RoutedEventArgs e)
        {
            if (CurrentTask == null) return;
            if (MessageBox.Show($"确定安全刷盘并删除任务「{CurrentTask.config.name}」？", "确认删除",
                MessageBoxButton.YesNo, MessageBoxImage.Question) != MessageBoxResult.Yes) return;

            try
            {
                await _api.DeleteTaskAsync(CurrentTask.config.id);
                _selectedTaskId = null;
                TxtStatus.Text = "已删除缓存任务";
                await RefreshAllAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "删除失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private void BtnL2Mgr_Click(object sender, RoutedEventArgs e)
        {
            var win = new L2ManagerWindow(_api) { Owner = this };
            win.ShowDialog();
        }

        private void BtnOpenDrive_Click(object sender, RoutedEventArgs e)
        {
            var drv = CurrentTask?.mounted_drive;
            if (string.IsNullOrEmpty(drv)) return;
            try
            {
                System.Diagnostics.Process.Start("explorer.exe", drv.EndsWith("\\") ? drv : drv + "\\");
            }
            catch (Exception ex)
            {
                MessageBox.Show(this, ex.Message, "打开加速盘失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private void BtnBenchmark_Click(object sender, RoutedEventArgs e)
        {
            var win = new BenchmarkWindow(_api) { Owner = this };
            win.ShowDialog();
        }

        private async void BtnWorkload_Click(object sender, RoutedEventArgs e)
        {
            if (CurrentTask == null) return;
            BtnWorkload.IsEnabled = false;
            TxtStatus.Text = "正在施加 1200 次热点+随机混合读写负载...";
            try
            {
                await _api.SimulateWorkloadAsync(CurrentTask.config.id, 1200);
                TxtStatus.Text = "演示负载完成，请观察上方命中率、脏数据与实时吞吐曲线";
                await RefreshAllAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "负载执行失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                BtnWorkload.IsEnabled = true;
            }
        }

        private static string FmtMb(long bytes) => $"{bytes / 1048576.0:F2} MB";
        private static string FmtMbNum(long bytes) => $"{bytes / 1048576.0:F1}";
    }
}
