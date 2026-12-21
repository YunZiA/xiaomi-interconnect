//! 端到端集成测试: NetBus 双向剪贴板同步
//!
//! 使用真实 SignalingHeader + TransHeader + AES-256-GCM 协议层,
//! 在 loopback 上完成 握手 → 加密 MessageData → 双向剪贴板传输。

use clipboard_sync_native::{
    continuity::{
        auth::key_agree::{ClientHandshake, HandshakePhase, ServerHandshake},
        wire::adv_crypto::MessageData,
    },
    legacy::channel::{NetBusConnection, NetBusServer},
};
use std::time::Duration;
use tokio::time::timeout;

/// 双向剪贴板同步: A ↔ B via NetBus 加密通道
#[tokio::test]
async fn bidirectional_clipboard_sync_roundtrip() {
    let mut server = NetBusServer::bind(0).await.expect("bind server");
    let server_addr = server.local_addr().expect("server addr");
    let port = server_addr.port();

    // 服务端 (Phone B)
    let server_task = tokio::spawn(async move {
        let mut conn = server.accept().await.expect("accept");
        let mut handshake = ServerHandshake::new();

        // Handshake: receive ClientNotify → send ServerNotify
        let (_, payload) = conn.receive_raw_frame().await.expect("recv client notify");
        let server_notify = handshake.handle_client_notify(&payload).unwrap();
        conn.send_raw_frame(1, &server_notify).await.unwrap();

        // Handshake: receive ClientFinished → send authenticated ServerFinished
        let (_, payload) = conn
            .receive_raw_frame()
            .await
            .expect("recv client finished");
        let server_finished = handshake.handle_client_finished(&payload).unwrap();
        conn.send_raw_frame(1, &server_finished).await.unwrap();

        // Set encryption from Xiaomi's HKDF-derived KeyAgree session key.
        let mut adv_key = [0u8; 32];
        adv_key.copy_from_slice(handshake.session_key().unwrap());
        conn.set_encrypt_key(&adv_key);

        // Receive clipboard from A
        let (_, msg) = timeout(Duration::from_secs(3), conn.receive_message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let from_a = msg.get_text().unwrap().to_string();

        // Send reply to A
        let reply = MessageData::new_text(2, "来自B的剪贴板 📋");
        conn.send_message(5, &reply).await.unwrap();

        from_a
    });

    // 客户端 (Linux A)
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut conn = NetBusConnection::connect(format!("127.0.0.1:{port}").parse().unwrap())
        .await
        .expect("connect");

    let mut hs = ClientHandshake::new();

    // Send ClientNotify
    conn.send_raw_frame(1, &hs.start().unwrap()).await.unwrap();

    // Receive ServerNotify
    let (_, payload) = conn.receive_raw_frame().await.unwrap();
    hs.handle(&payload).unwrap();

    // Send ClientFinished
    let finished = hs.build_client_finished().unwrap();
    conn.send_raw_frame(1, &finished).await.unwrap();

    // Receive ServerFinished
    let (_, payload) = conn.receive_raw_frame().await.unwrap();
    hs.handle(&payload).unwrap();

    assert_eq!(hs.phase, HandshakePhase::WaitAuth);

    // Set encryption
    let shared = hs.shared_secret().unwrap();
    let mut adv_key = [0u8; 32];
    adv_key.copy_from_slice(shared);
    conn.set_encrypt_key(&adv_key);

    // Send clipboard to B
    let a_text = "剪贴板内容 hello 世界";
    conn.send_message(5, &MessageData::new_text(3, a_text))
        .await
        .unwrap();

    // Receive B's reply
    let (_, reply) = timeout(Duration::from_secs(3), conn.receive_message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let b_to_a = reply.get_text().unwrap().to_string();
    let a_to_b = server_task.await.unwrap();

    assert_eq!(a_to_b, a_text, "A→B clipboard mismatch");
    assert_eq!(b_to_a, "来自B的剪贴板 📋", "B→A clipboard mismatch");
}
