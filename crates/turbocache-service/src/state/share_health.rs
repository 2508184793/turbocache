use std::io;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crate::log_util::log_info;

const FAILURE_WINDOW: Duration = Duration::from_secs(8);
const MIN_FAILURES: u32 = 3;

struct Pending {
    result: Receiver<io::Result<()>>,
    started: Instant,
    warned: bool,
}

#[derive(Default)]
pub(super) struct Monitor {
    pending: Option<Pending>,
    failures: u32,
    first_failure: Option<Instant>,
    last_write_bytes: u64,
}

impl Monitor {
    // SMB can block while the server is handling a burst of small writes.
    // Never wait under the task/configuration locks or count a pending request
    // twice. The receiver belongs to this mount, not to a shared path string.
    fn poll(&mut self, id: &str, path: &Path) -> Option<io::Result<()>> {
        if let Some(pending) = self.pending.as_mut() {
            match pending.result.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    return Some(result);
                }
                Err(TryRecvError::Empty) => {
                    if !pending.warned && pending.started.elapsed() >= FAILURE_WINDOW {
                        pending.warned = true;
                        log_info(&format!("[NAS] {id} 目录查询超过 {} 秒，继续等待，保留挂载状态", FAILURE_WINDOW.as_secs()));
                    }
                    return None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.reset_failures();
                }
            }
        }

        let path = path.to_owned();
        let task_id = id.to_owned();
        let (tx, result) = mpsc::channel();
        let started = Instant::now();
        match std::thread::Builder::new()
            .name("turbocache-unc-probe".into())
            .spawn(move || {
                let status = std::fs::metadata(path).and_then(|meta| {
                    if meta.is_dir() {
                        Ok(())
                    } else {
                        Err(io::Error::new(io::ErrorKind::NotADirectory, "共享路径不是目录"))
                    }
                });
                let elapsed = started.elapsed();
                if elapsed >= Duration::from_secs(2) && status.is_ok() {
                    log_info(&format!("[NAS] {task_id} 目录查询耗时 {} ms，已成功返回", elapsed.as_millis()));
                }
                let _ = tx.send(status);
            })
        {
            Ok(_) => self.pending = Some(Pending { result, started, warned: false }),
            Err(e) => {
                self.reset_failures();
                log_info(&format!("[NAS] {id} 无法启动目录检查，保留挂载状态：{e}"));
            }
        }
        None
    }

    pub(super) fn reset_failures(&mut self) {
        self.failures = 0;
        self.first_failure = None;
    }

    pub(super) fn ready_for_reconnect(&mut self, id: &str, path: &Path) -> bool {
        matches!(self.poll(id, path), Some(Ok(())))
    }

    pub(super) fn should_detach(
        &mut self,
        id: &str,
        path: &Path,
        busy: bool,
        written: u64,
    ) -> bool {
        let result = self.poll(id, path);
        self.observe(id, result, busy, written, Instant::now())
    }

    fn observe(
        &mut self,
        id: &str,
        result: Option<io::Result<()>>,
        busy: bool,
        written: u64,
        now: Instant,
    ) -> bool {
        // A file transfer can close and open many handles between two polls.
        let writing = busy || written != self.last_write_bytes;
        self.last_write_bytes = written;
        if writing {
            self.reset_failures();
        }
        match result {
            None => false,
            Some(Ok(())) => {
                self.reset_failures();
                false
            }
            Some(Err(error)) if writing => {
                log_info(&format!("[NAS] {id} 目录查询失败，写入期间保留挂载：{error}"));
                false
            }
            Some(Err(error)) => {
                self.failures = self.failures.saturating_add(1);
                let elapsed = now.duration_since(*self.first_failure.get_or_insert(now));
                let detach = self.failures >= MIN_FAILURES && elapsed >= FAILURE_WINDOW;
                log_info(&format!(
                    "[NAS] {id} 目录查询连续失败 {} 次，持续 {} ms，准备卸载={detach}：{error}",
                    self.failures, elapsed.as_millis()
                ));
                detach
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure() -> Option<io::Result<()>> {
        Some(Err(io::Error::from_raw_os_error(53)))
    }

    #[test]
    fn one_slow_smb_query_never_detaches_or_spawns_duplicates() {
        let (tx, result) = mpsc::channel();
        let mut monitor = Monitor {
            pending: Some(Pending {
                result,
                started: Instant::now() - Duration::from_secs(30),
                warned: false,
            }),
            ..Default::default()
        };
        let path = Path::new("not-a-real-share");
        for _ in 0..10 {
            assert!(!monitor.should_detach("test", path, false, 0));
            assert!(monitor.pending.as_ref().unwrap().warned);
        }
        tx.send(Ok(())).unwrap();
        assert!(!monitor.should_detach("test", path, false, 0));
        assert!(monitor.pending.is_none());
        assert_eq!(monitor.failures, 0);
    }

    #[test]
    fn errors_need_independent_results_over_time_and_reset_on_success() {
        let mut m = Monitor::default();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        for t in 0..4 {
            assert!(!m.observe("test", failure(), false, 0, at(t)));
        }
        assert!(!m.observe("test", None, false, 0, at(12)));
        assert!(!m.observe("test", Some(Ok(())), false, 0, at(13)));
        assert!(!m.observe("test", failure(), false, 0, at(14)));
        assert!(!m.observe("test", failure(), false, 0, at(25)));
        assert!(m.observe("test", failure(), false, 0, at(29)));
    }

    #[test]
    fn open_writer_or_progress_between_handles_prevents_detach() {
        let mut m = Monitor::default();
        let start = Instant::now();
        for (i, (busy, written)) in [
            (false, 0), (false, 0), (true, 0),
            (false, 0), (false, 0), (false, 588),
            (false, 588), (false, 588),
        ].into_iter().enumerate() {
            let now = start + Duration::from_secs(i as u64 * 5);
            assert!(!m.observe("test", failure(), busy, written, now));
        }
        assert!(m.observe("test", failure(), false, 588, start + Duration::from_secs(40)));
    }

    #[test]
    fn offline_needs_a_positive_directory_result() {
        let mut m = Monitor::default();
        let path = std::env::temp_dir();
        for (target, ready) in [(path.join("tc-missing").join("absent"), false), (path, true)] {
            assert!(!m.ready_for_reconnect("test", &target));
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let result = m.ready_for_reconnect("test", &target);
                if m.pending.is_none() {
                    assert_eq!(result, ready);
                    break;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}
