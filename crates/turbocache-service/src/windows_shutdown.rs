use std::ffi::c_void;
use std::io;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const WM_QUERYENDSESSION: u32 = 0x0011;
const WM_ENDSESSION: u32 = 0x0016;
static SHUTDOWN_REQUESTED: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);
static SESSION_ENDING: AtomicBool = AtomicBool::new(false);

#[repr(C)]
struct WindowClass {
    style: u32,
    procedure: unsafe extern "system" fn(isize, u32, usize, isize) -> isize,
    class_extra: i32,
    window_extra: i32,
    instance: isize,
    icon: isize,
    cursor: isize,
    background: isize,
    menu_name: *const u16,
    class_name: *const u16,
}

#[repr(C)]
struct Message {
    window: isize,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    point: [i32; 2],
    private: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(module_name: *const u16) -> isize;
    fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(window_class: *const WindowClass) -> u16;
    fn CreateWindowExW(
        extended_style: u32, class_name: *const u16, title: *const u16, style: u32,
        x: i32, y: i32, width: i32, height: i32, parent: isize, menu: isize,
        instance: isize, parameter: *const c_void,
    ) -> isize;
    fn DefWindowProcW(window: isize, message: u32, wparam: usize, lparam: isize) -> isize;
    fn GetMessageW(message: *mut Message, window: isize, min: u32, max: u32) -> i32;
    fn DispatchMessageW(message: *const Message) -> isize;
    fn ShutdownBlockReasonCreate(window: isize, reason: *const u16) -> i32;
    fn ShutdownBlockReasonDestroy(window: isize) -> i32;
}

pub fn register(shutdown_requested: Arc<AtomicBool>) {
    let _ = SHUTDOWN_REQUESTED.set(shutdown_requested);
    if unsafe { SetConsoleCtrlHandler(Some(console_handler), 1) } == 0 {
        crate::log_util::log_info(&format!("[Shutdown] 无法注册控制台退出回调：{}", io::Error::last_os_error()));
    }
    thread::spawn(|| {
        if let Err(error) = run_message_loop() {
            crate::log_util::log_info(&format!("[Shutdown] Windows 会话通知监听失败：{error}"));
        }
    });
}

pub fn session_ending() -> bool {
    SESSION_ENDING.load(Ordering::Acquire)
}

pub fn mark_complete() {
    SHUTDOWN_DONE.store(true, Ordering::Release);
}

fn request_and_wait() -> bool {
    if let Some(flag) = SHUTDOWN_REQUESTED.get() {
        flag.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(45);
        while !SHUTDOWN_DONE.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        return SHUTDOWN_DONE.load(Ordering::Acquire);
    }
    true
}

unsafe extern "system" fn console_handler(_control: u32) -> i32 {
    if request_and_wait() { 1 } else { 0 }
}

unsafe extern "system" fn window_proc(window: isize, message: u32, wparam: usize, lparam: isize) -> isize {
    match message {
        WM_QUERYENDSESSION => {
            let reason: Vec<u16> = "TurboCache 正在安全刷盘、保存缓存索引并还原原盘符…\0"
                .encode_utf16()
                .collect();
            let _ = ShutdownBlockReasonCreate(window, reason.as_ptr());
            1
        }
        WM_ENDSESSION => {
            if wparam != 0 {
                SESSION_ENDING.store(true, Ordering::Release);
                let _ = request_and_wait();
            }
            let _ = ShutdownBlockReasonDestroy(window);
            0
        }
        _ => DefWindowProcW(window, message, wparam, lparam),
    }
}

fn run_message_loop() -> io::Result<()> {
    let class_name: Vec<u16> = "TurboCacheEngineSessionWindow\0".encode_utf16().collect();
    let instance = unsafe { GetModuleHandleW(ptr::null()) };
    let window_class = WindowClass {
        style: 0,
        procedure: window_proc,
        class_extra: 0,
        window_extra: 0,
        instance,
        icon: 0,
        cursor: 0,
        background: 0,
        menu_name: ptr::null(),
        class_name: class_name.as_ptr(),
    };
    // WinFsp loads user32. Such a console process needs a top-level window
    // to receive Windows session notifications even without a console.
    if unsafe { RegisterClassW(&window_class) } == 0
        || unsafe {
            CreateWindowExW(0, class_name.as_ptr(), class_name.as_ptr(), 0,
                0, 0, 0, 0, 0, 0, instance, ptr::null())
        } == 0
    {
        return Err(io::Error::last_os_error());
    }
    crate::log_util::log_info("[Shutdown] 已监听 Windows 会话结束通知");
    let mut message = MaybeUninit::<Message>::uninit();
    loop {
        match unsafe { GetMessageW(message.as_mut_ptr(), 0, 0, 0) } {
            -1 => return Err(io::Error::last_os_error()),
            0 => return Ok(()),
            _ => unsafe { DispatchMessageW(message.as_ptr()); },
        }
    }
}
