use super::*;
use crate::services::trust_service::crypto::{aes_256_ecb_pkcs7_decrypt, encode_raw_rsa_pubkey};
use crate::services::trust_service::local_auth::LocalAuthCapabilities;
use interconnect_core::sdk::{
    protocol::{
        peer::PeerIdentity,
        session_registry::{PluginRouteGuard, PluginRoutes},
    },
    AuthenticatedTrust, ChannelDirection, MediumKind,
};
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::signature::Verifier;
use rsa::BoxedUint;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct MockVerifier {
    caps: LocalAuthCapabilities,
    outcome: Result<(), LocalAuthError>,
    wait_for_cancel: bool,
    saw_cancel: Arc<AtomicBool>,
    auth_calls: Arc<AtomicUsize>,
}

impl LocalAuthVerifier for MockVerifier {
    fn capabilities(&self) -> LocalAuthCapabilities {
        self.caps
    }

    fn authenticate(
        &self,
        _peer_id: &str,
        _reason: &str,
        cancel: &AuthCancelToken,
    ) -> Result<(), LocalAuthError> {
        self.auth_calls.fetch_add(1, Ordering::SeqCst);
        if self.wait_for_cancel {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !cancel.is_cancelled() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if cancel.is_cancelled() {
                self.saw_cancel.store(true, Ordering::SeqCst);
                return Err(LocalAuthError::Cancelled);
            }
        }
        self.outcome
    }
}

fn open_unlock_gate() -> Arc<crate::host::lock_policy::LatchMutex<Option<UnlockGate>>> {
    let gate: UnlockGate = Arc::new(|_| true);
    Arc::new(crate::host::lock_policy::LatchMutex::new(Some(gate)))
}

fn fixture_ctx_with_trust(trust: AuthenticatedTrust) -> (ChannelContext, PluginRouteGuard) {
    let routes = PluginRoutes::default();
    let peer = PeerIdentity::from_authenticated(Some("F1F2F3F4"), "fixture-cert", None).unwrap();
    let route = routes.register(&peer.short_id.to_string(), SERVICE);
    let ctx = ChannelContext {
        peer,
        service_name: SERVICE.into(),
        channel_id: 16,
        medium: MediumKind::Wlan,
        direction: ChannelDirection::Inbound,
        trust,
        sender: route.sender(),
    };
    (ctx, route)
}

fn fixture_ctx() -> (ChannelContext, PluginRouteGuard) {
    fixture_ctx_with_trust(AuthenticatedTrust::SameAccount)
}

fn recv_pending_timeout(route: &PluginRouteGuard, timeout: Duration) -> Option<Vec<u8>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(msg) = route.take_pending().into_iter().next() {
            return Some(msg);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn build_fixture_auth_token_b(challenge: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(2u8);
    // 无关项（tag 0x10）
    out.push(0x10);
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
    // 挑战项（tag 0x12）
    out.push(0x12);
    out.extend_from_slice(&(challenge.len() as u32).to_le_bytes());
    out.extend_from_slice(challenge);
    out
}

#[test]
fn registers_official_service_and_authenticated_wlan_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = ServiceRegistry::default();
    let svc = TrustService::new("FIXTURE_LOCAL_01", tmp.path().to_path_buf());
    register(&registry, svc).unwrap();
    assert!(registry.contains(SERVICE));
    assert!(registry.contains("mitrustservice"));
    let profile = registry.wlan_profile(SERVICE).unwrap();
    assert_eq!(profile.default_wire_trust, 0x30);
    assert_eq!(profile.allowed_wire_trust_levels, vec![0x10, 0x28, 0x30]);
    assert!(profile.compatible_socket_response);
    assert!(profile.allow_unwrapped_rpc);
    assert!(!profile.allow_p2p_upgrade);
    assert!(!profile.accept_p2p_upgrade_fallback);
}

#[test]
fn status_query_and_attestation_response_return_empty_without_loopback() {
    let tmp = tempfile::tempdir().unwrap();
    let (ctx, _route) = fixture_ctx();
    let svc = TrustService::new("FIXTURE_LOCAL_01", tmp.path().to_path_buf());
    let channel = TrustServiceChannel { service: svc };

    let query = serde_json::to_vec(&json!({
        "event_name": 16,
        "challenge": "fixture-challenge",
    }))
    .unwrap();
    assert!(channel.on_message(&ctx, &query).unwrap().is_empty());

    let response = serde_json::to_vec(&json!({
        "event_name": 17,
        "data": {
            "data": {
                "unlock_l1": "locked",
                "unlock_l2": "locked",
                "root_l1": "unroot",
                "selinux_l1": "Enforcing",
                "fr_counter_l1": "0",
                "challenge": "fixture-challenge",
            },
            "cert": { "hash": "fixture-hash", "cert_chain": "fixture-chain" },
        },
    }))
    .unwrap();
    assert!(channel.on_message(&ctx, &response).unwrap().is_empty());
}

#[test]
fn quickauth_crypto_tlv_and_signature_match_official_wire_layout() {
    let private = rsa::RsaPrivateKey::new(&mut rand::rng(), 2048).unwrap();
    let public = RsaPublicKey::from(&private);

    let raw = encode_raw_rsa_pubkey(&public).unwrap();
    assert_eq!(raw.len(), 267);
    assert_eq!(&raw[0..4], &256u32.to_le_bytes());
    assert_eq!(&raw[260..264], &3u32.to_le_bytes());
    assert_eq!(&raw[264..267], &[0x01, 0x00, 0x01]);

    let tlv = encode_identity_pubkey_tlv(&public).unwrap();
    assert_eq!(tlv.len(), 275);
    assert_eq!(
        &tlv[0..12],
        &[0x33, 0x00, 0x00, 0x00, 0x0b, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00]
    );
    assert_eq!(&tlv[8..], raw.as_slice());

    let hash = pubkey_hash_a(&public).unwrap();
    assert_eq!(hash.as_slice(), Sha256::digest(&raw).as_slice());

    // 校验 auth_token_B 提取与 auth_token_A RSA PKCS#1 v1.5 SHA-256 签名
    let challenge = b"fixture-challenge-32-bytes-00001";
    let token_b = build_fixture_auth_token_b(challenge);
    assert_eq!(
        extract_challenge_from_auth_token_b(&token_b).unwrap(),
        challenge
    );

    let said_a = derive_shared_auth_id_a("1000001", "FIXTURE_LOCAL_01");
    let body = build_auth_token_a_body(&said_a, 2, challenge);
    assert_eq!(body[0], 5);
    let signed = sign_auth_token_a(&private, &body).unwrap();
    assert_eq!(&signed[..body.len()], body.as_slice());
    assert_eq!(signed[body.len()], 0x01);
    let sig_len =
        u32::from_le_bytes(signed[body.len() + 1..body.len() + 5].try_into().unwrap()) as usize;
    assert_eq!(sig_len, 256);
    let sig_bytes = &signed[body.len() + 5..];
    assert_eq!(sig_bytes.len(), 256);

    let verifying_key = VerifyingKey::<Sha256>::new(public);
    let sig = Signature::try_from(sig_bytes).unwrap();
    verifying_key.verify(&body, &sig).unwrap();
}

#[test]
fn quickauth_full_side_b_roundtrip_status_bind_and_unlock_signature() {
    let tmp = tempfile::tempdir().unwrap();
    let (ctx, route) = fixture_ctx();
    let verifier = Arc::new(MockVerifier {
        caps: LocalAuthCapabilities {
            has_password: true,
            has_biometry: true,
        },
        outcome: Ok(()),
        wait_for_cancel: false,
        saw_cancel: Arc::new(AtomicBool::new(false)),
        auth_calls: Arc::new(AtomicUsize::new(0)),
    });
    let svc = TrustService::with_verifier(
        "FIXTURE_MAC_01",
        tmp.path().to_path_buf(),
        verifier,
        open_unlock_gate(),
    );
    svc.update_identity(
        Some("1000001".to_owned()),
        "FIXTURE_MAC_01",
        tmp.path().to_path_buf(),
    );
    let channel = TrustServiceChannel { service: svc };
    let said_b = "11".repeat(32);

    // 1. 未绑定状态查询：578 -> 577
    let q1 = serde_json::to_vec(&json!({
        "event_name": 0,
        "override_event_name": 578,
        "shared_auth_id_B": said_b,
    }))
    .unwrap();
    let r1 = channel.on_message(&ctx, &q1).unwrap();
    assert_eq!(r1.len(), 1);
    let v1: Value = serde_json::from_slice(&r1[0]).unwrap();
    assert_eq!(v1["event_name"], 577);
    assert_eq!(v1["shared_auth_status_A"], false);
    assert!(v1.get("pubkey_hash_A").is_none());
    assert_eq!(v1["auth_support_A"], true);
    assert_eq!(v1["locksetting_password_type"], true);
    assert_eq!(v1["locksetting_strength_A"], 2);
    assert_eq!(v1["finger_status_A"], true);
    assert_eq!(v1["finger_strength_A"], 2);
    let said_a_hex = v1["shared_auth_id_A"].as_str().unwrap().to_owned();

    // 2. TLS 握手：595 -> 593 -> 594
    let tls1 = serde_json::to_vec(&json!({
        "event_name": 595,
        "client_hello": "client_hello",
    }))
    .unwrap();
    let r_tls = channel.on_message(&ctx, &tls1).unwrap();
    assert_eq!(r_tls.len(), 1);
    let v_tls: Value = serde_json::from_slice(&r_tls[0]).unwrap();
    assert_eq!(v_tls["event_name"], 593);
    assert_eq!(v_tls["server_done"], "server_done");
    let session_key_hex = v_tls["sessionkey"].as_str().unwrap().to_owned();
    let session_key: [u8; 32] = hex::decode(&session_key_hex).unwrap().try_into().unwrap();

    let tls3 = serde_json::to_vec(&json!({
        "event_name": 594,
        "sessionkey": session_key_hex,
        "client_key_exchange": "client_key_exchange",
    }))
    .unwrap();
    assert!(channel.on_message(&ctx, &tls3).unwrap().is_empty());

    // 3. 绑定：546 -> 547（完全按 Android k.java:t() 验 HMAC + 解 AES-ECB）
    let bind_req = serde_json::to_vec(&json!({
        "event_name": 546,
        "shared_auth_id_B": said_b,
        "bind_challenge": "22".repeat(32),
    }))
    .unwrap();
    let r_bind = channel.on_message(&ctx, &bind_req).unwrap();
    assert_eq!(r_bind.len(), 1);
    let v_bind: Value = serde_json::from_slice(&r_bind[0]).unwrap();
    assert_eq!(v_bind["event_name"], 547);
    let ct_hex = v_bind["ciphertext"].as_str().unwrap();
    let hmac_hex = v_bind["hmac"].as_str().unwrap();
    let expected_hmac = hex::encode(hmac_sha256(&session_key, ct_hex.as_bytes()));
    assert_eq!(hmac_hex, expected_hmac);

    let plaintext = aes_256_ecb_pkcs7_decrypt(&session_key, &hex::decode(ct_hex).unwrap()).unwrap();
    let inner: Value = serde_json::from_slice(&plaintext).unwrap();
    assert_eq!(inner["shared_auth_id_A"], said_a_hex);
    assert_eq!(inner["pubkey_signer"], "apple");
    let pubkey_tlv = hex::decode(inner["identityPubkeyA"].as_str().unwrap()).unwrap();
    assert_eq!(pubkey_tlv.len(), 275);
    let raw_267 = &pubkey_tlv[8..];
    let expected_hash_hex = hex::encode(Sha256::digest(raw_267));

    // 从 267 字节裸公钥还原 RSA 公钥供后续验签
    let n = BoxedUint::from_be_slice(&raw_267[4..260], 2048).unwrap();
    let e = BoxedUint::from_be_slice(&raw_267[264..267], 24).unwrap();
    let bound_pub = RsaPublicKey::new(n, e).unwrap();

    // 4. 绑定后再次查询 578 -> 577，确认 shared_auth_status_A = true 且 pubkey_hash_A 精确匹配
    let r2 = channel.on_message(&ctx, &q1).unwrap();
    let v2: Value = serde_json::from_slice(&r2[0]).unwrap();
    assert_eq!(v2["shared_auth_status_A"], true);
    assert_eq!(v2["pubkey_hash_A"], expected_hash_hex);

    // 5. QuickAuth 解锁：562 -> 立即返回 flash_timestamp，后台异步发送 auth_token_A
    let challenge = b"phone-ta-random-challenge-123456";
    let token_b = build_fixture_auth_token_b(challenge);
    let auth_req = serde_json::to_vec(&json!({
        "event_name": 562,
        "shared_auth_id_B": said_b,
        "auth_token_B": hex::encode(&token_b),
        "auth_type": 5,
        "auth_level": 2,
    }))
    .unwrap();
    let r_auth = channel.on_message(&ctx, &auth_req).unwrap();
    assert_eq!(r_auth.len(), 1);
    let v_flash: Value = serde_json::from_slice(&r_auth[0]).unwrap();
    assert_eq!(v_flash["event_name"], 563);
    assert_eq!(v_flash["flash_timestamp"], true);

    // 等待后台签名线程通过 route.sender() 发回 auth_token_A
    let async_packet = recv_pending_timeout(&route, Duration::from_secs(3))
        .expect("应异步收到 auth_token_A");
    let v_token: Value = serde_json::from_slice(&async_packet).unwrap();
    assert_eq!(v_token["event_name"], 563);
    let token_a = hex::decode(v_token["auth_token_A"].as_str().unwrap()).unwrap();
    // 校验 token_a 签名
    let body_end = token_a.len() - (5 + 256);
    assert_eq!(token_a[body_end], 0x01);
    let sig_bytes = &token_a[body_end + 5..];
    let verifying_key = VerifyingKey::<Sha256>::new(bound_pub);
    let sig = Signature::try_from(sig_bytes).unwrap();
    verifying_key.verify(&token_a[..body_end], &sig).unwrap();
}

#[test]
fn quickauth_logged_out_returns_1794_and_560_cancels_inflight_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let (ctx, route) = fixture_ctx();
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let verifier = Arc::new(MockVerifier {
        caps: LocalAuthCapabilities {
            has_password: true,
            has_biometry: false,
        },
        outcome: Ok(()),
        wait_for_cancel: true,
        saw_cancel: saw_cancel.clone(),
        auth_calls: Arc::new(AtomicUsize::new(0)),
    });
    let svc = TrustService::with_verifier(
        "FIXTURE_MAC_02",
        tmp.path().to_path_buf(),
        verifier,
        open_unlock_gate(),
    );
    let channel = TrustServiceChannel {
        service: svc.clone(),
    };
    let said_b = "33".repeat(32);

    // 未登录时查询状态返回 1794
    let q = serde_json::to_vec(&json!({
        "event_name": 0,
        "override_event_name": 578,
        "shared_auth_id_B": said_b,
    }))
    .unwrap();
    let r = channel.on_message(&ctx, &q).unwrap();
    let v: Value = serde_json::from_slice(&r[0]).unwrap();
    assert_eq!(v["error_code"], 1794);

    // 登录后预置密钥，触发 562 后立即发送 560 取消
    svc.update_identity(
        Some("1000002".to_owned()),
        "FIXTURE_MAC_02",
        tmp.path().to_path_buf(),
    );
    svc.store
        .generate_and_store(tmp.path(), "1000002", "FIXTURE_MAC_02", &said_b)
        .unwrap();

    let token_b = build_fixture_auth_token_b(b"cancel-challenge");
    let auth_req = serde_json::to_vec(&json!({
        "event_name": 562,
        "shared_auth_id_B": said_b,
        "auth_token_B": hex::encode(&token_b),
        "auth_type": 4,
        "auth_level": 2,
    }))
    .unwrap();
    let _ = channel.on_message(&ctx, &auth_req).unwrap();

    let cancel_req = serde_json::to_vec(&json!({ "event_name": 560 })).unwrap();
    assert!(channel.on_message(&ctx, &cancel_req).unwrap().is_empty());

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !saw_cancel.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_cancel.load(Ordering::SeqCst), "560 应触发本机验证取消令牌");
    assert!(recv_pending_timeout(&route, Duration::from_millis(100)).is_none());
}

#[test]
fn tls_session_key_survives_idle_channel_close_until_546_or_537() {
    let tmp = tempfile::tempdir().unwrap();
    let (ctx1, _route1) = fixture_ctx();
    let verifier = Arc::new(MockVerifier {
        caps: LocalAuthCapabilities {
            has_password: true,
            has_biometry: true,
        },
        outcome: Ok(()),
        wait_for_cancel: false,
        saw_cancel: Arc::new(AtomicBool::new(false)),
        auth_calls: Arc::new(AtomicUsize::new(0)),
    });
    let svc = TrustService::with_verifier(
        "FIXTURE_MAC_03",
        tmp.path().to_path_buf(),
        verifier,
        open_unlock_gate(),
    );
    svc.update_identity(
        Some("1000003".to_owned()),
        "FIXTURE_MAC_03",
        tmp.path().to_path_buf(),
    );
    let channel = TrustServiceChannel { service: svc };
    let said_b = "44".repeat(32);

    // 1. 完成 595 -> 593 -> 594 后模拟手机 35 秒空闲断开通道，新通道仍可完成 546 -> 547 绑定
    let tls1 = serde_json::to_vec(&json!({
        "event_name": 595,
        "client_hello": "client_hello",
    }))
    .unwrap();
    let r_tls = channel.on_message(&ctx1, &tls1).unwrap();
    let v_tls: Value = serde_json::from_slice(&r_tls[0]).unwrap();
    let session_key_hex = v_tls["sessionkey"].as_str().unwrap().to_owned();
    let tls3 = serde_json::to_vec(&json!({
        "event_name": 594,
        "sessionkey": session_key_hex,
        "client_key_exchange": "client_key_exchange",
    }))
    .unwrap();
    assert!(channel.on_message(&ctx1, &tls3).unwrap().is_empty());

    channel.on_close(&ctx1, interconnect_core::sdk::CloseReason::PeerClosed);

    let (ctx2, _route2) = fixture_ctx();
    let bind_req = serde_json::to_vec(&json!({
        "event_name": 546,
        "shared_auth_id_B": said_b,
        "bind_challenge": "55".repeat(32),
    }))
    .unwrap();
    let r_bind = channel.on_message(&ctx2, &bind_req).unwrap();
    let v_bind: Value = serde_json::from_slice(&r_bind[0]).unwrap();
    assert_eq!(v_bind["event_name"], 547);
    assert!(v_bind.get("ciphertext").and_then(Value::as_str).is_some());

    // 2. 再次完成 TLS 握手后若收到显式 537（取消绑定），应立即清空密钥使 546 返回 1793
    let r_tls2 = channel.on_message(&ctx2, &tls1).unwrap();
    let v_tls2: Value = serde_json::from_slice(&r_tls2[0]).unwrap();
    let tls3_2 = serde_json::to_vec(&json!({
        "event_name": 594,
        "sessionkey": v_tls2["sessionkey"].as_str().unwrap(),
        "client_key_exchange": "client_key_exchange",
    }))
    .unwrap();
    assert!(channel.on_message(&ctx2, &tls3_2).unwrap().is_empty());

    let cancel_bind = serde_json::to_vec(&json!({ "event_name": 537 })).unwrap();
    assert!(channel.on_message(&ctx2, &cancel_bind).unwrap().is_empty());

    let r_bind_after_cancel = channel.on_message(&ctx2, &bind_req).unwrap();
    let v_err: Value = serde_json::from_slice(&r_bind_after_cancel[0]).unwrap();
    assert_eq!(v_err["event_name"], 547);
    assert_eq!(v_err["error_code"], 1793);
}

#[test]
fn quickauth_enforces_same_account_policy_and_explicit_unlock_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let auth_calls = Arc::new(AtomicUsize::new(0));
    let verifier = Arc::new(MockVerifier {
        caps: LocalAuthCapabilities {
            has_password: true,
            has_biometry: true,
        },
        outcome: Ok(()),
        wait_for_cancel: false,
        saw_cancel: Arc::new(AtomicBool::new(false)),
        auth_calls: auth_calls.clone(),
    });
    let said_b = "66".repeat(32);

    // 1. 非同账号（D2d）通道即使门禁开启也拒绝一切 QuickAuth 事件，绝不落盘密钥或触发认证。
    let (d2d_ctx, d2d_route) = fixture_ctx_with_trust(AuthenticatedTrust::D2d);
    let d2d_svc = TrustService::with_verifier(
        "FIXTURE_MAC_04",
        tmp.path().to_path_buf(),
        verifier.clone(),
        open_unlock_gate(),
    );
    d2d_svc.update_identity(
        Some("1000004".to_owned()),
        "FIXTURE_MAC_04",
        tmp.path().to_path_buf(),
    );
    let d2d_channel = TrustServiceChannel { service: d2d_svc };
    let status_req = serde_json::to_vec(&json!({
        "event_name": 0,
        "override_event_name": 578,
        "shared_auth_id_B": said_b,
    }))
    .unwrap();
    let tls_hello = serde_json::to_vec(&json!({
        "event_name": 595,
        "client_hello": "client_hello",
    }))
    .unwrap();
    let tls_kex = serde_json::to_vec(&json!({
        "event_name": 594,
        "sessionkey": "77".repeat(32),
        "client_key_exchange": "client_key_exchange",
    }))
    .unwrap();
    let bind_req = serde_json::to_vec(&json!({
        "event_name": 546,
        "shared_auth_id_B": said_b,
        "bind_challenge": "88".repeat(32),
    }))
    .unwrap();
    let token_b = build_fixture_auth_token_b(b"unsolicited-challenge");
    let auth_req = serde_json::to_vec(&json!({
        "event_name": 562,
        "shared_auth_id_B": said_b,
        "auth_token_B": hex::encode(&token_b),
        "auth_type": 5,
        "auth_level": 2,
    }))
    .unwrap();
    for payload in [&status_req, &tls_hello, &tls_kex, &bind_req, &auth_req] {
        assert!(d2d_channel.on_message(&d2d_ctx, payload).unwrap().is_empty());
    }
    assert!(!tmp.path().join("trust_quickauth_keys.json").exists());
    assert_eq!(auth_calls.load(Ordering::SeqCst), 0);
    assert!(recv_pending_timeout(&d2d_route, Duration::from_millis(50)).is_none());

    // 2. 同账号通道但未开启显式解锁门禁（None / false）时：
    //    578 只读状态查询正常放行；595/594/546/562 一律拒绝，绝不落盘或触发本机验证。
    let (same_ctx, same_route) = fixture_ctx();
    let gated_svc = TrustService::with_verifier(
        "FIXTURE_MAC_05",
        tmp.path().to_path_buf(),
        verifier,
        Arc::new(crate::host::lock_policy::LatchMutex::new(None)),
    );
    gated_svc.update_identity(
        Some("1000005".to_owned()),
        "FIXTURE_MAC_05",
        tmp.path().to_path_buf(),
    );
    let gated_channel = TrustServiceChannel { service: gated_svc };

    let r_status = gated_channel.on_message(&same_ctx, &status_req).unwrap();
    assert_eq!(r_status.len(), 1);
    let v_status: Value = serde_json::from_slice(&r_status[0]).unwrap();
    assert_eq!(v_status["event_name"], 577);

    assert!(gated_channel.on_message(&same_ctx, &tls_hello).unwrap().is_empty());
    assert!(gated_channel.on_message(&same_ctx, &tls_kex).unwrap().is_empty());

    let r_bind = gated_channel.on_message(&same_ctx, &bind_req).unwrap();
    assert_eq!(r_bind.len(), 1);
    let v_bind: Value = serde_json::from_slice(&r_bind[0]).unwrap();
    assert_eq!(v_bind["event_name"], 547);
    assert_eq!(v_bind["error_code"], 1793);
    assert!(!tmp.path().join("trust_quickauth_keys.json").exists());

    let r_auth = gated_channel.on_message(&same_ctx, &auth_req).unwrap();
    assert_eq!(r_auth.len(), 1);
    let v_auth: Value = serde_json::from_slice(&r_auth[0]).unwrap();
    assert_eq!(v_auth["event_name"], 563);
    assert_eq!(v_auth["error_code"], 1793);
    assert_eq!(auth_calls.load(Ordering::SeqCst), 0);
    assert!(recv_pending_timeout(&same_route, Duration::from_millis(50)).is_none());
}

#[test]
fn shared_file_status_requires_same_account_and_reports_actual_binding() {
    let tmp = tempfile::tempdir().unwrap();
    let (ctx, _route) = fixture_ctx();
    let (other, _other_route) = fixture_ctx_with_trust(AuthenticatedTrust::D2d);
    let service = TrustService::new("FIXTURE_LOCAL_01", tmp.path().to_path_buf());
    service.update_identity(
        Some("1000001".to_owned()),
        "FIXTURE_LOCAL_01",
        tmp.path().to_path_buf(),
    );
    let channel = TrustServiceChannel { service };
    let query = json!({"event_name": 66, "shared_auth_id_B": "11".repeat(32)});
    let bytes = serde_json::to_vec(&query).unwrap();
    assert!(channel.on_message(&other, &bytes).unwrap().is_empty());
    let replies = channel.on_message(&ctx, &bytes).unwrap();
    assert_eq!(replies.len(), 1);
    let result: Value = serde_json::from_slice(&replies[0]).unwrap();
    assert_eq!(result["event_name"], 65);
    assert_eq!(result["shared_auth_status_A"], false);
    assert!(result.get("pubkey_hash_A").is_none());
}

#[test]
fn overlapping_562_auth_requests_refcount_local_auth_lifecycle_events() {
    use std::sync::{Condvar, Mutex};

    struct OverlapState {
        calls: usize,
        first_entered: bool,
        second_entered: bool,
        release_second: bool,
    }

    struct OverlappingAuthVerifier {
        sync: Arc<(Mutex<OverlapState>, Condvar)>,
    }

    impl LocalAuthVerifier for OverlappingAuthVerifier {
        fn capabilities(&self) -> LocalAuthCapabilities {
            LocalAuthCapabilities {
                has_password: true,
                has_biometry: true,
            }
        }

        fn authenticate(
            &self,
            _peer_id: &str,
            _reason: &str,
            cancel: &AuthCancelToken,
        ) -> Result<(), LocalAuthError> {
            let (lock, cvar) = &*self.sync;
            let call_idx = {
                let mut st = lock.lock().unwrap();
                st.calls += 1;
                let idx = st.calls;
                if idx == 1 {
                    st.first_entered = true;
                } else if idx == 2 {
                    st.second_entered = true;
                }
                cvar.notify_all();
                idx
            };

            if call_idx == 1 {
                // 等待第二次 562 已进入本机认证且旧令牌已取消后再退场。
                let mut st = lock.lock().unwrap();
                while !st.second_entered {
                    let (guard, timeout) =
                        cvar.wait_timeout(st, Duration::from_secs(5)).unwrap();
                    assert!(!timeout.timed_out(), "等待第二次认证进入超时");
                    st = guard;
                }
                assert!(cancel.is_cancelled(), "第一次认证应已被第二次 562 取消");
                Err(LocalAuthError::Cancelled)
            } else {
                // 保持第二次认证阻塞，直到主测试线程确认尚未广播 Finished 后再放行。
                let mut st = lock.lock().unwrap();
                while !st.release_second {
                    let (guard, timeout) =
                        cvar.wait_timeout(st, Duration::from_secs(5)).unwrap();
                    assert!(!timeout.timed_out(), "等待放行第二次认证超时");
                    st = guard;
                }
                Ok(())
            }
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let (ctx, route) = fixture_ctx();
    let sync = Arc::new((
        Mutex::new(OverlapState {
            calls: 0,
            first_entered: false,
            second_entered: false,
            release_second: false,
        }),
        Condvar::new(),
    ));
    let verifier = Arc::new(OverlappingAuthVerifier { sync: sync.clone() });
    let svc = TrustService::with_verifier(
        "FIXTURE_MAC_OVERLAP",
        tmp.path().to_path_buf(),
        verifier,
        open_unlock_gate(),
    );
    let said_b = "99".repeat(32);
    svc.update_identity(
        Some("1000009".to_owned()),
        "FIXTURE_MAC_OVERLAP",
        tmp.path().to_path_buf(),
    );
    svc.store
        .generate_and_store(tmp.path(), "1000009", "FIXTURE_MAC_OVERLAP", &said_b)
        .unwrap();

    let events: Arc<Mutex<Vec<LocalAuthLifecycle>>> = Arc::new(Mutex::new(Vec::new()));
    let events_cb = events.clone();
    svc.set_local_auth_observer(Arc::new(move |_peer, ev| {
        events_cb.lock().unwrap().push(ev);
    }));

    let channel = TrustServiceChannel {
        service: svc.clone(),
    };
    let build_562 = |challenge: &[u8]| {
        let token_b = build_fixture_auth_token_b(challenge);
        serde_json::to_vec(&json!({
            "event_name": 562,
            "shared_auth_id_B": said_b,
            "auth_token_B": hex::encode(&token_b),
            "auth_type": 5,
            "auth_level": 2,
        }))
        .unwrap()
    };

    // 1. 发起第一次 562，等待认证线程进入 authenticate。
    let _ = channel
        .on_message(&ctx, &build_562(b"overlap-challenge-1"))
        .unwrap();
    {
        let (lock, cvar) = &*sync;
        let mut st = lock.lock().unwrap();
        while !st.first_entered {
            let (guard, timeout) = cvar.wait_timeout(st, Duration::from_secs(5)).unwrap();
            assert!(!timeout.timed_out(), "等待第一次认证进入超时");
            st = guard;
        }
    }
    assert_eq!(*events.lock().unwrap(), vec![LocalAuthLifecycle::Started]);

    // 2. 发起第二次 562 覆盖旧请求：等待第二次进入且第一次线程完全退场。
    let _ = channel
        .on_message(&ctx, &build_562(b"overlap-challenge-2"))
        .unwrap();
    {
        let (lock, cvar) = &*sync;
        let mut st = lock.lock().unwrap();
        while !st.second_entered {
            let (guard, timeout) = cvar.wait_timeout(st, Duration::from_secs(5)).unwrap();
            assert!(!timeout.timed_out(), "等待第二次认证进入超时");
            st = guard;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while svc.active_auth_threads.load(Ordering::Acquire) != 1 {
        assert!(Instant::now() < deadline, "等待第一次认证线程退出超时");
        std::thread::yield_now();
    }

    // 第一次线程已退出并释放其守卫，但第二次仍在认证中，因此绝不能提前发出 Finished。
    assert_eq!(*events.lock().unwrap(), vec![LocalAuthLifecycle::Started]);

    // 3. 放行第二次认证，等待签发完成并确认事件序列严格为 [Started, Finished]。
    {
        let (lock, cvar) = &*sync;
        let mut st = lock.lock().unwrap();
        st.release_second = true;
        cvar.notify_all();
    }
    let async_packet = recv_pending_timeout(&route, Duration::from_secs(3))
        .expect("第二次认证完成后应异步发送 auth_token_A");
    let v_token: Value = serde_json::from_slice(&async_packet).unwrap();
    assert_eq!(v_token["event_name"], 563);
    assert!(v_token.get("auth_token_A").and_then(Value::as_str).is_some());

    let deadline = Instant::now() + Duration::from_secs(5);
    while svc.active_auth_threads.load(Ordering::Acquire) != 0 {
        assert!(Instant::now() < deadline, "等待第二次认证线程退出超时");
        std::thread::yield_now();
    }
    assert_eq!(
        *events.lock().unwrap(),
        vec![LocalAuthLifecycle::Started, LocalAuthLifecycle::Finished]
    );
}
