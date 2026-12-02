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
                var rep = await _api.RunTaskBenchmarkAsync(_taskId, mb);
                GridBench.ItemsSource = rep.results;
                SetPaths($"源路径 {rep.direct_path}  →  加速路径 {rep.cached_path}");
                TxtSummary.Text = $"每条路径 {rep.data_size_mb} MiB，耗时 {rep.elapsed_total_ms / 1000.0:F1} 秒。"
                    + $"读取期间任务命中量  L1 {rep.l1_read_bytes / 1048576.0:F2} MiB  /  L2 {rep.l2_read_bytes / 1048576.0:F2} MiB";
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

        private void SetPaths(string text)
        {
            TxtPaths.Text = text;
            TxtPaths.ToolTip = text;
        }

        private void BtnClose_Click(object sender, RoutedEventArgs e) => Close();
    }
}
