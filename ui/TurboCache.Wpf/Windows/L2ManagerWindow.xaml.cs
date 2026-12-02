using System;
using System.Diagnostics;
using System.IO;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using TurboCache.Wpf.Models;
using TurboCache.Wpf.Services;

namespace TurboCache.Wpf.Windows
{
    public partial class L2ManagerWindow : Window
    {
        private readonly ApiClient _api;
        private L2StorageVolume _editingVolume;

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
                MessageBox.Show(this, ex.Message, "加载失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private void EnterEditMode(L2StorageVolume vol)
        {
            if (vol == null) return;
            _editingVolume = vol;
            TxtL2Name.Text = vol.name;
            TxtL2Size.Text = vol.size_mb.ToString();
            TxtL2Path.Text = vol.path;
            TxtL2Path.IsEnabled = false;
            BtnBrowseL2.IsEnabled = false;
            ChkSharedL2.IsChecked = vol.shared;
            ChkSharedL2.IsEnabled = false;
            BtnCreate.Content = "保存修改";
            BtnCancelEdit.Visibility = Visibility.Visible;
            TxtFormHint.Text = $"正在编辑「{vol.name}」：可直接修改名称或调整容量（MB），保存后立即生效。";
            TxtFormHint.Foreground = new SolidColorBrush(Color.FromRgb(15, 108, 189));
            CardForm.BorderBrush = new SolidColorBrush(Color.FromRgb(15, 108, 189));
            TxtL2Name.Focus();
            TxtL2Name.SelectAll();
        }

        private void ExitEditMode()
        {
            _editingVolume = null;
            TxtL2Name.Text = "L2 缓存";
            TxtL2Size.Text = "256";
            TxtL2Path.Clear();
            TxtL2Path.IsEnabled = true;
            BtnBrowseL2.IsEnabled = true;
            ChkSharedL2.IsEnabled = true;
            ChkSharedL2.IsChecked = true;
            BtnCreate.Content = "创建";
            BtnCancelEdit.Visibility = Visibility.Collapsed;
            TxtFormHint.Text = "在 SSD 上创建 L2 存储。共享存储允许多个任务各分一段额度，分配总量受存储容量限制。";
            TxtFormHint.Foreground = new SolidColorBrush(Color.FromRgb(74, 85, 104));
            CardForm.BorderBrush = (Brush)FindResource("CardBorderBrush");
        }

        private void BtnCancelEdit_Click(object sender, RoutedEventArgs e) => ExitEditMode();

        private async void BtnCreate_Click(object sender, RoutedEventArgs e)
        {
            if (!long.TryParse(TxtL2Size.Text, out long mb) || mb < 16)
            {
                MessageBox.Show(this, "容量至少为 16 MB。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            if (string.IsNullOrWhiteSpace(TxtL2Name.Text))
            {
                MessageBox.Show(this, "请输入名称。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }

            BtnCreate.IsEnabled = false;
            try
            {
                if (_editingVolume != null)
                {
                    await _api.UpdateL2StorageAsync(_editingVolume.id, TxtL2Name.Text.Trim(), mb);
                    ExitEditMode();
                    await LoadAsync();
                }
                else
                {
                    if (string.IsNullOrWhiteSpace(TxtL2Path.Text))
                    {
                        MessageBox.Show(this, "请选择缓存文件所在的文件夹。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
                        return;
                    }
                    await _api.CreateL2StorageAsync(TxtL2Name.Text.Trim(), TxtL2Path.Text.Trim(), mb, ChkSharedL2.IsChecked == true);
                    TxtL2Path.Clear();
                    await LoadAsync();
                }
            }
            catch (Exception ex)
            {
                MessageBox.Show(this, ex.Message, _editingVolume != null ? "保存失败" : "创建失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                BtnCreate.IsEnabled = true;
            }
        }

        private void GridL2_PreviewMouseRightButtonDown(object sender, MouseButtonEventArgs e)
        {
            var dep = (DependencyObject)e.OriginalSource;
            while (dep != null && !(dep is DataGridRow))
            {
                dep = VisualTreeHelper.GetParent(dep);
            }
            if (dep is DataGridRow row)
            {
                row.IsSelected = true;
                GridL2.SelectedItem = row.Item;
            }
        }

        private void GridL2_ContextMenuOpening(object sender, ContextMenuEventArgs e)
        {
            if (!(GridL2.SelectedItem is L2StorageVolume vol))
            {
                e.Handled = true;
                return;
            }
            bool isBound = !string.IsNullOrEmpty(vol.used_by_task_id);
            bool multiple = vol.used_by_task_ids.Count > 1;
            MenuUnbindL2.IsEnabled = isBound && !multiple;
            MenuUnbindL2.Header = multiple ? "请在对应任务中解绑此存储"
                : isBound ? $"解除任务绑定 ({vol.used_by_task_id})" : "解除任务绑定（当前未绑定）";
            MenuDeleteL2.IsEnabled = !isBound;
        }

        private void GridL2_MouseDoubleClick(object sender, MouseButtonEventArgs e)
        {
            if (GridL2.SelectedItem is L2StorageVolume vol)
            {
                EnterEditMode(vol);
            }
        }

        private void MenuEditL2_Click(object sender, RoutedEventArgs e)
        {
            if (GridL2.SelectedItem is L2StorageVolume vol)
            {
                EnterEditMode(vol);
            }
        }

        private async void MenuClearL2_Click(object sender, RoutedEventArgs e)
        {
            if (!(GridL2.SelectedItem is L2StorageVolume vol)) return;
            if (MessageBox.Show(this, $"确定清空「{vol.name}」内的所有缓存数据？（不会删除该存储卷及任务绑定）",
                "清空 L2 缓存", MessageBoxButton.YesNo, MessageBoxImage.Question) != MessageBoxResult.Yes) return;
            try
            {
                await _api.ClearL2StorageAsync(vol.id);
                MessageBox.Show(this, $"已清空「{vol.name}」的缓存数据。", "完成", MessageBoxButton.OK, MessageBoxImage.Information);
                await LoadAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(this, ex.Message, "清空失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private async void MenuUnbindL2_Click(object sender, RoutedEventArgs e)
        {
            if (!(GridL2.SelectedItem is L2StorageVolume vol) || string.IsNullOrEmpty(vol.used_by_task_id)) return;
            if (MessageBox.Show(this, $"确定从任务「{vol.used_by_task_id}」解除此 L2 存储的绑定？",
                "解除绑定", MessageBoxButton.YesNo, MessageBoxImage.Question) != MessageBoxResult.Yes) return;
            try
            {
                await _api.UnbindL2StorageAsync(vol.id);
                await LoadAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(this, ex.Message, "解绑失败", MessageBoxButton.OK, MessageBoxImage.Warning);
            }
        }

        private void MenuOpenFolder_Click(object sender, RoutedEventArgs e)
        {
            if (!(GridL2.SelectedItem is L2StorageVolume vol) || string.IsNullOrWhiteSpace(vol.path)) return;
            try
            {
                if (File.Exists(vol.path))
                    Process.Start("explorer.exe", $"/select,\"{vol.path}\"");
                else if (Directory.Exists(vol.path))
                    Process.Start("explorer.exe", $"\"{vol.path}\"");
                else if (Directory.Exists(Path.GetDirectoryName(vol.path)))
                    Process.Start("explorer.exe", $"\"{Path.GetDirectoryName(vol.path)}\"");
            }
            catch (Exception ex)
            {
                MessageBox.Show(this, ex.Message, "打开失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private void MenuCopyPath_Click(object sender, RoutedEventArgs e)
        {
            if (GridL2.SelectedItem is L2StorageVolume vol && !string.IsNullOrWhiteSpace(vol.path))
            {
                Clipboard.SetText(vol.path);
            }
        }

        private async void BtnDelete_Click(object sender, RoutedEventArgs e)
        {
            if (!(GridL2.SelectedItem is L2StorageVolume vol)) return;
            if (!string.IsNullOrEmpty(vol.used_by_task_id))
            {
                MessageBox.Show(this, "该存储正在被任务使用，请先右键「解除任务绑定」或在任务中关闭 L2。", "L2 存储正在使用", MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (MessageBox.Show(this, $"删除「{vol.name}」及其缓存文件？", "删除 L2 存储", MessageBoxButton.YesNo,
                MessageBoxImage.Warning, MessageBoxResult.No) != MessageBoxResult.Yes) return;
            try
            {
                if (_editingVolume != null && _editingVolume.id == vol.id) ExitEditMode();
                await _api.DeleteL2StorageAsync(vol.id);
                await LoadAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(this, ex.Message, "删除失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private void BtnClose_Click(object sender, RoutedEventArgs e) => Close();
    }
}
