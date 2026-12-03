using System;
using System.Text;
using System.Windows;
using System.Windows.Controls;
using TurboCache.Wpf.Models;
using TurboCache.Wpf.Services;

namespace TurboCache.Wpf.Windows
{
    public partial class BenchmarkWindow : Window
    {
        private readonly ApiClient _api;
        private readonly string _taskId;
        private readonly string _taskTitle;
        private BenchmarkReport _lastReport;

        public BenchmarkWindow(ApiClient api, TaskSummary task)
        {
            InitializeComponent();
            _api = api;
            _taskId = task.config.id;
            _taskTitle = task.TitleText;
            TxtTask.Text = task.TitleText;
            SetPaths(task.backend_mode);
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

        private void CmbSuite_SelectionChanged(object sender, SelectionChangedEventArgs e)
        {
            if (IsLoaded) UpdateSuiteInputs();
        }

        private void UpdateSuiteInputs()
        {
            if (TxtSizeMb == null || TxtMultiCount == null) return;
            var suite = SelectedSuite;
            TxtSizeMb.IsEnabled = suite != "multi_file";
            TxtMultiCount.IsEnabled = suite != "quick";
        }

        private async void BtnRun_Click(object sender, RoutedEventArgs e)
        {
            var suite = SelectedSuite;
            long mb = 32;
            if (suite != "multi_file" && (!long.TryParse(TxtSizeMb.Text, out mb) || mb <= 0))
            {
                TxtSummary.Text = "单文件大小请输入正整数（单位 MiB）。";
                return;
            }
            int? multiCount = null;
            if (suite != "quick")
            {
                if (!int.TryParse(TxtMultiCount.Text, out int parsed) || parsed < 16 || parsed > 256)
                {
                    TxtSummary.Text = "小文件数请输入 16 到 256 之间的整数。";
                    return;
                }
                multiCount = parsed;
            }

            BtnRun.IsEnabled = false;
            BtnCopy.IsEnabled = false;
            CmbSuite.IsEnabled = false;
            GridBench.ItemsSource = null;
            _lastReport = null;
            TxtSummary.Text = "正在对比所选任务的源路径与加速路径（含并发与多文件场景），请稍候…";
            try
            {
                var rep = await _api.RunTaskBenchmarkAsync(
                    _taskId,
                    suite == "multi_file" ? 0 : mb,
                    CmbBenchmarkVolume.SelectedItem as string,
                    suite,
                    multiCount);
                _lastReport = rep;
                GridBench.ItemsSource = rep.results;
                BtnCopy.IsEnabled = rep.results != null && rep.results.Count > 0;
                SetPaths($"源路径 {rep.direct_path}  →  加速路径 {rep.cached_path}");
                TxtReadMode.Text = rep.unbuffered_reads
                    ? "两条路径的读测试均使用无缓冲读（FILE_FLAG_NO_BUFFERING），排除 Windows 页面缓存干扰。"
                    : "读速包含 Windows 和网络共享端缓存的影响。";

                var scopeDesc = rep.suite == "multi_file"
                    ? $"多文件专项（{rep.multi_file_count} × {rep.multi_file_kb} KiB）"
                    : rep.suite == "quick"
                    ? $"快速单文件（{rep.data_size_mb} MiB）"
                    : $"全面测试（单文件 {rep.data_size_mb} MiB + {rep.multi_file_count} × {rep.multi_file_kb} KiB 小文件）";

                TxtSummary.Text = $"{scopeDesc}，总耗时 {rep.elapsed_total_ms / 1000.0:F1} 秒。"
                    + $" 全部读测试命中量：L1 {FormatMib(rep.l1_read_bytes)} / L2 {FormatMib(rep.l2_read_bytes)}"
                    + $"\n首读任务请求 {FormatMib(rep.first_read_task_bytes)}，前台回源 {FormatMib(rep.first_read_origin_bytes)}"
                    + $"，预读回源 {FormatMib(rep.first_read_readahead_bytes)}，L2 命中 {FormatMib(rep.first_read_l2_bytes)}";
            }
            catch (Exception ex)
            {
                TxtSummary.Text = $"测试失败: {ex.Message}";
            }
            finally
            {
                BtnRun.IsEnabled = true;
                CmbSuite.IsEnabled = true;
            }
        }

        private void BtnCopy_Click(object sender, RoutedEventArgs e)
        {
            if (_lastReport == null) return;
            var sb = new StringBuilder();
            sb.AppendLine($"### TurboCache 跑分报告 · {_taskTitle}");
            sb.AppendLine($"- 路径：`{_lastReport.direct_path}` → `{_lastReport.cached_path}`");
            sb.AppendLine($"- 套件：`{_lastReport.suite}` | 总耗时：{_lastReport.elapsed_total_ms / 1000.0:F1}s | L1 命中：{FormatMib(_lastReport.l1_read_bytes)} | L2 命中：{FormatMib(_lastReport.l2_read_bytes)}");
            sb.AppendLine();
            sb.AppendLine("| 分类 | 测试项目 | 源路径直通 | 任务加速路径 | 加速倍率 |");
            sb.AppendLine("| --- | --- | ---: | ---: | ---: |");
            foreach (var r in _lastReport.results)
            {
                sb.AppendLine($"| {r.CategoryDisplay} | {r.name} | {r.DirectDisplay} | {r.CachedDisplay} | {r.SpeedupDisplay} |");
            }
            Clipboard.SetText(sb.ToString());
            TxtReadMode.Text = "已复制 Markdown 跑分报告到剪贴板。";
        }

        private static string FormatMib(long bytes) => $"{bytes / 1048576.0:F2} MiB";

        private void SetPaths(string text)
        {
            TxtPaths.Text = text;
            TxtPaths.ToolTip = text;
        }

        private void BtnClose_Click(object sender, RoutedEventArgs e) => Close();
    }
}
