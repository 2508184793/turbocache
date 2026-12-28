using System;
using System.Threading;
using System.Windows;

namespace TurboCache.Wpf
{
    public partial class App : Application
    {
        private const string ShowEventName = "Local\\TurboCache_ShowMainWindow_Event";
        private static Mutex _singleMutex;
        private static EventWaitHandle _showEvent;
        private bool _showingError;

        internal static EventWaitHandle UpdateStartup { get; private set; }
        internal static string UpdateToken { get; private set; }

        internal static void ConfirmStartup()
        {
            UpdateStartup?.Set();
            UpdateStartup?.Dispose();
            UpdateStartup = null;
        }

        public static bool StartMinimized { get; private set; }

        public static void ReleaseSingleInstanceMutex()
        {
            try { _showEvent?.Dispose(); _showEvent = null; } catch { }
            try { _singleMutex?.ReleaseMutex(); } catch { }
            try { _singleMutex?.Dispose(); _singleMutex = null; } catch { }
        }

        public static bool TryReacquireSingleInstance()
        {
            if (_singleMutex != null) return true;
            try
            {
                _singleMutex = new Mutex(true, "Local\\TurboCache_SingleInstance_Mutex", out bool createdNew);
                if (!createdNew)
                {
                    _singleMutex.Dispose();
                    _singleMutex = null;
                    return false;
                }
                StartShowEventListener();
                return true;
            }
            catch
            {
                return false;
            }
        }

        private static void StartShowEventListener()
        {
            try { _showEvent?.Dispose(); } catch { }
            _showEvent = new EventWaitHandle(false, EventResetMode.AutoReset, ShowEventName);
            var ev = _showEvent;
            var listenThread = new Thread(() =>
            {
                while (true)
                {
                    try
                    {
                        ev.WaitOne();
                        Current?.Dispatcher?.BeginInvoke(new Action(() =>
                        {
                            if (Current?.MainWindow is Windows.MainWindow mw)
                            {
                                mw.RestoreFromTray();
                            }
                        }));
                    }
                    catch
                    {
                        break;
                    }
                }
            })
            {
                IsBackground = true
            };
            listenThread.Start();
        }

        protected override void OnStartup(StartupEventArgs e)
        {
            if (e.Args.Length > 0 && e.Args[0] == "--apply-update")
            {
                Services.GitHubUpdate.Apply(e.Args);
                Shutdown();
                return;
            }
            if (e.Args.Length == 2 && e.Args[0] == "--updated")
            {
                UpdateToken = e.Args[1];
                UpdateStartup = Services.GitHubUpdate.OpenStartupEvent(UpdateToken);
            }
            StartMinimized = e.Args != null && Array.Exists(e.Args, a => a == "--minimized");
            bool createdNew = false;
            for (int attempt = 0; attempt < 25; attempt++)
            {
                _singleMutex = new Mutex(true, "Local\\TurboCache_SingleInstance_Mutex", out createdNew);
                if (createdNew) break;
                _singleMutex.Dispose();
                _singleMutex = null;
                if (e.Args != null && Array.Exists(e.Args, a => a == "--elevated-restart"))
                {
                    Thread.Sleep(100);
                }
                else
                {
                    break;
                }
            }
            if (!createdNew)
            {
                // 已有实例在托盘或后台运行：发信号直接唤起原窗口
                try
                {
                    using (var ev = EventWaitHandle.OpenExisting(ShowEventName))
                    {
                        ev.Set();
                    }
                }
                catch { }
                Shutdown();
                return;
            }

            StartShowEventListener();

            DispatcherUnhandledException += (s, ex) =>
            {
                ex.Handled = true;
                if (_showingError) return;
                _showingError = true;
                try
                {
                    MessageBox.Show($"程序运行时发生异常：\n{ex.Exception.Message}", "TurboCache 错误",
                        MessageBoxButton.OK, MessageBoxImage.Error);
                }
                finally
                {
                    _showingError = false;
                }
            };
            base.OnStartup(e);
            var mainWindow = new Windows.MainWindow();
            MainWindow = mainWindow;
            mainWindow.Show();
        }

        protected override void OnExit(ExitEventArgs e)
        {
            try { _showEvent?.Dispose(); } catch { }
            try { _singleMutex?.ReleaseMutex(); _singleMutex?.Dispose(); } catch { }
            base.OnExit(e);
        }
    }
}
