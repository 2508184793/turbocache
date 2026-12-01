using System;
using System.Diagnostics;
using System.Text;

namespace TurboCache.Wpf.Services
{
    /// <summary>
    /// 基于 Windows 任务计划程序实现“开机自动启动（免 UAC 弹窗最高权限）”，
    /// 便于原盘符接管与 NAS 加速开机后静默驻留托盘生效。
    /// </summary>
    public static class AutoStartManager
    {
        private const string TaskName = "TurboCacheAutoStart";

        public static bool IsEnabled()
        {
            try
            {
                var res = RunSchtasks($"/Query /TN \"{TaskName}\"");
                return res.ExitCode == 0;
            }
            catch
            {
                return false;
            }
        }

        public static void Enable(string exePath)
        {
            if (string.IsNullOrWhiteSpace(exePath))
            {
                throw new InvalidOperationException("无法定位 TurboCache.exe 路径");
            }
            string tr = $"\\\"{exePath}\\\" --minimized";
            var args = $"/Create /TN \"{TaskName}\" /SC ONLOGON /RL HIGHEST /TR \"{tr}\" /F";
            var res = RunSchtasks(args);
            if (res.ExitCode != 0)
            {
                var msg = string.IsNullOrWhiteSpace(res.Error) ? res.Output : res.Error;
                throw new InvalidOperationException($"创建开机自启计划任务失败（请确认已以管理员身份运行）：{msg.Trim()}");
            }
        }

        public static void Disable()
        {
            var res = RunSchtasks($"/Delete /TN \"{TaskName}\" /F");
            if (res.ExitCode != 0 && IsEnabled())
            {
                var msg = string.IsNullOrWhiteSpace(res.Error) ? res.Output : res.Error;
                throw new InvalidOperationException($"取消开机自启失败：{msg.Trim()}");
            }
        }

        private struct CmdResult
        {
            public int ExitCode;
            public string Output;
            public string Error;
        }

        private static CmdResult RunSchtasks(string arguments)
        {
            var psi = new ProcessStartInfo
            {
                FileName = "schtasks.exe",
                Arguments = arguments,
                UseShellExecute = false,
                CreateNoWindow = true,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                StandardOutputEncoding = Encoding.Default,
                StandardErrorEncoding = Encoding.Default
            };
            using (var proc = Process.Start(psi))
            {
                string stdout = proc.StandardOutput.ReadToEnd();
                string stderr = proc.StandardError.ReadToEnd();
                proc.WaitForExit(8000);
                return new CmdResult
                {
                    ExitCode = proc.ExitCode,
                    Output = stdout,
                    Error = stderr
                };
            }
        }
    }
}
