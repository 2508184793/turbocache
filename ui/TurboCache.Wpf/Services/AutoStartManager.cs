using System;
using System.Diagnostics;
using System.IO;
using System.Security;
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
            string escapedExe = SecurityElement.Escape(exePath);
            string escapedDir = SecurityElement.Escape(Path.GetDirectoryName(exePath) ?? "");
            string xml = $@"<?xml version=""1.0"" encoding=""UTF-16""?>
<Task version=""1.2"" xmlns=""http://schemas.microsoft.com/windows/2004/02/mit/task"">
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id=""Author"">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>false</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context=""Author"">
    <Exec>
      <Command>{escapedExe}</Command>
      <Arguments>--minimized</Arguments>
      <WorkingDirectory>{escapedDir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>";

            string tempXml = Path.Combine(Path.GetTempPath(), $"turbocache_autostart_{Guid.NewGuid():N}.xml");
            try
            {
                File.WriteAllText(tempXml, xml, Encoding.Unicode);
                var args = $"/Create /TN \"{TaskName}\" /XML \"{tempXml}\" /F";
                var res = RunSchtasks(args);
                if (res.ExitCode != 0)
                {
                    var msg = string.IsNullOrWhiteSpace(res.Error) ? res.Output : res.Error;
                    throw new InvalidOperationException($"创建开机自启计划任务失败（请确认已以管理员身份运行）：{msg.Trim()}");
                }
            }
            finally
            {
                try { if (File.Exists(tempXml)) File.Delete(tempXml); } catch { }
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
                if (proc == null)
                {
                    return new CmdResult { ExitCode = -1, Output = "", Error = "无法启动 schtasks.exe" };
                }
                var outTask = proc.StandardOutput.ReadToEndAsync();
                var errTask = proc.StandardError.ReadToEndAsync();
                if (!proc.WaitForExit(8000))
                {
                    try { proc.Kill(); } catch { }
                    return new CmdResult { ExitCode = -1, Output = "", Error = "执行 schtasks.exe 超时" };
                }
                string stdout = outTask.Wait(1000) ? outTask.Result : "";
                string stderr = errTask.Wait(1000) ? errTask.Result : "";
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
