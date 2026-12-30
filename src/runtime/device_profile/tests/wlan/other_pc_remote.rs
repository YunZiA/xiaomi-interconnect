//! 回环手机只提供文件服务的控制应答和一份虚构的 MediaStore 快照。
//! 通过桌面端操作入口打开双通道并列出索引目录，不启动 SMB 或挂载系统目录。

use super::*;
use crate::{
    continuity::{
        channel_rpc::{wrap_file_stream_data, wrap_file_stream_state, wrap_packet_file_metadata_with_tag},
        discovery::mdns::DiscoveredXiaomiDevice,
    },
    host::{device_profile::{Business, IdentityPlan}, lock_policy::LatchMutex},
    services::remote_file::{
        DISTRIBUTED_FILE_DATA_SERVICE_NAME as DATA, DISTRIBUTED_FILE_FULL_SERVICE_NAME as CONTROL,
    },
};
use interconnect_core::sdk::{
    ble::{build_fcc0_service_data, XiaomiBleAdvertisement},
    ChannelContext, ChannelDirection, ChannelProfile, EncryptedChannelStream, MediumPolicy,
    RpcChannelHandler, ServiceSpec, StreamChannelHandler, StreamContext, TrustPolicy,
};
use serde_json::{json, Value};
use std::{sync::mpsc, time::Instant};

const WAIT: Duration = Duration::from_secs(12);

fn service(name: &str) -> ServiceSpec {
    ServiceSpec {
        canonical_name: name.into(),
        aliases: Vec::new(),
        capability_mask: 0,
        profile: ChannelProfile {
            trust_policy: TrustPolicy::Authenticated,
            medium_policy: MediumPolicy::WlanOnly,
            idle_timeout: Duration::from_secs(30),
        },
        mdns_extensions: Vec::new(),
    }
}

struct Control {
    expected: ShortDeviceId,
    requests: mpsc::Sender<Value>,
}

impl RpcChannelHandler for Control {
    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        ensure!(ctx.direction == ChannelDirection::Inbound && ctx.medium == MediumKind::Wlan);
        ensure!(ctx.peer.short_id == self.expected);
        let request: Value = serde_json::from_slice(payload)?;
        let result = match request["method"].as_str() {
            Some("distributedfile.getPathInfo") => json!([{
                "mDiskName": "示例存储", "mAbsolutePath": "/sdcard", "mTotalSize": 65536,
            }]),
            _ => Value::Null,
        };
        let reply = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
        self.requests.send(request)?;
        Ok(vec![serde_json::to_vec(&reply)?])
    }
}

struct IndexStream {
    expected: ShortDeviceId,
    gate: LatchMutex<Option<mpsc::Receiver<()>>>,
    database: Vec<u8>,
    completed: mpsc::Sender<()>,
}

impl StreamChannelHandler for IndexStream {
    fn on_stream(&self, ctx: StreamContext, mut stream: EncryptedChannelStream<'_>) -> Result<()> {
        ensure!(ctx.direction == ChannelDirection::Inbound && ctx.medium == MediumKind::Wlan);
        ensure!(ctx.peer.short_id == self.expected);
        let gate = self.gate.with(Option::take).context("重复打开索引通道")?;
        // 测试线程收到 generateDb 后才允许手机发索引。等目录查询完成后再关闭数据通道。
        gate.recv_timeout(WAIT)?;
        let metadata = wrap_packet_file_metadata_with_tag(
            self.database.len(), "application/octet-stream", "example.db", r#"{"file_type":"android_DB"}"#,
        )?;
        stream.send_control_packet(&metadata)?;
        ensure!(stream.receive_packet(WAIT)? == wrap_file_stream_state(0, 2, 0xffff));
        stream.send_control_packet(&wrap_file_stream_data(0, 0, &self.database)?)?;
        let terminal = wrap_file_stream_state(0, 3, 0xffff);
        stream.send_control_packet(&terminal)?;
        ensure!(stream.receive_packet(WAIT)? == terminal);
        self.completed.send(())?;
        gate.recv_timeout(WAIT)?;
        Ok(())
    }
}

fn media_snapshot(fixture: &Fixture) -> Vec<u8> {
    let path = fixture.root.join("example-phone.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE files (_id, _data, _display_name, _size, mime_type, date_modified);
         INSERT INTO files VALUES (1, '/sdcard/Example/demo.txt', 'demo.txt', 123, 'text/plain', 0);",
    ).unwrap();
    drop(db);
    std::fs::read(path).unwrap()
}

#[test]
fn other_pc_remote_files_open_control_and_stream_and_list_the_received_index() {
    verify_remote_files(false);
}

#[test]
fn secondary_other_pc_owns_remote_control_data_and_index_queries() {
    verify_remote_files(true);
}

fn verify_remote_files(secondary: bool) {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let profile = fixture.prepare(DeviceMode::OtherPc, ACCOUNT, 21);
    let expected = ShortDeviceId::from_hex(&profile.device_id_short_hex()).unwrap();
    let runtime = fixture.open();
    if secondary {
        let mut plan = IdentityPlan::pair(DeviceMode::XiaomiPc, DeviceMode::OtherPc);
        plan.assign(Business::RemoteFile, DeviceMode::OtherPc);
        runtime.set_identity_plan(
            runtime.account_session_generation(), DeviceMode::XiaomiPc, Some(plan),
        ).unwrap();
    } else {
        runtime.set_device_mode(DeviceMode::OtherPc).unwrap();
    }
    runtime.start_unified_service().unwrap();
    let engine = runtime.business_engine(Business::RemoteFile).unwrap();
    assert!(engine.registry().is_enabled(CONTROL));
    assert!(engine.registry().is_enabled(DATA));
    if secondary {
        assert!(!Arc::ptr_eq(&engine, &runtime.engine));
        assert!(!runtime.engine.registry().is_enabled(CONTROL));
        assert!(!runtime.engine.registry().is_enabled(DATA));
        assert!(runtime.engine.registry().is_enabled("universalClipboard"));
    }
    let (phone, _, id, _) = phone(&fixture);
    let registry = phone.registry();
    let (requests, control) = mpsc::channel();
    let (publish, gate) = mpsc::channel();
    let (completed, receipt) = mpsc::channel();
    registry.register_rpc(service(CONTROL), Arc::new(Control { expected, requests })).unwrap();
    registry.register_stream(service(DATA), Arc::new(IndexStream {
        expected,
        gate: LatchMutex::new(Some(gate)),
        database: media_snapshot(&fixture),
        completed,
    })).unwrap();
    for name in [CONTROL, DATA] {
        registry.set_wlan_profile(name, crate::services::auxiliary_wlan_profile(0x10, true)).unwrap();
    }
    phone.start().unwrap();
    if secondary {
        // 主端已认证不能使副身份的远程文件命令获得权限。
        connect(&runtime.engine, &phone, id);
        assert_eq!(runtime.remote_file_mkdir(&id.to_string(), "/sdcard/Example")
            .unwrap_err().code, "device_offline");
        assert!(control.try_recv().is_err());
    }
    connect(&engine, &phone, id);

    // 只向发现缓存注入设备记录。所有认证、RPC 及文件流量均经已建立的 WLAN 会话。
    let mut data = build_fcc0_service_data(id.to_bytes(), account_hash_for_uid(ACCOUNT), "示例手机", &[]);
    data[2] = 1;
    let advert = XiaomiBleAdvertisement::parse_fcc0(Default::default(), None, &data).unwrap();
    let mut candidate = DiscoveredXiaomiDevice::from_ble_advertisement(&advert).unwrap();
    candidate.ip_addresses = vec![Ipv4Addr::LOCALHOST.to_string()];
    candidate.kcp_port = Some(phone.snapshot().wlan_endpoint.unwrap().port());
    runtime.engine.discovery().unwrap().record_ble_device(candidate);
    let peer = id.to_string();
    runtime.remote_file_list(&peer, "/sdcard/Example").unwrap();
    for method in ["distributedfile.getPathInfo", "distributedfile.init", "distributedfile.generateDb"] {
        let request = control.recv_timeout(WAIT).expect("未收到远程文件初始化 RPC");
        assert_eq!(request["method"], method);
        assert_eq!(request["params"][0], expected.to_string());
    }
    assert!(runtime.plugin_host.remote_file.is_data_channel_ready(&peer));
    publish.send(()).unwrap();
    receipt.recv_timeout(WAIT).expect("索引流未收到终态确认");

    let deadline = Instant::now() + WAIT;
    loop {
        let states = runtime.remote_file_status_snapshot();
        if states.iter().any(|s| s.indexed_file_count > 0
            && s.storage_info.iter().any(|volume| volume.disk_name == "示例存储" && volume.total_size == 65536))
        {
            break;
        }
        assert!(Instant::now() < deadline, "未收到存储信息或未导入索引");
        std::thread::sleep(Duration::from_millis(20));
    }
    let (_, entries) = runtime.remote_file_list(&peer, "/sdcard/Example").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "demo.txt");
    assert_eq!(entries[0].size, 123);
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    publish.send(()).unwrap();
    phone.stop().unwrap();
    runtime.shutdown_daemon_runtime();
}
