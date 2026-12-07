mod api;
mod benchmark;
mod kernel_volume;
mod log_util;
#[cfg(windows)]
mod native_l2;
mod state;
mod sysinfo;
mod volume_takeover;
#[cfg(windows)]
mod winfsp;
mod winfsp_bridge;
mod winfsp_fs;

use state::AppState;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;
use sysinfo::CpuIdleMonitor;

#[cfg(windows)]
static CTRL_SHUTDOWN_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();
#[cfg(windows)]
static CTRL_SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
fn install_console_ctrl_handler(shutdown_flag: Arc<AtomicBool>) {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }

    unsafe extern "system" fn ctrl_handler(_ctrl_type: u32) -> i32 {
        if let Some(flag) = CTRL_SHUTDOWN_FLAG.get() {
            flag.store(true, Ordering::SeqCst);
        }
        // 等待主线程安全刷盘并还原所有被接管的原盘符（最多等待 60 秒，避免大脏缓存未刷完被强杀）
        for _ in 0..1200 {
            if CTRL_SHUTDOWN_DONE.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        1
    }

    let _ = CTRL_SHUTDOWN_FLAG.set(shutdown_flag);
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), 1);
    }
}

fn main() {
    let mut port: u16 = 17890;
    let mut data_dir = default_data_dir();

    let args: Vec<String> = std::env::args().collect();
    #[cfg(windows)]
    if args.get(1).is_some_and(|arg| arg == "--native-l2-broker") {
        if let Err(error) = native_l2::run(&args[2..]) {
            eprintln!("无法运行原盘 L2：{error}");
            std::process::exit(1);
        }
        return;
    }
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--port" if i + 1 < args.len() => {
                if let Ok(p) = args[i + 1].parse() {
                    port = p;
                }
                i += 2;
            }
            "--data-dir" if i + 1 < args.len() => {
                data_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            _ => i += 1,
        }
    }

    let addr = format!("127.0.0.1:{}", port);
    let listener = TcpListener::bind(&addr).expect("无法监听 TurboCache 服务端口");
    let _ = listener.set_nonblocking(true);

    log_util::init_log_file(&data_dir);
    log_util::log_info(&format!(
        "服务监听 http://{} | data_dir={} | is_admin={}",
        addr,
        data_dir.display(),
        volume_takeover::is_elevated()
    ));

    #[cfg(windows)]
    {
        if winfsp_fs::try_init_winfsp() {
            println!("[TurboCache Service] WinFsp 驱动运行时已初始化，支持透明加速盘挂载。");
        }
    }

    let state = Arc::new(AppState::init(data_dir.clone()));
    let auth_token = Arc::new(api::init_auth_token(&data_dir));
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    install_console_ctrl_handler(Arc::clone(&shutdown_flag));

    // 启动 1 秒周期监控采样线程（CPU 忙闲检测 + 实时吞吐曲线记录 + 硬盘拔出/重插巡检）
    {
        let st = Arc::clone(&state);
        let sf = Arc::clone(&shutdown_flag);
        thread::spawn(move || {
            let mut cpu_mon = CpuIdleMonitor::default();
            let mut tick_count: u64 = 0;
            while !sf.load(Ordering::Relaxed) {
                let busy = cpu_mon.sample_busy_percent();
                st.tick_sample(busy);
                tick_count = tick_count.wrapping_add(1);
                #[cfg(windows)]
                if tick_count % 2 == 0 {
                    st.check_device_health();
                }
                if tick_count % 5 == 0 {
                    st.redistribute_shared_l2();
                }
                thread::sleep(Duration::from_secs(1));
            }
        });
    }

    println!(
        "[TurboCache Service] 已启动，监听 http://{} (数据目录: {})",
        addr,
        data_dir.display()
    );

    while !shutdown_flag.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));
                let st = Arc::clone(&state);
                let sf = Arc::clone(&shutdown_flag);
                let tok = Arc::clone(&auth_token);
                thread::spawn(move || {
                    api::handle_connection(stream, st, sf, tok);
                });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    thread::sleep(Duration::from_millis(120));
    state.shutdown_all();
    log_util::log_info("[Shutdown] 后台关闭流程已完成");
    #[cfg(windows)]
    CTRL_SHUTDOWN_DONE.store(true, Ordering::SeqCst);
    if state.exits_without_source_flush() {
        println!("[TurboCache Service] 已按要求跳过源盘刷盘并退出。");
    } else {
        println!("[TurboCache Service] 已执行正常退出流程。");
    }
}

fn default_data_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("TurboCache")
    } else {
        PathBuf::from("data")
    }
}
