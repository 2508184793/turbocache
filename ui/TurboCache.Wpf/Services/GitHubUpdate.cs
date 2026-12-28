using System;
using System.Diagnostics;
using System.IO;
using System.Net;
using System.Net.Http;
using System.Reflection;
using System.Security.Cryptography;
using System.Threading;
using System.Threading.Tasks;
using System.Web.Script.Serialization;
using System.Windows;

namespace TurboCache.Wpf.Services
{
    internal sealed class GitHubUpdate : IDisposable
    {
        private const string Repo = "2508184793/turbocache";
        internal const string Releases = "https://github.com/" + Repo + "/releases";
        internal static readonly Version Current = typeof(GitHubUpdate).Assembly.GetName().Version;
        public sealed class Asset
        {
            public string name { get; set; }
            public long size { get; set; }
            public string digest { get; set; }
        }
        public sealed class Release
        {
            public string tag_name { get; set; }
            public bool prerelease { get; set; }
            public bool draft { get; set; }
            public Asset[] assets { get; set; }
        }

        internal Version Latest { get; private set; }
        private string url, hash, staged;
        private long size;
        private readonly string target = typeof(GitHubUpdate).Assembly.Location;
        private readonly string token = Guid.NewGuid().ToString("N");

        private static HttpClient CreateHttpClient()
        {
            // Read the current Windows system proxy dynamically on each check/download
            // so proxies enabled or switched after TurboCache starts take effect immediately.
            var proxy = WebRequest.GetSystemWebProxy();
            if (proxy != null) proxy.Credentials = CredentialCache.DefaultCredentials;
            var handler = new HttpClientHandler
            {
                UseProxy = true,
                Proxy = proxy,
                SslProtocols = System.Security.Authentication.SslProtocols.Tls12
            };
            var client = new HttpClient(handler) { Timeout = Timeout.InfiniteTimeSpan };
            client.DefaultRequestHeaders.UserAgent.ParseAdd("TurboCache/" + Current.ToString(3));
            return client;
        }

        internal static async Task<GitHubUpdate> CheckAsync()
        {
            using (var http = CreateHttpClient())
            using (var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(25)))
            using (var response = await http.GetAsync(
                "https://api.github.com/repos/" + Repo + "/releases/latest?check=" + Guid.NewGuid().ToString("N"),
                timeout.Token).ConfigureAwait(false))
            {
                response.EnsureSuccessStatusCode();
                string json = await response.Content.ReadAsStringAsync().ConfigureAwait(false);
                return Parse(json);
            }
        }

        internal static GitHubUpdate Parse(string json)
        {
            var release = new JavaScriptSerializer().Deserialize<Release>(json);
            string tag = release?.tag_name ?? "";
            string number = tag.StartsWith("v", StringComparison.OrdinalIgnoreCase) ? tag.Substring(1) : tag;
            if (release == null || release.draft || release.prerelease ||
                !Version.TryParse(number, out var v) || v.Build < 0 || v.Revision >= 0 || number != v.ToString())
                throw new InvalidDataException("无法识别 GitHub 稳定版版本号。");
            var update = new GitHubUpdate { Latest = new Version(v.Major, v.Minor, v.Build, 0) };
            if (update.Latest <= Current) return update;
            var asset = Array.Find(release.assets ?? new Asset[0], a => a?.name == "TurboCache.exe");
            if (asset == null || asset.size <= 0 || asset.size > 256L * 1024 * 1024 ||
                asset.digest == null || !System.Text.RegularExpressions.Regex.IsMatch(asset.digest, @"\Asha256:[a-fA-F0-9]{64}\z"))
                throw new InvalidDataException("新版缺少可验证的 TurboCache.exe，请查看 GitHub 发布页。");
            update.size = asset.size;
            update.hash = asset.digest.Substring(7);
            update.url = Releases + "/download/" + tag + "/TurboCache.exe";
            return update;
        }

        private static string Digest(string path)
        {
            using (var sha = SHA256.Create())
            using (var file = File.OpenRead(path))
                return BitConverter.ToString(sha.ComputeHash(file)).Replace("-", "");
        }

        internal async Task DownloadAsync(IProgress<int> progress)
        {
            using (var http = CreateHttpClient())
            using (var timeout = new CancellationTokenSource(TimeSpan.FromMinutes(5)))
            using (var response = await http.GetAsync(url, HttpCompletionOption.ResponseHeadersRead, timeout.Token).ConfigureAwait(false))
            {
                response.EnsureSuccessStatusCode();
                using (var input = await response.Content.ReadAsStreamAsync().ConfigureAwait(false))
                using (timeout.Token.Register(input.Dispose))
                using (var output = new FileStream(target + "." + token + ".download", FileMode.CreateNew, FileAccess.Write, FileShare.None))
                {
                    staged = output.Name;
                    var buffer = new byte[65536];
                    int last = -1;
                    int read;
                    while ((read = await input.ReadAsync(buffer, 0, buffer.Length, timeout.Token).ConfigureAwait(false)) > 0)
                    {
                        if (output.Position + read > size) throw new InvalidDataException("下载文件过大。");
                        output.Write(buffer, 0, read);
                        int percent = (int)(output.Position * 100 / size);
                        if (percent != last) progress.Report(last = percent);
                    }
                    if (output.Length != size) throw new InvalidDataException("下载不完整。");
                    output.Flush(true);
                }
            }
            if (!Digest(staged).Equals(hash, StringComparison.OrdinalIgnoreCase))
                throw new InvalidDataException("SHA-256 校验失败，已取消更新。");
            var identity = AssemblyName.GetAssemblyName(staged);
            if (identity.Name != typeof(GitHubUpdate).Assembly.GetName().Name || identity.Version != Latest)
                throw new InvalidDataException("程序名称或版本与发布信息不符。");
        }

        // A copy of the running version waits for Windows to release the original EXE.
        internal void HandOff()
        {
            string helper = target + "." + token + ".updater.exe";
            File.Copy(target, helper);
            try
            {
                using (var ready = new EventWaitHandle(false, EventResetMode.AutoReset, @"Local\TurboCache_" + token))
                using (var parent = Process.GetCurrentProcess())
                using (var child = Process.Start(new ProcessStartInfo(helper, "--apply-update " + parent.Id + " " + token + " " + hash)
                    { UseShellExecute = false }))
                {
                    var elapsed = Stopwatch.StartNew();
                    while (!ready.WaitOne(100))
                    {
                        if (child.HasExited)
                            throw new IOException($"更新程序意外退出 (代码 {child.ExitCode})。");
                        if (elapsed.Elapsed >= TimeSpan.FromSeconds(15))
                            throw new IOException("更新程序启动超时。");
                    }
                    staged = null;
                }
            }
            catch { Delete(helper); throw; }
        }

        internal static void Apply(string[] args)
        {
            try
            {
                if (args.Length != 4 || !Guid.TryParseExact(args[2], "N", out _)) return;
                string target;
                using (var ready = EventWaitHandle.OpenExisting(@"Local\TurboCache_" + args[2]))
                using (var parent = Process.GetProcessById(int.Parse(args[1])))
                {
                    target = parent.MainModule.FileName;
                    string helper = typeof(GitHubUpdate).Assembly.Location;
                    if (!helper.Equals(target + "." + args[2] + ".updater.exe", StringComparison.OrdinalIgnoreCase)
                        || Digest(target) != Digest(helper)) throw new IOException("无法确认原程序。");
                    ready.Set();
                    if (!parent.WaitForExit(60000)) throw new IOException("原程序仍在运行，未替换。");
                }
                string file = target + "." + args[2] + ".download";
                string backup = target + "." + args[2] + ".previous";
                if (!Digest(file).Equals(args[3], StringComparison.OrdinalIgnoreCase)) throw new IOException("安装前校验失败。");
                File.Replace(file, target, backup);
                try
                {
                    using (var installed = File.OpenRead(target))
                    {
                        if (!Digest(target).Equals(args[3], StringComparison.OrdinalIgnoreCase))
                            throw new IOException("替换后校验失败，已取消启动。");
                        using (var started = new EventWaitHandle(false, EventResetMode.ManualReset, StartupEvent(args[2])))
                        using (var child = Process.Start(new ProcessStartInfo(target, "--updated " + args[2]) { UseShellExecute = false }))
                        {
                            var elapsed = Stopwatch.StartNew();
                            while (!started.WaitOne(250))
                            {
                                if (child.HasExited)
                                    throw new IOException("新版启动失败，已恢复旧版。");
                                if (elapsed.Elapsed >= TimeSpan.FromMinutes(3))
                                {
                                    MessageBox.Show("新版仍在运行，启动确认超时。旧版保留在 " + backup, "TurboCache 更新");
                                    return;
                                }
                            }
                        }
                    }
                }
                catch
                {
                    File.Replace(backup, target, null);
                    Process.Start(target);
                    throw;
                }
                Delete(backup);
            }
            catch (Exception ex) { MessageBox.Show(ex.Message, "TurboCache 更新失败"); }
        }

        private static string StartupEvent(string token) => @"Local\TurboCache_Started_" + token;

        internal static EventWaitHandle OpenStartupEvent(string token)
        {
            if (!Guid.TryParseExact(token, "N", out _)) return null;
            try { return EventWaitHandle.OpenExisting(StartupEvent(token)); }
            catch (WaitHandleCannotBeOpenedException) { return null; } // v1.0.6 updater
        }

        internal static async Task CleanupAsync(string token)
        {
            if (!Guid.TryParseExact(token, "N", out _)) return;
            string file = typeof(GitHubUpdate).Assembly.Location + "." + token + ".updater.exe";
            for (int i = 0; i < 20 && File.Exists(file); i++)
            {
                await Task.Delay(500).ConfigureAwait(false);
                Delete(file);
            }
        }

        private static void Delete(string file) { try { File.Delete(file); } catch { } }
        public void Dispose() { if (staged != null) Delete(staged); }
    }
}
