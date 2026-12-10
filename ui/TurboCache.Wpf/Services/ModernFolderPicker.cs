using System;
using System.Runtime.InteropServices;
using System.Windows;
using System.Windows.Interop;

namespace TurboCache.Wpf.Services
{
    /// <summary>
    /// Windows 10/11 原生现代文件夹选择器（IFileOpenDialog + FOS_PICKFOLDERS），
    /// 支持「此电脑 → 网络位置（如 NAS/SMB/WebDAV）」、UNC 路径与地址栏粘贴。
    /// </summary>
    public static class ModernFolderPicker
    {
        public static string PickFolder(Window owner, string title, string initialDir = null)
        {
            var dialog = (IFileOpenDialog)new FileOpenDialog();
            try
            {
                dialog.SetTitle(title ?? "选择文件夹");

                dialog.GetOptions(out uint options);
                // FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM (允许网络共享与本地目录，禁用纯虚拟非路径节点)
                const uint FOS_PICKFOLDERS = 0x00000020;
                const uint FOS_FORCEFILESYSTEM = 0x00000040;
                const uint FOS_PATHMUSTEXIST = 0x00000800;
                const uint FOS_NOVALIDATE = 0x00000100;
                dialog.SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOVALIDATE);

                if (!string.IsNullOrWhiteSpace(initialDir))
                {
                    if (SHCreateItemFromParsingName(initialDir, IntPtr.Zero, typeof(IShellItem).GUID, out IShellItem initItem) == 0 && initItem != null)
                    {
                        dialog.SetFolder(initItem);
                        Marshal.ReleaseComObject(initItem);
                    }
                }

                IntPtr hwnd = owner != null ? new WindowInteropHelper(owner).Handle : IntPtr.Zero;
                int hr = dialog.Show(hwnd);
                if (hr != 0) return null; // 用户取消

                dialog.GetResult(out IShellItem result);
                if (result == null) return null;
                try
                {
                    // 仅接受真实文件系统路径或 UNC 路径，拒绝 ::{CLSID} 虚拟 Shell 节点与 http/file URL
                    if (result.GetDisplayName(SIGDN.SIGDN_FILESYSPATH, out string fsPath) == 0 && !string.IsNullOrWhiteSpace(fsPath))
                        return fsPath;
                    if (result.GetDisplayName(SIGDN.SIGDN_DESKTOPABSOLUTEPARSING, out string parsePath) == 0
                        && !string.IsNullOrWhiteSpace(parsePath)
                        && !parsePath.StartsWith("::", StringComparison.Ordinal)
                        && (parsePath.StartsWith(@"\\", StringComparison.Ordinal)
                            || (parsePath.Length >= 2 && char.IsLetter(parsePath[0]) && parsePath[1] == ':')))
                        return parsePath;
                    return null;
                }
                finally
                {
                    Marshal.ReleaseComObject(result);
                }
            }
            catch
            {
                return null;
            }
            finally
            {
                Marshal.ReleaseComObject(dialog);
            }
        }

        [DllImport("shell32.dll", CharSet = CharSet.Unicode, PreserveSig = true)]
        private static extern int SHCreateItemFromParsingName(
            [MarshalAs(UnmanagedType.LPWStr)] string pszPath,
            IntPtr pbc,
            [MarshalAs(UnmanagedType.LPStruct)] Guid riid,
            out IShellItem ppv);

        private enum SIGDN : uint
        {
            SIGDN_DESKTOPABSOLUTEPARSING = 0x80028000,
            SIGDN_FILESYSPATH = 0x80058000,
            SIGDN_URL = 0x80068000
        }

        [ComImport]
        [Guid("DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7")]
        private class FileOpenDialog { }

        [ComImport]
        [Guid("42f85136-db7e-439c-85f1-e4075d135fc8")]
        [InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        private interface IFileOpenDialog
        {
            [PreserveSig] int Show(IntPtr parent);
            void SetFileTypes(uint cFileTypes, IntPtr rgFilterSpec);
            void SetFileTypeIndex(uint iFileType);
            void GetFileTypeIndex(out uint piFileType);
            void Advise(IntPtr pfde, out uint pdwCookie);
            void Unadvise(uint dwCookie);
            void SetOptions(uint fos);
            void GetOptions(out uint pfos);
            void SetDefaultFolder(IShellItem psi);
            void SetFolder(IShellItem psi);
            void GetFolder(out IShellItem ppsi);
            void GetCurrentSelection(out IShellItem ppsi);
            void SetFileName([MarshalAs(UnmanagedType.LPWStr)] string pszName);
            void GetFileName([MarshalAs(UnmanagedType.LPWStr)] out string pszName);
            void SetTitle([MarshalAs(UnmanagedType.LPWStr)] string pszTitle);
            void SetOkButtonLabel([MarshalAs(UnmanagedType.LPWStr)] string pszText);
            void SetFileNameLabel([MarshalAs(UnmanagedType.LPWStr)] string pszLabel);
            void GetResult(out IShellItem ppsi);
        }

        [ComImport]
        [Guid("43826D1E-E718-42EE-BC55-A1E261C37BFE")]
        [InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        private interface IShellItem
        {
            void BindToHandler(IntPtr pbc, [MarshalAs(UnmanagedType.LPStruct)] Guid bhid, [MarshalAs(UnmanagedType.LPStruct)] Guid riid, out IntPtr ppv);
            void GetParent(out IShellItem ppsi);
            [PreserveSig] int GetDisplayName(SIGDN sigdnName, [MarshalAs(UnmanagedType.LPWStr)] out string ppszName);
            void GetAttributes(uint sfgaoMask, out uint psfgaoAttribs);
            void Compare(IShellItem psi, uint hint, out int piOrder);
        }
    }
}
