using System;
using System.IO;
using System.Threading.Tasks;
using System.Windows;
using TurboCache.Wpf.Models;
using TurboCache.Wpf.Services;
using Forms = System.Windows.Forms;

namespace TurboCache.Wpf.Windows
{
    public partial class L2ManagerWindow : Window
    {
        private readonly ApiClient _api;

        public L2ManagerWindow(ApiClient api)
        {
            InitializeComponent();
            _api = api;
            TxtL2Path.Text = Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "TurboCache", $"l2_ssd_{DateTime.Now:HHmmss}.tcl2");
            Loaded += async (_, __) => await LoadAsync();
        }

        private void BtnBrowseL2_Click(object sender, RoutedEventArgs e)
        {
            using (var dlg = new Forms.FolderBrowserDialog())
            {
                dlg.Description = "选择存放 L2 SSD 二级缓存文件的文件夹（建议选高速 NVMe SSD 分区）";
                if (dlg.ShowDialog() == Forms.DialogResult.OK)
                {
                    TxtL2Path.Text = Path.Combine(dlg.SelectedPath, $"l2_ssd_{DateTime.Now:HHmmss}.tcl2");
                }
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
            try
            {
                await _api.CreateL2StorageAsync(TxtL2Name.Text.Trim(), TxtL2Path.Text.Trim(), mb);
                await LoadAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(ex.Message, "创建失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private async void BtnDelete_Click(object sender, RoutedEventArgs e)
        {
            if (!(GridL2.SelectedItem is L2StorageVolume vol)) return;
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
