using System;
using System.ComponentModel;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Data;
using Microsoft.Win32;
using TurboCache.Wpf.Models;
using TurboCache.Wpf.Services;

namespace TurboCache.Wpf.Windows
{
    public partial class BenchmarkWindow : Window
    {
        private const int ClipboardBusy = unchecked((int)0x800401D0);
        private readonly ApiClient _api;
        private readonly string _taskId;
        private readonly string _taskTitle;
        private BenchmarkReport _lastReport;
        private bool _copyingReport;
        private bool _running;
        private bool _isClosed;
        private CancellationTokenSource _runCts;

        public BenchmarkWindow(ApiClient api, TaskSummary task)
        {
            InitializeComponent();
            _api = api;
            _taskId = task.config.id;
            _taskTitle = task.TitleText;
            Closing += BenchmarkWindow_Closing;
            Closed += (_, __) =>
            {
                _isClosed = true;
                _runCts?.Cancel();
                _runCts?.Dispose();
                _runCts = null;
            };
            TxtTask.Text = task.TitleText;
            SetPaths(task.backend_mode);

            long l1 = task.config?.l1_size_mb ?? 0;
            long l2 = task.config?.l2_enabled == true ? task.config.l2_size_mb : 0;
            bool defer = task.config?.defer_write?.enabled == true;
            TxtConfigBadge.Text = $"L1 {l1} MiB · L2 {l2} MiB · {(defer ? "延迟写入" : "直写模式")}";

            if (task.mounted_drives?.Count > 1)
            {
                CmbBenchmarkVolume.ItemsSource = task.mounted_drives;
                CmbBenchmarkVolume.SelectedIndex = 0;
                CmbBenchmarkVolume.Visibility = Visibility.Visible;
                CmbBenchmarkVolume.ToolTip = "选择要对比的原盘符";
            }
            UpdateSuiteInputs();
        }

        private string SelectedSuite => (CmbSuite.SelectedItem as ComboBoxItem)?.Tag?.ToString() ?? "full";

        private int SelectedMultiKb
        {
            get
            {
                var tag = (CmbMultiKb.SelectedItem as ComboBoxItem)?.Tag?.ToString();
                return int.TryParse(tag, out int kb) ? kb : 256;
            }
        }

        private void CmbSuite_SelectionChanged(object sender, SelectionChangedEventArgs e)
        {
            if (IsLoaded) UpdateSuiteInputs();
        }

        private void UpdateSuiteInputs()
        {
            if (TxtSizeMb == null || TxtMultiCount == null || CmbMultiKb == null) return;
            var suite = SelectedSuite;
            TxtSizeMb.IsEnabled = suite != "multi_file";
            bool hasMulti = suite != "quick";
            TxtMultiCount.IsEnabled = hasMulti;
            CmbMultiKb.IsEnabled = hasMulti;
            ChkMultiRandom.IsEnabled = hasMulti;
        }

        private void BenchmarkWindow_Closing(object sender, CancelEventArgs e)
        {
            if (_running)
            {
                var res = MessageBox.Show(
                    this,
                    "跑分测试正在运行中，关闭窗口将中止等待（后台服务完成当前步骤后自动清理临时文件）。\n\n确定关闭跑分窗口吗？",
                    "跑分正在运行",
                    MessageBoxButton.YesNo,
                    MessageBoxImage.Question,
                    MessageBoxResult.No);
                if (res != MessageBoxResult.Yes)
                {
                    e.Cancel = true;
                    return;
                }
                _runCts?.Cancel();
            }
        }

        private async void BtnRun_Click(object sender, RoutedEventArgs e)
        {
            if (_running) return;
            var suite = SelectedSuite;
            long mb = 32;
            if (suite != "multi_file" && (!long.TryParse(TxtSizeMb.Text, out mb) || mb <= 0))
            {
                TxtSummary.Text = "单文件大小请输入正整数（单位 MiB）。";
                return;
            }
            long? multiCount = null;
            int? multiKb = null;
            if (suite != "quick")
            {
                if (!long.TryParse(TxtMultiCount.Text, out long parsed) || parsed <= 0)
                {
                    TxtSummary.Text = "文件数量请输入大于 0 的整数。";
                    return;
                }
                multiCount = parsed;
                multiKb = SelectedMultiKb;
            }

            _running = true;
            _runCts?.Dispose();
            _runCts = new CancellationTokenSource();
            SetRunningState(true);
            GridBench.ItemsSource = null;
            CmbResultCategory.SelectedIndex = 0;
            BorderNotes.Visibility = Visibility.Collapsed;
            _lastReport = null;
            TxtReportStatus.Text = "";
            TxtSummary.Text = "正在对比源路径与加速路径，请稍候…（请勿同时在该盘执行大文件拷贝）";
            try
            {
                var rep = await _api.RunTaskBenchmarkAsync(
                    _taskId,
                    suite == "multi_file" ? 0 : mb,
                    CmbBenchmarkVolume.SelectedItem as string,
                    suite,
                    multiCount,
                    multiKb,
                    multiCount.HasValue && ChkMultiRandom.IsChecked == true,
                    _runCts.Token);
                if (_isClosed) return;
                _lastReport = rep;
                GridBench.ItemsSource = rep.results;
                ApplyResultFilter();
                SetPaths($"源路径 {rep.direct_path}  →  加速路径 {rep.cached_path}");
                TxtConfigBadge.Text = $"L1 {rep.l1_size_mb} MiB · L2 {rep.l2_size_mb} MiB · {(rep.defer_write_enabled ? "延迟写入" : "直写模式")}";

                TxtReadMode.Text = FormatReadMode(rep) + (rep.results.Any(r => r.lower_is_better)
                    ? " P95 耗时越低越好。" : "");

                UpdateKpiCards(rep);
                UpdateNotes(rep);

                var scopeDesc = FormatSuiteScope(rep);
                TxtSummary.Text = $"测试完成：{scopeDesc}，共 {rep.results.Count} 项指标，总耗时 {rep.elapsed_total_ms / 1000.0:F1} 秒。";
            }
            catch (OperationCanceledException)
            {
                if (!_isClosed) TxtSummary.Text = "已取消等待跑分结果。";
            }
            catch (Exception ex)
            {
                if (!_isClosed) TxtSummary.Text = $"测试失败：{ex.Message}";
            }
            finally
            {
                _running = false;
                if (!_isClosed) SetRunningState(false);
            }
        }

        private void SetRunningState(bool running)
        {
            BtnRun.IsEnabled = !running;
            BtnRun.Content = running ? "测试中…" : "开始对比";
            CmbSuite.IsEnabled = !running;
            CmbBenchmarkVolume.IsEnabled = !running;
            CmbResultCategory.IsEnabled = !running && _lastReport != null;
            BtnCopy.IsEnabled = !running && !_copyingReport && _lastReport?.results?.Count > 0;
            BtnSave.IsEnabled = !running && _lastReport?.results?.Count > 0;
            if (running)
            {
                TxtSizeMb.IsEnabled = false;
                TxtMultiCount.IsEnabled = false;
                CmbMultiKb.IsEnabled = false;
                ChkMultiRandom.IsEnabled = false;
                BtnCopy.IsEnabled = false;
                PrgRunning.Visibility = Visibility.Visible;
            }
            else
            {
                PrgRunning.Visibility = Visibility.Collapsed;
                UpdateSuiteInputs();
            }
        }

        private void UpdateKpiCards(BenchmarkReport rep)
        {
            var first = rep.results?.FirstOrDefault(r => r.name.StartsWith("顺序首读", StringComparison.Ordinal)
                || r.name.StartsWith("多文件首读", StringComparison.Ordinal));
            if (first != null)
            {
                TxtKpiPeak.Text = first.SpeedupDisplay;
                TxtKpiPeakSub.Text = $"{first.direct_value:F2} → {first.cached_value:F2} {first.unit}";
                TxtKpiPeakSub.ToolTip = TxtKpiPeakSub.Text;
            }
            else
            {
                TxtKpiPeak.Text = "—";
                TxtKpiPeakSub.Text = "无结果";
            }

            long totalHit = rep.l1_read_bytes + rep.l2_read_bytes + rep.gather_read_bytes;
            TxtKpiHit.Text = FormatMib(totalHit);
            TxtKpiHitSub.Text = $"L1 {FormatMib(rep.l1_read_bytes)} / L2 {FormatMib(rep.l2_read_bytes)}"
                + (rep.gather_read_bytes > 0 ? $" / 队列 {FormatMib(rep.gather_read_bytes)}" : "");
            TxtKpiHitSub.ToolTip = TxtKpiHitSub.Text;

            TxtKpiOrigin.Text = $"{FormatMib(rep.first_read_task_bytes)}";
            TxtKpiOriginSub.Text = $"回源 {FormatMib(rep.first_read_origin_bytes)} · 预读 {FormatMib(rep.first_read_readahead_bytes)} · L2 {FormatMib(rep.first_read_l2_bytes)}";
            TxtKpiOriginSub.ToolTip = TxtKpiOriginSub.Text + $" · L1 {FormatMib(rep.first_read_l1_bytes)} · 队列 {FormatMib(rep.first_read_gather_bytes)}";

            TxtKpiTime.Text = $"{rep.elapsed_total_ms / 1000.0:F1} 秒";
            TxtKpiTimeSub.Text = FormatSuiteScope(rep);
        }

        private void UpdateNotes(BenchmarkReport rep)
        {
            if (rep.notes != null && rep.notes.Count > 0)
            {
                TxtNotes.Text = string.Join("\n", rep.notes.Select(n => "• " + n));
                BorderNotes.Visibility = Visibility.Visible;
            }
            else
            {
                BorderNotes.Visibility = Visibility.Collapsed;
            }
        }

        private static string FormatSuiteScope(BenchmarkReport rep)
        {
            if (rep.suite == "quick")
                return $"快速单文件（{rep.data_size_mb} MiB）";
            var multi = rep.multi_file_random
                ? $"{rep.multi_file_count} 个文件，随机 4–{rep.multi_file_kb} KiB，共 {FormatMib(rep.multi_file_bytes)}"
                : $"{rep.multi_file_count} × {rep.multi_file_kb} KiB";
            if (rep.suite == "multi_file")
                return $"多文件专项（{multi}）";
            if (rep.suite == "read_heavy")
                return $"游戏与素材加载（{rep.data_size_mb} MiB + {multi}）";
            return $"全面测试（{rep.data_size_mb} MiB + {multi}）";
        }

        private void CmbResultCategory_SelectionChanged(object sender, SelectionChangedEventArgs e)
        {
            ApplyResultFilter();
        }

        private void ApplyResultFilter()
        {
            if (GridBench?.ItemsSource == null || CmbResultCategory == null) return;
            var category = (CmbResultCategory.SelectedItem as ComboBoxItem)?.Tag as string;
            var view = CollectionViewSource.GetDefaultView(GridBench.ItemsSource);
            view.Filter = string.IsNullOrEmpty(category) ? null : new Predicate<object>(item =>
                item is BenchmarkMetricPair metric && metric.CategoryDisplay == category);
        }

        private async void BtnCopy_Click(object sender, RoutedEventArgs e)
        {
            if (_lastReport == null || _copyingReport) return;
            var report = _lastReport;
            _copyingReport = true;
            BtnCopy.IsEnabled = false;
            TxtReportStatus.Text = "";
            try
            {
                await CopyTextWithRetryAsync(BuildReport(report), Clipboard.SetText);
                TxtReportStatus.Text = "已复制完整报告。";
            }
            catch (ExternalException ex)
            {
                TxtReportStatus.Text = ex.ErrorCode == ClipboardBusy
                    ? "剪贴板仍被占用，可以重试或保存报告。"
                    : "无法写入剪贴板，可以保存报告。";
            }
            finally
            {
                _copyingReport = false;
                BtnCopy.IsEnabled = BtnRun.IsEnabled && _lastReport?.results?.Count > 0;
            }
        }

        private static async Task CopyTextWithRetryAsync(string text, Action<string> setClipboardText)
        {
            for (int attempt = 0; ; attempt++)
            {
                try
                {
                    setClipboardText(text);
                    return;
                }
                catch (ExternalException ex) when (ex.ErrorCode == ClipboardBusy && attempt < 5)
                {
                    await Task.Delay(80 * (attempt + 1));
                }
            }
        }

        private void BtnSave_Click(object sender, RoutedEventArgs e)
        {
            if (_lastReport == null) return;
            var dialog = new SaveFileDialog
            {
                FileName = $"TurboCache-跑分-{DateTime.Now:yyyyMMdd-HHmmss}.md",
                DefaultExt = ".md",
                Filter = "Markdown 报告 (*.md)|*.md|文本文件 (*.txt)|*.txt"
            };
            if (dialog.ShowDialog(this) != true) return;
            try
            {
                File.WriteAllText(dialog.FileName, BuildReport(_lastReport), new UTF8Encoding(false));
                TxtReportStatus.Text = $"报告已保存为 {Path.GetFileName(dialog.FileName)}";
            }
            catch (Exception ex) when (ex is IOException || ex is UnauthorizedAccessException)
            {
                TxtReportStatus.Text = $"保存失败，{ex.Message}";
            }
        }

        private string BuildReport(BenchmarkReport report)
        {
            var sb = new StringBuilder();
            sb.AppendLine($"### TurboCache 跑分报告 · {_taskTitle}");
            sb.AppendLine();
            sb.AppendLine($"- L1 {report.l1_size_mb} MiB / L2 {report.l2_size_mb} MiB / {(report.defer_write_enabled ? "延迟写入" : "直写模式")}");
            sb.AppendLine($"- `{report.direct_path}` → `{report.cached_path}`");
            sb.AppendLine($"- {FormatSuiteScope(report)}，耗时 {report.elapsed_total_ms / 1000.0:F1} 秒");
            sb.AppendLine($"- 读取命中 L1 {FormatMib(report.l1_read_bytes)} / L2 {FormatMib(report.l2_read_bytes)} / 收集队列 {FormatMib(report.gather_read_bytes)}");
            sb.AppendLine($"- 首读请求 {FormatMib(report.first_read_task_bytes)}，回源 {FormatMib(report.first_read_origin_bytes)}，预读 {FormatMib(report.first_read_readahead_bytes)}，L1 命中 {FormatMib(report.first_read_l1_bytes)}，L2 命中 {FormatMib(report.first_read_l2_bytes)}，队列命中 {FormatMib(report.first_read_gather_bytes)}");
            sb.AppendLine($"- {FormatReadMode(report)}");
            sb.AppendLine();
            sb.AppendLine("| 分类 | 测试项目 | 源路径直通 | 任务加速路径 | 加速倍率 |");
            sb.AppendLine("| --- | --- | ---: | ---: | ---: |");
            foreach (var r in report.results)
            {
                sb.AppendLine($"| {r.CategoryDisplay} | {r.name} | {r.DirectDisplay} | {r.CachedDisplay} | {r.SpeedupDisplay} |");
            }
            if (report.results.Any(r => r.lower_is_better))
            {
                sb.AppendLine();
                sb.AppendLine("P95 是 95% 的文件操作完成所用的时间上限，越低越好。吞吐率和延迟的加速倍率均为越高越好。");
            }
            if (report.notes != null && report.notes.Count > 0)
            {
                sb.AppendLine();
                sb.AppendLine("**测试说明**");
                sb.AppendLine();
                foreach (var note in report.notes)
                {
                    sb.AppendLine($"- {note}");
                }
            }
            return sb.ToString();
        }

        private static string FormatReadMode(BenchmarkReport report) => report.unbuffered_reads
            ? "客户端测试句柄使用无缓冲读，回源仍可能受 Windows 和硬盘缓存影响。"
            : "读速包含 Windows 和网络共享端文件缓存的影响。";

        private static string FormatMib(long bytes) => $"{bytes / 1048576.0:F2} MiB";

        private void SetPaths(string text)
        {
            TxtPaths.Text = text;
            TxtPaths.ToolTip = text;
        }

        private void BtnClose_Click(object sender, RoutedEventArgs e) => Close();
    }
}
