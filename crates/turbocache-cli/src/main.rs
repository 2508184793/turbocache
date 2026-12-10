use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

const DEFAULT_ADDR: &str = "127.0.0.1:17890";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help" | "/?") {
        print_help();
        return;
    }

    let cmd = args[0].as_str();
    let res = match cmd {
        "sys" => cmd_sys(),
        "ls" => cmd_ls(),
        "status" => {
            if args.len() < 2 {
                Err("用法: turbocache status <task_id>".into())
            } else {
                cmd_status(&args[1])
            }
        }
        "pause" | "resume" | "flush" | "clear" | "reset" => {
            if args.len() < 2 {
                Err(format!("用法: turbocache {} <task_id>", cmd))
            } else {
                cmd_task_action(&args[1], cmd)
            }
        }
        "workload" => (|| -> Result<(), String> {
            if args.len() < 2 {
                return Err("用法: turbocache workload <task_id> [ops]".into());
            }
            let ops: usize = match args.get(2) {
                Some(s) => s.parse().map_err(|_| format!("无效的操作次数参数: {s}"))?,
                None => 800,
            };
            cmd_workload(&args[1], ops)
        })(),
        "del" => {
            if args.len() < 2 {
                Err("用法: turbocache del <task_id>".into())
            } else {
                cmd_delete(&args[1])
            }
        }
        "bench" => (|| -> Result<(), String> {
            let latency: u64 = match args.get(1) {
                Some(s) => s.parse().map_err(|_| format!("无效的延迟参数: {s}"))?,
                None => 250,
            };
            let size_mb: u64 = match args.get(2) {
                Some(s) => s.parse().map_err(|_| format!("无效的测试大小参数: {s}"))?,
                None => 16,
            };
            cmd_bench(latency, size_mb)
        })(),
        "shutdown" => cmd_shutdown(),
        _ => Err(format!("未知命令: {}（输入 turbocache --help 查看帮助）", cmd)),
    };

    if let Err(e) = res {
        eprintln!("[错误] {}", e);
        std::process::exit(1);
    }
}

fn print_help() {
    println!(
        r#"TurboCache CLI 命令行工具

用法:
  turbocache sys                         查看主机内存、Windows 卷、WinFsp 与内核驱动状态
  turbocache ls                          列出所有缓存任务及 L2 二级缓存存储卷
  turbocache status <task_id>            查看指定缓存任务的详细统计（命中率/写入削减/脏块）
  turbocache pause  <task_id>            暂停缓存（自动先安全刷盘）
  turbocache resume <task_id>            恢复缓存
  turbocache flush  <task_id>            手动立即将延迟写入脏数据刷回磁盘
  turbocache clear  <task_id>            清空任务缓存内容
  turbocache reset  <task_id>            重置统计计数器
  turbocache workload <task_id> [ops]    对指定任务施加随机+热点混合读写负载
  turbocache del    <task_id>            安全刷盘并删除任务
  turbocache bench [latency_us] [mb]     运行"直通磁盘 vs L1/L2 缓存加速"对比基准测试
  turbocache shutdown                    通知后台服务安全刷盘并退出"#
    );
}

fn load_service_token() -> String {
    let token_path = if let Ok(local) = std::env::var("LOCALAPPDATA") {
        std::path::PathBuf::from(local)
            .join("TurboCache")
            .join("service.token")
    } else {
        std::path::PathBuf::from("data").join("service.token")
    };
    std::fs::read_to_string(token_path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn http_json(method: &str, path: &str, body: Option<&str>) -> Result<Value, String> {
    http_json_with_timeout(method, path, body, Some(Duration::from_secs(60)))
}

fn http_json_with_timeout(
    method: &str,
    path: &str,
    body: Option<&str>,
    read_timeout: Option<Duration>,
) -> Result<Value, String> {
    let mut stream = TcpStream::connect(DEFAULT_ADDR)
        .map_err(|_| format!("无法连接 TurboCache 后台服务 ({})，请先启动 turbocache-service.exe", DEFAULT_ADDR))?;
    let _ = stream.set_read_timeout(read_timeout);

    let token = load_service_token();
    let payload = body.unwrap_or("");
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nX-TurboCache-Token: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        method,
        path,
        DEFAULT_ADDR,
        token,
        payload.len(),
        payload
    );
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;

    let mut raw = String::new();
    stream.read_to_string(&mut raw).map_err(|e| e.to_string())?;
    let Some((_, body_part)) = raw.split_once("\r\n\r\n") else {
        return Err("服务端返回了无效的 HTTP 响应".into());
    };
    let val: Value = serde_json::from_str(body_part)
        .map_err(|e| format!("JSON 解析失败: {} ({})", e, body_part))?;
    if let Some(err) = val.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }
    Ok(val)
}

fn fmt_mb(bytes: u64) -> String {
    format!("{:.2} MB", bytes as f64 / 1_048_576.0)
}

fn cmd_sys() -> Result<(), String> {
    let v = http_json("GET", "/api/system", None)?;
    let total_gb = v["total_ram_bytes"].as_u64().unwrap_or(0) as f64 / 1_073_741_824.0;
    let avail_gb = v["available_ram_bytes"].as_u64().unwrap_or(0) as f64 / 1_073_741_824.0;
    println!("=== TurboCache 主机环境 ===");
    println!(
        "物理内存: {:.2} GB (可用 {:.2} GB, 占用 {}%)",
        total_gb,
        avail_gb,
        v["ram_load_percent"].as_u64().unwrap_or(0)
    );
    println!(
        "CPU 占用: {:.1}% | 系统状态: {}",
        v["cpu_busy_percent"].as_f64().unwrap_or(0.0),
        if v["system_idle"].as_bool().unwrap_or(false) { "空闲 (Idle)" } else { "繁忙 (Busy)" }
    );
    println!(
        "WinFsp 驱动: {}",
        if v["winfsp_installed"].as_bool().unwrap_or(false) {
            "已安装（可挂载透明加速盘）"
        } else {
            "未安装（可运行 winget install WinFsp.WinFsp）"
        }
    );
    println!(
        "内核卷过滤驱动 (TurboCacheDrv.sys): {}",
        if v["kernel_driver_loaded"].as_bool().unwrap_or(false) {
            "已加载"
        } else {
            "未加载（当前使用用户态引擎）"
        }
    );
    println!("\n检测到的本地逻辑卷:");
    if let Some(vols) = v["volumes"].as_array() {
        for vol in vols {
            let t = vol["total_bytes"].as_u64().unwrap_or(0) as f64 / 1_073_741_824.0;
            let f = vol["free_bytes"].as_u64().unwrap_or(0) as f64 / 1_073_741_824.0;
            println!(
                "  {:<4} [{:<9}] 总容量 {:>7.1} GB | 可用 {:>7.1} GB",
                vol["letter"].as_str().unwrap_or("?"),
                vol["drive_type"].as_str().unwrap_or("?"),
                t,
                f
            );
        }
    }
    Ok(())
}

fn cmd_ls() -> Result<(), String> {
    let v = http_json("GET", "/api/tasks", None)?;
    println!("=== 缓存任务列表 ===");
    if let Some(tasks) = v["tasks"].as_array() {
        for t in tasks {
            let cfg = &t["config"];
            let m = &t["metrics"];
            let dirty_bytes = m["l1_dirty_bytes"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(m["l2_dirty_bytes"].as_u64().unwrap_or(0));
            let state_label = if t["disconnect_failed"].as_bool().unwrap_or(false) {
                "断开失败"
            } else if t["device_offline"].as_bool().unwrap_or(false) {
                "原盘离线"
            } else if t["safely_detached"].as_bool().unwrap_or(false) {
                "已断开"
            } else if m["paused"].as_bool().unwrap_or(false) {
                "已暂停"
            } else {
                "运行中"
            };
            println!(
                "[{}] {} | 策略: {} | L1: {}MiB | L2: {}MiB | 命中率: {:.2}% | 脏数据: {} | 状态: {}",
                cfg["id"].as_str().unwrap_or(""),
                cfg["name"].as_str().unwrap_or(""),
                cfg["strategy"].as_str().unwrap_or(""),
                cfg["l1_size_mb"].as_u64().unwrap_or(0),
                if cfg["l2_enabled"].as_bool().unwrap_or(false) {
                    cfg["l2_size_mb"].as_u64().unwrap_or(0)
                } else {
                    0
                },
                m["cache_hit_rate_percent"].as_f64().unwrap_or(0.0),
                fmt_mb(dirty_bytes),
                state_label
            );
        }
    }
    let l2 = http_json("GET", "/api/l2", None)?;
    println!("\n=== L2 二级缓存存储卷 ===");
    if let Some(arr) = l2["storages"].as_array() {
        for s in arr {
            println!(
                "[{}] {} | {} MB | {}",
                s["id"].as_str().unwrap_or(""),
                s["name"].as_str().unwrap_or(""),
                s["size_mb"].as_u64().unwrap_or(0),
                s["path"].as_str().unwrap_or("")
            );
        }
    }
    Ok(())
}

fn cmd_status(id: &str) -> Result<(), String> {
    let t = http_json("GET", &format!("/api/tasks/{}", id), None)?;
    let cfg = &t["config"];
    let m = &t["metrics"];
    println!("=== 缓存任务详情: {} ({}) ===", cfg["name"].as_str().unwrap_or(""), id);
    println!("后端模式       : {}", t["backend_mode"].as_str().unwrap_or(""));
    println!("缓存策略       : {} | 块大小: {}", cfg["strategy"].as_str().unwrap_or(""), cfg["block_size"].as_str().unwrap_or(""));
    println!("总读取         : {}", fmt_mb(m["total_read_bytes"].as_u64().unwrap_or(0)));
    println!("缓存命中读取   : {} (L1: {}, L2: {})",
        fmt_mb(m["cached_read_bytes"].as_u64().unwrap_or(0)),
        fmt_mb(m["l1_read_bytes"].as_u64().unwrap_or(0)),
        fmt_mb(m["l2_read_bytes"].as_u64().unwrap_or(0))
    );
    println!("缓存命中率     : {:.2}%", m["cache_hit_rate_percent"].as_f64().unwrap_or(0.0));
    println!("总写入         : {}", fmt_mb(m["total_write_bytes"].as_u64().unwrap_or(0)));
    println!("延迟写入       : {}", fmt_mb(m["deferred_write_bytes"].as_u64().unwrap_or(0)));
    println!("实际落盘写入   : {} (正常: {}, 紧急: {})",
        fmt_mb(m["actual_disk_write_bytes"].as_u64().unwrap_or(0)),
        fmt_mb(m["normal_flushed_bytes"].as_u64().unwrap_or(0)),
        fmt_mb(m["urgent_flushed_bytes"].as_u64().unwrap_or(0))
    );
    println!("合并修剪写入   : {} (写入削减率: {:.2}%)",
        fmt_mb(m["trimmed_write_bytes"].as_u64().unwrap_or(0)),
        m["write_reduction_percent"].as_f64().unwrap_or(0.0)
    );
    println!("L1 使用 / 总量 : {} / {} (脏数据: {}, {} 块)",
        fmt_mb(m["l1_used_bytes"].as_u64().unwrap_or(0)),
        fmt_mb(m["l1_capacity_bytes"].as_u64().unwrap_or(0)),
        fmt_mb(m["l1_dirty_bytes"].as_u64().unwrap_or(0)),
        m["l1_dirty_blocks"].as_u64().unwrap_or(0)
    );
    println!("L2 使用 / 总量 : {} / {} (脏数据: {}, {} 块 | 待收集队列: {} 块)",
        fmt_mb(m["l2_used_bytes"].as_u64().unwrap_or(0)),
        fmt_mb(m["l2_capacity_bytes"].as_u64().unwrap_or(0)),
        fmt_mb(m["l2_dirty_bytes"].as_u64().unwrap_or(0)),
        m["l2_dirty_blocks"].as_u64().unwrap_or(0),
        m["l2_pending_gather_blocks"].as_u64().unwrap_or(0)
    );
    println!("开机预取块数   : {} | TRIM 回收块数: {}",
        m["prefetched_blocks"].as_u64().unwrap_or(0),
        m["trim_discarded_blocks"].as_u64().unwrap_or(0)
    );
    Ok(())
}

fn cmd_task_action(id: &str, action: &str) -> Result<(), String> {
    let timeout = if matches!(action, "flush" | "pause" | "clear") {
        None
    } else {
        Some(Duration::from_secs(60))
    };
    let v = http_json_with_timeout("POST", &format!("/api/tasks/{}/{}", id, action), None, timeout)?;
    println!("执行 {} 成功: {}", action, v);
    Ok(())
}

fn cmd_workload(id: &str, ops: usize) -> Result<(), String> {
    let body = json!({ "ops": ops }).to_string();
    let v = http_json_with_timeout("POST", &format!("/api/tasks/{}/workload", id), Some(&body), None)?;
    let dirty_bytes = v["l1_dirty_bytes"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(v["l2_dirty_bytes"].as_u64().unwrap_or(0));
    println!(
        "负载完成 ({} ops) -> 命中率: {:.2}% | 脏数据: {} | 写入削减: {:.2}%",
        ops,
        v["cache_hit_rate_percent"].as_f64().unwrap_or(0.0),
        fmt_mb(dirty_bytes),
        v["write_reduction_percent"].as_f64().unwrap_or(0.0)
    );
    Ok(())
}

fn cmd_delete(id: &str) -> Result<(), String> {
    http_json_with_timeout("DELETE", &format!("/api/tasks/{}", id), None, None)?;
    println!("已安全刷盘并删除任务: {}", id);
    Ok(())
}

fn cmd_bench(latency_us: u64, size_mb: u64) -> Result<(), String> {
    println!(
        "正在执行读写加速对比压测 (附加后端延迟: {} us, 测试规模: {} MiB)...",
        latency_us, size_mb
    );
    let body = json!({
        "simulated_hdd_latency_us": latency_us,
        "data_size_mb": size_mb,
        "block_size_kb": 16
    })
    .to_string();
    let v = http_json_with_timeout("POST", "/api/benchmark", Some(&body), None)?;
    println!("\n{:<30} {:>14} {:>14} {:>10}", "测试项目", "未加速直通", "TurboCache加速", "加速倍率");
    println!("{}", "-".repeat(74));
    if let Some(arr) = v["results"].as_array() {
        for r in arr {
            println!(
                "{:<30} {:>10.2} {:<3} {:>10.2} {:<3} {:>8.2}x",
                r["name"].as_str().unwrap_or(""),
                r["direct_value"].as_f64().unwrap_or(0.0),
                r["unit"].as_str().unwrap_or(""),
                r["cached_value"].as_f64().unwrap_or(0.0),
                r["unit"].as_str().unwrap_or(""),
                r["speedup_factor"].as_f64().unwrap_or(0.0)
            );
        }
    }
    println!(
        "\n缓存命中率: {:.2}% | 延迟写合并削减率: {:.2}% | 耗时: {} ms",
        v["cache_hit_rate_percent"].as_f64().unwrap_or(0.0),
        v["write_reduction_percent"].as_f64().unwrap_or(0.0),
        v["elapsed_total_ms"].as_u64().unwrap_or(0)
    );
    Ok(())
}

fn cmd_shutdown() -> Result<(), String> {
    let v = http_json_with_timeout("POST", "/api/shutdown", None, None)?;
    println!("{}", v["message"].as_str().unwrap_or("OK"));
    Ok(())
}
