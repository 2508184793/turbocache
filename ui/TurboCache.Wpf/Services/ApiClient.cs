using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.Http;
using System.Reflection;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Web.Script.Serialization;
using TurboCache.Wpf.Models;

namespace TurboCache.Wpf.Services
{
    public class ApiException : Exception
    {
        public HttpStatusCode StatusCode { get; }
        public bool AllowSkipFlush { get; }

        public ApiException(HttpStatusCode statusCode, string message, bool allowSkipFlush = false) : base(message)
        {
            StatusCode = statusCode;
            AllowSkipFlush = allowSkipFlush;
        }
    }

    public class ApiClient
    {
        private readonly HttpClient _http;
        private readonly HttpClient _longHttp;
        private readonly HttpClient _infiniteHttp;
        private readonly JavaScriptSerializer _json;
        private string _cachedToken;
        public string BaseUrl { get; }

        private static HttpClient CreateLocalHttpClient(TimeSpan timeout) =>
            new HttpClient(new HttpClientHandler { UseProxy = false }) { Timeout = timeout };

        public ApiClient(string baseUrl = "http://127.0.0.1:17890")
        {
            BaseUrl = baseUrl.TrimEnd('/');
            _http = CreateLocalHttpClient(TimeSpan.FromSeconds(45));
            _longHttp = CreateLocalHttpClient(TimeSpan.FromSeconds(180));
            _infiniteHttp = CreateLocalHttpClient(Timeout.InfiniteTimeSpan);
            _json = new JavaScriptSerializer { MaxJsonLength = int.MaxValue };
        }

        private string LoadAuthToken(bool forceReload = false)
        {
            if (!forceReload && !string.IsNullOrEmpty(_cachedToken))
                return _cachedToken;
            try
            {
                var tokenPath = Path.Combine(
                    Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                    "TurboCache", "service.token");
                if (File.Exists(tokenPath))
                {
                    _cachedToken = File.ReadAllText(tokenPath).Trim();
                    return _cachedToken;
                }
            }
            catch { }
            return "";
        }

        private HttpRequestMessage CreateRequest(HttpMethod method, string path, string jsonBody = null, bool forceReloadToken = false)
        {
            var req = new HttpRequestMessage(method, $"{BaseUrl}{path}");
            var token = LoadAuthToken(forceReloadToken);
            if (!string.IsNullOrEmpty(token))
            {
                req.Headers.TryAddWithoutValidation("X-TurboCache-Token", token);
            }
            if (jsonBody != null)
            {
                req.Content = new StringContent(jsonBody, Encoding.UTF8, "application/json");
            }
            return req;
        }

        public async Task<bool> CheckHealthAsync()
        {
            var health = await GetHealthVersionAsync().ConfigureAwait(false);
            return health.ok;
        }

        private async Task<(bool ok, string version, int pid)> GetHealthVersionAsync()
        {
            try
            {
                using (var resp = await _http.GetAsync($"{BaseUrl}/api/health").ConfigureAwait(false))
                {
                    if (!resp.IsSuccessStatusCode) return (false, null, 0);
                    var raw = await resp.Content.ReadAsStringAsync().ConfigureAwait(false);
                    var dict = _json.Deserialize<Dictionary<string, object>>(raw);
                    string ver = dict != null && dict.TryGetValue("version", out var v) ? v?.ToString() : null;
                    int pid = dict != null && dict.TryGetValue("process_id", out var id) ? Convert.ToInt32(id) : 0;
                    return (true, ver, pid);
                }
            }
            catch
            {
                return (false, null, 0);
            }
        }

        public async Task<bool> HasMatchingEngineAsync()
        {
            return (await GetHealthVersionAsync().ConfigureAwait(false)).version == CurrentAppVersion();
        }

        private static string CurrentAppVersion()
        {
            var v = Assembly.GetExecutingAssembly().GetName().Version;
            return v != null ? $"{v.Major}.{v.Minor}.{v.Build}" : null;
        }

        public static bool IsCurrentProcessAdmin()
        {
            try
            {
                using (var id = WindowsIdentity.GetCurrent())
                {
                    return new WindowsPrincipal(id).IsInRole(WindowsBuiltInRole.Administrator);
                }
            }
            catch
            {
                return false;
            }
        }

        /// <summary>
        /// 若后台 Rust 引擎服务未运行，优先从内嵌资源自动释放并静默启动 turbocache-service.exe（支持单文件双击运行）
        /// </summary>
        public async Task<bool> EnsureServiceRunningAsync(bool updating = false)
        {
            var health = await GetHealthVersionAsync().ConfigureAwait(false);
            if (health.ok)
            {
                bool versionMatches = health.version == CurrentAppVersion();
                bool needRestart = !versionMatches;
                if (versionMatches && IsCurrentProcessAdmin())
                {
                    try
                    {
                        var info = await GetSystemInfoAsync().ConfigureAwait(false);
                        if (info != null && !info.is_admin)
                        {
                            needRestart = true;
                        }
                    }
                    catch
                    {
                        return true;
                    }
                }

                if (!needRestart)
                {
                    return true;
                }

                // 尝试平滑关闭旧权限/旧版本后台服务；若因离线脏数据被 409 拦截则保持现状以防数据丢失
                try
                {
                    await ShutdownServiceAsync().ConfigureAwait(false);
                    for (int i = 0; i < 30; i++)
                    {
                        await Task.Delay(150).ConfigureAwait(false);
                        if (!await CheckHealthAsync().ConfigureAwait(false)) break;
                    }
                    if (await CheckHealthAsync().ConfigureAwait(false)) return versionMatches;
                }
                catch
                {
                    return versionMatches;
                }
            }

            var exeDir = AppDomain.CurrentDomain.BaseDirectory;
            var extractDir = Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "TurboCache", "bin");
            var extractedExe = Path.Combine(extractDir, "turbocache-service.exe");

            string[] candidates;
            using (var stream = Assembly.GetExecutingAssembly().GetManifestResourceStream("turbocache-service.exe"))
            {
                if (stream != null)
                {
                    try
                    {
                        Directory.CreateDirectory(extractDir);
                        ExtractEngine(stream, extractedExe);
                    }
                    catch (Exception ex) when (ex is IOException || ex is UnauthorizedAccessException)
                    {
                        return false;
                    }
                    candidates = new[] { extractedExe };
                }
                else
                {
                    candidates = new[]
                    {
                        Path.Combine(exeDir, "turbocache-service.exe"),
                        Path.GetFullPath(Path.Combine(exeDir, @"..\..\..\..\target\release\turbocache-service.exe")),
                        Path.GetFullPath(Path.Combine(exeDir, @"..\..\..\..\target\debug\turbocache-service.exe")),
                    };
                }
            }

            foreach (var path in candidates)
            {
                if (File.Exists(path))
                {
                    try
                    {
                        using (var proc = Process.Start(new ProcessStartInfo
                        {
                            FileName = path,
                            UseShellExecute = false,
                            CreateNoWindow = true,
                            WorkingDirectory = Path.GetDirectoryName(path)
                        }))
                        {
                            // 若进程仍在运行（如正在恢复大型 L2 索引），等待其完成就绪，避免重复拉起多个服务实例
                            int attempts = updating ? 400 : 60;
                            for (int i = 0; i < attempts; i++)
                            {
                                await Task.Delay(150).ConfigureAwait(false);
                                var started = await GetHealthVersionAsync().ConfigureAwait(false);
                                if (started.ok) return started.version == CurrentAppVersion();
                                if (proc != null && proc.HasExited) break;
                            }
                            if (proc != null && !proc.HasExited)
                            {
                                return (await GetHealthVersionAsync().ConfigureAwait(false)).version == CurrentAppVersion();
                            }
                        }
                    }
                    catch
                    {
                        // ignore and try next
                    }
                }
            }
            return false;
        }

        private static void ExtractEngine(Stream stream, string path)
        {
            using (var sha = SHA256.Create())
            {
                byte[] expected = sha.ComputeHash(stream);
                if (File.Exists(path))
                {
                    using (var current = File.OpenRead(path))
                        if (expected.SequenceEqual(sha.ComputeHash(current))) return;
                }
                string temp = path + "." + Guid.NewGuid().ToString("N") + ".tmp";
                try
                {
                    stream.Position = 0;
                    using (var file = new FileStream(temp, FileMode.CreateNew, FileAccess.ReadWrite, FileShare.None))
                    {
                        stream.CopyTo(file);
                        file.Flush(true);
                        file.Position = 0;
                        if (!expected.SequenceEqual(sha.ComputeHash(file)))
                            throw new IOException("内嵌引擎校验失败。");
                    }
                    if (File.Exists(path)) File.Replace(temp, path, null);
                    else File.Move(temp, path);
                }
                finally { if (File.Exists(temp)) File.Delete(temp); }
            }
        }

        public async Task StopForUpdateAsync()
        {
            var health = await GetHealthVersionAsync().ConfigureAwait(false);
            if (health.version != CurrentAppVersion() || health.pid <= 0)
                throw new InvalidOperationException("无法确认运行中的引擎版本，请重启软件后再更新。");
            using (var process = Process.GetProcessById(health.pid))
            {
                // Keep the original process handle even if Windows reuses its PID.
                _ = process.Handle;
                string response = await SendJsonAsync(HttpMethod.Post, "/api/shutdown-for-update", null, _longHttp)
                    .ConfigureAwait(false);
                var reply = _json.Deserialize<Dictionary<string, object>>(response);
                if (reply == null || !reply.TryGetValue("process_id", out var id) || Convert.ToInt32(id) != health.pid)
                    throw new IOException("引擎退出确认无效，已取消安装。");
                if (!await Task.Run(() => process.WaitForExit(60000)).ConfigureAwait(false))
                    throw new TimeoutException("引擎仍在关闭，已取消安装。");
                if (process.ExitCode != 0)
                    throw new IOException("引擎关闭异常，已取消安装。请查看服务日志并重新启动。");
            }
        }

        public async Task<SystemInfo> GetSystemInfoAsync()
        {
            var raw = await GetRawAsync("/api/system").ConfigureAwait(false);
            return _json.Deserialize<SystemInfo>(raw);
        }

        public async Task<List<ThroughputSample>> GetHistoryAsync(string taskId)
        {
            var raw = await GetRawAsync($"/api/tasks/{Uri.EscapeDataString(taskId)}/history").ConfigureAwait(false);
            return _json.Deserialize<List<ThroughputSample>>(raw);
        }

        public async Task<List<TaskSummary>> GetTrayTasksAsync()
        {
            var raw = await GetRawAsync("/api/tray").ConfigureAwait(false);
            return _json.Deserialize<List<TaskSummary>>(raw);
        }

        public async Task<TaskListResponse> GetTasksAsync()
        {
            var raw = await GetRawAsync("/api/tasks").ConfigureAwait(false);
            return _json.Deserialize<TaskListResponse>(raw) ?? new TaskListResponse();
        }

        public async Task<TaskSummary> CreateTaskAsync(CacheTaskConfig cfg)
        {
            var raw = await SendJsonAsync(HttpMethod.Post, "/api/tasks", cfg, _infiniteHttp).ConfigureAwait(false);
            return _json.Deserialize<TaskSummary>(raw);
        }

        public async Task UpdateTaskAsync(string taskId, CacheTaskConfig cfg)
        {
            await SendJsonAsync(HttpMethod.Put, $"/api/tasks/{taskId}", cfg, _infiniteHttp).ConfigureAwait(false);
        }

        public async Task DeleteTaskAsync(string taskId)
        {
            await SendJsonAsync(HttpMethod.Delete, $"/api/tasks/{taskId}", null, _infiniteHttp).ConfigureAwait(false);
        }

        public async Task TaskActionAsync(string taskId, string action, object body = null)
        {
            var client = (action == "pause" || action == "resume" || action == "flush" || action == "clear")
                ? _infiniteHttp
                : _http;
            await SendJsonAsync(HttpMethod.Post, $"/api/tasks/{taskId}/{action}", body, client).ConfigureAwait(false);
        }

        public async Task<TaskSummary> EjectTaskAsync(string taskId)
        {
            var raw = await SendJsonAsync(HttpMethod.Post, $"/api/tasks/{taskId}/eject", null, _infiniteHttp).ConfigureAwait(false);
            return _json.Deserialize<TaskSummary>(raw);
        }

        public async Task CheckDevicesAsync()
        {
            await SendJsonAsync(HttpMethod.Post, "/api/device-check", null).ConfigureAwait(false);
        }

        public async Task<List<L2StorageVolume>> GetL2StoragesAsync()
        {
            var raw = await GetRawAsync("/api/l2").ConfigureAwait(false);
            var wrap = _json.Deserialize<L2ListResponse>(raw);
            return wrap?.storages ?? new List<L2StorageVolume>();
        }

        public async Task<L2StorageVolume> CreateL2StorageAsync(string name, string path, long sizeMb, bool shared)
        {
            var raw = await SendJsonAsync(HttpMethod.Post, "/api/l2", new
            {
                name,
                path,
                size_mb = sizeMb,
                shared
            }, _longHttp).ConfigureAwait(false);
            return _json.Deserialize<L2StorageVolume>(raw);
        }

        public async Task DeleteL2StorageAsync(string id)
        {
            await SendJsonAsync(HttpMethod.Delete, $"/api/l2/{id}", null).ConfigureAwait(false);
        }

        public async Task<L2StorageVolume> UpdateL2StorageAsync(string id, string name, long sizeMb)
        {
            var raw = await SendJsonAsync(HttpMethod.Put, $"/api/l2/{id}", new
            {
                name,
                size_mb = sizeMb
            }, _infiniteHttp).ConfigureAwait(false);
            return _json.Deserialize<L2StorageVolume>(raw);
        }

        public async Task ClearL2StorageAsync(string id)
        {
            await SendJsonAsync(HttpMethod.Post, $"/api/l2/{id}/clear", null, _infiniteHttp).ConfigureAwait(false);
        }

        public async Task UnbindL2StorageAsync(string id)
        {
            await SendJsonAsync(HttpMethod.Post, $"/api/l2/{id}/unbind", null, _infiniteHttp).ConfigureAwait(false);
        }

        public async Task<DirtySummary> GetDirtySummaryAsync(bool throwOnError = false)
        {
            try
            {
                var raw = await GetRawAsync("/api/dirty-summary").ConfigureAwait(false);
                return _json.Deserialize<DirtySummary>(raw) ?? new DirtySummary();
            }
            catch
            {
                if (throwOnError) throw;
                return new DirtySummary();
            }
        }

        public async Task FlushAllAsync(bool sleepOnly = false)
        {
            var client = sleepOnly ? _http : _infiniteHttp;
            await SendJsonAsync(HttpMethod.Post, "/api/flush-all", new { sleep_only = sleepOnly }, client).ConfigureAwait(false);
        }

        public async Task ShutdownServiceAsync()
        {
            try
            {
                await SendJsonAsync(HttpMethod.Post, "/api/shutdown", null, _longHttp).ConfigureAwait(false);
            }
            catch (ApiException)
            {
                // 服务端显式返回 HTTP 409 / 5xx 拒绝退出（如离线任务仍有脏数据）必须上抛，不能静默吞掉
                throw;
            }
            catch (HttpRequestException)
            {
                // 服务可能已先退出关闭连接，视为已退出
            }
            catch (IOException)
            {
            }
            catch (TaskCanceledException)
            {
            }
        }

        public async Task ShutdownWithoutSourceFlushAsync()
        {
            await SendJsonAsync(HttpMethod.Post, "/api/shutdown-without-flush", null, _longHttp,
                notFoundMessage: "TurboCache 仍连接到旧后台，该版本不支持不刷盘退出。\n\n"
                    + "请在任务管理器的「详细信息」中结束 turbocache-service.exe，再打开新版 TurboCache。"
                    + "结束进程可能丢失尚未写回的数据。").ConfigureAwait(false);
        }

        public async Task<BenchmarkReport> RunTaskBenchmarkAsync(
            string taskId,
            long sizeMb,
            string volumeLetter,
            string suite = "full",
            long? multiFileCount = null,
            int? multiFileKb = null,
            bool multiFileRandom = false,
            CancellationToken cancellationToken = default)
        {
            var path = $"/api/tasks/{Uri.EscapeDataString(taskId)}/benchmark";
            var raw = await SendJsonAsync(
                HttpMethod.Post,
                path,
                new
                {
                    data_size_mb = sizeMb,
                    volume_letter = volumeLetter,
                    suite = suite,
                    multi_file_count = multiFileCount,
                    multi_file_kb = multiFileKb,
                    multi_file_random = multiFileRandom,
                },
                _infiniteHttp,
                cancellationToken: cancellationToken).ConfigureAwait(false);
            return _json.Deserialize<BenchmarkReport>(raw);
        }

        private async Task<string> GetRawAsync(string path)
        {
            HttpResponseMessage resp = null;
            try
            {
                using (var req = CreateRequest(HttpMethod.Get, path))
                {
                    resp = await _http.SendAsync(req).ConfigureAwait(false);
                }
                if (resp.StatusCode == HttpStatusCode.Unauthorized)
                {
                    resp.Dispose();
                    using (var req = CreateRequest(HttpMethod.Get, path, forceReloadToken: true))
                    {
                        resp = await _http.SendAsync(req).ConfigureAwait(false);
                    }
                }
                var text = await resp.Content.ReadAsStringAsync().ConfigureAwait(false);
                if (!resp.IsSuccessStatusCode)
                {
                    throw CreateApiException(resp.StatusCode, text);
                }
                return text;
            }
            finally
            {
                resp?.Dispose();
            }
        }

        private async Task<string> SendJsonAsync(HttpMethod method, string path, object body,
            HttpClient client = null, string notFoundMessage = null, CancellationToken cancellationToken = default)
        {
            client = client ?? _http;
            var json = body != null ? _json.Serialize(body) : null;
            HttpResponseMessage resp = null;
            try
            {
                using (var req = CreateRequest(method, path, json))
                {
                    resp = await client.SendAsync(req, cancellationToken).ConfigureAwait(false);
                }
                if (resp.StatusCode == HttpStatusCode.Unauthorized)
                {
                    resp.Dispose();
                    using (var req = CreateRequest(method, path, json, forceReloadToken: true))
                    {
                        resp = await client.SendAsync(req, cancellationToken).ConfigureAwait(false);
                    }
                }
                var text = await resp.Content.ReadAsStringAsync().ConfigureAwait(false);
                if (!resp.IsSuccessStatusCode)
                {
                    if (resp.StatusCode == HttpStatusCode.NotFound && notFoundMessage != null)
                        throw new InvalidOperationException(notFoundMessage);
                    throw CreateApiException(resp.StatusCode, text);
                }
                return text;
            }
            finally
            {
                resp?.Dispose();
            }
        }

        private ApiException CreateApiException(HttpStatusCode statusCode, string raw)
        {
            try
            {
                var dict = _json.Deserialize<Dictionary<string, object>>(raw);
                if (dict != null)
                {
                    string message = dict.ContainsKey("error") ? (dict["error"]?.ToString() ?? raw) : raw;
                    bool allowSkipFlush = dict.TryGetValue("allow_skip_flush", out var flag)
                        && flag is bool b && b;
                    return new ApiException(statusCode, message, allowSkipFlush);
                }
            }
            catch { }
            return new ApiException(statusCode, raw);
        }
    }
}
