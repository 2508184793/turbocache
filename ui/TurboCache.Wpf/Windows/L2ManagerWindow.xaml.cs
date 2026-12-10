using System;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using System.Windows.Media.Media3D;
using TurboCache.Wpf.Models;
using TurboCache.Wpf.Services;

namespace TurboCache.Wpf.Windows
{
    public partial class L2ManagerWindow : Window
    {
        private const int ClipboardBusy = unchecked((int)0x800401D0);
        private readonly ApiClient _api;
        private L2StorageVolume _editingVolume;
        private bool _isClosed;
        private bool _busy;

        public L2ManagerWindow(ApiClient api)
        {
            InitializeComponent();
            _api = api;
            Closed += (_, __) => _isClosed = true;
            Loaded += async (_, __) => await LoadAsync();
        }

        private void ShowDialogMessage(string text, string caption, MessageBoxButton buttons, MessageBoxImage icon)
        {
            if (_isClosed) return;
            MessageBox.Show(this, text, caption, buttons, icon);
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
                var list = await _api.GetL2StoragesAsync();
                if (_isClosed) return;
                GridL2.ItemsSource = list;
            }
            catch (Exception ex)
            {
                ShowDialogMessage(ex.Message, "加载失败", MessageBoxButton.OK, MessageBoxImage.Error);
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
            TxtFormHint.Text = $"正在编辑「{vol.name}」：可直接修改名称或调整容量（MiB），保存后立即生效。";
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
            TxtFormHint.Text = "多个任务可以使用同一个 L2 存储池。启用按需分配的任务可以借用池内空闲配额。";
            TxtFormHint.Foreground = new SolidColorBrush(Color.FromRgb(74, 85, 104));
            CardForm.BorderBrush = (Brush)FindResource("CardBorderBrush");
        }

        private void BtnCancelEdit_Click(object sender, RoutedEventArgs e) => ExitEditMode();

        private async void BtnCreate_Click(object sender, RoutedEventArgs e)
        {
            if (_busy) return;
            if (!long.TryParse(TxtL2Size.Text, out long mb) || mb < 16)
            {
                ShowDialogMessage("容量至少为 16 MiB。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }
            if (string.IsNullOrWhiteSpace(TxtL2Name.Text))
            {
                ShowDialogMessage("请输入名称。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
                return;
            }

            _busy = true;
            BtnCreate.IsEnabled = false;
            try
            {
                if (_editingVolume != null)
                {
                    await _api.UpdateL2StorageAsync(_editingVolume.id, TxtL2Name.Text.Trim(), mb);
                    if (_isClosed) return;
                    ExitEditMode();
                    await LoadAsync();
                }
                else
                {
                    if (string.IsNullOrWhiteSpace(TxtL2Path.Text))
                    {
                        ShowDialogMessage("请选择缓存文件所在的文件夹。", "提示", MessageBoxButton.OK, MessageBoxImage.Warning);
                        return;
                    }
                    await _api.CreateL2StorageAsync(TxtL2Name.Text.Trim(), TxtL2Path.Text.Trim(), mb, ChkSharedL2.IsChecked == true);
                    if (_isClosed) return;
                    TxtL2Path.Clear();
                    await LoadAsync();
                }
            }
            catch (Exception ex)
            {
                ShowDialogMessage(ex.Message, _editingVolume != null ? "保存失败" : "创建失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                _busy = false;
                if (!_isClosed) BtnCreate.IsEnabled = true;
            }
        }

        private static DependencyObject GetParentObject(DependencyObject child)
        {
            if (child == null) return null;
            if (child is Visual || child is Visual3D) return VisualTreeHelper.GetParent(child);
            if (child is ContentElement ce) return ContentOperations.GetParent(ce) ?? LogicalTreeHelper.GetParent(ce);
            return LogicalTreeHelper.GetParent(child);
        }

        private void GridL2_PreviewMouseRightButtonDown(object sender, MouseButtonEventArgs e)
        {
            var dep = e.OriginalSource as DependencyObject;
            while (dep != null && !(dep is DataGridRow))
            {
                dep = GetParentObject(dep);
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
            MenuUnbindL2.IsEnabled = isBound && !multiple && !_busy;
            MenuUnbindL2.Header = multiple ? "请在对应任务中解绑此存储"
                : isBound ? $"解除任务绑定 ({vol.used_by_task_id})" : "解除任务绑定（当前未绑定）";
            MenuDeleteL2.IsEnabled = !isBound && !_busy;
            MenuClearL2.IsEnabled = !_busy;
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
            if (_busy || !(GridL2.SelectedItem is L2StorageVolume vol)) return;
            if (MessageBox.Show(this, $"确定清空「{vol.name}」内的所有缓存数据？（不会删除该存储卷及任务绑定）",
                "清空 L2 缓存", MessageBoxButton.YesNo, MessageBoxImage.Question) != MessageBoxResult.Yes) return;
            _busy = true;
            try
            {
                await _api.ClearL2StorageAsync(vol.id);
                if (_isClosed) return;
                ShowDialogMessage($"已清空「{vol.name}」的缓存数据。", "完成", MessageBoxButton.OK, MessageBoxImage.Information);
                await LoadAsync();
            }
            catch (Exception ex)
            {
                ShowDialogMessage(ex.Message, "清空失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                _busy = false;
            }
        }

        private async void MenuUnbindL2_Click(object sender, RoutedEventArgs e)
        {
            if (_busy || !(GridL2.SelectedItem is L2StorageVolume vol) || string.IsNullOrEmpty(vol.used_by_task_id)) return;
            if (MessageBox.Show(this, $"确定从任务「{vol.used_by_task_id}」解除此 L2 存储的绑定？",
                "解除绑定", MessageBoxButton.YesNo, MessageBoxImage.Question) != MessageBoxResult.Yes) return;
            _busy = true;
            try
            {
                await _api.UnbindL2StorageAsync(vol.id);
                if (_isClosed) return;
                await LoadAsync();
            }
            catch (Exception ex)
            {
                ShowDialogMessage(ex.Message, "解绑失败", MessageBoxButton.OK, MessageBoxImage.Warning);
            }
            finally
            {
                _busy = false;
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
                ShowDialogMessage(ex.Message, "打开失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
        }

        private async void MenuCopyPath_Click(object sender, RoutedEventArgs e)
        {
            if (!(GridL2.SelectedItem is L2StorageVolume vol) || string.IsNullOrWhiteSpace(vol.path)) return;
            for (int attempt = 0; attempt < 5; attempt++)
            {
                try
                {
                    Clipboard.SetText(vol.path);
                    return;
                }
                catch (ExternalException ex) when (ex.ErrorCode == ClipboardBusy && attempt < 4)
                {
                    await Task.Delay(60 * (attempt + 1));
                }
                catch (ExternalException)
                {
                    ShowDialogMessage("剪贴板正被其他程序占用，请稍后重试。", "复制失败", MessageBoxButton.OK, MessageBoxImage.Warning);
                    return;
                }
            }
        }

        private async void BtnDelete_Click(object sender, RoutedEventArgs e)
        {
            if (_busy || !(GridL2.SelectedItem is L2StorageVolume vol)) return;
            if (!string.IsNullOrEmpty(vol.used_by_task_id))
            {
                ShowDialogMessage("该存储正在被任务使用，请先右键「解除任务绑定」或在任务中关闭 L2。", "L2 存储正在使用", MessageBoxButton.OK, MessageBoxImage.Information);
                return;
            }
            if (MessageBox.Show(this, $"删除「{vol.name}」及其缓存文件？", "删除 L2 存储", MessageBoxButton.YesNo,
                MessageBoxImage.Warning, MessageBoxResult.No) != MessageBoxResult.Yes) return;
            _busy = true;
            try
            {
                if (_editingVolume != null && _editingVolume.id == vol.id) ExitEditMode();
                await _api.DeleteL2StorageAsync(vol.id);
                if (_isClosed) return;
                await LoadAsync();
            }
            catch (Exception ex)
            {
                ShowDialogMessage(ex.Message, "删除失败", MessageBoxButton.OK, MessageBoxImage.Error);
            }
            finally
            {
                _busy = false;
            }
        }

        private void BtnClose_Click(object sender, RoutedEventArgs e) => Close();
    }
}
