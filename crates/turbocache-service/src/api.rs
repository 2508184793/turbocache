use crate::benchmark::{run_comparison_benchmark, BenchmarkRequest};
use crate::state::AppState;
use crate::sysinfo::collect_system_info;
use crate::winfsp_bridge::verify_winfsp_dll_loadable;
use serde::Deserialize;
use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use turbocache_core::CacheTaskConfig;

/// 为本地控制接口生成每次启动独立的 256-bit 随机鉴权令牌，并落盘到当前用户私有的 `<data_dir>/service.token`
pub fn init_auth_token(data_dir: &Path) -> String {
    let mut bytes = [0u8; 32];
    fill_random_bytes(&mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{:02x}", b);
    }
    let _ = std::fs::create_dir_all(data_dir);
    let token_path = data_dir.join("service.token");
    let _ = turbocache_core::l2::replace_cache_metadata(&token_path, hex.as_bytes());
    hex
}

fn fill_random_bytes(out: &mut [u8]) {
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptGenRandom(
                hAlgorithm: isize,
                pbBuffer: *mut u8,
                cbBuffer: u32,
                dwFlags: u32,
            ) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        let st = unsafe {
            BCryptGenRandom(0, out.as_mut_ptr(), out.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
        };
        if st == 0 {
            return;
        }
    }
    // 跨平台兜底熵源
    let mut x = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15)
        ^ (std::process::id() as u64).rotate_left(17);
    for b in out.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x & 0xFF) as u8;
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Deserialize)]
struct CreateL2Req {
    name: String,
    path: String,
    size_mb: u64,
    #[serde(default)]
    shared: bool,
}

#[derive(Deserialize)]
struct UpdateL2Req {
    name: String,
    size_mb: u64,
}

#[derive(Deserialize)]
struct WorkloadReq {
    ops: Option<usize>,
}

const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
const MAX_HEADER_COUNT: usize = 64;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

fn read_bounded_line<R: BufRead>(reader: &mut R, max_len: usize) -> Result<Option<String>, u16> {
    let mut buf = Vec::new();
    let mut limited = reader.take((max_len + 1) as u64);
    let n = limited.read_until(b'\n', &mut buf).map_err(|_| 400u16)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_len {
        return Err(431);
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn send_json_response(stream: &mut TcpStream, status_code: u16, response_json: serde_json::Value) {
    let payload = response_json.to_string();
    let status_text = match status_code {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let http_resp = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status_code,
        status_text,
        payload.len(),
        payload
    );
    let _ = stream.write_all(http_resp.as_bytes());
    let _ = stream.flush();
}

pub fn handle_connection(
    mut stream: TcpStream,
    state: Arc<AppState>,
    shutdown_flag: Arc<AtomicBool>,
    auth_token: Arc<String>,
) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let request_line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) => return,
        Err(code) => {
            send_json_response(&mut stream, code, json!({ "error": "请求行过长或格式无效" }));
            return;
        }
    };
    let parts: Vec<&str> = request_line.trim().split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let raw_path = parts[1];
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    let mut content_length: usize = 0;
    let mut provided_token: Option<String> = None;
    let mut header_count = 0usize;
    loop {
        let line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(code) => {
                send_json_response(&mut stream, code, json!({ "error": "请求头过长" }));
                return;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > MAX_HEADER_COUNT {
            send_json_response(&mut stream, 431, json!({ "error": "请求头数量超限" }));
            return;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("Transfer-Encoding") {
                if v.to_ascii_lowercase().contains("chunked") {
                    send_json_response(&mut stream, 501, json!({ "error": "不支持 chunked 传输编码" }));
                    return;
                }
            } else if k.eq_ignore_ascii_case("Content-Length") {
                match v.trim().parse::<usize>() {
                    Ok(len) if len <= MAX_BODY_BYTES => content_length = len,
                    Ok(_) => {
                        send_json_response(&mut stream, 413, json!({ "error": "请求体超过 4 MiB 上限" }));
                        return;
                    }
                    Err(_) => {
                        send_json_response(&mut stream, 400, json!({ "error": "无效的 Content-Length" }));
                        return;
                    }
                }
            } else if k.eq_ignore_ascii_case("X-TurboCache-Token") {
                provided_token = Some(v.trim().to_string());
            }
        }
    }

    let mut body = vec![0u8; content_length];
    if !body.is_empty() && reader.read_exact(&mut body).is_err() {
        send_json_response(&mut stream, 400, json!({ "error": "请求体读取不完整或超时" }));
        return;
    }
    let body_str = String::from_utf8_lossy(&body);

    // 仅 /api/health 免鉴权供启动器探测端口；其余所有控制与查询接口均强制校验本地随机令牌（禁止未授权调用与浏览器跨域访问）
    let mut trigger_shutdown = false;
    let (status_code, response_json) = if !(method == "GET" && path == "/api/health")
        && !provided_token
            .as_deref()
            .is_some_and(|t| constant_time_eq(t.as_bytes(), auth_token.as_bytes()))
    {
        (
            401,
            json!({ "error": "未授权访问：缺少或无效的 X-TurboCache-Token 本地控制令牌" }),
        )
    } else {
        route(method, path, &body_str, &state, &mut trigger_shutdown)
    };
    send_json_response(&mut stream, status_code, response_json);
    if trigger_shutdown {
        // 先确保响应发出，再用 Release 语义通知主循环进入退出流程
        shutdown_flag.store(true, Ordering::Release);
    }
}

fn route(
    method: &str,
    path: &str,
    body: &str,
    state: &Arc<AppState>,
    trigger_shutdown: &mut bool,
) -> (u16, serde_json::Value) {
    // 1. 健康检查与系统信息
    if method == "GET" && path == "/api/health" {
        return (200, json!({
            "ok": true, "service": "TurboCache", "version": env!("CARGO_PKG_VERSION"),
            "process_id": std::process::id()
        }));
    }
    if method == "GET" && path == "/api/logs" {
        return (
            200,
            json!({
                "path": crate::log_util::log_file_path(),
                "logs": crate::log_util::read_recent_logs(200)
            }),
        );
    }
    if method == "GET" && path == "/api/system" {
        let cpu = *state.last_cpu_busy.lock().unwrap();
        let mounted = state.mounted_drives();
        #[cfg(windows)]
        let info = collect_system_info(cpu, &mounted, &state.active_takeover_records());
        #[cfg(not(windows))]
        let info = collect_system_info(cpu, &mounted);
        return (200, serde_json::to_value(info).unwrap_or_default());
    }
    if method == "POST" && path == "/api/volumes/restore" {
        #[cfg(windows)]
        {
            let restored = state.restore_orphan_takeovers();
            return (200, json!({ "ok": true, "restored": restored }));
        }
        #[cfg(not(windows))]
        return (200, json!({ "ok": true, "restored": [] }));
    }
    if let ("GET", Some(drive)) = (method, path.strip_prefix("/api/driver/volumes/")) {
        let Some(letter) = crate::kernel_volume::normalize_letter(drive) else {
            return (400, json!({ "error": "请输入单个盘符，例如 F" }));
        };
        return match crate::kernel_volume::query(letter) {
            Ok(stats) => (200, json!({ "volume": format!("{letter}:"), "stats": stats })),
            Err(err) => (404, json!({
                "error": format!("无法读取 {letter}: 的卷过滤驱动统计：{err}")
            })),
        };
    }
    if method == "GET" && path == "/api/winfsp/verify" {
        let cpu = *state.last_cpu_busy.lock().unwrap();
        let mounted = state.mounted_drives();
        #[cfg(windows)]
        let info = collect_system_info(cpu, &mounted, &state.active_takeover_records());
        #[cfg(not(windows))]
        let info = collect_system_info(cpu, &mounted);
        if let Some(dll) = info.winfsp_dll_path {
            match verify_winfsp_dll_loadable(&dll) {
                Ok(msg) => return (200, json!({ "ok": true, "dll": dll, "message": msg })),
                Err(e) => return (400, json!({ "ok": false, "error": e })),
            }
        } else {
            return (
                404,
                json!({
                    "ok": false,
                    "error": "未检测到 WinFsp，可运行 `winget install WinFsp.WinFsp` 安装以启用透明盘符挂载"
                }),
            );
        }
    }

    // 2. 缓存任务 CRUD 与设备健康即时检测
    #[cfg(windows)]
    if method == "POST" && path == "/api/device-check" {
        let events = state.check_device_health();
        return (200, json!({ "ok": true, "events": events }));
    }
    // Tray mode needs alarms and flush status, not charts or system/volume details.
    if method == "GET" && path == "/api/tray" {
        let tasks = state.tasks.lock().unwrap();
        let rows: Vec<_> = tasks.values().map(|task| {
            let s = task.summary_with_history(0);
            json!({
                "config": { "id": s.config.id, "name": s.config.name, "target": s.config.target },
                "metrics": { "l1_dirty_bytes": s.metrics.l1_dirty_bytes,
                    "l2_dirty_bytes": s.metrics.l2_dirty_bytes, "flush_error_count": s.metrics.flush_error_count },
                "device_event_seq": s.device_event_seq, "device_alert": s.device_alert,
                "device_offline": s.device_offline, "safely_detached": s.safely_detached,
                "disconnect_failed": s.disconnect_failed, "pending_offline_writes": s.pending_offline_writes,
                "mounted_drive": s.mounted_drive, "takeover_active": s.takeover_active,
                "native_volume_active": s.native_volume_active, "native_volume_paused": s.native_volume_paused
            })
        }).collect();
        return (200, serde_json::Value::Array(rows));
    }
    if method == "GET" && path == "/api/tasks" {
        let list = state.list_tasks();
        let shared_pools: Vec<_> = state.l2_storages.lock().unwrap().iter()
            .filter(|pool| pool.shared)
            .map(|pool| json!({ "path": pool.path, "name": pool.name, "size_mb": pool.size_mb }))
            .collect();
        return (200, json!({ "tasks": list, "shared_l2_pools": shared_pools }));
    }
    if method == "POST" && path == "/api/tasks" {
        return match serde_json::from_str::<CacheTaskConfig>(body) {
            Ok(cfg) => match state.create_task(cfg) {
                Ok(summary) => (201, serde_json::to_value(summary).unwrap_or_default()),
                Err(e) => (400, json!({ "error": e })),
            },
            Err(e) => (400, json!({ "error": format!("无效的任务配置 JSON: {}", e) })),
        };
    }

    // 3. L2 二级存储卷管理
    if method == "GET" && path == "/api/l2" {
        return (200, json!({ "storages": state.list_l2_storages() }));
    }
    if method == "POST" && path == "/api/l2" {
        return match serde_json::from_str::<CreateL2Req>(body) {
            Ok(req) => match if req.shared {
                state.create_l2_storage_with_mode(req.name, PathBuf::from(req.path), req.size_mb, true)
            } else {
                state.create_l2_storage(req.name, PathBuf::from(req.path), req.size_mb)
            } {
                Ok(vol) => (201, serde_json::to_value(vol).unwrap_or_default()),
                Err(e) => (400, json!({ "error": e })),
            },
            Err(e) => (400, json!({ "error": format!("无效参数: {}", e) })),
        };
    }
    if method == "DELETE" {
        if let Some(id) = path.strip_prefix("/api/l2/") {
            if !id.is_empty() && !id.contains('/') {
                return match state.delete_l2_storage(id) {
                    Ok(()) => (200, json!({ "ok": true })),
                    Err(e) => (400, json!({ "error": e })),
                };
            }
        }
    }
    if let Some(rest) = path.strip_prefix("/api/l2/") {
        let segs: Vec<&str> = rest.split('/').collect();
        let id = segs[0];
        let action = segs.get(1).copied();
        match (method, action) {
            ("PUT", None) => {
                return match serde_json::from_str::<UpdateL2Req>(body) {
                    Ok(req) => match state.update_l2_storage(id, req.name, req.size_mb) {
                        Ok(vol) => (200, serde_json::to_value(vol).unwrap_or_default()),
                        Err(e) => (400, json!({ "error": e })),
                    },
                    Err(e) => (400, json!({ "error": format!("无效参数: {}", e) })),
                };
            }
            ("POST", Some("clear")) => {
                return match state.clear_l2_storage(id) {
                    Ok(()) => (200, json!({ "ok": true })),
                    Err(e) => (400, json!({ "error": e })),
                };
            }
            ("POST", Some("unbind")) => {
                return match state.unbind_l2_storage(id) {
                    Ok(tid) => (200, json!({ "ok": true, "task_id": tid })),
                    Err(e) => (400, json!({ "error": e })),
                };
            }
            _ => {}
        }
    }

    // 4. 独立对比基准跑分
    if method == "POST" && path == "/api/benchmark" {
        let req = if body.trim().is_empty() {
            BenchmarkRequest {
                simulated_hdd_latency_us: None,
                data_size_mb: None,
                block_size_kb: None,
                defer_write_mode: None,
            }
        } else {
            serde_json::from_str(body).unwrap_or(BenchmarkRequest {
                simulated_hdd_latency_us: None,
                data_size_mb: None,
                block_size_kb: None,
                defer_write_mode: None,
            })
        };
        return match run_comparison_benchmark(req) {
            Ok(report) => (200, serde_json::to_value(report).unwrap_or_default()),
            Err(e) => (500, json!({ "error": e })),
        };
    }

    // 5. 全量刷盘、脏数据汇总与优雅关闭服务
    if method == "GET" && path == "/api/dirty-summary" {
        let (total, l1, l2, dirty_tasks) = state.dirty_summary();
        return (
            200,
            json!({
                "total_dirty_bytes": total,
                "l1_dirty_bytes": l1,
                "l2_dirty_bytes": l2,
                "dirty_tasks": dirty_tasks
            }),
        );
    }
    if method == "POST" && path == "/api/flush-all" {
        let sleep_only = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v.get("sleep_only").and_then(|b| b.as_bool()))
            .unwrap_or(false);
        return match state.flush_all_tasks(sleep_only) {
            Ok(blocks) => (200, json!({ "ok": true, "flushed_blocks": blocks })),
            Err(e) => (500, json!({ "ok": false, "error": e })),
        };
    }
    if method == "POST" && path == "/api/shutdown-without-flush" {
        return match state.prepare_exit_without_source_flush() {
            Ok(()) => {
                *trigger_shutdown = true;
                (200, json!({ "ok": true, "skip_source_flush": true }))
            }
            Err(error) => (409, json!({ "error": error })),
        };
    }
    if method == "POST" && path == "/api/shutdown-for-update" {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(150);
        return match state.prepare_update(deadline) {
            Ok(()) => {
                *trigger_shutdown = true;
                (200, json!({ "process_id": std::process::id() }))
            }
            Err(error) => (409, json!({ "error": error })),
        };
    }
    if method == "POST" && path == "/api/shutdown" {
        let ending_session = serde_json::from_str::<serde_json::Value>(body).ok()
            .and_then(|v| v.get("ending_session").and_then(serde_json::Value::as_bool))
            .unwrap_or(false);
        if !ending_session {
            if let Err((allow_skip_flush, error)) = state.prepare_manual_shutdown() {
                return (409, json!({ "error": error, "allow_skip_flush": allow_skip_flush }));
            }
        }
        *trigger_shutdown = true;
        return (200, json!({ "ok": true, "message": "已收到退出指令，正在安全刷盘并卸载加速盘" }));
    }

    // 6. 单任务操作：/api/tasks/:id[/:action]
    if let Some(rest) = path.strip_prefix("/api/tasks/") {
        let segs: Vec<&str> = rest.split('/').collect();
        let id = segs[0];
        let action = segs.get(1).copied();

        #[cfg(windows)]
        if method == "POST"
            && matches!(action, Some("pause" | "resume" | "flush" | "clear" | "reset"))
        {
            let (is_kernel_native, needs_reattach, is_offline, is_detached) = {
                let tasks = state.tasks.lock().unwrap();
                match tasks.get(id) {
                    Some(task) => {
                        let target = task.engine.config().target;
                        let pending_mount = match &target {
                            turbocache_core::TargetBackendConfig::DirectoryProxy { .. } => task.winfsp_mounts.is_empty(),
                            _ => target.is_windows_volume() && !task.is_winfsp_takeover_active(),
                        };
                        (
                            task.uses_native_controls(),
                            pending_mount || task.device_offline || task.safely_detached,
                            task.device_offline,
                            task.safely_detached,
                        )
                    }
                    None => (false, false, false, false),
                }
            };
            if is_kernel_native {
                return match state.control_native(id, action.unwrap()) {
                    Ok(()) => (200, json!({ "ok": true })),
                    Err(error) => (400, json!({ "error": error })),
                };
            }
            if needs_reattach {
                if action == Some("resume") {
                    return match state.reattach_task(id) {
                        Ok(summary) => (200, serde_json::to_value(summary).unwrap_or_default()),
                        Err(error) => (400, json!({ "error": error })),
                    };
                }
                if action == Some("clear") {
                    let force = serde_json::from_str::<serde_json::Value>(body)
                        .ok()
                        .and_then(|v| v.get("force").and_then(|f| f.as_bool()))
                        .unwrap_or(false);
                    return match state.clear_task_cache(id, force) {
                        Ok(()) => (200, json!({ "ok": true })),
                        Err(error) => (400, json!({ "error": error })),
                    };
                }
                let hint = if is_offline {
                    "任务未连接原卷，请先在任务中重试恢复"
                } else if is_detached {
                    "加速已断开，请先重新接管或挂载"
                } else {
                    "任务尚未接管或挂载，请先重试连接"
                };
                return (400, json!({ "error": hint }));
            }
        }

        match (method, action) {
            #[cfg(windows)]
            ("POST", Some("eject")) if segs.len() == 2 => {
                return match state.eject_task(id) {
                    Ok(summary) => (200, serde_json::to_value(summary).unwrap_or_default()),
                    Err(error) => (400, json!({ "error": error })),
                };
            }
            #[cfg(windows)]
            ("POST", Some("benchmark")) if segs.len() == 2 => {
                let Ok(req) = serde_json::from_str::<crate::benchmark::task::TaskBenchmarkRequest>(body) else {
                    return (400, json!({ "error": "跑分参数无效" }));
                };
                return match state.benchmark_task(id, &req) {
                    Ok(report) => (200, json!(report)),
                    Err(error) => (400, json!({ "error": error })),
                };
            }
            ("GET", Some("history")) if segs.len() == 2 => {
                return match state.task_history(id) {
                    Some(samples) => (200, json!(samples)),
                    None => (404, json!({ "error": format!("任务 {} 不存在", id) })),
                };
            }
            ("GET", None) => match state.get_task_summary(id) {
                Some(s) => return (200, serde_json::to_value(s).unwrap_or_default()),
                None => return (404, json!({ "error": format!("任务 {} 不存在", id) })),
            },
            ("DELETE", None) => match state.delete_task(id) {
                Ok(()) => return (200, json!({ "ok": true })),
                Err(e) => {
                    let code = if e.contains("不存在") { 404 } else { 409 };
                    return (code, json!({ "error": e }));
                }
            },
            ("PUT", None) => {
                let Ok(new_cfg) = serde_json::from_str::<CacheTaskConfig>(body) else {
                    return (400, json!({ "error": "配置 JSON 解析失败" }));
                };
                return match state.update_task(id, new_cfg) {
                    Ok(config) => (200, json!({ "ok": true, "config": config })),
                    Err(e) => (400, json!({ "error": e })),
                };
            }
            ("POST", Some("pause")) => {
                let eng = state.tasks.lock().unwrap().get(id).map(|t| Arc::clone(&t.engine));
                let Some(eng) = eng else {
                    return (404, json!({ "error": "任务不存在" }));
                };
                return match eng.pause() {
                    Ok(()) => (200, json!({ "ok": true, "paused": true })),
                    Err(e) => (500, json!({ "error": e.to_string() })),
                };
            }
            ("POST", Some("resume")) => {
                let eng = state.tasks.lock().unwrap().get(id).map(|t| Arc::clone(&t.engine));
                let Some(eng) = eng else {
                    return (404, json!({ "error": "任务不存在" }));
                };
                eng.resume();
                return (200, json!({ "ok": true, "paused": false }));
            }
            ("POST", Some("flush")) => {
                let eng = state.tasks.lock().unwrap().get(id).map(|t| Arc::clone(&t.engine));
                let Some(eng) = eng else {
                    return (404, json!({ "error": "任务不存在" }));
                };
                return match eng.flush_all() {
                    Ok(n) => (200, json!({ "ok": true, "flushed_blocks": n })),
                    Err(e) => (500, json!({ "error": e.to_string() })),
                };
            }
            ("POST", Some("clear")) => {
                let force = serde_json::from_str::<serde_json::Value>(body)
                    .ok()
                    .and_then(|v| v.get("force").and_then(|f| f.as_bool()))
                    .unwrap_or(false);
                return match state.clear_task_cache(id, force) {
                    Ok(()) => (200, json!({ "ok": true })),
                    Err(e) => (400, json!({ "error": e })),
                };
            }
            ("POST", Some("reset")) => {
                let mut tasks = state.tasks.lock().unwrap();
                let Some(task) = tasks.get_mut(id) else {
                    return (404, json!({ "error": "任务不存在" }));
                };
                task.reset_metrics();
                return (200, json!({ "ok": true }));
            }
            ("POST", Some("workload")) => {
                let req = serde_json::from_str::<WorkloadReq>(body).unwrap_or(WorkloadReq { ops: Some(600) });
                return match state.simulate_workload(id, req.ops.unwrap_or(600)) {
                    Ok(snap) => (200, serde_json::to_value(snap).unwrap_or_default()),
                    Err(e) => (400, json!({ "error": e })),
                };
            }
            _ => {}
        }
    }

    (404, json!({ "error": format!("未找到接口: {} {}", method, path) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn send_raw(addr: std::net::SocketAddr, req: &str) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn test_local_api_requires_token_and_has_no_wildcard_cors() {
        let dir = std::env::temp_dir().join("turbocache_api_auth_test");
        let _ = std::fs::remove_dir_all(&dir);
        let state = Arc::new(AppState::init(dir.clone()));
        let token = Arc::new(init_auth_token(&dir));
        assert_eq!(token.len(), 64);
        let sf = Arc::new(AtomicBool::new(false));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let st = Arc::clone(&state);
        let tok = Arc::clone(&token);
        let sf_bg = Arc::clone(&sf);
        let server = std::thread::spawn(move || {
            for _ in 0..5 {
                let (stream, _) = listener.accept().unwrap();
                handle_connection(stream, Arc::clone(&st), Arc::clone(&sf_bg), Arc::clone(&tok));
            }
        });

        let r1 = send_raw(addr, "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(r1.starts_with("HTTP/1.1 200 OK"));
        assert!(!r1.contains("Access-Control-Allow-Origin"), "不应返回通配 CORS 头");

        let r2 = send_raw(addr, "GET /api/tasks HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(r2.starts_with("HTTP/1.1 401 Unauthorized"));

        let r3 = send_raw(
            addr,
            "GET /api/tasks HTTP/1.1\r\nHost: 127.0.0.1\r\nX-TurboCache-Token: wrong\r\n\r\n",
        );
        assert!(r3.starts_with("HTTP/1.1 401 Unauthorized"));

        let r4 = send_raw(
            addr,
            &format!(
                "GET /api/tasks HTTP/1.1\r\nHost: 127.0.0.1\r\nX-TurboCache-Token: {}\r\n\r\n",
                token
            ),
        );
        assert!(r4.starts_with("HTTP/1.1 200 OK"));

        let reply = send_raw(addr, &format!(
            "POST /api/shutdown-for-update HTTP/1.1\r\nHost: 127.0.0.1\r\nX-TurboCache-Token: {token}\r\nContent-Length: 0\r\n\r\n"
        ));
        server.join().unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK"));
        assert!(reply.contains(&std::process::id().to_string()));
        assert!(sf.load(Ordering::Acquire));
        assert!(state.shutdown_all());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn test_api_offline_clear_force_and_shared_auto_l2_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "turbocache_api_e2e_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(AppState::init(dir.join("state")));
        let token = Arc::new(init_auth_token(&dir.join("state")));
        let sf = Arc::new(AtomicBool::new(false));
        let pool_path = dir.join("api_pool.tcl2");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let st = Arc::clone(&state);
        let tok = Arc::clone(&token);
        let sf_bg = Arc::clone(&sf);
        let server = std::thread::spawn(move || {
            for _ in 0..10 {
                let (stream, _) = listener.accept().unwrap();
                handle_connection(stream, Arc::clone(&st), Arc::clone(&sf_bg), Arc::clone(&tok));
            }
        });

        let send_json = |method: &str, path: &str, body: &str| -> String {
            send_raw(
                addr,
                &format!(
                    "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-TurboCache-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            )
        };

        // 1. 创建共享 L2 池 (20 MiB)
        let pool_body = json!({
            "name": "ApiPool",
            "path": pool_path.to_string_lossy(),
            "size_mb": 20,
            "shared": true
        })
        .to_string();
        let r_l2 = send_json("POST", "/api/l2", &pool_body);
        assert!(r_l2.starts_with("HTTP/1.1 201"), "unexpected: {r_l2}");

        // 2. 创建离线原盘自动分配任务（l2_size_mb=0, l2_auto_size=true -> 自动获得 20 MiB）
        let unused_letter = ('M'..='Z')
            .rev()
            .map(|c| format!("{c}:"))
            .find(|l| !std::path::Path::new(&format!("{l}\\")).exists())
            .expect("at least one unused drive letter");
        let task_cfg = json!({
            "id": "api-offline",
            "name": "离线自动任务",
            "target": { "WindowsVolume": { "volume_letter": unused_letter } },
            "block_size": "Kb64",
            "strategy": "ReadWrite",
            "l1_size_mb": 0,
            "l2_enabled": true,
            "l2_storage_path": pool_path.to_string_lossy(),
            "l2_size_mb": 0,
            "l2_auto_size": true,
            "l2_gather_interval": "Fast",
            "l2_trim_enabled": true,
            "defer_write": {
                "enabled": false, "latency_secs": 10, "mode": "Intelligent",
                "ignore_busy": false, "free_cache_on_written": false,
                "flush_on_sleep": true, "skip_flush_on_shutdown": false
            },
            "prefetch": { "prefetch_last_cache": false, "lock_cache_content": false }
        });
        let r_create = send_json("POST", "/api/tasks", &task_cfg.to_string());
        assert!(r_create.starts_with("HTTP/1.1 201"), "unexpected: {r_create}");
        assert!(r_create.contains("\"l2_size_mb\":20"));
        assert!(r_create.contains("\"l2_auto_size\":true"));

        assert!(r_create.contains(r#""adaptive_write_pacing":true"#));
        let history = send_json("GET", "/api/tasks/api-offline/history", "");
        assert!(history.starts_with("HTTP/1.1 200"), "unexpected: {history}");
        assert!(history.trim_end().ends_with("[]"));

        // 3. 写入非空 .dirty.wal -> 普通清空 (400) 与离线编辑 (400) 均被拦截
        let child = turbocache_core::l2::L2SsdCache::task_storage_path(&pool_path, "api-offline");
        let mut wal_os = child.as_os_str().to_os_string();
        wal_os.push(".dirty.wal");
        let wal_path = PathBuf::from(wal_os);
        std::fs::write(&wal_path, b"pending-wal").unwrap();

        let r_clear_deny = send_json("POST", "/api/tasks/api-offline/clear", "");
        assert!(r_clear_deny.starts_with("HTTP/1.1 400"), "unexpected: {r_clear_deny}");

        let mut edited_cfg = task_cfg.clone();
        edited_cfg["name"] = json!("修改后名称");
        edited_cfg["adaptive_write_pacing"] = json!(false);
        let r_edit_deny = send_json("PUT", "/api/tasks/api-offline", &edited_cfg.to_string());
        assert!(r_edit_deny.starts_with("HTTP/1.1 400"), "unexpected: {r_edit_deny}");

        // 4. force=true 强制清空 -> HTTP 200，且立即解锁编辑与删除！
        let r_clear_force = send_json("POST", "/api/tasks/api-offline/clear", r#"{"force":true}"#);
        assert!(r_clear_force.starts_with("HTTP/1.1 200"), "unexpected: {r_clear_force}");
        assert!(!wal_path.exists());

        let r_edit_ok = send_json("PUT", "/api/tasks/api-offline", &edited_cfg.to_string());
        assert!(r_edit_ok.starts_with("HTTP/1.1 200"), "unexpected: {r_edit_ok}");
        assert!(r_edit_ok.contains("修改后名称"));
        assert!(r_edit_ok.contains(r#""adaptive_write_pacing":false"#));

        let events = send_json("GET", "/api/tray", "");
        assert!(events.contains("flush_error_count") && !events.contains("history"));
        assert!(events.contains("pending_offline_writes"));
        state.tasks.lock().unwrap().get_mut("api-offline").unwrap().push_device_alert("test".into());
        let events = send_json("GET", "/api/tray", "");
        assert!(events.contains(r#""device_event_seq":1"#) && events.contains(r#""device_alert":"test""#));

        let r_del_ok = send_json("DELETE", "/api/tasks/api-offline", "");
        assert!(r_del_ok.starts_with("HTTP/1.1 200"), "unexpected: {r_del_ok}");

        server.join().unwrap();
        state.shutdown_all();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
