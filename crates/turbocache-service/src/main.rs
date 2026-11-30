mod api;
mod benchmark;
mod kernel_volume;
#[cfg(windows)]
mod native_l2;
mod state;
mod sysinfo;
mod winfsp_bridge;
mod winfsp_fs;

use state::AppState;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use sysinfo::CpuIdleMonitor;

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

    #[cfg(windows)]
    {
        if winfsp_fs::try_init_winfsp() {
            println!("[TurboCache Service] WinFsp 驱动运行时已初始化，支持透明加速盘挂载。");
        }
    }

    let state = Arc::new(AppState::init(data_dir.clone()));
    let shutdown_flag = Arc::new(AtomicBool::new(false));

    // 启动 1 秒周期监控采样线程（CPU 忙闲检测 + 实时吞吐曲线记录）
    {
        let st = Arc::clone(&state);
        let sf = Arc::clone(&shutdown_flag);
        thread::spawn(move || {
            let mut cpu_mon = CpuIdleMonitor::default();
            while !sf.load(Ordering::Relaxed) {
                let busy = cpu_mon.sample_busy_percent();
                st.tick_sample(busy);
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
                let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
                let st = Arc::clone(&state);
                let sf = Arc::clone(&shutdown_flag);
                thread::spawn(move || {
                    api::handle_connection(stream, st, sf);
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
    println!("[TurboCache Service] 已安全刷盘并退出。");
}

fn default_data_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("TurboCache")
    } else {
        PathBuf::from("data")
    }
}
