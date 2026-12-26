using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Drawing.Drawing2D;
using System.Linq;
using System.Runtime.InteropServices;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Interop;
using System.Windows.Media;
using System.Windows.Media.Media3D;
using System.Windows.Threading;
using Microsoft.Win32;
using TurboCache.Wpf.Models;
using TurboCache.Wpf.Services;
using Drawing = System.Drawing;
using Forms = System.Windows.Forms;

namespace TurboCache.Wpf.Windows
{
    // Keep list containers stable without mutating snapshots used by ongoing commands.
    internal sealed class TaskListRow : INotifyPropertyChanged
    {
        public event PropertyChangedEventHandler PropertyChanged;
        public string Id { get; }
        public TaskListRow(TaskSummary task) { Id = task.config.id; Update(task); }

        private void Set<T>(ref T field, T value, string name)
        {
            if (EqualityComparer<T>.Default.Equals(field, value)) return;
            field = value;
            PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(name));
        }

        private string _StatusBadge;
        public string StatusBadge => _StatusBadge;
        private string _StatusBadgeBg;
        public string StatusBadgeBg => _StatusBadgeBg;
        private string _StatusBadgeFg;
        public string StatusBadgeFg => _StatusBadgeFg;
        private string _TitleText;
        public string TitleText => _TitleText;
        private bool _UsesL2;
        public bool UsesL2 => _UsesL2;
        private string _L2Mode;
        public string L2Mode => _L2Mode;
        private string _L2ListText;
        public string L2ListText => _L2ListText;
        private string _CacheAccessBadge;
        public string CacheAccessBadge => _CacheAccessBadge;
        private string _SubText;
        public string SubText => _SubText;

        public void Update(TaskSummary task)
        {
            Set(ref _StatusBadge, task.StatusBadge, nameof(StatusBadge));
            Set(ref _StatusBadgeBg, task.StatusBadgeBg, nameof(StatusBadgeBg));
            Set(ref _StatusBadgeFg, task.StatusBadgeFg, nameof(StatusBadgeFg));
            Set(ref _TitleText, task.TitleText, nameof(TitleText));
            Set(ref _UsesL2, task.UsesL2, nameof(UsesL2));
            Set(ref _L2Mode, task.L2Mode, nameof(L2Mode));
            Set(ref _L2ListText, task.L2ListText, nameof(L2ListText));
            Set(ref _CacheAccessBadge, task.CacheAccessBadge, nameof(CacheAccessBadge));
            Set(ref _SubText, task.SubText, nameof(SubText));
        }
    }

    public partial class MainWindow : Window
    {
        [DllImport("user32.dll", SetLastError = true)]
        private static extern bool DestroyIcon(IntPtr hIcon);

        private const int WM_DEVICECHANGE = 0x0219;
        private const int DBT_DEVNODES_CHANGED = 0x0007;
        private const int DBT_DEVICEARRIVAL = 0x8000;
        private const int DBT_DEVICEREMOVECOMPLETE = 0x8004;

        private readonly ApiClient _api = new ApiClient();
        private readonly DispatcherTimer _timer = new DispatcherTimer();
        private readonly DispatcherTimer _deviceDebounce = new DispatcherTimer();
        private readonly Dictionary<string, long> _seenDeviceEventSeq = new Dictionary<string, long>();
        private List<TaskSummary> _tasks = new List<TaskSummary>();
        private List<L2StorageVolume> _sharedL2Pools = new List<L2StorageVolume>();
        private SystemInfo _sysInfo;
        private string _selectedTaskId;
        private string _deviceActionTaskId;
        private string _deviceActionMessage;
        private bool _refreshing;
        private bool ChartVisible => IsVisible && WindowState != WindowState.Minimized;
        private bool _engineReady;
        private bool _exiting;
        private bool _actionBusy;
        private bool _trayFlushing;
        private bool _writeInfoExpanded;

        private Forms.NotifyIcon _trayIcon;
        private Forms.MenuItem _itemAutoStart;
        private bool _forceExit;
        private bool _trayHintShown;

        public MainWindow()
        {
            InitializeComponent();
            LoadUiPrefs();
            ApplyWriteInfoExpandedState();
            ChartRange.SelectionChanged += async (_, __) =>
            {
                UpdateLiveChart(CurrentTask);
                if (ChartSeconds > 60) await RefreshAllAsync();
            };
            UpdateVersionFooter();
            InitTrayIcon();
            SystemEvents.PowerModeChanged += OnPowerModeChanged;
            Loaded += MainWindow_Loaded;
            Closing += MainWindow_Closing;
            _timer.Interval = TimeSpan.FromSeconds(1);
            _timer.Tick += async (_, __) => await RefreshAllAsync();
            IsVisibleChanged += async (_, __) =>
            {
                if (_timer.IsEnabled && ChartVisible) await RefreshAllAsync();
            };
            StateChanged += async (_, __) =>
            {
                if (_timer.IsEnabled && ChartVisible) await RefreshAllAsync();
            };
            _deviceDebounce.Interval = TimeSpan.FromMilliseconds(250);
            _deviceDebounce.Tick += async (_, __) =>
            {
                _deviceDebounce.Stop();
                if (_exiting) return;
                try { await _api.CheckDevicesAsync(); } catch { }
                await RefreshAllAsync();
            };
        }

        protected override void OnSourceInitialized(EventArgs e)
        {
            base.OnSourceInitialized(e);
            if (PresentationSource.FromVisual(this) is HwndSource source)
            {
                source.AddHook(WndProc);
            }
        }

        private IntPtr WndProc(IntPtr hwnd, int msg, IntPtr wParam, IntPtr lParam, ref bool handled)
        {
            if (msg == WM_DEVICECHANGE && !_exiting)
            {
                int evt = unchecked((int)wParam.ToInt64());
                if (evt == DBT_DEVICEARRIVAL
                    || evt == DBT_DEVICEREMOVECOMPLETE
                    || evt == DBT_DEVNODES_CHANGED)
                {
                    _deviceDebounce.Stop();
                    _deviceDebounce.Start();
                }
            }
            return IntPtr.Zero;
        }

        private void OnPowerModeChanged(object sender, PowerModeChangedEventArgs e)
        {
            if (e.Mode == PowerModes.Suspend)
            {
                try
                {
                    // 系统即将进入睡眠/休眠：在线程池上触发睡眠刷盘并限时等待，避免 UI SynchronizationContext 死锁
                    Task.Run(() => _api.FlushAllAsync(sleepOnly: true)).Wait(TimeSpan.FromSeconds(15));
                }
                catch { }
            }
        }

        private void UpdateVersionFooter()
        {
            try
            {
                var asm = System.Reflection.Assembly.GetExecutingAssembly();
                var ver = asm.GetName().Version;
                string verStr = ver != null ? $"v{ver.Major}.{ver.Minor}.{ver.Build}" : "v0.2.0";
                string buildTag = "";
                try
                {
                    var exePath = System.Diagnostics.Process.GetCurrentProcess().MainModule?.FileName;
                    if (!string.IsNullOrEmpty(exePath) && System.IO.File.Exists(exePath))
                    {
                        var dt = System.IO.File.GetLastWriteTime(exePath);
                        buildTag = $" ({dt:MM-dd HH:mm})";
                    }
                }
                catch { }
                TxtVersionFooter.Text = $"TurboCache {verStr}{buildTag}  |  引擎 127.0.0.1:17890";
            }
            catch { }
        }

        private void InitTrayIcon()
        {
            // NotifyIcon's native menu uses the shell cursor's screen coordinates.
            var menu = new Forms.ContextMenu();
            var itemOpen = new Forms.MenuItem("显示 TurboCache 主窗口") { DefaultItem = true };
            itemOpen.Click += (_, __) => Dispatcher.Invoke(RestoreFromTray);

            var itemFlush = new Forms.MenuItem("立即全部刷盘 (Flush)");
            itemFlush.Click += async (_, __) =>
            {
                if (_trayFlushing || _exiting) return;
                _trayFlushing = true;
                try
                {
                    await _api.FlushAllAsync(sleepOnly: false);
                    _trayIcon?.ShowBalloonTip(1500, "TurboCache", "已将所有缓存任务脏数据安全刷回磁盘。", Forms.ToolTipIcon.Info);
                }
                catch (Exception ex)
                {
                    _trayIcon?.ShowBalloonTip(2500, "TurboCache 刷盘告警", ex.Message, Forms.ToolTipIcon.Warning);
                }
                finally
                {
                    _trayFlushing = false;
                }
            };

            _itemAutoStart = new Forms.MenuItem("开机自动启动（免 UAC 弹窗）")
            {
                Checked = false
            };
            _itemAutoStart.Click += async (_, __) => await ToggleAutoStartAsync();

            var itemLogs = new Forms.MenuItem("打开诊断日志 (service.log)");
            itemLogs.Click += (_, __) =>
            {
                try
                {
                    var logPath = System.IO.Path.Combine(
                        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                        "TurboCache", "service.log");
                    if (System.IO.File.Exists(logPath))
                    {
                        System.Diagnostics.Process.Start("notepad.exe", $"\"{logPath}\"");
                    }
                    else
                    {
                        MessageBox.Show($"暂无日志文件：\n{logPath}", "诊断日志", MessageBoxButton.OK, MessageBoxImage.Information);
                    }
                }
                catch (Exception ex)
                {
                    MessageBox.Show(ex.Message, "打开日志失败", MessageBoxButton.OK, MessageBoxImage.Error);
                }
            };

            var itemExit = new Forms.MenuItem("退出 TurboCache（安全刷盘）");
            itemExit.Click += async (_, __) => await ExitApplicationSafelyAsync();
            var itemExitWithoutFlush = new Forms.MenuItem("不刷盘退出…");
            itemExitWithoutFlush.Click += async (_, __) => await ExitApplicationWithoutSourceFlushAsync();

            var itemUpdate = new Forms.MenuItem("检查更新…");
            itemUpdate.Click += (_, __) => Dispatcher.InvokeAsync(() =>
            {
                RestoreFromTray();
                CheckUpdate_Click(this, null);
            });
            menu.MenuItems.AddRange(new[]
            {
                itemOpen, itemFlush, _itemAutoStart, itemLogs, itemUpdate, new Forms.MenuItem("-"),
                itemExit, itemExitWithoutFlush
            });

            _trayIcon = new Forms.NotifyIcon
            {
                Text = "TurboCache — 硬盘缓存加速运行中",
                Icon = CreateAppTrayIcon(),
                ContextMenu = menu,
                Visible = true
            };
            _trayIcon.MouseDoubleClick += (_, e) =>
            {
                if (e.Button == Forms.MouseButtons.Left) Dispatcher.Invoke(RestoreFromTray);
            };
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
                IntPtr hIcon = bmp.GetHicon();
                try
                {
                    using (var temp = Drawing.Icon.FromHandle(hIcon))
                    {
                        return (Drawing.Icon)temp.Clone();
                    }
                }
                finally
                {
                    DestroyIcon(hIcon);
                }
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

        private async Task ToggleAutoStartAsync()
        {
            if (_actionBusy || _exiting) return;
            _actionBusy = true;
            try
            {
                bool currentlyEnabled = await Task.Run(() => AutoStartManager.IsEnabled());
                if (!ApiClient.IsCurrentProcessAdmin())
                {
                    var action = currentlyEnabled ? "取消" : "开启";
                    RestoreFromTray();
                    if (MessageBox.Show(
                        this,
                        $"{action}「开机免 UAC 弹窗自动启动」需要管理员权限写入 Windows 任务计划程序。\n\n是否立即以管理员身份重启 TurboCache？",
                        "需要管理员权限",
                        MessageBoxButton.YesNo,
                        MessageBoxImage.Question) == MessageBoxResult.Yes)
                    {
                        await RestartAsAdministratorAsync();
                    }
                    return;
                }
                try
                {
                    if (currentlyEnabled)
                    {
                        await Task.Run(() => AutoStartManager.Disable());
                        if (_itemAutoStart != null) _itemAutoStart.Checked = false;
                        TxtStatus.Text = "已关闭开机自动启动";
                        _trayIcon?.ShowBalloonTip(1500, "TurboCache", "已关闭开机自动启动。", Forms.ToolTipIcon.Info);
                    }
                    else
                    {
                        var exePath = System.Diagnostics.Process.GetCurrentProcess().MainModule?.FileName;
                        await Task.Run(() => AutoStartManager.Enable(exePath));
                        if (_itemAutoStart != null) _itemAutoStart.Checked = true;
                        TxtStatus.Text = "已开启开机自动启动（开机后免 UAC 弹窗静默驻留托盘并自动接管加速盘）";
                        _trayIcon?.ShowBalloonTip(2000, "TurboCache", "已开启开机自动启动（免 UAC 弹窗，开机静默生效）。", Forms.ToolTipIcon.Info);
                    }
                }
                catch (Exception ex)
                {
                    MessageBox.Show(ex.Message, "开机自启设置失败", MessageBoxButton.OK, MessageBoxImage.Error);
                }
            }
            finally
            {
                _actionBusy = false;
            }
        }

        private void SetTrayTooltipSafe(string text)
        {
            if (_trayIcon == null || string.IsNullOrEmpty(text)) return;
            var value = text.Length <= 63 ? text : text.Substring(0, 63);
            if (_trayIcon.Text != value) _trayIcon.Text = value;
        }

        private async void CheckUpdate_Click(object sender, RoutedEventArgs e)
        {
            if (!BtnUpdate.IsEnabled || _exiting || !IsEnabled) return;
            BtnUpdate.IsEnabled = false;
            BtnUpdate.Content = "检查中…";
            try
            {
                using (var update = await GitHubUpdate.CheckAsync())
                {
                    if (_exiting) return;
                    string versions = $"当前版本 v{GitHubUpdate.Current.ToString(3)} · GitHub 稳定版 v{update.Latest.ToString(3)}";
                    if (update.Latest <= GitHubUpdate.Current)
                    {
                        MessageBox.Show(this, versions + "\n没有可用的新版本。", "检查更新");
                        return;
                    }
                    if (MessageBox.Show(this, versions + "\n\n下载并验证新版？安装前会再次确认。", "发现新版本",
                        MessageBoxButton.YesNo, MessageBoxImage.Information) != MessageBoxResult.Yes) return;
                    BtnUpdate.Content = "下载中…";
                    await update.DownloadAsync(new Progress<int>(p => BtnUpdate.Content = $"下载 {p}%"));
                    if (_exiting) return;
                    if (_actionBusy || _trayFlushing || _deviceActionTaskId != null || !IsEnabled)
                        throw new InvalidOperationException("请等待当前操作完成并关闭其他对话框后重试。");
                    if (!IsVisible) RestoreFromTray();
                    if (MessageBox.Show(this, "新版已通过校验。请先关闭正在使用加速盘的游戏和文件。\n\n现在安全刷盘、卸载加速盘并重启 TurboCache？",
                        "安装更新", MessageBoxButton.YesNo, MessageBoxImage.Warning, MessageBoxResult.No) != MessageBoxResult.Yes) return;
                    await InstallUpdateAsync(update);
                }
            }
            catch (Exception ex)
            {
                if (!_exiting && MessageBox.Show(this, ex.GetBaseException().Message + "\n\n打开 GitHub 发布页？", "未完成更新",
                    MessageBoxButton.YesNo, MessageBoxImage.Warning, MessageBoxResult.No) == MessageBoxResult.Yes)
                {
                    try { System.Diagnostics.Process.Start(GitHubUpdate.Releases); }
                    catch { MessageBox.Show(this, GitHubUpdate.Releases); }
                }
            }
            finally
            {
                BtnUpdate.Content = "检查更新";
                BtnUpdate.IsEnabled = true;
            }
        }

        private async Task InstallUpdateAsync(GitHubUpdate update)
        {
            if (_exiting) return;
            _exiting = true;
            IsEnabled = false;
            _timer.Stop();
            _deviceDebounce.Stop();
            SystemEvents.PowerModeChanged -= OnPowerModeChanged;
            try
            {
                BtnUpdate.Content = "正在刷盘…";
                try { await _api.StopForUpdateAsync(); }
                catch (OperationCanceledException)
                {
                    throw new TimeoutException("等待引擎刷盘超时，已取消安装。请检查原盘连接和待写数据。");
                }
                BtnUpdate.Content = "正在安装…";
                try { await Task.Run(update.HandOff); }
                catch
                {
                    await _api.EnsureServiceRunningAsync();
                    throw;
                }
            }
            catch
            {
                IsEnabled = true;
                RestoreAfterExitFailure();
                throw;
            }
            _forceExit = true;
            CloseApplication();
        }

        private async Task ExitApplicationSafelyAsync()
        {
            if (_exiting) return;
            _exiting = true;
            _forceExit = true;
            _timer.Stop();
            _deviceDebounce.Stop();
            SystemEvents.PowerModeChanged -= OnPowerModeChanged;

            try
            {
                DirtySummary dirty;
                try
                {
                    dirty = await _api.GetDirtySummaryAsync(throwOnError: true);
                }
                catch
                {
                    dirty = new DirtySummary();
                }

                if (dirty.total_dirty_bytes > 0)
                {
                    double dirtyMb = dirty.total_dirty_bytes / 1048576.0;
                    TxtStatus.Text = $"正在将 {dirtyMb:F1} MiB 缓存脏数据安全刷回磁盘，请稍候...";
                    SetTrayTooltipSafe($"TurboCache — 退出前刷盘中 ({dirtyMb:F1} MiB)");
                    _trayIcon?.ShowBalloonTip(
                        2000,
                        "TurboCache 正在安全刷盘",
                        $"还有 {dirtyMb:F1} MiB 延迟写入数据待落盘，刷盘完成后将自动退出。",
                        Forms.ToolTipIcon.Info);

                    var flushTask = _api.FlushAllAsync(sleepOnly: false);
                    while (!flushTask.IsCompleted)
                    {
                        await Task.Delay(300);
                        var cur = await _api.GetDirtySummaryAsync();
                        double remMb = cur.total_dirty_bytes / 1048576.0;
                        TxtStatus.Text = $"正在安全刷盘，剩余 {remMb:F1} MiB...";
                        SetTrayTooltipSafe($"TurboCache — 退出前刷盘中 ({remMb:F1} MiB)");
                    }
                    try
                    {
                        await flushTask;
                    }
                    catch (Exception flushEx)
                    {
                        RestoreAfterExitFailure();
                        await ExitApplicationWithoutSourceFlushAsync(flushEx.Message);
                        return;
                    }
                }

                TxtStatus.Text = "正在卸载加速盘并安全关闭引擎...";
                try
                {
                    await _api.ShutdownServiceAsync();
                }
                catch (ApiException apiEx)
                {
                    RestoreAfterExitFailure();
                    if (apiEx.AllowSkipFlush)
                        await ExitApplicationWithoutSourceFlushAsync(apiEx.Message);
                    else
                        MessageBox.Show(this, apiEx.Message, "暂不能安全退出", MessageBoxButton.OK, MessageBoxImage.Warning);
                    return;
                }
                for (int i = 0; i < 40; i++)
                {
                    await Task.Delay(100);
                    if (!await _api.CheckHealthAsync()) break;
                }
            }
            catch { }

            CloseApplication();
        }

        private async Task ExitApplicationWithoutSourceFlushAsync(string flushError = null)
        {
            if (_exiting) return;
            if (!IsVisible) RestoreFromTray();
            var reason = string.IsNullOrWhiteSpace(flushError) ? "" : $"常规刷盘失败。\n{flushError}\n\n";
            var confirm = MessageBox.Show(this, reason
                + "确定跳过源盘刷盘并退出 TurboCache？\n\n"
                + "L1 中的待写数据会随退出丢失。程序会保存本地 L2 待写日志，缺少源文件位置的数据仍需单独恢复。"
                + "\n\n选择「否」可继续运行并保留当前缓存。",
                "不刷盘退出", MessageBoxButton.YesNo, MessageBoxImage.Warning, MessageBoxResult.No);
            if (confirm != MessageBoxResult.Yes) return;

            _exiting = true;
            _forceExit = true;
            _timer.Stop();
            _deviceDebounce.Stop();
            SystemEvents.PowerModeChanged -= OnPowerModeChanged;
            TxtStatus.Text = "正在保留本地 L2 待写记录并停止加速…";
            try
            {
                await _api.ShutdownWithoutSourceFlushAsync();
            }
            catch (Exception error)
            {
                RestoreAfterExitFailure();
                MessageBox.Show(this, error.Message, "不刷盘退出失败", MessageBoxButton.OK, MessageBoxImage.Error);
                return;
            }
            for (int i = 0; i < 40; i++)
            {
                await Task.Delay(100);
                if (!await _api.CheckHealthAsync()) break;
            }
            CloseApplication();
        }

        private void RestoreAfterExitFailure()
        {
            _exiting = false;
            _forceExit = false;
            SystemEvents.PowerModeChanged -= OnPowerModeChanged;
            SystemEvents.PowerModeChanged += OnPowerModeChanged;
            _timer.Start();
            TxtStatus.Text = "已保留当前缓存，程序继续运行。";
        }

        private void CloseApplication()
        {
            _timer.Stop();
            _deviceDebounce.Stop();
            SystemEvents.PowerModeChanged -= OnPowerModeChanged;
            if (_trayIcon != null)
            {
                _trayIcon.Visible = false;
                var icon = _trayIcon.Icon;
                _trayIcon.Icon = null;
                icon?.Dispose();
                _trayIcon.ContextMenu?.Dispose();
                _trayIcon.Dispose();
                _trayIcon = null;
            }
            Dispatcher.Invoke(() => Application.Current.Shutdown());
        }

        private async Task RestartAsAdministratorAsync()
        {
            bool releasedMutex = false;
            try
            {
                _timer.Stop();
                _deviceDebounce.Stop();
                TxtStatus.Text = "正在安全停止当前后台服务并申请管理员权限重启...";
                try
                {
                    await _api.ShutdownServiceAsync();
                }
                catch (ApiException apiEx)
                {
                    MessageBox.Show(this, $"当前无法重启后台服务：{apiEx.Message}", "暂不能重启", MessageBoxButton.OK, MessageBoxImage.Warning);
                    _timer.Start();
                    return;
                }
                for (int i = 0; i < 20; i++)
                {
                    await Task.Delay(100);
                    if (!await _api.CheckHealthAsync()) break;
                }

                var exePath = System.Diagnostics.Process.GetCurrentProcess().MainModule?.FileName;
                if (string.IsNullOrEmpty(exePath))
                {
                    MessageBox.Show("无法定位当前程序路径，请手动右键以管理员身份运行 TurboCache.exe。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
                    await _api.EnsureServiceRunningAsync();
                    _timer.Start();
                    return;
                }

                App.ReleaseSingleInstanceMutex();
                releasedMutex = true;
                var psi = new System.Diagnostics.ProcessStartInfo
                {
                    FileName = exePath,
                    Arguments = "--elevated-restart",
                    UseShellExecute = true,
                    Verb = "runas"
                };
                using (System.Diagnostics.Process.Start(psi)) { }

                _forceExit = true;
                CloseApplication();
            }
            catch (Win32Exception ex) when (ex.NativeErrorCode == 1223)
            {
                // 用户在 UAC 窗口点击了“否”
                if (releasedMutex) App.TryReacquireSingleInstance();
                TxtStatus.Text = "已取消管理员提权，正在重新连接后台服务...";
                await _api.EnsureServiceRunningAsync();
                _timer.Start();
                await RefreshAllAsync();
            }
            catch (Exception ex)
            {
                if (releasedMutex) App.TryReacquireSingleInstance();
                MessageBox.Show($"提权重启失败：{ex.Message}\n可手动右键 TurboCache.exe 选择「以管理员身份运行」。", "提权失败", MessageBoxButton.OK, MessageBoxImage.Error);
                await _api.EnsureServiceRunningAsync();
                _timer.Start();
            }
        }

        private async void BadgeAdmin_Click(object sender, System.Windows.Input.MouseButtonEventArgs e)
        {
            if (_sysInfo == null || _sysInfo.is_admin) return;
            if (MessageBox.Show(
                "以管理员身份重启 TurboCache 后，即可直接原位接管机械硬盘原盘符（如 F:），无需修改任何软件或游戏路径。\n\n是否立即以管理员身份重启？",
                "开启原盘符接管权限",
                MessageBoxButton.YesNo,
                MessageBoxImage.Question) == MessageBoxResult.Yes)
            {
                await RestartAsAdministratorAsync();
            }
        }

        private async void MainWindow_Loaded(object sender, RoutedEventArgs e)
        {
            if (App.StartMinimized)
            {
                Hide();
            }
            // 后台异步检测开机自启状态，避免启动阶段阻塞 UI 线程
            _ = Task.Run(() => AutoStartManager.IsEnabled()).ContinueWith(t =>
            {
                if (!t.IsFaulted && !t.IsCanceled && _itemAutoStart != null)
                {
                    Dispatcher.BeginInvoke(new Action(() =>
                    {
                        if (_itemAutoStart != null) _itemAutoStart.Checked = t.Result;
                    }));
                }
            });

            TxtStatus.Text = "正在启动并连接 TurboCache Rust 核心服务...";
            try
            {
                _engineReady = await _api.EnsureServiceRunningAsync(updating: App.UpdateStartup != null);
            }
            catch (Exception) when (App.UpdateStartup != null)
            {
                _engineReady = false;
            }
            if (!_engineReady)
            {
                if (App.UpdateStartup != null)
                {
                    _forceExit = true;
                    CloseApplication();
                    return;
                }
                TxtStatus.Text = "等待相同版本的引擎连接…";
                if (!App.StartMinimized)
                {
                    MessageBox.Show(
                        "无法连接到 TurboCache 后台服务 (127.0.0.1:17890)。\n请先运行 scripts/run-app.ps1 或手动启动 turbocache-service.exe，启动后界面将自动连接。",
                        "服务未启动", MessageBoxButton.OK, MessageBoxImage.Warning);
                }
                _timer.Start();
                return;
            }
            TxtStatus.Text = "已连接到 TurboCache 核心引擎，正在实时监控";
            await RefreshAllAsync();
            _timer.Start();
            App.ConfirmStartup();
            if (App.UpdateToken != null) _ = GitHubUpdate.CleanupAsync(App.UpdateToken);
        }

        private async Task RefreshAllAsync()
        {
            if (_refreshing) return;
            _refreshing = true;
            try
            {
                if (!_engineReady)
                {
                    _engineReady = await _api.HasMatchingEngineAsync();
                    if (!_engineReady) return;
                }
                if (!ChartVisible)
                {
                    List<TaskSummary> trayTasks;
                    try { trayTasks = await _api.GetTrayTasksAsync(); }
                    catch (ApiException ex) when (ex.StatusCode == System.Net.HttpStatusCode.NotFound)
                    {
                        trayTasks = (await _api.GetTasksAsync()).tasks;
                    }
                    if (!ChartVisible)
                    {
                        ProcessDeviceAlerts(trayTasks);
                        UpdateTrayStatus(trayTasks);
                        return;
                    }
                }
                _sysInfo = await _api.GetSystemInfoAsync();
                var response = await _api.GetTasksAsync();
                if (ChartSeconds > 60)
                {
                    var selectedId = _selectedTaskId ?? response.tasks.FirstOrDefault()?.config?.id;
                    var selected = response.tasks.FirstOrDefault(t => t.config.id == selectedId);
                    if (selected != null && !selected.NeedsConnection && selected.history.Count >= 60)
                        await ExtendChartHistoryAsync(selected);
                }
                _tasks = response.tasks;
                _sharedL2Pools = response.shared_l2_pools;
                ProcessDeviceAlerts(_tasks);
                if (!ChartVisible) return;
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

        private void ProcessDeviceAlerts(IEnumerable<TaskSummary> tasks)
        {
            foreach (var task in tasks)
            {
                if (task?.config == null || task.device_event_seq <= 0 || string.IsNullOrWhiteSpace(task.device_alert))
                    continue;
                string id = task.config.id;
                if (_seenDeviceEventSeq.TryGetValue(id, out long seen) && seen >= task.device_event_seq)
                    continue;
                _seenDeviceEventSeq[id] = task.device_event_seq;

                if (task.NeedsConnection && !task.safely_detached)
                {
                    var icon = task.pending_offline_writes || task.disconnect_failed
                        ? Forms.ToolTipIcon.Error : Forms.ToolTipIcon.Warning;
                    _trayIcon?.ShowBalloonTip(5000, $"TurboCache — {task.StatusBadge}", task.device_alert, icon);
                }
                else
                {
                    string title = task.safely_detached
                        ? "TurboCache — 已断开加速"
                        : "TurboCache — 任务通知";
                    _trayIcon?.ShowBalloonTip(3500, title, task.device_alert, Forms.ToolTipIcon.Info);
                }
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

            if (_sysInfo.is_admin)
            {
                BadgeKernel.Background = new SolidColorBrush(Color.FromRgb(230, 244, 234));
                BadgeKernel.Cursor = System.Windows.Input.Cursors.Arrow;
                BadgeKernel.ToolTip = "已获得管理员权限，支持免签名 WinFsp 原盘符无缝接管";
                TxtKernelBadge.Text = "原盘接管: 管理员已就绪";
                TxtKernelBadge.Foreground = new SolidColorBrush(Color.FromRgb(16, 137, 62));
            }
            else
            {
                BadgeKernel.Background = new SolidColorBrush(Color.FromRgb(254, 243, 199));
                BadgeKernel.Cursor = System.Windows.Input.Cursors.Hand;
                BadgeKernel.ToolTip = "点击以管理员身份重启，开启原盘符无缝接管（如直接加速 F:）";
                TxtKernelBadge.Text = "点此提权 (开启原盘接管)";
                TxtKernelBadge.Foreground = new SolidColorBrush(Color.FromRgb(180, 83, 9));
            }

            var volumes = LstVolumes.ItemsSource as List<VolumeInfo>;
            if (volumes == null || volumes.Count != _sysInfo.volumes.Count ||
                volumes.Where((v, i) => v.letter != _sysInfo.volumes[i].letter ||
                    v.drive_type != _sysInfo.volumes[i].drive_type ||
                    v.total_bytes != _sysInfo.volumes[i].total_bytes ||
                    v.free_bytes / 1048576 != _sysInfo.volumes[i].free_bytes / 1048576).Any())
                PreserveVerticalScroll(LstVolumes, () => LstVolumes.ItemsSource = _sysInfo.volumes);
        }

        private void UpdateTaskListUi()
        {
            var sel = _tasks.FirstOrDefault(t => t.config.id == _selectedTaskId) ?? _tasks.FirstOrDefault();
            _selectedTaskId = sel?.config.id;
            var rows = LstTasks.ItemsSource as List<TaskListRow>;
            if (rows != null && rows.Count == _tasks.Count &&
                !rows.Where((row, i) => row.Id != _tasks[i].config.id).Any())
            {
                for (int i = 0; i < rows.Count; i++) rows[i].Update(_tasks[i]);
                return;
            }
            PreserveVerticalScroll(LstTasks, () =>
            {
                var items = _tasks.Select(t => new TaskListRow(t)).ToList();
                LstTasks.ItemsSource = items;
                LstTasks.SelectedItem = items.FirstOrDefault(row => row.Id == sel?.config.id);
            });
        }

        private static ScrollViewer FindScrollViewer(DependencyObject root)
        {
            if (root == null) return null;
            if (root is ScrollViewer sv) return sv;
            int count = VisualTreeHelper.GetChildrenCount(root);
            for (int i = 0; i < count; i++)
            {
                var found = FindScrollViewer(VisualTreeHelper.GetChild(root, i));
                if (found != null) return found;
            }
            return null;
        }

        private static void PreserveVerticalScroll(DependencyObject control, Action update)
        {
            var sv = FindScrollViewer(control);
            double offset = sv?.VerticalOffset ?? 0;
            update();
            if (sv != null && offset > 0)
            {
                sv.ScrollToVerticalOffset(offset);
            }
        }

        private static DependencyObject GetParentObject(DependencyObject child)
        {
            if (child == null) return null;
            if (child is Visual || child is Visual3D)
            {
                return VisualTreeHelper.GetParent(child);
            }
            if (child is ContentElement ce)
            {
                return ContentOperations.GetParent(ce) ?? LogicalTreeHelper.GetParent(ce);
            }
            return LogicalTreeHelper.GetParent(child);
        }

        private TaskSummary CurrentTask => _tasks.FirstOrDefault(t => t.config.id == _selectedTaskId);

        private bool DeviceActionRunning(TaskSummary task) => task != null && task.config.id == _deviceActionTaskId;

        private string PrimaryTaskAction(TaskSummary task)
        {
            if (DeviceActionRunning(task)) return "处理中…";
            switch (task.ConnectionState)
            {
                case TaskConnectionState.DisconnectFailed: return "重试连接";
                case TaskConnectionState.Offline: return task.IsNetworkSource ? "重试连接共享" : "重试连接原盘";
                case TaskConnectionState.Detached:
                case TaskConnectionState.AwaitingMount:
                    return task.IsWholeVolume
                        ? (_sysInfo?.is_admin == true ? "重新接管" : "提权接管")
                        : "重新挂载";
                default: return task.metrics?.paused == true ? "恢复缓存" : "暂停缓存";
            }
        }

        private void UpdateTaskNotice(TaskSummary task)
        {
            string message = null;
            bool isError = false;
            if (DeviceActionRunning(task))
            {
                message = _deviceActionMessage;
            }
            else if (task != null)
            {
                switch (task.ConnectionState)
                {
                    case TaskConnectionState.DisconnectFailed:
                        message = (task.device_alert ?? task.backend_mode) + "\n可重试断开，或重新连接继续使用。";
                        isError = true;
                        break;
                    case TaskConnectionState.Offline:
                        if (task.IsNetworkSource)
                            message = task.pending_offline_writes
                                ? "还有待写数据。请恢复 NAS 共享后重试连接。"
                                : "等待 NAS 共享恢复。";
                        else
                            message = task.pending_offline_writes
                                ? "还有待写数据。请插回原盘后重试连接，恢复前无法删除任务。"
                                : "等待原盘连接。换入其他硬盘时，此任务仍绑定原盘。";
                        if (!string.IsNullOrWhiteSpace(task.backend_mode)) message += "\n" + task.backend_mode;
                        isError = task.pending_offline_writes;
                        break;
                    case TaskConnectionState.Detached:
                        message = task.device_alert ?? "加速已断开。拔盘前请等待 Windows 确认可以安全移除。";
                        break;
                    case TaskConnectionState.AwaitingMount:
                        message = task.backend_mode ?? "尚未连接，请重试挂载。";
                        break;
                }
            }
            TxtTaskNotice.Text = message ?? "";
            TaskNotice.Background = new SolidColorBrush(isError
                ? Color.FromRgb(253, 232, 232) : Color.FromRgb(254, 243, 199));
            TaskNotice.Visibility = string.IsNullOrEmpty(message) ? Visibility.Collapsed : Visibility.Visible;
        }

        private void UpdateL2Card(TaskSummary task, L2StorageVolume pool)
        {
            bool enabled = task?.UsesL2 == true;
            bool active = task?.HasL2Usage == true;
            KpiL2Usage.Text = active ? task.L2Used : enabled
                ? (task.NeedsConnection ? task.StatusBadge : "未运行")
                : (task == null ? "—" : "已关闭");
            KpiL2Quota.Text = enabled ? $"当前配额 {task.L2Quota}" : "";
            KpiL2Pool.Text = pool == null ? "" : $"共享池 {TaskSummary.FormatCacheMiB(pool.size_mb)}";
            KpiL2Mode.Text = enabled ? task.L2Mode : "";
            L2ModeBadge.Visibility = enabled ? Visibility.Visible : Visibility.Collapsed;
            BarL2Usage.Visibility = active ? Visibility.Visible : Visibility.Collapsed;
            BarL2Usage.Value = active ? Math.Min(100, 100.0 * task.metrics.l2_used_bytes / task.metrics.l2_capacity_bytes) : 0;
            string poolHint = pool?.size_mb > 0
                ? $"\n共享池「{pool.name}」共 {TaskSummary.FormatCacheMiB(pool.size_mb)}，本任务获分 {(double)task.config.l2_size_mb / pool.size_mb:P1}"
                : "";
            string autoHint = task?.config.l2_auto_size == true ? "\n需要时借用空闲配额，有待刷数据时暂缓调整。" : "";
            L2Card.ToolTip = enabled ? $"本任务当前配额 {task.L2Quota}{poolHint}{autoHint}" : null;
        }

        private int ChartSeconds => int.Parse((string)((ComboBoxItem)ChartRange.SelectedItem).Tag);

        // 每秒只合并最近的采样，首次切换长窗口或刷新中断后才补取完整历史。
        private async Task ExtendChartHistoryAsync(TaskSummary task)
        {
            var previous = CurrentTask;
            var recent = task.history;
            long first = recent[0].timestamp_sec;
            long cutoff = recent.Last().timestamp_sec - 3600;
            if (previous?.config.id == task.config.id && previous.history.Count > 60
                && previous.history[0].timestamp_sec < first
                && previous.history.Last().timestamp_sec >= first)
            {
                var buffer = previous.history;
                int expired = 0;
                while (expired < buffer.Count && buffer[expired].timestamp_sec < cutoff) expired++;
                if (expired != 0) buffer.RemoveRange(0, expired);
                int overlap = buffer.Count;
                while (overlap > 0 && buffer[overlap - 1].timestamp_sec >= first) overlap--;
                buffer.RemoveRange(overlap, buffer.Count - overlap);
                buffer.AddRange(recent);
                task.history = buffer;
                return;
            }
            try
            {
                task.history = await _api.GetHistoryAsync(task.config.id);
            }
            catch (ApiException ex) when (ex.StatusCode == System.Net.HttpStatusCode.NotFound)
            {
                // 旧服务或刚被删除的任务仍可显示本轮任务列表返回的采样。
            }
        }

        private void UpdateLiveChart(TaskSummary task)
        {
            var samples = task?.NeedsConnection == false ? task.history : null;
            var latest = samples?.LastOrDefault();
            TxtChartRead.Text = $"■ 读 {(latest == null ? "—" : latest.read_mb_s.ToString("F2"))} MB/s";
            TxtChartWrite.Text = $"■ 写 {(latest == null ? "—" : latest.write_mb_s.ToString("F2"))} MB/s";
            var sum = ThroughputSample.WindowTotals(samples, ChartSeconds);
            var rate = sum.read_bytes > 0 ? $"{sum.hit_rate_percent:F2}%" : "—";
            KpiHitLabel.Text = $"近 {((ComboBoxItem)ChartRange.SelectedItem).Content}命中率";
            KpiHitRate.Text = rate;
            KpiHitSub.Text = sum.read_bytes > 0
                ? $"命中 {HitSize(sum.l1_bytes + sum.l2_bytes + sum.gather_bytes)} / {HitSize(sum.read_bytes)}"
                : "时段内暂无读取";
            KpiHitSub.ToolTip = $"L1 {sum.l1_bytes:N0} 字节 · L2 {sum.l2_bytes:N0} 字节 · 收集队列 {sum.gather_bytes:N0} 字节 · 总读取 {sum.read_bytes:N0} 字节";
            TxtChartHitRate.Text = $"┄ 命中率 {rate}";
            LiveChart.SetSamples(samples, ChartSeconds);
        }

        private void UpdateTrayStatus(List<TaskSummary> tasks)
        {
            long allDirtyBytes = tasks.Sum(x => (x.metrics?.l1_dirty_bytes ?? 0) + (x.metrics?.l2_dirty_bytes ?? 0));
            var offlineTask = tasks.FirstOrDefault(x => x.device_offline);
            var errTask = tasks.FirstOrDefault(x => x.metrics != null && x.metrics.flush_error_count > 0);
            if (offlineTask != null)
            {
                SetTrayTooltipSafe($"TurboCache — {offlineTask.StatusBadge} ({offlineTask.config?.name})");
            }
            else if (errTask != null)
            {
                SetTrayTooltipSafe("TurboCache — 目标盘暂不可达 (脏数据待恢复)");
            }
            else if (allDirtyBytes > 0)
            {
                SetTrayTooltipSafe($"TurboCache — 刷盘中 (剩余 {allDirtyBytes / 1048576.0:F1} MB)");
            }
            else
            {
                SetTrayTooltipSafe("TurboCache — 硬盘缓存加速运行中 (已同步)");
            }
        }

        private void UpdateDetailUi()
        {
            var t = CurrentTask;
            bool hasTask = t != null;
            bool busy = DeviceActionRunning(t);
            bool cacheAvailable = hasTask && !busy && t.CanControlCache;
            BtnEditTask.IsEnabled = hasTask && !busy && t.CanEdit;
            BtnPauseResume.IsEnabled = hasTask && _deviceActionTaskId == null;
            BtnFlush.IsEnabled = cacheAvailable;
            BtnClear.IsEnabled = hasTask && !busy && t.CanClearCache;
            BtnReset.IsEnabled = cacheAvailable;
            BtnDelete.IsEnabled = hasTask && !busy && t.CanDelete;
            BtnBenchmark.IsEnabled = hasTask && !busy && t.CanBenchmark;
            UpdateLiveChart(t);
            UpdateWriteInfoPanel(t);
            UpdateTaskNotice(t);
            var pool = t?.UsesL2 == true
                ? _sharedL2Pools.FirstOrDefault(p => string.Equals(p.path, t.config.l2_storage_path, StringComparison.OrdinalIgnoreCase))
                : null;
            UpdateL2Card(t, pool);

            UpdateTrayStatus(_tasks);

            if (!hasTask)
            {
                BtnOpenDrive.Visibility = Visibility.Collapsed;
                BtnEject.Visibility = Visibility.Collapsed;
                TxtSelectedTaskHeader.Text = "尚未创建缓存任务 — 点击左上角「+ 新建缓存任务」添加加速目标";
                KpiL1Usage.Text = "0.0 / 0.0 MB";
                KpiDirtySub.Text = "延迟写脏数据: 0.00 MB";
                KpiWriteReduce.Text = "0.00%";
                KpiWriteSub.Text = "重复写修剪: 0.00 MB";
                GridStats.ItemsSource = null;
                return;
            }

            var m = t.metrics;
            var c = t.config;
            BtnPauseResume.Content = PrimaryTaskAction(t);

            if (t.CanOpenDrive)
            {
                BtnOpenDrive.Content = t.takeover_active
                    ? $"打开 {t.DriveDisplay} 原盘"
                    : $"打开 {t.mounted_drive} 加速盘";
                BtnOpenDrive.IsEnabled = !busy;
                BtnOpenDrive.Visibility = Visibility.Visible;
            }
            else
            {
                BtnOpenDrive.Visibility = Visibility.Collapsed;
            }
            BtnEject.Visibility = t.CanEject ? Visibility.Visible : Visibility.Collapsed;
            BtnEject.IsEnabled = t.CanEject && _deviceActionTaskId == null;
            BtnEject.Content = t.disconnect_failed ? "重试断开" : "刷盘并断开";
            TxtSelectedTaskHeader.Text = $"实时趋势 — {c.name} [{t.backend_mode}]";


            KpiL1Usage.Text = m.l1_capacity_bytes == 0 ? "已关闭" : $"{FmtMbNum(m.l1_used_bytes)} / {FmtMbNum(m.l1_capacity_bytes)} MB";
            long totalDirtyBytes = m.l1_dirty_bytes + m.l2_dirty_bytes;
            int totalDirtyBlocks = m.l1_dirty_blocks + m.l2_dirty_blocks;
            KpiDirtySub.Text = m.l2_dirty_bytes > 0
                ? $"待刷脏数据: {FmtMb(totalDirtyBytes)} (L2: {FmtMb(m.l2_dirty_bytes)})"
                : $"延迟写脏数据: {FmtMb(totalDirtyBytes)} ({totalDirtyBlocks} 块)";

            KpiWriteReduce.Text = $"{m.write_reduction_percent:F2}%";
            KpiWriteSub.Text = $"重复写修剪: {FmtMb(m.trimmed_write_bytes)}";

            var rows = new List<StatRow>
            {
                new StatRow { MetricName = "任务状态 / 策略", MetricValue = $"{t.StatusBadge} | {c.strategy} ({(t.DeferWriteActive ? "延迟写入" : "直写")})", Description = t.IsWholeVolume
                    ? t.backend_mode : "文件夹任务通过加速盘访问" },
                new StatRow { MetricName = "块大小 (Block Size)", MetricValue = c.block_size, Description = "4KB ~ 512KB 可配置缓存粒度" },
                new StatRow { MetricName = "总读取 (Total Read)", MetricValue = $"{FmtMb(m.total_read_bytes)} ({m.read_ops} ops)", Description = "应用层发出的全部读取请求" },
                new StatRow { MetricName = "累计缓存命中读取", MetricValue = $"{FmtMb(m.cached_read_bytes)} ({m.cache_hit_rate_percent:F2}%)", Description = "自任务启动或重置统计以来，包含 L1、L2 和收集队列命中" },
                new StatRow { MetricName = "L1 内存读取 / L2 读取", MetricValue = $"{FmtMb(m.l1_read_bytes)} / {FmtMb(m.l2_read_bytes)}", Description = $"L2 含零块索引命中 {FmtMb(m.l2_zero_hit_bytes)} · 零块免写 SSD {FmtMb(m.l2_zero_fill_bytes)}" },
                new StatRow { MetricName = "总写入 (Total Write)", MetricValue = $"{FmtMb(m.total_write_bytes)} ({m.write_ops} ops)", Description = "应用层发出的全部写入请求" },
                new StatRow { MetricName = "延迟写入量 (Deferred Write)", MetricValue = FmtMb(m.deferred_write_bytes), Description = $"模式: {c.defer_write?.mode} | 延迟: {c.defer_write?.latency_secs}s | 开启: {c.defer_write?.enabled}" },
                new StatRow { MetricName = "实际落盘写入 (Normal / Urgent)", MetricValue = $"{FmtMb(m.normal_flushed_bytes)} / {FmtMb(m.urgent_flushed_bytes)}", Description = "正常异步顺序聚合刷盘 vs 缓存满紧急刷盘" },
                new StatRow { MetricName = "合并修剪写入 (Trimmed Write)", MetricValue = $"{FmtMb(m.trimmed_write_bytes)} ({m.write_reduction_percent:F2}%)", Description = "延迟写窗口内重复覆盖同一块减少的物理写入量" },
                new StatRow { MetricName = "L2 累计写入量", MetricValue = FmtMb(m.l2_written_bytes), Description = $"L2 TRIM: {(c.l2_trim_enabled ? "启用" : "关闭")} | 收集间隔: {c.l2_gather_interval}" },
                new StatRow { MetricName = "顺序预读 / 预取 / TRIM", MetricValue = $"{m.readahead_blocks} / {m.prefetched_blocks} / {m.trim_discarded_blocks} 块", Description = $"连续冷读自动预读 | 开机预取: {(c.prefetch?.prefetch_last_cache == true ? "启用" : "关闭")} | 锁定热块: {(c.prefetch?.lock_cache_content == true ? "启用" : "关闭")}" },
            };
            if (t.UsesL2)
            {
                string poolLabel = pool == null ? "" : $"共享池「{pool.name}」共 {TaskSummary.FormatCacheMiB(pool.size_mb)}。";
                string quotaState = c.l2_auto_size
                    ? (t.DirtyBytes > 0 ? "有待刷数据，暂缓调整配额。" : "配额随同池任务的使用情况调整。")
                    : "本任务使用固定配额。";
                rows.Insert(2, new StatRow
                {
                    MetricName = t.HasL2Usage ? "L2 已用 / 当前配额" : "L2 当前配额",
                    MetricValue = t.HasL2Usage ? $"{t.L2Used} / {t.L2Quota}" : t.L2Quota,
                    Description = poolLabel + quotaState
                });
                string ratio = c.l2_read_ratio_percent.HasValue
                    ? $"{c.l2_read_ratio_percent.Value}% / {100 - c.l2_read_ratio_percent.Value}%"
                    : "共享任务配额";
                rows.Insert(3, new StatRow
                {
                    MetricName = "L2 读 / 写空间",
                    MetricValue = t.native_volume_active ? "只缓存读取" : ratio,
                    Description = $"{(!t.native_volume_active && !t.DeferWriteActive && c.strategy != "ReadOnly" ? "未开延迟写入，当前写入直通源盘 · " : "")}待刷 {FmtMb(m.l2_dirty_bytes)} · 待收集 {m.l2_pending_gather_blocks} 块"
                });
                if (!t.native_volume_active)
                {
                    rows.Insert(4, new StatRow
                    {
                        MetricName = "L2 收集速度 / 积压",
                        MetricValue = $"{m.l2_gather_mib_s:F2} MiB/s / {m.l2_pending_gather_bytes / 1048576.0:F2} MiB",
                        Description = $"队列命中 {FmtMb(m.l2_gather_hit_bytes)} · 队列或槽位不足跳过 {FmtMb(m.l2_gather_dropped_bytes)} · SSD 写失败 {FmtMb(m.l2_gather_failed_bytes)}"
                    });
                }
            }
            if (t.mounted_drives?.Count > 1 && t.volume_stats != null)
                rows.AddRange(t.volume_stats.OrderBy(entry => entry.Key).Select(entry => new StatRow
                    {
                        MetricName = $"{entry.Key} 分区读写",
                        MetricValue = $"读 {FmtMb(entry.Value.read_bytes)} / 写 {FmtMb(entry.Value.write_bytes)}",
                        Description = $"L1 命中 {FmtMb(entry.Value.l1_read_bytes)} / L2 命中 {FmtMb(entry.Value.l2_read_bytes)}"
                    }));
            var current = GridStats.ItemsSource as List<StatRow>;
            if (current == null || current.Count != rows.Count ||
                current.Where((row, i) => row.MetricName != rows[i].MetricName).Any())
                PreserveVerticalScroll(GridStats, () => GridStats.ItemsSource = rows);
            else
                for (int i = 0; i < rows.Count; i++) current[i].Update(rows[i]);
        }

        private void LstTasks_SelectionChanged(object sender, System.Windows.Controls.SelectionChangedEventArgs e)
        {
            if (LstTasks.SelectedItem is TaskListRow ts && ts.Id != _selectedTaskId)
            {
                _selectedTaskId = ts.Id;
                UpdateDetailUi();
            }
        }

        private void LstTasks_PreviewMouseRightButtonDown(object sender, System.Windows.Input.MouseButtonEventArgs e)
        {
            var dep = e.OriginalSource as DependencyObject;
            while (dep != null && !(dep is System.Windows.Controls.ListBoxItem))
            {
                dep = GetParentObject(dep);
            }
            if (dep is System.Windows.Controls.ListBoxItem item)
            {
                item.IsSelected = true;
                if (item.DataContext is TaskListRow ts)
                {
                    _selectedTaskId = ts.Id;
                    UpdateDetailUi();
                }
            }
        }

        private void LstTasks_ContextMenuOpening(object sender, System.Windows.Controls.ContextMenuEventArgs e)
        {
            var t = CurrentTask;
            if (t == null)
            {
                e.Handled = true;
                return;
            }
            bool busy = DeviceActionRunning(t);
            bool cacheAvailable = !busy && t.CanControlCache;
            MnuTaskOpenDrive.Visibility = t.CanOpenDrive ? Visibility.Visible : Visibility.Collapsed;
            MnuTaskOpenDrive.IsEnabled = !busy;
            if (t.CanOpenDrive)
            {
                MnuTaskOpenDrive.Header = t.takeover_active
                    ? $"打开 {t.DriveDisplay} 原盘"
                    : $"打开 {t.mounted_drive} 加速盘";
            }
            MnuTaskEject.Visibility = t.CanEject ? Visibility.Visible : Visibility.Collapsed;
            MnuTaskEject.IsEnabled = _deviceActionTaskId == null;
            MnuTaskEject.Header = t.disconnect_failed ? "重试断开" : t.takeover_active
                ? $"刷盘并停止接管 {t.DriveDisplay}"
                : $"刷盘并关闭 {t.mounted_drive}";
            MnuTaskPauseResume.Header = PrimaryTaskAction(t);

            MnuTaskEdit.IsEnabled = !busy && t.CanEdit;
            MnuTaskPauseResume.IsEnabled = _deviceActionTaskId == null;
            MnuTaskFlush.IsEnabled = cacheAvailable;
            MnuTaskClear.IsEnabled = !busy && t.CanClearCache;
            MnuTaskReset.IsEnabled = cacheAvailable;
            MnuTaskDelete.IsEnabled = !busy && t.CanDelete;
        }

        private async void BtnNewTask_Click(object sender, RoutedEventArgs e)
        {
            if (_actionBusy) return;
            _actionBusy = true;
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

                    if (created.IsWholeVolume && !created.IsWholeVolumeActive && _sysInfo?.is_admin != true)
                    {
                        if (MessageBox.Show(
                            "缓存任务已保存！\n接管原盘符（保持原路径如 F:\\ 访问）需要管理员权限。\n\n是否立即以管理员身份重启 TurboCache 并自动完成原盘接管？",
                            "需要管理员权限",
                            MessageBoxButton.YesNo,
                            MessageBoxImage.Question) == MessageBoxResult.Yes)
                        {
                            await RestartAsAdministratorAsync();
                        }
                    }
                }
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "创建任务失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                _actionBusy = false;
            }
        }

        private async void BtnEditTask_Click(object sender, RoutedEventArgs e)
        {
            if (_actionBusy) return;
            var task = CurrentTask;
            if (task?.CanEdit != true || DeviceActionRunning(task)) return;
            var editing = task.config;
            _actionBusy = true;
            try
            {
                var l2s = await _api.GetL2StoragesAsync();
                var win = new TaskWizardWindow(_api, _sysInfo, l2s, editing, allowEditVolumes: task.takeover_active,
                    mountedDrives: task.takeover_active ? task.mounted_drives : null) { Owner = this };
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
            finally
            {
                _actionBusy = false;
            }
        }

        private async void BtnPauseResume_Click(object sender, RoutedEventArgs e)
        {
            var task = CurrentTask;
            if (task == null || _deviceActionTaskId != null) return;

            if (task.IsWholeVolume && task.NeedsConnection && _sysInfo?.is_admin != true)
            {
                if (MessageBox.Show(
                    "原盘符无缝接管需要管理员权限。\n是否立即以管理员身份重启 TurboCache 并自动接管该原盘？",
                    "需要管理员权限",
                    MessageBoxButton.YesNo,
                    MessageBoxImage.Question) == MessageBoxResult.Yes)
                {
                    await RestartAsAdministratorAsync();
                }
                return;
            }

            bool needsReattach = task.NeedsConnection;
            bool pause = !needsReattach && task.metrics?.paused != true;
            _deviceActionTaskId = task.config.id;
            _deviceActionMessage = needsReattach ? "正在检查源盘身份并恢复连接…" : "正在更新缓存状态…";
            UpdateDetailUi();
            try
            {
                await _api.TaskActionAsync(task.config.id, pause ? "pause" : "resume");
                TxtStatus.Text = needsReattach
                    ? (task.IsWholeVolume ? "原盘已成功重新接管并恢复加速" : "加速盘已重新挂载并恢复加速")
                    : (task.IsWholeVolume && !task.takeover_active
                        ? (pause ? "已暂停原盘 L2" : "原盘已成功接管并开始加速")
                        : (pause ? "已安全刷盘并暂停缓存" : "已恢复缓存加速"));
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "操作失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                await FinishDeviceActionAsync();
            }
        }

        private async Task FinishDeviceActionAsync()
        {
            await RefreshAllAsync();
            _deviceActionTaskId = null;
            _deviceActionMessage = null;
            UpdateDetailUi();
        }

        private async void BtnEject_Click(object sender, RoutedEventArgs e)
        {
            var task = CurrentTask;
            if (task == null || !task.CanEject || _deviceActionTaskId != null) return;

            long dirtyBytes = task.DirtyBytes;
            string dirtyHint = dirtyBytes > 0
                ? $"\n\n当前有 {FmtMb(dirtyBytes)} 待写数据。"
                : "";
            string msg = task.disconnect_failed
                ? $"重试刷盘和断开任务「{task.config.name}」？请保持原盘连接。{dirtyHint}"
                : task.takeover_active
                ? $"确定停止接管 {task.DriveDisplay}？程序会停止加速、刷盘并还原原盘符。\n\n如果要拔盘，请等 Windows 托盘确认可安全移除。{dirtyHint}"
                : $"确定刷盘并关闭加速盘 {task.mounted_drive}？如果要拔盘，请等 Windows 托盘确认可安全移除。{dirtyHint}";

            if (MessageBox.Show(this, msg, "刷盘并断开", MessageBoxButton.YesNo, MessageBoxImage.Question) != MessageBoxResult.Yes)
                return;

            _deviceActionTaskId = task.config.id;
            _deviceActionMessage = "正在停止加速并确认刷盘，请保持原盘连接…";
            UpdateDetailUi();
            try
            {
                var updated = await _api.EjectTaskAsync(task.config.id);
                if (updated?.device_event_seq > 0)
                {
                    _seenDeviceEventSeq[task.config.id] = updated.device_event_seq;
                }
                string doneMsg = updated?.device_alert ?? "加速盘已关闭。";
                TxtStatus.Text = $"{doneMsg} 重启后仍保持断开，可手动恢复。";
            }
            catch (Exception ex)
            {
                MessageBox.Show(this, ex.Message, "断开加速失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                await FinishDeviceActionAsync();
            }
        }

        private async void BtnFlush_Click(object sender, RoutedEventArgs e)
        {
            if (_actionBusy || CurrentTask == null) return;
            var taskId = CurrentTask.config.id;
            _actionBusy = true;
            try
            {
                await _api.TaskActionAsync(taskId, "flush");
                TxtStatus.Text = "已将所有延迟写入脏数据安全刷回磁盘";
                await RefreshAllAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "刷盘失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                _actionBusy = false;
            }
        }

        private async void BtnClear_Click(object sender, RoutedEventArgs e)
        {
            if (_actionBusy || CurrentTask == null) return;
            var task = CurrentTask;
            if (task?.CanClearCache != true || DeviceActionRunning(task)) return;

            bool hasOfflineDirty = task.NeedsConnection && (task.pending_offline_writes || task.DirtyBytes > 0);
            object payload = null;
            if (hasOfflineDirty)
            {
                string sizeHint = task.DirtyBytes > 0 ? $"（约 {FmtMb(task.DirtyBytes)}）" : "";
                var confirm = MessageBox.Show(
                    this,
                    $"任务「{task.config.name}」当前未连接原盘，且仍有未落盘的待写数据{sizeHint}。\n\n强制清空缓存将【永久丢弃】这些尚未写入原盘的数据，同时解除该任务的编辑与删除限制。\n\n确定要放弃待写数据并强制清空缓存吗？",
                    "确认强制清空离线缓存",
                    MessageBoxButton.YesNo,
                    MessageBoxImage.Warning);
                if (confirm != MessageBoxResult.Yes) return;
                payload = new { force = true };
            }

            _actionBusy = true;
            try
            {
                await _api.TaskActionAsync(task.config.id, "clear", payload);
                TxtStatus.Text = hasOfflineDirty
                    ? "已强制清空离线缓存并放弃未落盘待写数据"
                    : (task.NeedsConnection ? "已清空该离线任务的缓存索引" : "已刷盘并清空任务缓存内容");
                await RefreshAllAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "清空失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                _actionBusy = false;
            }
        }

        private async void BtnReset_Click(object sender, RoutedEventArgs e)
        {
            if (_actionBusy || CurrentTask == null) return;
            var taskId = CurrentTask.config.id;
            _actionBusy = true;
            try
            {
                await _api.TaskActionAsync(taskId, "reset");
                TxtStatus.Text = "已重置统计计数";
                await RefreshAllAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "重置失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                _actionBusy = false;
            }
        }

        private async void BtnDelete_Click(object sender, RoutedEventArgs e)
        {
            if (_actionBusy) return;
            var task = CurrentTask;
            if (task?.CanDelete != true || DeviceActionRunning(task)) return;
            string confirmMsg = task.takeover_active
                ? $"确定删除任务「{task.config.name}」？程序会尝试刷盘、卸载加速层并还原原盘符 {task.DriveDisplay}。"
                : $"确定删除任务「{task.config.name}」？";
            if (MessageBox.Show(confirmMsg, "确认删除",
                MessageBoxButton.YesNo, MessageBoxImage.Question) != MessageBoxResult.Yes) return;

            _actionBusy = true;
            try
            {
                await _api.DeleteTaskAsync(task.config.id);
                _selectedTaskId = null;
                TxtStatus.Text = "已删除缓存任务并安全还原磁盘状态";
                await RefreshAllAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "删除失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                _actionBusy = false;
            }
        }

        private void BtnL2Mgr_Click(object sender, RoutedEventArgs e)
        {
            var win = new L2ManagerWindow(_api) { Owner = this };
            win.ShowDialog();
        }

        private void BtnOpenDrive_Click(object sender, RoutedEventArgs e)
        {
            var task = CurrentTask;
            if (task?.CanOpenDrive != true || DeviceActionRunning(task)) return;
            if (task?.mounted_drives?.Count > 1)
            {
                var menu = new System.Windows.Controls.ContextMenu { PlacementTarget = BtnOpenDrive };
                foreach (var drive in task.mounted_drives)
                {
                    var item = new System.Windows.Controls.MenuItem { Header = $"打开 {drive}" };
                    item.Click += (s, args) =>
                    {
                        var current = CurrentTask;
                        if (current?.config.id == task.config.id && current.CanOpenDrive
                            && !DeviceActionRunning(current) && current.mounted_drives.Contains(drive))
                            OpenDrive(drive);
                    };
                    menu.Items.Add(item);
                }
                menu.IsOpen = true;
                return;
            }
            OpenDrive(task?.mounted_drive);
        }

        private void OpenDrive(string drv)
        {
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
            var task = CurrentTask;
            if (task?.CanBenchmark != true || DeviceActionRunning(task))
            {
                TxtStatus.Text = "跑分需要已连接且未暂停的加速盘。";
                return;
            }
            var win = new BenchmarkWindow(_api, task) { Owner = this };
            win.ShowDialog();
        }

        private sealed class WriteActivityRow
        {
            public string StateText { get; set; }
            public Brush StateBg { get; set; }
            public Brush StateFg { get; set; }
            public string PathText { get; set; }
            public string MetaText { get; set; }
        }

        private static string UiPrefsPath => System.IO.Path.Combine(
            Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
            "TurboCache", "ui-prefs.json");

        private void LoadUiPrefs()
        {
            try
            {
                var path = UiPrefsPath;
                if (!System.IO.File.Exists(path)) return;
                var json = System.IO.File.ReadAllText(path);
                var dict = new System.Web.Script.Serialization.JavaScriptSerializer()
                    .Deserialize<Dictionary<string, object>>(json);
                if (dict != null && dict.TryGetValue("write_info_expanded", out var val) && val is bool expanded)
                    _writeInfoExpanded = expanded;
            }
            catch { }
        }

        private void SaveUiPrefs()
        {
            try
            {
                var path = UiPrefsPath;
                var dir = System.IO.Path.GetDirectoryName(path);
                if (!string.IsNullOrEmpty(dir)) System.IO.Directory.CreateDirectory(dir);
                var json = new System.Web.Script.Serialization.JavaScriptSerializer()
                    .Serialize(new Dictionary<string, object> { ["write_info_expanded"] = _writeInfoExpanded });
                System.IO.File.WriteAllText(path, json);
            }
            catch { }
        }

        private void ApplyWriteInfoExpandedState()
        {
            WriteInfoBody.Visibility = _writeInfoExpanded ? Visibility.Visible : Visibility.Collapsed;
            TxtWriteToggleIcon.Text = _writeInfoExpanded ? "▾" : "▸";
            TxtWriteToggleHint.Text = _writeInfoExpanded ? "收起" : "展开详情";
        }

        private void BtnToggleWriteInfo_Click(object sender, RoutedEventArgs e)
        {
            _writeInfoExpanded = !_writeInfoExpanded;
            ApplyWriteInfoExpandedState();
            SaveUiPrefs();
            UpdateWriteInfoPanel(CurrentTask);
        }

        private static string FormatRelativeAge(long lastWriteSec)
        {
            if (lastWriteSec <= 0) return "";
            long now = DateTimeOffset.UtcNow.ToUnixTimeSeconds();
            long diff = Math.Max(0, now - lastWriteSec);
            if (diff < 3) return "刚刚";
            if (diff < 60) return $"{diff} 秒前";
            if (diff < 3600) return $"{diff / 60} 分钟前";
            return $"{diff / 3600} 小时前";
        }

        private static readonly Dictionary<string, SolidColorBrush> _brushCache = new Dictionary<string, SolidColorBrush>();
        private static SolidColorBrush CachedBrush(string hex)
        {
            if (_brushCache.TryGetValue(hex, out var brush)) return brush;
            brush = (SolidColorBrush)new BrushConverter().ConvertFromString(hex);
            brush.Freeze();
            _brushCache[hex] = brush;
            return brush;
        }

        private void UpdateWriteInfoPanel(TaskSummary task)
        {
            if (task?.config == null || task.metrics == null)
            {
                BadgeWriteMode.Background = CachedBrush("#EEF2F7");
                TxtWriteModeBadge.Foreground = CachedBrush("#5A6B82");
                TxtWriteModeBadge.Text = "未选择任务";
                TxtWriteSummaryBar.Text = "选择缓存任务后可查看写入模式、落盘状态与活跃写入文件";
                if (_writeInfoExpanded)
                {
                    TxtWritePathValue.Text = "—";
                    TxtWritePathSub.Text = "—";
                    TxtWriteTotalValue.Text = "—";
                    TxtWriteTotalSub.Text = "—";
                    TxtWriteBufferValue.Text = "—";
                    TxtWriteBufferSub.Text = "—";
                    TxtWriteFlushValue.Text = "—";
                    TxtWriteFlushSub.Text = "—";
                    TxtActiveWritersCount.Text = "活跃可写句柄: 0";
                    LstRecentWrites.ItemsSource = null;
                    TxtNoRecentWrites.Visibility = Visibility.Visible;
                    TxtNoRecentWrites.Text = "暂无文件写入记录";
                }
                return;
            }

            var c = task.config;
            var m = task.metrics;
            var latest = task.NeedsConnection ? null : task.history?.LastOrDefault();
            double writeMbS = latest?.write_mb_s ?? 0.0;
            long dirtyBytes = m.l1_dirty_bytes + m.l2_dirty_bytes;
            bool isReadOnly = c.strategy == "ReadOnly" || task.native_volume_active;
            bool deferActive = task.DeferWriteActive && !task.native_volume_active;

            if (m.flush_error_count > 0)
            {
                BadgeWriteMode.Background = CachedBrush("#FDECEC");
                TxtWriteModeBadge.Foreground = CachedBrush("#C42B1C");
                TxtWriteModeBadge.Text = $"刷盘异常 ({m.flush_error_count})";
            }
            else if (isReadOnly)
            {
                BadgeWriteMode.Background = CachedBrush("#EEF2F7");
                TxtWriteModeBadge.Foreground = CachedBrush("#5A6B82");
                TxtWriteModeBadge.Text = "仅读缓存";
            }
            else if (deferActive)
            {
                BadgeWriteMode.Background = CachedBrush("#E6F4EA");
                TxtWriteModeBadge.Foreground = CachedBrush("#10893E");
                TxtWriteModeBadge.Text = $"延迟写入 · {c.defer_write?.mode} {c.defer_write?.latency_secs}s";
            }
            else
            {
                BadgeWriteMode.Background = CachedBrush("#FFF4E5");
                TxtWriteModeBadge.Foreground = CachedBrush("#B45309");
                TxtWriteModeBadge.Text = "直写 · 直通源盘";
            }

            var activeFile = task.recent_writes?.FirstOrDefault(w => w.active);
            string activeHint = activeFile != null && !string.IsNullOrWhiteSpace(activeFile.path)
                ? $" · 正在写: {System.IO.Path.GetFileName(activeFile.path)}"
                : "";
            string writersText = task.active_writers > 0 ? $" · 活跃写句柄 {task.active_writers}" : "";
            TxtWriteSummaryBar.Text = task.NeedsConnection
                ? $"{task.StatusBadge} · 待刷 {HitSize(dirtyBytes)} · 累计写入 {HitSize(m.total_write_bytes)}"
                : $"实时写 {writeMbS:F2} MB/s · 总写 {HitSize(m.total_write_bytes)} · 待刷 {HitSize(dirtyBytes)}{writersText}{activeHint}";
            TxtWriteSummaryBar.ToolTip = TxtWriteSummaryBar.Text;

            if (!_writeInfoExpanded) return;

            if (isReadOnly)
            {
                TxtWritePathValue.Text = "仅缓存读取";
                TxtWritePathSub.Text = task.native_volume_active ? "原生卷只读缓存，写入直通系统" : "策略为 ReadOnly，写入不进缓存";
            }
            else if (deferActive)
            {
                bool l1Write = c.l1_size_mb > 0 && c.l1_read_ratio_percent != 100;
                bool l2Write = c.l2_enabled && c.l2_read_ratio_percent != 100;
                TxtWritePathValue.Text = l1Write && l2Write ? "L1 内存 + L2 SSD 缓写"
                    : l1Write ? "L1 内存缓写" : l2Write ? "L2 SSD 缓写 (WAL 保护)" : "写配额为 0（直通源盘）";
                TxtWritePathSub.Text = $"模式 {c.defer_write?.mode} · 延迟 {c.defer_write?.latency_secs}s · 休眠刷盘 {(c.defer_write?.flush_on_sleep == true ? "开" : "关")}";
            }
            else
            {
                TxtWritePathValue.Text = "直通源盘（未缓写）";
                TxtWritePathSub.Text = $"写让路: {(c.adaptive_write_pacing ? "开" : "关")} · 编辑任务勾选「延迟写入」可加速";
            }
            TxtWritePathSub.ToolTip = TxtWritePathSub.Text;

            TxtWriteTotalValue.Text = $"{writeMbS:F2} MB/s  ({HitSize(m.total_write_bytes)})";
            TxtWriteTotalSub.Text = $"请求 {m.write_ops:N0} ops · 合并修剪 {HitSize(m.trimmed_write_bytes)} ({m.write_reduction_percent:F1}%)";
            TxtWriteTotalSub.ToolTip = TxtWriteTotalSub.Text;

            TxtWriteBufferValue.Text = $"待刷 {HitSize(dirtyBytes)}";
            TxtWriteBufferValue.Foreground = dirtyBytes > 0 ? CachedBrush("#D97706") : CachedBrush("#0F6CBD");
            TxtWriteBufferSub.Text = $"延迟写 {HitSize(m.deferred_write_bytes)} · L1 {HitSize(m.l1_dirty_bytes)} / L2 {HitSize(m.l2_dirty_bytes)}";
            TxtWriteBufferSub.ToolTip = TxtWriteBufferSub.Text;

            if (m.flush_error_count > 0)
            {
                TxtWriteFlushValue.Text = $"刷盘失败 {m.flush_error_count} 次";
                TxtWriteFlushValue.Foreground = CachedBrush("#C42B1C");
                TxtWriteFlushSub.Text = string.IsNullOrWhiteSpace(m.last_flush_error) ? "请检查原盘连接" : m.last_flush_error;
            }
            else
            {
                TxtWriteFlushValue.Text = $"落盘 {HitSize(m.normal_flushed_bytes + m.urgent_flushed_bytes)}";
                TxtWriteFlushValue.Foreground = CachedBrush("#10893E");
                TxtWriteFlushSub.Text = $"正常 {HitSize(m.normal_flushed_bytes)} · 紧急 {HitSize(m.urgent_flushed_bytes)} · L2 写 {HitSize(m.l2_written_bytes)}";
            }
            TxtWriteFlushSub.ToolTip = TxtWriteFlushSub.Text;

            TxtActiveWritersCount.Text = $"活跃可写句柄: {task.active_writers}";
            TxtActiveWritersCount.Foreground = task.active_writers > 0 ? CachedBrush("#B45309") : CachedBrush("#5A6B82");

            var recent = task.recent_writes ?? new List<WriteActivityItem>();
            if (recent.Count == 0)
            {
                LstRecentWrites.ItemsSource = null;
                TxtNoRecentWrites.Visibility = Visibility.Visible;
                TxtNoRecentWrites.Text = task.IsImageTask
                    ? "块镜像任务不按文件粒度统计"
                    : "暂无文件写入记录";
            }
            else
            {
                TxtNoRecentWrites.Visibility = Visibility.Collapsed;
                var activeBg = CachedBrush("#FFF4E5");
                var activeFg = CachedBrush("#B45309");
                var closedBg = CachedBrush("#EEF2F7");
                var closedFg = CachedBrush("#5A6B82");
                LstRecentWrites.ItemsSource = recent.Take(5).Select(item => new WriteActivityRow
                {
                    StateText = item.active ? "写入中" : "已关闭",
                    StateBg = item.active ? activeBg : closedBg,
                    StateFg = item.active ? activeFg : closedFg,
                    PathText = string.IsNullOrWhiteSpace(item.path) ? "(根目录文件)" : item.path,
                    MetaText = $"{HitSize(item.bytes_written)} · {FormatRelativeAge(item.last_write_sec)}"
                }).ToList();
            }
        }

        private static string HitSize(long bytes) =>
            bytes < 1024 ? $"{bytes} B" : bytes < 1048576 ? $"{bytes / 1024.0:0.#} KiB"
            : bytes < 1073741824 ? $"{bytes / 1048576.0:0.#} MiB" : $"{bytes / 1073741824.0:0.##} GiB";

        private static string FmtMb(long bytes) => $"{bytes / 1048576.0:F2} MB";
        private static string FmtMbNum(long bytes) => $"{bytes / 1048576.0:F1}";
    }
}
