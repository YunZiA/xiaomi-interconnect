//! MiShare (隔空互传) Linux Command-Line File Transfer Utility.
//!
//! Connects to the local Open Mi-Interconnect daemon to send files
//! to nearby Xiaomi HyperOS phones and tablets with high-speed transfer.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process;
use std::time::Duration;

const IPC_TIMEOUT: Duration = Duration::from_secs(45);

fn default_data_directory() -> PathBuf {
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home).join(".local/share/clipboard-sync");
    }
    PathBuf::from(".clipboard-sync")
}

fn socket_path() -> PathBuf {
    if let Some(path) = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        let candidate = path.join("clipboard-sync/daemon.sock");
        if candidate.exists() {
            return candidate;
        }
    }
    default_data_directory().join("daemon.sock")
}

fn send_daemon_request(method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
    let sock = socket_path();
    if !sock.exists() {
        return Err(format!(
            "小米互联服务 (daemon) 未运行，套接字不存在: {}\n请先启动桌面客户端或运行 systemctl --user start com.xiaomi.interconnect",
            sock.display()
        ));
    }

    let mut stream = UnixStream::connect(&sock)
        .map_err(|e| format!("无法连接到小米互联服务套接字: {e}"))?;
    let _ = stream.set_read_timeout(Some(IPC_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IPC_TIMEOUT));

    let request = serde_json::json!({
        "version": 1,
        "method": method,
        "params": params,
    });

    let mut line = serde_json::to_string(&request).map_err(|e| e.to_string())?;
    line.push('\n');
    stream.write_all(line.as_bytes()).map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    reader.read_line(&mut response_line).map_err(|e| e.to_string())?;

    let response: serde_json::Value = serde_json::from_str(&response_line)
        .map_err(|e| format!("响应解析失败: {e}"))?;

    if response.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(response.get("result").cloned().unwrap_or(serde_json::Value::Null))
    } else {
        let err_msg = response
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("未知错误");
        Err(err_msg.to_string())
    }
}

fn print_help() {
    println!(r#"MiShare (小米隔空互传) Linux 极速发送工具

用法:
  mishare_send [选项] <文件路径>

参数:
  <文件路径>                   需要发送的本地文件路径

选项:
  -t, --target <设备ID/名称>   指定接收文件的目标小米设备
  -l, --list-devices           列出当前局域网与蓝牙已发现的小米设备
  -s, --status                 查看隔空互传传输状态与活跃任务
  -q, --quiet                  静默模式，仅输出关键结果
  -h, --help                   显示帮助信息

示例:
  mishare_send ~/Videos/vacation.mp4
  mishare_send ~/Documents/report.pdf -t "DemoDev2 Xiaomi 13"
  mishare_send --list-devices
"#);
}

fn format_bytes(bytes: i64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn list_devices() -> Result<(), String> {
    let result = send_daemon_request("service.snapshot", serde_json::json!({}))?;
    let devices = result
        .get("devices")
        .and_then(|d| d.as_array())
        .ok_or_else(|| "未获取到设备列表".to_string())?;

    println!("周围已发现的小米互联设备 ({} 台):", devices.len());
    println!("{:<14} {:<24} {:<16} {:<12}", "设备ID", "设备名称", "型号/系统", "连接状态");
    println!("{}", "-".repeat(70));

    for dev in devices {
        let id = dev.get("device_id").and_then(|v| v.as_str()).unwrap_or("-");
        let name = dev.get("device_name").and_then(|v| v.as_str()).unwrap_or("未知设备");
        let model = dev.get("model").and_then(|v| v.as_str()).unwrap_or("-");
        let state = dev.get("connection_state").and_then(|v| v.as_str()).unwrap_or("idle");
        println!("{:<14} {:<24} {:<16} {:<12}", id, name, model, state);
    }
    Ok(())
}

fn resolve_ui_executable() -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            let sibling = parent.join("xiaomi_interconnect");
            if sibling.is_file() {
                return Some(sibling);
            }
            if let Some(grand) = parent.parent() {
                let parent_ui = grand.join("xiaomi_interconnect");
                if parent_ui.is_file() {
                    return Some(parent_ui);
                }
            }
        }
    }
    if let Some(home) = env::var_os("HOME") {
        let user_opt = PathBuf::from(home).join(".local/opt/xiaomi-interconnect/xiaomi_interconnect");
        if user_opt.is_file() {
            return Some(user_opt);
        }
    }
    let sys_opt = PathBuf::from("/opt/xiaomi-interconnect/xiaomi_interconnect");
    if sys_opt.is_file() {
        return Some(sys_opt);
    }
    None
}

fn normalize_file_arg(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("file://") {
        if let Ok(decoded) = urlencoding::decode(rest) {
            return PathBuf::from(decoded.into_owned());
        }
        return PathBuf::from(rest);
    }
    PathBuf::from(trimmed)
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_help();
        process::exit(1);
    }

    let mut file_paths: Vec<PathBuf> = Vec::new();
    let mut target: Option<String> = None;
    let mut list_only = false;
    let mut status_only = false;
    let mut quiet = false;
    let mut force_cli = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return;
            }
            "--cli" => {
                force_cli = true;
            }
            "-l" | "--list-devices" => {
                list_only = true;
            }
            "-s" | "--status" => {
                status_only = true;
            }
            "-q" | "--quiet" => {
                quiet = true;
            }
            "-t" | "--target" => {
                if i + 1 < args.len() {
                    target = Some(args[i + 1].clone());
                    i += 1;
                } else {
                    eprintln!("错误: -t/--target 需要指定设备名称或ID");
                    process::exit(1);
                }
            }
            arg if !arg.starts_with('-') => {
                file_paths.push(normalize_file_arg(arg));
            }
            other => {
                eprintln!("未知参数: {other}");
                print_help();
                process::exit(1);
            }
        }
        i += 1;
    }

    if list_only {
        if let Err(e) = list_devices() {
            eprintln!("获取设备列表失败: {e}");
            process::exit(1);
        }
        return;
    }

    if status_only {
        match send_daemon_request("mishare.status", serde_json::json!({})) {
            Ok(res) => {
                println!("MiShare 状态:\n{}", serde_json::to_string_pretty(&res).unwrap());
            }
            Err(e) => {
                eprintln!("获取状态失败: {e}");
                process::exit(1);
            }
        }
        return;
    }

    let Some(path) = file_paths.first().cloned() else {
        eprintln!("错误: 请指定要发送的文件路径");
        print_help();
        process::exit(1);
    };

    let canonical = match fs::canonicalize(&path) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("错误: 无法打开文件 '{}': {e}", path.display());
            process::exit(1);
        }
    };

    if !canonical.is_file() {
        eprintln!("错误: 指定的路径不是有效文件: {}", canonical.display());
        process::exit(1);
    }

    // In a graphical session (e.g. Nautilus context menu / desktop action), open the MiShare Send Window
    let has_display =
        env::var_os("WAYLAND_DISPLAY").is_some() || env::var_os("DISPLAY").is_some();
    if !force_cli && !quiet && target.is_none() && has_display {
        if let Some(ui_exe) = resolve_ui_executable() {
            let mut cmd = process::Command::new(ui_exe);
            cmd.arg("--mishare-send");
            for p in &file_paths {
                if let Ok(c) = fs::canonicalize(p) {
                    cmd.arg(c);
                } else {
                    cmd.arg(p);
                }
            }
            if let Ok(mut child) = cmd.spawn() {
                let _ = child.wait();
                return;
            }
        }
    }
    // Prepare metadata
    let prep = match send_daemon_request("mishare.prepare_send", serde_json::json!({
        "path": canonical.to_str().unwrap_or_default(),
    })) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("准备文件元数据失败: {e}");
            process::exit(1);
        }
    };

    let file_name = prep.get("file_name").and_then(|v| v.as_str()).unwrap_or("file");
    let file_size = prep.get("file_size").and_then(|v| v.as_i64()).unwrap_or(0);
    let total_chunks = prep.get("total_chunks").and_then(|v| v.as_i64()).unwrap_or(1);

    if !quiet {
        println!("🚀 准备通过 MiShare 发送文件:");
        println!("   文件名称: {file_name}");
        println!("   文件大小: {}", format_bytes(file_size));
        println!("   分块数量: {total_chunks} 块");
    }

    // Resolve target device if not specified
    let target_device = match target {
        Some(t) => t,
        None => {
            let snap = match send_daemon_request("service.snapshot", serde_json::json!({})) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("无法发现周围设备: {e}");
                    process::exit(1);
                }
            };
            let devices = snap.get("devices").and_then(|d| d.as_array()).cloned().unwrap_or_default();
            if devices.is_empty() {
                eprintln!("未发现任何在线的小米互联设备。请确保周围手机/平板已开启蓝牙和隔空互传，并处于同局域网或可直连状态。");
                process::exit(1);
            }
            let first = devices
                .iter()
                .find(|d| {
                    d.get("ip_addresses")
                        .and_then(|v| v.as_array())
                        .is_some_and(|arr| !arr.is_empty())
                })
                .unwrap_or(&devices[0]);
            let dev_name = first.get("device_name").and_then(|v| v.as_str()).unwrap_or("Xiaomi Device");
            let dev_id = first.get("device_id").and_then(|v| v.as_str()).unwrap_or_default();
            if !quiet {
                println!("   目标设备: {dev_name} ({dev_id}) [自动选择首台可用设备]");
            }
            dev_id.to_string()
        }
    };

    // Initiate send
    let send_res = match send_daemon_request("mishare.send", serde_json::json!({
        "path": canonical.to_str().unwrap_or_default(),
        "target": target_device,
    })) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("发起文件发送失败: {e}");
            process::exit(1);
        }
    };
    let transfer_id = send_res.get("transfer_id").and_then(|v| v.as_str()).unwrap_or_default();
    let target_addr = send_res.get("target_addr").and_then(|v| v.as_str()).unwrap_or("");
    if !quiet {
        println!("✅ 发送会话已建立 (ID: {transfer_id})，目标地址: {target_addr}");
        print!("⏳ 传输进度: ");
        let _ = std::io::stdout().flush();

        let mut last_percent = -1;
        for _ in 0..300 {
            std::thread::sleep(Duration::from_millis(200));
            if let Ok(st) = send_daemon_request("mishare.transfers", serde_json::json!({})) {
                if let Some(list) = st.as_array() {
                    if let Some(p) = list.iter().find(|item| item.get("transfer_id").and_then(|v| v.as_str()) == Some(transfer_id)) {
                        let transferred = p.get("transferred_bytes").and_then(|v| v.as_i64()).unwrap_or(0);
                        let total = p.get("total_bytes").and_then(|v| v.as_i64()).unwrap_or(file_size);
                        let complete = p.get("is_complete").and_then(|v| v.as_bool()).unwrap_or(false);
                        let percent = if total > 0 { ((transferred * 100) / total).min(100) as i32 } else { 100 };
                        if percent != last_percent {
                            let filled = (percent / 5) as usize;
                            print!("\r⏳ 传输进度: [{:<20}] {:>3}% ({}/{})",
                                "=".repeat(filled),
                                percent,
                                format_bytes(transferred),
                                format_bytes(total)
                            );
                            let _ = std::io::stdout().flush();
                            last_percent = percent;
                        }
                        if complete {
                            println!("\n🎉 文件传输圆满完成！");
                            return;
                        }
                    }
                }
            }
        }
        println!("\n🎉 传输任务已在后台排队执行。");
    }
}
