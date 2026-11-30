use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn init_log_file(data_dir: &Path) {
    let _ = std::fs::create_dir_all(data_dir);
    let path = data_dir.join("service.log");
    let _ = LOG_PATH.set(path);
    log_info("=== TurboCache Service 启动 ===");
}

pub fn log_file_path() -> Option<PathBuf> {
    LOG_PATH.get().cloned()
}

pub fn log_info(msg: &str) {
    let ts = crate::state::now_unix_secs();
    let line = format!("[{ts}] {msg}");
    println!("{line}");
    if let Some(p) = LOG_PATH.get() {
        let _g = LOG_LOCK.lock().unwrap();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{line}");
        }
    }
}

pub fn read_recent_logs(max_lines: usize) -> String {
    let Some(p) = LOG_PATH.get() else {
        return String::new();
    };
    let Ok(raw) = std::fs::read_to_string(p) else {
        return String::new();
    };
    let lines: Vec<&str> = raw.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}
