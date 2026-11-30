using System;
using System.Windows;
using System.Windows.Controls;
using TurboCache.Wpf.Services;

namespace TurboCache.Wpf.Windows
{
    public partial class BenchmarkWindow : Window
    {
        private readonly ApiClient _api;

        public BenchmarkWindow(ApiClient api)
        {
            InitializeComponent();
            _api = api;
        }

        private async void BtnRun_Click(object sender, RoutedEventArgs e)
        {
            long.TryParse(TxtLatency.Text, out long lat);
            long.TryParse(TxtSizeMb.Text, out long mb);
            if (mb < 4) mb = 16;
            string mode = (CmbMode.SelectedItem as ComboBoxItem)?.Content?.ToString() ?? "Intelligent";

            BtnRun.IsEnabled = false;
            TxtSummary.Text = "正在执行直通与 L1/L2 缓存对比测试，请稍候...";
            try
            {
                var rep = await _api.RunBenchmarkAsync(lat, mb, 16, mode);
                GridBench.ItemsSource = rep.results;
                TxtSummary.Text = $"测试完成（耗时 {rep.elapsed_total_ms} ms）| 缓存命中率: {rep.cache_hit_rate_percent:F2}% | 重复写入削减率: {rep.write_reduction_percent:F2}%";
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

        private void BtnClose_Click(object sender, RoutedEventArgs e) => Close();
    }
}
