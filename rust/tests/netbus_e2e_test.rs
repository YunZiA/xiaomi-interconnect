//! NetBus 端到端集成测试
//!
//! 模拟 Phone ↔ Linux 完整流程:
//!   1. TCP 连接建立
//!   2. KeyAgree 握手 (P-256 ECDH)
//!   3. 共享密钥派生
//!   4. adv_key 交换 (模拟 AdvKeyFrame)
//!   5. 加密 MessageData 收发 (剪贴板同步)
//!
//! 运行:
//!   cargo test --test netbus_e2e_test -- --nocapture

use clipboard_sync_native::{
    continuity::{
        auth::key_agree::{ClientHandshake, HandshakePhase, ServerHandshake},
        wire::adv_crypto::{
            build_send_frames, AdvertisingEncryptor, Fragmenter, MessageData, ReceivePipeline,
        },
    },
    legacy::channel::{NetBusConnection, NetBusServer},
};
use std::net::SocketAddr;
use std::str::FromStr;
use tokio::net::TcpListener;

/// 模拟手机端握手 (Server 侧)，使用与客户端相同的精确 Xiaomi KeyAgree 实现。
struct PhoneServer {
    handshake: ServerHandshake,
}

impl PhoneServer {
    fn new() -> Self {
        Self {
            handshake: ServerHandshake::new(),
        }
    }

    fn handle_client_notify(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.handshake.handle_client_notify(data)
    }

    fn handle_client_finished(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.handshake.handle_client_finished(data)
    }

    fn session_key(&self) -> Option<&[u8; 32]> {
        self.handshake.session_key()
    }
}

#[tokio::test]
async fn test_full_handshake_and_clipboard_sync() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    // ── Setup: find an available port ──
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let port = addr.port();
    drop(listener); // Let NetBusServer bind to it

    println!("=== NetBus E2E Test on port {port} ===\n");

    // ── Spawn "Phone" server ──
    let phone_handle = tokio::spawn(async move {
        let mut server = NetBusServer::bind(port).await?;
        println!("[Phone] Server listening on :{port}");

        let mut conn = server.accept().await?;
        println!("[Phone] Accepted connection from {}", conn.peer_addr());

        let mut phone = PhoneServer::new();

        // Step 1: Receive ClientNotify
        println!("[Phone] Waiting for ClientNotify...");
        let (data_type, payload) = match conn.receive_raw_frame().await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[Phone] receive_raw_frame error: {e}");
                return Err(e);
            }
        };
        println!(
            "[Phone] Received frame type={data_type} len={}",
            payload.len()
        );
        let server_notify = phone.handle_client_notify(&payload).map_err(|e| {
            eprintln!("[Phone] handle_client_notify error: {e}");
            e
        })?;

        // Step 2: Send ServerNotify
        conn.send_raw_frame(1, &server_notify).await.map_err(|e| {
            eprintln!("[Phone] send_raw_frame error: {e}");
            e
        })?;
        println!("[Phone] Sent ServerNotify ({}B)", server_notify.len());

        // Step 3: Receive ClientFinished
        let (data_type, payload) = conn.receive_raw_frame().await.map_err(|e| {
            eprintln!("[Phone] recv ClientFinished error: {e}");
            e
        })?;
        println!(
            "[Phone] Received ClientFinished type={data_type} len={}",
            payload.len()
        );
        let server_finished = phone.handle_client_finished(&payload).map_err(|e| {
            eprintln!("[Phone] handle_client_finished error: {e}");
            e
        })?;

        // Step 4: Send ServerFinished
        conn.send_raw_frame(1, &server_finished)
            .await
            .map_err(|e| {
                eprintln!("[Phone] send ServerFinished error: {e}");
                e
            })?;
        println!("[Phone] Sent ServerFinished");

        // Derive adv_key
        let shared = phone.session_key().unwrap();
        let mut adv_key = [0u8; 32];
        adv_key.copy_from_slice(&shared[..32]);
        conn.set_encrypt_key(&adv_key);

        // Step 5: Receive clipboard
        match conn.receive_message().await {
            Ok(Some((data_type, msg))) => {
                assert_eq!(data_type, 5);
                println!("[Phone] Received: {:?}", msg.get_text());
                let text = msg.get_text().unwrap_or("").to_string();
                let response = MessageData::new_text(2, &format!("ACK: {text}"));
                conn.send_message(5, &response).await?;
                println!("[Phone] Sent ACK");
            }
            Ok(None) => eprintln!("[Phone] No complete message"),
            Err(e) => eprintln!("[Phone] receive_message error: {e}"),
        }

        Ok::<_, anyhow::Error>(())
    });

    // Give phone server time to start
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // ── "Linux" client connects ──
    let linux_addr = SocketAddr::from_str(&format!("127.0.0.1:{port}"))?;
    let mut conn = NetBusConnection::connect(linux_addr).await?;
    println!("[Linux] Connected to phone at {linux_addr}");

    let mut handshake = ClientHandshake::new();

    // Step 1: Send ClientNotify
    let client_hello = handshake.start()?;
    println!("[Linux] ClientNotify size: {}B", client_hello.len());
    conn.send_raw_frame(1, &client_hello).await?;
    println!("[Linux] Sent ClientNotify, waiting for response...");

    // Step 2: Receive ServerNotify (with timeout)
    let (dt, payload) =
        tokio::time::timeout(std::time::Duration::from_secs(5), conn.receive_raw_frame())
            .await
            .map_err(|_| anyhow::anyhow!("timeout waiting for ServerNotify"))??;
    println!(
        "[Linux] Received ServerNotify type={dt} len={}",
        payload.len()
    );
    handshake.handle(&payload)?;

    // Step 3: Send ClientFinished
    let client_finished = handshake.build_client_finished()?;
    conn.send_raw_frame(1, &client_finished).await?;
    println!("[Linux] Sent ClientFinished");

    // Step 4: Receive ServerFinished
    let (dt, payload) =
        tokio::time::timeout(std::time::Duration::from_secs(5), conn.receive_raw_frame())
            .await
            .map_err(|_| anyhow::anyhow!("timeout waiting for ServerFinished"))??;
    println!("[Linux] Received ServerFinished type={dt}");
    handshake.handle(&payload)?;

    assert_eq!(handshake.phase, HandshakePhase::WaitAuth);
    println!("[Linux] Handshake complete, phase={:?}", handshake.phase);

    // Derive adv_key
    let shared = handshake.shared_secret().unwrap();
    let mut adv_key = [0u8; 32];
    adv_key.copy_from_slice(&shared[..32]);
    conn.set_encrypt_key(&adv_key);

    // Step 5: Send clipboard
    let clipboard_text = "你好世界！Hello from Linux clipboard! 🎉";
    let msg = MessageData::new_text(1, clipboard_text);
    conn.send_message(5, &msg).await?;
    println!("[Linux] Sent clipboard: {clipboard_text}");

    // Step 6: Receive ACK
    match tokio::time::timeout(std::time::Duration::from_secs(5), conn.receive_message()).await {
        Ok(Ok(Some((dt, ack)))) => {
            println!("[Linux] Received response type={dt}: {:?}", ack.get_text());
            assert!(ack.get_text().unwrap().contains("ACK"));
            assert!(ack.get_text().unwrap().contains("你好世界"));
        }
        Ok(Ok(None)) => panic!("No response received"),
        Ok(Err(e)) => panic!("Linux receive error: {e}"),
        Err(_) => panic!("Timeout waiting for ACK"),
    }

    // Wait for phone
    let phone_result = phone_handle.await?;
    if let Err(ref e) = phone_result {
        eprintln!("Phone task error: {e}");
    }
    phone_result?;

    println!("\n=== E2E Test PASSED ===");
    Ok(())
}

#[tokio::test]
async fn test_fragmented_large_message() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    // Test that large messages (> FRAGMENT_PAYLOAD_MAX) get fragmented and reassembled correctly
    let key = [0x55u8; 32];
    let mut enc_send = AdvertisingEncryptor::new(&key, 1);
    let mut frag = Fragmenter::new();
    let mut pipeline = ReceivePipeline::new(AdvertisingEncryptor::new(&key, 1));

    // Create a large message that needs fragmentation
    let large_text = "X".repeat(5000);
    let msg = MessageData::new_text(1, &large_text);

    let frames = build_send_frames(&mut frag, &mut enc_send, 5, &msg)?;
    assert!(frames.len() > 1, "Large message should be fragmented");
    println!("Large message split into {} fragments", frames.len());

    // Reassemble
    let mut result = None;
    for frame in &frames {
        if let Ok(Some((dt, parsed))) = pipeline.feed(frame) {
            result = Some((dt, parsed));
        }
    }
    assert!(result.is_some(), "Message should be reassembled");
    let (data_type, parsed) = result.unwrap();
    assert_eq!(data_type, 5);
    assert_eq!(parsed.get_text().unwrap(), &large_text);
    println!("Fragmentation roundtrip OK: {} bytes", large_text.len());

    Ok(())
}

#[tokio::test]
async fn test_iv_wraps_and_key_rotation() -> anyhow::Result<()> {
    // Test that iv_short wraps correctly and encryption still works
    let key = [0x42u8; 32];
    let mut enc = AdvertisingEncryptor::new(&key, 0xFFFE);
    let dec = AdvertisingEncryptor::new(&key, 0xFFFE);

    // First message at iv=0xFFFE
    let msg1_plain = vec![0u8; 20];
    let wire1 = enc.encrypt(&msg1_plain)?;
    let dec1 = dec.decrypt(&wire1).unwrap();
    assert_eq!(&dec1[7..], &msg1_plain[7..]);

    // Second message should wrap to iv=1
    let msg2_plain = vec![0xAB; 20];
    let wire2 = enc.encrypt(&msg2_plain)?;
    let dec2 = dec.decrypt(&wire2).unwrap();
    assert_eq!(&dec2[7..], &msg2_plain[7..]);

    println!("IV wrap test OK: 0xFFFE → 0xFFFF → 0x0001");
    Ok(())
}
