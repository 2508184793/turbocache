using System;
using System.Windows;
using TurboCache.Wpf.Models;
using TurboCache.Wpf.Services;

namespace TurboCache.Wpf.Windows
{
    public partial class BenchmarkWindow : Window
    {
        private readonly ApiClient _api;
        private readonly string _taskId;

        public BenchmarkWindow(ApiClient api, TaskSummary task)
        {
            InitializeComponent();
            _api = api;
            _taskId = task.config.id;
            TxtTask.Text = task.TitleText;
            SetPaths(task.backend_mode);
            if (task.mounted_drives?.Count > 1)
            {
                CmbBenchmarkVolume.ItemsSource = task.mounted_drives;
                CmbBenchmarkVolume.SelectedIndex = 0;
                CmbBenchmarkVolume.Visibility = Visibility.Visible;
                CmbBenchmarkVolume.ToolTip = "选择要对比的原盘符";
            }
        }

        private async void BtnRun_Click(object sender, RoutedEventArgs e)
        {
            if (!long.TryParse(TxtSizeMb.Text, out long mb) || mb <= 0)
            {
                TxtSummary.Text = "请输入正整数，单位为 MiB。";
                return;
            }

            BtnRun.IsEnabled = false;
            GridBench.ItemsSource = null;
            TxtSummary.Text = "正在比较所选任务的源路径和加速路径，请稍候…";
            try
            {
                var rep = await _api.RunTaskBenchmarkAsync(_taskId, mb, CmbBenchmarkVolume.SelectedItem as string);
                GridBench.ItemsSource = rep.results;
                SetPaths($"源路径 {rep.direct_path}  →  加速路径 {rep.cached_path}");
                TxtReadMode.Text = rep.unbuffered_reads
                    ? "两条路径均使用无缓冲读。TurboCache 和磁盘硬件缓存仍可生效。"
                    : "读速包含 Windows 和共享端文件缓存的影响。";
                TxtSummary.Text = $"每条路径 {rep.data_size_mb} MiB，耗时 {rep.elapsed_total_ms / 1000.0:F1} 秒。"
                    + $" 全部读测试命中量  L1 {FormatMib(rep.l1_read_bytes)} / L2 {FormatMib(rep.l2_read_bytes)}"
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
            }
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
