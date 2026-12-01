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

        public static bool StartMinimized { get; private set; }

        public static void ReleaseSingleInstanceMutex()
        {
            try { _showEvent?.Dispose(); _showEvent = null; } catch { }
            try { _singleMutex?.ReleaseMutex(); } catch { }
            try { _singleMutex?.Dispose(); _singleMutex = null; } catch { }
        }

        protected override void OnStartup(StartupEventArgs e)
        {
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

            SessionEnding += (s, ev) =>
            {
                try
                {
                    if (MainWindow is Windows.MainWindow mw)
                    {
                        mw.ShutdownServiceBlocking();
                    }
                }
                catch { }
            };

            _showEvent = new EventWaitHandle(false, EventResetMode.AutoReset, ShowEventName);
            var listenThread = new Thread(() =>
            {
                while (true)
                {
                    try
                    {
                        _showEvent.WaitOne();
                        Dispatcher.BeginInvoke(new Action(() =>
                        {
                            if (MainWindow is Windows.MainWindow mw)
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
        }

        protected override void OnExit(ExitEventArgs e)
        {
            try { _showEvent?.Dispose(); } catch { }
            try { _singleMutex?.ReleaseMutex(); _singleMutex?.Dispose(); } catch { }
            base.OnExit(e);
        }
    }
}
