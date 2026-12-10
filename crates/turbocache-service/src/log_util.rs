use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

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

pub fn rotate_if_needed(path: &Path, max_bytes: u64) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() >= max_bytes {
            let mut backup_os = path.as_os_str().to_os_string();
            backup_os.push(".1");
            let backup = PathBuf::from(backup_os);
            let _ = std::fs::remove_file(&backup);
            let _ = std::fs::rename(path, &backup);
        }
    }
}

pub fn log_info(msg: &str) {
    let ts = crate::state::now_unix_secs();
    let line = format!("[{ts}] {msg}");
    println!("{line}");
    if let Some(p) = LOG_PATH.get() {
        let _g = LOG_LOCK.lock().unwrap();
        rotate_if_needed(p, MAX_LOG_BYTES);
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{line}");
        }
    }
}

pub fn read_recent_logs(max_lines: usize) -> String {
    let Some(p) = LOG_PATH.get() else {
        return String::new();
    };
    let _g = LOG_LOCK.lock().unwrap();
    let Ok(raw) = std::fs::read_to_string(p) else {
        return String::new();
    };
    let lines: Vec<&str> = raw.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_log_rotation() {
        let dir = std::env::temp_dir().join("turbocache_log_rotate_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("service.log");
        let backup_path = dir.join("service.log.1");

        std::fs::write(&log_path, vec![b'A'; 2048]).unwrap();
        rotate_if_needed(&log_path, 1024);

        assert!(!log_path.exists(), "超限日志文件应被轮转移动");
        assert!(backup_path.exists(), "应生成 .1 历史日志备份");
        assert_eq!(std::fs::metadata(&backup_path).unwrap().len(), 2048);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
