//! 小米连续性（Lyra / HyperOS）线路不变量黄金回归测试集。
//!
//! 对应规范文档 `docs/xiaomi_continuity_wire_invariants.md` §1–§5，
//! 所有用例均采用明显虚构占位标识，禁止硬编码任何真实设备身份信息。

use prost::Message;

use crate::bluetooth::ble_advertiser::{XiaomiAdvPayloadBuilder, build_fcc0_service_data};
use crate::continuity::channel_rpc::{ChannelUserInfo, UniversalClipboardChannelClient};
use crate::continuity::wire::adv_crypto::{AdvertisingEncryptor, MiAes256Gcm};
use crate::continuity::wire::sync_frame::{
    CertificateCredentialFrame, CredentialFeatureFrame, SAME_ACCOUNT_TRUSTED_TYPE,
    TrustedDeviceInfoFrame, TrustedGroupInfoFrame, build_device_info_sync, credential_feature_frame,
    parse_device_info_exchange, DeviceInfoExchange,
};
use crate::services::ringfind::packet::{RingFindPacket, ring_state};
use crate::services::shared_channel::protocol::{
    CALLER_RINGFIND, unwrap_caller_payload, wrap_caller_payload,
};

/// 规范 §2：`ChannelUserInfo.system_data` 必须保持 29 字节精确布局，
/// 严禁把偏移 7（TLV 总长度 `0x15` = 21 字节）与偏移 14..=15（`device_type = 4`）混淆。
#[test]
fn golden_channel_user_info_system_data_wire_layout() {
    let client = UniversalClipboardChannelClient::new();
    let encoded = client.connection_private_data();
    let decoded = ChannelUserInfo::decode(encoded.as_slice()).expect("decode ChannelUserInfo");

    let sys = &decoded.system_data;
    assert_eq!(sys.len(), 29, "SystemData 必须恒为 8 字节头 + 21 字节体 = 29 字节");
    assert_eq!(&sys[0..=1], &[0x01, 0x00], "SystemData header version 必须为 1 (u16 LE/wire)");
    assert_eq!(&sys[2..=3], &[0xFF, 0xFF], "SystemData magic 必须为 0xFFFF");
    assert_eq!(
        &sys[4..=7],
        &[0x00, 0x00, 0x00, 0x15],
        "偏移 4..=7 必须是 TLV 载荷总长 0x15 (21)，严禁错改成 0x04"
    );
    assert_eq!(&sys[8..=9], &[0x00, 0x03], "TLV Tag 必须为 0x0003 (DeviceType)");
    assert_eq!(
        &sys[14..=15],
        &[0x00, 0x04],
        "偏移 14..=15 必须是 PC 设备类型 0x0004"
    );
    assert_eq!(sys[18], 0xFF, "偏移 18 能力掩码必须为 0xFF");
    assert_eq!(&sys[21..=28], &[0x06, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x01]);
}

/// 规范 §2：MiShare 与 DistributedFile 必须声明 `platform_type = 2`，其余默认 `1`。
#[test]
fn golden_channel_user_info_platform_type_by_service() {
    let client = UniversalClipboardChannelClient::new();

    let clip = ChannelUserInfo::decode(
        client
            .connection_private_data_for_app("com.milink.service:universalClipboard")
            .as_slice(),
    )
    .unwrap();
    assert_eq!(clip.platform_type, 1);
    assert_eq!(clip.app_id, "com.milink.service");

    let mishare = ChannelUserInfo::decode(
        client
            .connection_private_data_for_app("com.miui.mishare.connectivity:miShareBasic")
            .as_slice(),
    )
    .unwrap();
    assert_eq!(mishare.platform_type, 2);
    assert_eq!(mishare.app_id, "com.miui.mishare.connectivity");

    let dist_file = ChannelUserInfo::decode(
        client
            .connection_private_data_for_app("com.milink.service:DistributedFile")
            .as_slice(),
    )
    .unwrap();
    assert_eq!(dist_file.platform_type, 2);
}

/// 规范 §3：`LogiConnSyncInfoFrame.encrypted_cred` 必须封装为 `TrustedGroupInfoFrame`；
/// 反例验证：若直接把裸 `CredentialFeatureFrame` 当作 `TrustedGroupInfoFrame` 解码，
/// `same_account_credential` 会为空且 `trusted_types` 错位为 3（触发手机 `52019` 拒绝）。
#[test]
fn golden_trusted_group_envelope_prevents_52019_field_misalignment() {
    let raw_cred = CredentialFeatureFrame {
        credential_type: 3,
        psk_credential: Vec::new(),
        pub_key_credential: Vec::new(),
        credential: Some(credential_feature_frame::Credential::Certificate(
            CertificateCredentialFrame {
                challenge: vec![0xAA; 16],
                certificate_der: vec![0x30, 0x82, 0x01, 0x02],
                signature_der: vec![0x30, 0x45, 0x02, 0x21],
            },
        )),
    }
    .encode_to_vec();

    // 正确封套：包进 TrustedGroupInfoFrame（tag 1 = 1, tag 3 = raw_cred）
    let wrapped = TrustedGroupInfoFrame {
        trusted_types: SAME_ACCOUNT_TRUSTED_TYPE,
        same_account_credential: raw_cred.clone(),
        ..Default::default()
    }
    .encode_to_vec();
    let parsed_ok = TrustedGroupInfoFrame::decode(wrapped.as_slice()).unwrap();
    assert_eq!(parsed_ok.trusted_types, SAME_ACCOUNT_TRUSTED_TYPE);
    assert_eq!(parsed_ok.same_account_credential, raw_cred);
    assert!(parsed_ok.reserved_credential.is_empty());

    // 反例验证：裸传 CredentialFeatureFrame 会导致字段号错位（tag 1=3, tag 4=reserved, tag 3 为空）
    let misparsed = TrustedGroupInfoFrame::decode(raw_cred.as_slice()).unwrap();
    assert_eq!(misparsed.trusted_types, 3);
    assert!(
        misparsed.same_account_credential.is_empty(),
        "裸 CredentialFeatureFrame 解码为 TrustedGroupInfoFrame 时 same_account_credential 为空，必触发 52019"
    );
    assert!(!misparsed.reserved_credential.is_empty());
}

/// 规范 §1 & §5.1：`TrustedDeviceInfoFrame` 必须保持 `device_type = 4`、`build_region = "cn"`、
/// 32 字节 `adv_key` 以及 8 位大写十六进制 `device_id` / `device_id_short`。
#[test]
fn golden_device_info_sync_preserves_pc_identity_invariants() {
    let missing_adv_key = TrustedDeviceInfoFrame {
        device_name: "Demo-PC".to_owned(),
        device_type: 4,
        device_id: "CAFEBABE".to_owned(),
        device_id_short: "DEADBEEF".to_owned(),
        build_region: "cn".to_owned(),
        ..Default::default()
    };
    assert!(
        build_device_info_sync(missing_adv_key).is_err(),
        "缺少 32 字节 AdvKey 的设备宣告必须被编码器拒绝"
    );

    let frame = TrustedDeviceInfoFrame {
        device_name: "Demo-PC".to_owned(),
        device_type: 4,
        device_id: "CAFEBABE".to_owned(),
        device_id_short: "DEADBEEF".to_owned(),
        build_region: "cn".to_owned(),
        adv_key: vec![0xAB; 32],
        ..Default::default()
    };
    let wire = build_device_info_sync(frame).expect("encode SyncDeviceInfo");
    match parse_device_info_exchange(&wire).expect("decode SyncDeviceInfo") {
        DeviceInfoExchange::Request { device, .. } => {
            assert_eq!(device.device_type, 4);
            assert_eq!(device.build_region, "cn");
            assert_eq!(device.adv_key.len(), 32);
            assert_eq!(device.device_id.len(), 8);
            assert_eq!(device.device_id_short.len(), 8);
            assert!(device.device_id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
        }
        _ => panic!("expected DeviceInfoExchange::Request"),
    }
}

/// 规范 §1.1 & BLE 广播：`0x038F` Tag 5 携带 `device_type = 4`（`0x45`），`0xFCC0` 服务数据完整携带真实账号哈希。
#[test]
fn golden_ble_advertisement_carries_device_type_4_and_explicit_uid_hash() {
    let short_id = [0x12, 0x34, 0x56, 0x78];
    let uid_hash = [0x11, 0x22];
    let sd = build_fcc0_service_data(short_id, uid_hash, "TestPC", &[]);
    assert!(
        sd.windows(2).any(|w| w == uid_hash),
        "0xFCC0 服务数据必须携带调用方提供的真实 2 字节账号哈希"
    );

    let builder = XiaomiAdvPayloadBuilder::new(4, short_id)
        .with_uid_hash(uid_hash)
        .with_device_name("TestPC")
        .with_fcc0_service_data(sd);
    let mfg = builder.build();
    assert!(!mfg.is_empty(), "0x038F 厂商广播负载不应为空");
    assert!(
        mfg.contains(&0x45),
        "0x038F Tag 5 必须编码 device_type=4 ((4 << 4) | 5 = 0x45)"
    );
    assert!(
        mfg.windows(3).any(|w| w == [0x29, 0x11, 0x22]),
        "0x038F Tag 9 必须携带真实账号哈希 [0x29, uid_hash[0], uid_hash[1]]"
    );
}

/// 规范 §5.2：响铃查找经 `shared_channel` 封装后的线格式与状态码往返不变量。
#[test]
fn golden_ringfind_shared_channel_wire_format() {
    let start_pkt = RingFindPacket::StartRing {
        user_name: "demo_user".to_owned(),
        device_name: "DemoPC".to_owned(),
        timestamp: "1700000000000".to_owned(),
    };
    let wrapped = wrap_caller_payload(CALLER_RINGFIND, &start_pkt.encode());
    assert_eq!(wrapped[0], CALLER_RINGFIND);
    assert_eq!(wrapped[1], 0x00, "方向字节：0x00 = 请求");
    assert_eq!(wrapped[2], 0x01, "方法字节：0x01 = StartRing");

    let (caller, inner) = unwrap_caller_payload(&wrapped).expect("unwrap caller");
    assert_eq!(caller, CALLER_RINGFIND);
    let decoded = RingFindPacket::decode(inner).expect("decode StartRing");
    assert_eq!(decoded, start_pkt);

    // 校验 100 / 101 / 303 状态码编码长度（最小大端整数表示）
    assert_eq!(
        RingFindPacket::Response {
            method: 0x01,
            status: ring_state::RINGING
        }
        .encode(),
        vec![0x01, 0x01, 0x64]
    );
    assert_eq!(
        RingFindPacket::Response {
            method: 0x01,
            status: ring_state::IDLE
        }
        .encode(),
        vec![0x01, 0x01, 0x65]
    );
    assert_eq!(
        RingFindPacket::Response {
            method: 0x01,
            status: ring_state::STOP_RING_BY_USER
        }
        .encode(),
        vec![0x01, 0x01, 0x01, 0x2F]
    );
}

/// 小米非标准 2 字节 IV + 4 字节截断 tag 的 AES-256-GCM 确定性往返与防篡改校验。
#[test]
fn golden_mi_aes_256_gcm_truncated_tag_roundtrip_and_tamper_detection() {
    let key = [0x5Au8; 32];
    let iv = [0x00, 0x07];
    let plaintext = b"xiaomi-continuity-wire-invariant-check";
    let cipher = MiAes256Gcm::new(&key);
    let mut tag = [0u8; 4];
    let ciphertext = cipher.encrypt(&iv, plaintext, &mut tag);
    assert_eq!(ciphertext.len(), plaintext.len());
    assert_eq!(cipher.decrypt(&iv, &ciphertext, &tag).as_deref(), Some(plaintext.as_slice()));

    // 篡改密文任意 1 字节必须校验失败
    let mut tampered = ciphertext.clone();
    tampered[0] ^= 0x01;
    assert!(cipher.decrypt(&iv, &tampered, &tag).is_none());

    // 篡改截断 tag 任意 1 位必须校验失败
    let mut bad_tag = tag;
    bad_tag[3] ^= 0x80;
    assert!(cipher.decrypt(&iv, &ciphertext, &bad_tag).is_none());

    // AdvertisingEncryptor 0xFCC0 载荷往返
    let mut enc = AdvertisingEncryptor::new(&key, 0x0009);
    let a2 = enc.encrypt_fcc0_payload(plaintext);
    let dec = AdvertisingEncryptor::new(&key, 0);
    assert_eq!(dec.decrypt_fcc0_payload(&a2).as_deref(), Some(plaintext.as_slice()));
}
