//! Temporary diagnostic: print the Lyra AppData TLV structure of discovered
//! devices (tag/length only, values never printed).

use base64::Engine;
use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};

fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--services") {
        for service in
            clipboard_sync_native::continuity::wire::sync_frame::linux_pc_business_services()
        {
            let bytes = prost::Message::encode_to_vec(&service);
            println!(
                "{} | {} | {}",
                service.service_name,
                service.package_name,
                hex::encode(&bytes)
            );
        }
        return Ok(());
    }
    let daemon = ServiceDaemon::new()?;
    let _ = daemon.disable_interface(IfKind::Name("Meta".to_string()));
    let _ = daemon.disable_interface(IfKind::Addr(std::net::IpAddr::V4(std::net::Ipv4Addr::new(
        198, 18, 0, 1,
    ))));
    let receiver = daemon.browse("_lyra-mdns._udp.local.")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
    let mut seen = std::collections::HashSet::new();
    while std::time::Instant::now() < deadline {
        if let Ok(event) = receiver.recv_timeout(std::time::Duration::from_secs(2)) {
            if let ServiceEvent::ServiceResolved(info) = event {
                let fullname = info.get_fullname().to_string();
                if !seen.insert(fullname.clone()) {
                    continue;
                }
                print_shape(&info);
            }
        }
    }
    Ok(())
}

fn print_shape(info: &ServiceInfo) {
    let props = info.get_properties();
    let Some(app_data_prop) = props.get("AppData") else {
        println!("{}: no AppData", info.get_fullname());
        return;
    };
    let Ok(app_data) =
        base64::engine::general_purpose::STANDARD.decode(app_data_prop.val_str().as_bytes())
    else {
        println!("{}: AppData not base64", info.get_fullname());
        return;
    };
    let mut parts = Vec::new();
    let mut offset = 16usize;
    while offset + 2 <= app_data.len() {
        let tag = app_data[offset];
        let len = app_data[offset + 1] as usize;
        offset += 2;
        if offset + len > app_data.len() {
            break;
        }
        let value = &app_data[offset..offset + len];
        let shown = if tag == 0x26 && len > 0 {
            format!("{:02x}:{}:{}", tag, len, hex::encode(value))
        } else {
            format!("{:02x}:{}", tag, len)
        };
        parts.push(shown);
        offset += len;
    }
    println!(
        "{}: appdata_len={} tlvs=[{}]",
        info.get_fullname(),
        app_data.len(),
        parts.join(",")
    );
}
