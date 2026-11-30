use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// WinFsp 动态桥接模块
///
/// 设计原则：
/// - 运行时按需加载 `winfsp-x64.dll`，不要求本机编译期安装 WinFsp SDK
/// - 当系统安装了 WinFsp 时，可将目录代理任务挂载为透明加速盘符（如 X:）
/// - 当系统尚未安装 WinFsp 时，提供清晰状态检测与一键安装指引（`winget install WinFsp.WinFsp`），
///   同时不影响块镜像加速引擎与基准对比测试正常使用
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WinFspMountInfo {
    pub task_id: String,
    pub source_dir: PathBuf,
    pub mount_point: String,
    pub active: bool,
    pub status_message: String,
}

#[cfg(windows)]
pub fn verify_winfsp_dll_loadable(dll_path: &str) -> Result<String, String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(lpLibFileName: *const u16) -> isize;
        fn GetProcAddress(hModule: isize, lpProcName: *const i8) -> isize;
        fn FreeLibrary(hLibModule: isize) -> i32;
    }

    let wide: Vec<u16> = OsStr::new(dll_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let handle = LoadLibraryW(wide.as_ptr());
        if handle == 0 {
            return Err(format!("无法加载 WinFsp 动态库: {}", dll_path));
        }
        let sym = b"FspFileSystemCreate\0";
        let proc = GetProcAddress(handle, sym.as_ptr() as *const i8);
        FreeLibrary(handle);
        if proc == 0 {
            Err("WinFsp DLL 缺少 FspFileSystemCreate 导出符号".into())
        } else {
            Ok("WinFsp FspFileSystemCreate 符号验证通过，可挂载透明加速盘".into())
        }
    }
}

#[cfg(not(windows))]
pub fn verify_winfsp_dll_loadable(_dll_path: &str) -> Result<String, String> {
    Err("仅 Windows 支持 WinFsp 挂载".into())
}
