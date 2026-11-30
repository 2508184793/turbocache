using System;
using System.IO;
using System.Threading.Tasks;
using System.Windows;
using TurboCache.Wpf.Models;
using TurboCache.Wpf.Services;

namespace TurboCache.Wpf.Windows
{
    public partial class L2ManagerWindow : Window
    {
        private readonly ApiClient _api;

        public L2ManagerWindow(ApiClient api)
        {
            InitializeComponent();
            _api = api;
            Loaded += async (_, __) => await LoadAsync();
        }

        private void BtnBrowseL2_Click(object sender, RoutedEventArgs e)
        {
            var picked = Services.ModernFolderPicker.PickFolder(
                this,
                "选择存放 L2 SSD 二级缓存文件的文件夹（建议选高速 NVMe SSD 分区）");
            if (!string.IsNullOrWhiteSpace(picked))
            {
                TxtL2Path.Text = Path.Combine(picked, $"l2_{DateTime.Now:yyyyMMdd_HHmmss_fff}.tcl2");
            }
        }

        private async Task LoadAsync()
        {
            try
            {
                GridL2.ItemsSource = await _api.GetL2StoragesAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "加载失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private async void BtnCreate_Click(object sender, RoutedEventArgs e)
        {
            if (!long.TryParse(TxtL2Size.Text, out long mb) || mb < 16)
            {
                MessageBox.Show("容量至少为 16 MB。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            if (string.IsNullOrWhiteSpace(TxtL2Name.Text) || string.IsNullOrWhiteSpace(TxtL2Path.Text))
            {
                MessageBox.Show(this, "请输入名称并选择缓存文件所在的文件夹。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            BtnCreate.IsEnabled = false;
            try
            {
                await _api.CreateL2StorageAsync(TxtL2Name.Text.Trim(), TxtL2Path.Text.Trim(), mb);
                TxtL2Path.Clear();
                await LoadAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "创建失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                BtnCreate.IsEnabled = true;
            }
        }

        private async void BtnDelete_Click(object sender, RoutedEventArgs e)
        {
            if (!(GridL2.SelectedItem is L2StorageVolume vol)) return;
            if (!string.IsNullOrEmpty(vol.used_by_task_id))
            {
                MessageBox.Show(this, "请先在使用此存储的任务里关闭 L2 或切换到其他存储。", "L2 存储正在使用", MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (MessageBox.Show(this, $"删除「{vol.name}」及其缓存文件？", "删除 L2 存储", MessageBoxButton.YesNo,
                MessageBoxImage.Warning, MessageBoxResult.No) != MessageBoxResult.Yes) return;
            try
            {
                await _api.DeleteL2StorageAsync(vol.id);
                await LoadAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "删除失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private void BtnClose_Click(object sender, RoutedEventArgs e) => Close();
    }
}
