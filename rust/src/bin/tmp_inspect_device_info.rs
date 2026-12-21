//! 隐私安全的结构化检查器：解码 `XIAOMI_PROBE_CAPTURE_DEVICE_INFO` 目录下
//! 捕获的手机 device-info 请求/应答原始载荷。
//!
//! 只打印机型（model_name）、协议版本（lyra_version）、区域、设备类型、
//! 业务服务名等非敏感结构字段；不打印设备 ID、账号 ID、设备名、MAC、
//! IP、证书、密钥或剪贴板内容。
//!
//! 用法: tmp_inspect_device_info <文件>...  （每个文件为一次捕获的原始载荷）

use anyhow::{bail, Context, Result};
use clipboard_sync_native::continuity::wire::sync_frame::{
    parse_device_info_exchange, DeviceInfoExchange, TrustedDeviceInfoFrame,
};
use std::path::PathBuf;

fn main() -> Result<()> {
    let files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if files.is_empty() {
        bail!("用法: tmp_inspect_device_info <捕获文件>...");
    }
    for path in files {
        let bytes = std::fs::read(&path).context("读取捕获文件")?;
        println!("==== {}", path.display());
        match parse_device_info_exchange(&bytes) {
            Ok(DeviceInfoExchange::Request { device }) => {
                println!("方向：手机 → Linux 的 device-info 请求");
                inspect_device(&device, "手机");
            }
            Ok(DeviceInfoExchange::Reply { result, device }) => {
                println!("方向：手机 → Linux 的 device-info 应答，结果码={result}");
                if let Some(device) = device {
                    inspect_device(&device, "手机");
                }
            }
            Err(error) => println!("解析失败：{error:#}"),
        }
    }
    Ok(())
}

fn inspect_device(
    device: &TrustedDeviceInfoFrame,
    label: &str,
) {
    println!("{label}记录：设备类型={}，OS 类型={}，区域={:?}，机型={:?}，Lyra 版本={:?}，miss_ver={:?}，state_version={}，mdns_online_code={}，介质类型=0x{:x}，kcp_port={}，adv_key={}。",
        device.device_type,
        device.os_type,
        nonempty(&device.build_region),
        nonempty(&device.model_name),
        nonempty(&device.lyra_version),
        nonempty(&device.miss_ver),
        device.state_version,
        device.mdns_online_code,
        device.medium_types,
        device.kcp_port,
        yes_no(!device.adv_key.is_empty()),
    );
    if device.business_services.is_empty() {
        println!("{label}业务服务：无。");
    } else {
        println!("{label}业务服务（{} 项）：", device.business_services.len());
        for service in &device.business_services {
            println!(
                "  {}:{} 数据={:02x?} 标志={}",
                service.package_name, service.service_name, service.service_data, service.flag
            );
        }
    }
}

fn nonempty(value: &str) -> Option<&str> {
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "是"
    } else {
        "否"
    }
}
