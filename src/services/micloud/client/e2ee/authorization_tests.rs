//! 本地模拟可信设备、两个业务域和历史密钥分页。模拟服务只使用客户端临时公钥回包。

use super::*;
use crate::services::micloud::{
    insert_test_cloud_sid_token, CloudSidToken, SID_IMICOM, SID_MICLOUD,
};
use aes_gcm::{
    aead::{Aead, Payload},
    Aes256Gcm, KeyInit,
};
use rsa::{pkcs1::DecodeRsaPublicKey, Oaep, RsaPublicKey};
use serde_json::json;
use sha1::Sha1;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn response_for(body: &Value, first: bool, omit_history: bool) -> Result<Value> {
    let public = RsaPublicKey::from_pkcs1_pem(body["tpubString"].as_str().unwrap())?;
    let secret = rand::random::<[u8; 32]>();
    let iv = rand::random::<[u8; 12]>();
    let aad = b"fixture-aad";
    let b64 = URL_SAFE_NO_PAD;
    let wrapped = public.encrypt(&mut rand::rng(), Oaep::<Sha1>::new(), &secret)?;
    let namespace = &body["nameSpace"];
    let mut reply = json!({});
    let version = if first {
        assert_eq!(namespace, "gallery");
        assert!(body["clientTicket"].as_str().unwrap().starts_with("101~"));
        reply["encryptToken"] = json!("fixture-grant");
        2
    } else {
        assert!(body["clientTokenTicket"].is_string());
        if namespace == "gallery" {
            assert_eq!(body["lastAppKeyVersion"], 2);
            1
        } else {
            assert_eq!(namespace, "micloud");
            match body["lastAppKeyVersion"].as_u64() {
                Some(0) => 2,
                Some(2) => 1,
                _ => anyhow::bail!("历史密钥游标错误"),
            }
        }
    };
    let key = if namespace == "gallery" { 11 } else { 22 };
    reply["appKey"] = json!([{"appKeyVersion":version,"appKey":b64.encode([key;32])}]);
    if omit_history && namespace == "micloud" && version == 1 {
        reply["appKey"] = json!([]);
    }
    let msg = serde_json::to_vec(&reply)?;
    let sealed = Aes256Gcm::new((&secret).into())
        .encrypt((&iv).into(), Payload { msg: &msg, aad })
        .unwrap();
    let mut response = json!({
        "tephemeralKey":b64.encode(wrapped), "ephemeralKeyIv":b64.encode(iv),
        "ephemeralKeyAad":b64.encode(aad), "totalAppKeyCnt":2
    });
    response[if first {
        "tokenAppkeyTicket"
    } else {
        "appkeyTicket"
    }] = json!(b64.encode(sealed));
    Ok(response)
}

async fn serve(mut socket: tokio::net::TcpStream, version: u64, omit_history: bool) -> Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    let (headers, body) = loop {
        let n = socket.read(&mut chunk).await?;
        ensure!(n > 0 && buffer.len() < 65536, "模拟请求不完整");
        buffer.extend_from_slice(&chunk[..n]);
        let request = std::str::from_utf8(&buffer)?;
        if let Some((head, data)) = request.split_once("\r\n\r\n") {
            let size = head
                .lines()
                .filter_map(|s| s.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .map(|(_, v)| v.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            if data.len() == size {
                break (head, data);
            }
        }
    };
    let path = headers.split_whitespace().nth(1).unwrap();
    let path = reqwest::Url::parse(&format!("https://example.invalid{path}"))?;
    let body = reqwest::Url::parse(&format!("https://example.invalid/?{body}"))?;
    let params = body.query_pairs().into_owned().collect::<BTreeMap<_, _>>();
    let data = match path.path().rsplit('/').next().unwrap() {
        "records" => {
            let lower = headers.to_ascii_lowercase();
            assert!(lower.contains("x-e2ee-status: true"));
            assert!(lower.contains("x-e2ee: "));
            let record = Record::new();
            let keys = Keys {
                authorization_id: 1,
                gallery: Default::default(),
                micloud: Versions::from([(1, Secret::new(vec![22; 32]))]),
            };
            let info = record.wrap(&keys, Business::Micloud)?;
            let text = record.seal_text("示例待办")?;
            json!({"records":[{"id":"mock-task","eTag":"mock-tag","contentJson":{"entity":{
                "content": text, "plainText": text, "encryptInfo":info
            }}}]})
        }
        "getEncInfo" => json!({"e2eeStatus":"open","maxAppkey":{"appKeyVersion":version},
            "zone":101,"serverSignZone":1,"nonce":"fixture-nonce"}),
        "getUserTrustDevices" => json!({"deviceInfoList":[{"modelInfo":{"modelName":"示例手机"}}]}),
        action => {
            assert!(params.contains_key("serviceToken"));
            let body: Value = serde_json::from_str(&params["data"])?;
            assert!(body.get("captchaCode").is_none() && body.get("encryptToken").is_none());
            match action {
                "keybagCaptchaPush" => {
                    assert_eq!(body["captchaActionType"], "micloud");
                    json!({})
                }
                "getAppkeyTokenByCaptcha" => response_for(&body, true, omit_history)?,
                "getAppkeyByToken" => response_for(&body, false, omit_history)?,
                _ => anyhow::bail!("意外的模拟接口"),
            }
        }
    };
    let json = json!({"code":0,"data":data}).to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
        json.len()
    );
    socket.write_all(response.as_bytes()).await?;
    Ok(())
}

#[tokio::test]
async fn verifies_both_namespaces_then_locks_on_rotation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    let version = Arc::new(std::sync::atomic::AtomicU64::new(2));
    let server_version = version.clone();
    let omit_history = Arc::new(AtomicBool::new(true));
    let server_omit = omit_history.clone();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            serve(
                socket,
                server_version.load(Ordering::Acquire),
                server_omit.load(Ordering::Acquire),
            )
            .await
            .unwrap();
        }
    });
    let uid = 42.to_string();
    for sid in [SID_IMICOM, SID_MICLOUD] {
        insert_test_cloud_sid_token(
            dir.path(),
            CloudSidToken {
                sid: sid.into(),
                user_id: uid.clone(),
                c_user_id: "fixture-user".into(),
                service_token: "{{SECRET_9mjnwncr}}".into(),
                ssecurity: base64::engine::general_purpose::STANDARD.encode([5; 16]),
                expires_at_ms: u64::MAX / 2,
            },
        );
    }
    let mut client = MiCloudAccountClient::new(
        uid,
        "fixture-pass".into(),
        "fixture-user".into(),
        dir.path().into(),
    );
    client.keybag_loopback = Some(addr);
    let fresh = || {
        let mut next = client.clone();
        next.content_state = Default::default();
        next
    };
    assert!(client.content_keys().await.is_err());
    assert_eq!(client.send_cloud_code().await?, ["示例手机"]);
    assert!(client
        .verify_cloud_code(Zeroizing::new("012345".into()))
        .await
        .is_err());
    assert!(matches!(
        client.content_access.e2ee.state()?.as_ref(),
        State::Locked
    ));
    omit_history.store(false, Ordering::Release);
    client
        .verify_cloud_code(Zeroizing::new("012345".into()))
        .await?;
    let next = fresh();
    let keys = next.content_keys().await?.unwrap();
    assert_eq!(keys.gallery.len(), 2);
    assert_eq!(keys.gallery[&1].as_slice(), &[11; 32]);
    assert_eq!(keys.micloud.len(), 2);
    assert_eq!(keys.micloud[&1].as_slice(), &[22; 32]);
    assert_eq!(keys.micloud[&2].as_slice(), &[22; 32]);
    let todos = next.list_todos_from_host(&format!("http://{addr}")).await?;
    assert_eq!(todos[0].title, "示例待办");
    assert!(!todos[0]
        .raw_record
        .as_ref()
        .unwrap()
        .to_string()
        .contains("示例待办"));
    assert!(client.checked_keys().is_err());
    version.store(3, Ordering::Release);
    assert!(fresh().content_keys().await.is_err());
    assert!(next.checked_keys().is_err());
    server.abort();
    Ok(())
}
