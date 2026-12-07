using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Net.Http;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Web.Script.Serialization;
using TurboCache.Wpf.Models;

namespace TurboCache.Wpf.Services
{
    public class ApiClient
    {
        private readonly HttpClient _http;
        private readonly HttpClient _longHttp;
        private readonly JavaScriptSerializer _json;
        private string _cachedToken;
        public string BaseUrl { get; }

        public ApiClient(string baseUrl = "http://127.0.0.1:17890")
        {
            BaseUrl = baseUrl.TrimEnd('/');
            _http = new HttpClient { Timeout = TimeSpan.FromSeconds(45) };
            _longHttp = new HttpClient { Timeout = TimeSpan.FromSeconds(180) };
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
            try
            {
                var resp = await _http.GetAsync($"{BaseUrl}/api/health");
                return resp.IsSuccessStatusCode;
            }
            catch
            {
                return false;
            }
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
        public async Task<bool> EnsureServiceRunningAsync()
        {
            if (await CheckHealthAsync())
            {
                // 若当前 UI 已提权为管理员，但后台仍是旧的普通权限服务，则平滑重启后台服务以继承管理员权限
                if (IsCurrentProcessAdmin())
                {
                    try
                    {
                        var info = await GetSystemInfoAsync();
                        if (info != null && !info.is_admin)
                        {
                            await ShutdownServiceAsync();
                            for (int i = 0; i < 20; i++)
                            {
                                await Task.Delay(120);
                                if (!await CheckHealthAsync()) break;
                            }
                        }
                        else
                        {
                            return true;
                        }
                    }
                    catch
                    {
                        return true;
                    }
                }
                else
                {
                    return true;
                }
            }

            var exeDir = AppDomain.CurrentDomain.BaseDirectory;
            var extractDir = Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "TurboCache", "bin");
            var extractedExe = Path.Combine(extractDir, "turbocache-service.exe");

            // 1. 尝试从单文件 EXE 内嵌资源释放最新引擎
            try
            {
                var asm = System.Reflection.Assembly.GetExecutingAssembly();
                using (var stream = asm.GetManifestResourceStream("turbocache-service.exe"))
                {
                    if (stream != null)
                    {
                        Directory.CreateDirectory(extractDir);
                        bool needWrite = !File.Exists(extractedExe) || new FileInfo(extractedExe).Length != stream.Length;
                        if (!needWrite)
                        {
                            using (var sha = SHA256.Create())
                            using (var cached = File.OpenRead(extractedExe))
                            {
                                needWrite = !sha.ComputeHash(cached).SequenceEqual(sha.ComputeHash(stream));
                                stream.Position = 0;
                            }
                        }
                        if (needWrite)
                        {
                            using (var fs = File.Create(extractedExe))
                            {
                                stream.CopyTo(fs);
                            }
                        }
                    }
                }
            }
            catch
            {
                // 如果文件正被占用或释放失败，继续尝试候选路径
            }

            var candidates = new[]
            {
                extractedExe,
                Path.Combine(exeDir, "turbocache-service.exe"),
                Path.GetFullPath(Path.Combine(exeDir, @"..\..\..\..\target\release\turbocache-service.exe")),
                Path.GetFullPath(Path.Combine(exeDir, @"..\..\..\..\target\debug\turbocache-service.exe")),
            };

            foreach (var path in candidates)
            {
                if (File.Exists(path))
                {
                    try
                    {
                        Process.Start(new ProcessStartInfo
                        {
                            FileName = path,
                            UseShellExecute = false,
                            CreateNoWindow = true,
                            WorkingDirectory = Path.GetDirectoryName(path)
                        });
                        for (int i = 0; i < 20; i++)
                        {
                            await Task.Delay(150);
                            if (await CheckHealthAsync()) return true;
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

        public async Task<SystemInfo> GetSystemInfoAsync()
        {
            var raw = await GetRawAsync("/api/system");
            return _json.Deserialize<SystemInfo>(raw);
        }

        public async Task<TaskListResponse> GetTasksAsync()
        {
            var raw = await GetRawAsync("/api/tasks");
            return _json.Deserialize<TaskListResponse>(raw) ?? new TaskListResponse();
        }

        public async Task<TaskSummary> CreateTaskAsync(CacheTaskConfig cfg)
        {
            var raw = await SendJsonAsync(HttpMethod.Post, "/api/tasks", cfg);
            return _json.Deserialize<TaskSummary>(raw);
        }

        public async Task UpdateTaskAsync(string taskId, CacheTaskConfig cfg)
        {
            await SendJsonAsync(HttpMethod.Put, $"/api/tasks/{taskId}", cfg);
        }

        public async Task DeleteTaskAsync(string taskId)
        {
            await SendJsonAsync(HttpMethod.Delete, $"/api/tasks/{taskId}", null);
        }

        public async Task TaskActionAsync(string taskId, string action, object body = null)
        {
            if (action == "pause" || action == "resume")
            {
                using (var client = new HttpClient { Timeout = System.Threading.Timeout.InfiniteTimeSpan })
                    await SendJsonAsync(HttpMethod.Post, $"/api/tasks/{taskId}/{action}", body, client);
            }
            else
            {
                await SendJsonAsync(HttpMethod.Post, $"/api/tasks/{taskId}/{action}", body);
            }
        }

        public async Task<TaskSummary> EjectTaskAsync(string taskId)
        {
            using (var client = new HttpClient { Timeout = System.Threading.Timeout.InfiniteTimeSpan })
            {
                var raw = await SendJsonAsync(HttpMethod.Post, $"/api/tasks/{taskId}/eject", null, client);
                return _json.Deserialize<TaskSummary>(raw);
            }
        }

        public async Task CheckDevicesAsync()
        {
            await SendJsonAsync(HttpMethod.Post, "/api/device-check", null);
        }

        public async Task<List<L2StorageVolume>> GetL2StoragesAsync()
        {
            var raw = await GetRawAsync("/api/l2");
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
            });
            return _json.Deserialize<L2StorageVolume>(raw);
        }

        public async Task DeleteL2StorageAsync(string id)
        {
            await SendJsonAsync(HttpMethod.Delete, $"/api/l2/{id}", null);
        }

        public async Task<L2StorageVolume> UpdateL2StorageAsync(string id, string name, long sizeMb)
        {
            var raw = await SendJsonAsync(HttpMethod.Put, $"/api/l2/{id}", new
            {
                name,
                size_mb = sizeMb
            });
            return _json.Deserialize<L2StorageVolume>(raw);
        }

        public async Task ClearL2StorageAsync(string id)
        {
            await SendJsonAsync(HttpMethod.Post, $"/api/l2/{id}/clear", null);
        }

        public async Task UnbindL2StorageAsync(string id)
        {
            await SendJsonAsync(HttpMethod.Post, $"/api/l2/{id}/unbind", null);
        }

        public async Task<DirtySummary> GetDirtySummaryAsync()
        {
            try
            {
                var raw = await GetRawAsync("/api/dirty-summary");
                return _json.Deserialize<DirtySummary>(raw) ?? new DirtySummary();
            }
            catch
            {
                return new DirtySummary();
            }
        }

        public async Task FlushAllAsync(bool sleepOnly = false)
        {
            var json = _json.Serialize(new { sleep_only = sleepOnly });
            var resp = await _longHttp.SendAsync(CreateRequest(HttpMethod.Post, "/api/flush-all", json));
            if (resp.StatusCode == System.Net.HttpStatusCode.Unauthorized)
            {
                resp = await _longHttp.SendAsync(CreateRequest(HttpMethod.Post, "/api/flush-all", json, forceReloadToken: true));
            }
            var text = await resp.Content.ReadAsStringAsync();
            if (!resp.IsSuccessStatusCode)
            {
                throw new Exception(ExtractError(text));
            }
        }

        public async Task ShutdownServiceAsync()
        {
            try
            {
                await SendJsonAsync(HttpMethod.Post, "/api/shutdown", null);
            }
            catch
            {
                // 忽略已退出情况
            }
        }

        internal void ShutdownServiceForSessionEnding(TimeSpan timeout)
        {
            using (var cancellation = new CancellationTokenSource(timeout))
            {
                // The session-ending handler waits synchronously on the WPF thread.
                Task.Run(() => ShutdownServiceForSessionEndingAsync(cancellation.Token))
                    .GetAwaiter().GetResult();
            }
        }

        private async Task ShutdownServiceForSessionEndingAsync(CancellationToken cancellationToken)
        {
            using (var response = await _http.GetAsync($"{BaseUrl}/api/health", cancellationToken))
            {
                response.EnsureSuccessStatusCode();
                var health = _json.Deserialize<Dictionary<string, object>>(await response.Content.ReadAsStringAsync());
                if (!health.TryGetValue("process_id", out var id) || !(id is int processId) || processId <= 0)
                    throw new InvalidOperationException("TurboCache 后台未返回进程 ID");

                using (var service = Process.GetProcessById(processId))
                {
                    await SendJsonAsync(HttpMethod.Post, "/api/shutdown", new { ending_session = true },
                        cancellationToken: cancellationToken);
                    // The HTTP acknowledgement precedes saving the index and restoring the mounts.
                    while (!service.WaitForExit(100))
                    {
                        cancellationToken.ThrowIfCancellationRequested();
                    }
                }
            }
        }

        public async Task ShutdownWithoutSourceFlushAsync()
        {
            await SendJsonAsync(HttpMethod.Post, "/api/shutdown-without-flush", null, _longHttp,
                notFoundMessage: "TurboCache 仍连接到旧后台，该版本不支持不刷盘退出。\n\n"
                    + "请在任务管理器的「详细信息」中结束 turbocache-service.exe，再打开新版 TurboCache。"
                    + "结束进程可能丢失尚未写回的数据。");
        }

        public async Task<BenchmarkReport> RunTaskBenchmarkAsync(
            string taskId,
            long sizeMb,
            string volumeLetter,
            string suite = "full",
            long? multiFileCount = null,
            int? multiFileKb = null,
            bool multiFileRandom = false)
        {
            var path = $"/api/tasks/{Uri.EscapeDataString(taskId)}/benchmark";
            using (var client = new HttpClient { Timeout = System.Threading.Timeout.InfiniteTimeSpan })
            {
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
                    client);
                return _json.Deserialize<BenchmarkReport>(raw);
            }
        }

        private async Task<string> GetRawAsync(string path)
        {
            var resp = await _http.SendAsync(CreateRequest(HttpMethod.Get, path));
            if (resp.StatusCode == System.Net.HttpStatusCode.Unauthorized)
            {
                resp = await _http.SendAsync(CreateRequest(HttpMethod.Get, path, forceReloadToken: true));
            }
            var text = await resp.Content.ReadAsStringAsync();
            if (!resp.IsSuccessStatusCode)
            {
                throw new Exception(ExtractError(text));
            }
            return text;
        }

        private async Task<string> SendJsonAsync(HttpMethod method, string path, object body,
            HttpClient client = null, string notFoundMessage = null, CancellationToken cancellationToken = default)
        {
            client = client ?? _http;
            var json = body != null ? _json.Serialize(body) : null;
            var resp = await client.SendAsync(CreateRequest(method, path, json), cancellationToken);
            if (resp.StatusCode == System.Net.HttpStatusCode.Unauthorized)
            {
                resp = await client.SendAsync(CreateRequest(method, path, json, forceReloadToken: true), cancellationToken);
            }
            var text = await resp.Content.ReadAsStringAsync();
            if (!resp.IsSuccessStatusCode)
            {
                if (resp.StatusCode == System.Net.HttpStatusCode.NotFound && notFoundMessage != null)
                    throw new InvalidOperationException(notFoundMessage);
                throw new Exception(ExtractError(text));
            }
            return text;
        }

        private string ExtractError(string raw)
        {
            try
            {
                var dict = _json.Deserialize<Dictionary<string, object>>(raw);
                if (dict != null && dict.ContainsKey("error"))
                    return dict["error"]?.ToString() ?? raw;
            }
            catch { }
            return raw;
        }
    }
}
