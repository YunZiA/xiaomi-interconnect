//! System-keyring credentials, with verified migration from legacy SQLite.
//! Backend errors deliberately contain no secret values or D-Bus payloads.
use crate::host::storage::Database;
use anyhow::Context;
use serde::{de::DeserializeOwned, Serialize};

pub trait StoredCredential: Serialize + DeserializeOwned {
    fn is_valid_credential(&self) -> bool;
}

const LEGACY_KEY: &str = "xiaomi_credential";
const LOGGED_OUT_KEY: &str = "xiaomi_credential_logged_out";

pub trait SecretStore {
    fn lookup(&self) -> anyhow::Result<Option<String>>;
    fn store(&self, secret: &str) -> anyhow::Result<()>;
    fn clear(&self) -> anyhow::Result<()>;
}

pub struct CredentialVault<S: SecretStore> {
    store: S,
}
impl<S: SecretStore> CredentialVault<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }

    pub fn save<T: StoredCredential>(&self, db: &Database, token: &T) -> anyhow::Result<()> {
        let secret = serde_json::to_string(token).context("serialize account credential")?;
        self.store.store(&secret)?;
        // Never delete the only working copy until the keyring has read it back.
        if self.store.lookup()?.as_deref() != Some(secret.as_str()) {
            anyhow::bail!("系统密钥环未能验证保存结果，旧凭据已保留");
        }
        db.delete_kv(LEGACY_KEY)?;
        db.delete_kv(LOGGED_OUT_KEY)?;
        Ok(())
    }

    pub fn load<T: StoredCredential>(&self, db: &Database) -> anyhow::Result<Option<T>> {
        // A failed keyring deletion must never silently log the user back in.
        if db.get_kv(LOGGED_OUT_KEY)?.as_deref() == Some("true") {
            return Ok(None);
        }
        if let Some(secret) = self.store.lookup()? {
            let token = parse(&secret)?;
            db.delete_kv(LEGACY_KEY)?;
            return Ok(Some(token));
        }
        let Some(legacy) = db.get_kv(LEGACY_KEY)? else {
            return Ok(None);
        };
        let token = parse(&legacy)?;
        self.save(db, &token)?;
        Ok(Some(token))
    }

    pub fn clear(&self, db: &Database) -> anyhow::Result<()> {
        // Durable revocation precedes operations which may fail on a locked vault.
        db.set_kv(LOGGED_OUT_KEY, "true")?;
        db.delete_kv(LEGACY_KEY)?;
        self.store.clear()
    }
}

fn parse<T: StoredCredential>(secret: &str) -> anyhow::Result<T> {
    let token: T =
        serde_json::from_str(secret).map_err(|_| anyhow::anyhow!("系统密钥环中的账号凭据无效"))?;
    if !token.is_valid_credential() {
        anyhow::bail!("系统密钥环中的账号凭据不完整");
    }
    Ok(token)
}

pub fn system_vault(scope: &str) -> CredentialVault<SystemSecretStore> {
    CredentialVault::new(SystemSecretStore {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        scope: scope.to_owned(),
    })
}
pub struct SystemSecretStore {
    /// Installation scope that separates credentials per device identity,
    /// mirroring libsecret's schema attribute on Linux.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    scope: String,
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::ptr;
    use std::time::Duration;

    // Opaque pointers keep the libsecret/GLib ABI layout in its own libraries.
    #[link(name = "secret-1")]
    extern "C" {
        fn secret_schema_new(name: *const c_char, flags: c_int, ...) -> *mut c_void;
        fn secret_schema_unref(schema: *mut c_void);
        fn secret_password_store_sync(
            schema: *const c_void,
            collection: *const c_char,
            label: *const c_char,
            password: *const c_char,
            cancellable: *mut c_void,
            error: *mut *mut c_void,
            ...
        ) -> c_int;
        fn secret_password_lookup_sync(
            schema: *const c_void,
            cancellable: *mut c_void,
            error: *mut *mut c_void,
            ...
        ) -> *mut c_char;
        fn secret_password_clear_sync(
            schema: *const c_void,
            cancellable: *mut c_void,
            error: *mut *mut c_void,
            ...
        ) -> c_int;
        fn secret_password_free(password: *mut c_char);
    }
    #[link(name = "gio-2.0")]
    extern "C" {
        fn g_cancellable_new() -> *mut c_void;
        fn g_cancellable_cancel(cancellable: *mut c_void);
    }
    #[link(name = "gobject-2.0")]
    extern "C" {
        fn g_object_unref(object: *mut c_void);
    }
    #[link(name = "glib-2.0")]
    extern "C" {
        fn g_error_free(error: *mut c_void);
    }

    struct Session {
        schema: *mut c_void,
        cancellable: *mut c_void,
        done: Option<std::sync::mpsc::Sender<()>>,
        timeout: Option<std::thread::JoinHandle<()>>,
    }
    impl Session {
        fn new() -> anyhow::Result<Self> {
            // SAFETY: Names are static NUL-terminated strings; attribute kind 0
            // is SECRET_SCHEMA_ATTRIBUTE_STRING, followed by a null sentinel.
            let schema = unsafe {
                secret_schema_new(
                    c"com.xiaomi.interconnect.Account".as_ptr(),
                    0,
                    c"installation".as_ptr(),
                    0 as c_int,
                    ptr::null::<c_char>(),
                )
            };
            let cancellable = unsafe { g_cancellable_new() };
            if schema.is_null() || cancellable.is_null() {
                unsafe {
                    if !schema.is_null() {
                        secret_schema_unref(schema);
                    }
                    if !cancellable.is_null() {
                        g_object_unref(cancellable);
                    }
                }
                anyhow::bail!("无法初始化系统密钥环");
            }
            let (done, wait) = std::sync::mpsc::channel();
            // GCancellable is thread-safe. Drop joins before unref, so the
            // timeout thread never dereferences a released GObject.
            let pointer = cancellable as usize;
            let timeout = std::thread::spawn(move || {
                if matches!(
                    wait.recv_timeout(Duration::from_secs(8)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    unsafe {
                        g_cancellable_cancel(pointer as *mut c_void);
                    }
                }
            });
            Ok(Self {
                schema,
                cancellable,
                done: Some(done),
                timeout: Some(timeout),
            })
        }
        fn check(&self, error: *mut c_void) -> anyhow::Result<()> {
            if !error.is_null() {
                unsafe {
                    g_error_free(error);
                }
                anyhow::bail!("无法访问系统密钥环，请解锁桌面密钥环后重试");
            }
            Ok(())
        }
    }
    impl Drop for Session {
        fn drop(&mut self) {
            if let Some(done) = self.done.take() {
                let _ = done.send(());
            }
            if let Some(timeout) = self.timeout.take() {
                let _ = timeout.join();
            }
            unsafe {
                secret_schema_unref(self.schema);
                g_object_unref(self.cancellable);
            }
        }
    }
    impl SecretStore for SystemSecretStore {
        fn lookup(&self) -> anyhow::Result<Option<String>> {
            let session = Session::new()?;
            let scope = CString::new(self.scope.as_str())?;
            let mut error = ptr::null_mut();
            let value = unsafe {
                secret_password_lookup_sync(
                    session.schema,
                    session.cancellable,
                    &mut error,
                    c"installation".as_ptr(),
                    scope.as_ptr(),
                    ptr::null::<c_char>(),
                )
            };
            let result = if value.is_null() {
                None
            } else {
                let result = unsafe { CStr::from_ptr(value) }.to_str().map(str::to_owned);
                unsafe {
                    secret_password_free(value);
                }
                Some(result.map_err(|_| anyhow::anyhow!("系统密钥环凭据编码无效"))?)
            };
            session.check(error)?;
            Ok(result)
        }
        fn store(&self, secret: &str) -> anyhow::Result<()> {
            let session = Session::new()?;
            let scope = CString::new(self.scope.as_str())?;
            let secret = CString::new(secret)?;
            let mut error = ptr::null_mut();
            let stored = unsafe {
                secret_password_store_sync(
                    session.schema,
                    ptr::null(),
                    c"小米互联 · 小米账号".as_ptr(),
                    secret.as_ptr(),
                    session.cancellable,
                    &mut error,
                    c"installation".as_ptr(),
                    scope.as_ptr(),
                    ptr::null::<c_char>(),
                )
            };
            session.check(error)?;
            if stored == 0 {
                anyhow::bail!("账号凭据未保存，请解锁系统密钥环后重试");
            }
            Ok(())
        }
        fn clear(&self) -> anyhow::Result<()> {
            let session = Session::new()?;
            let scope = CString::new(self.scope.as_str())?;
            let mut error = ptr::null_mut();
            unsafe {
                secret_password_clear_sync(
                    session.schema,
                    session.cancellable,
                    &mut error,
                    c"installation".as_ptr(),
                    scope.as_ptr(),
                    ptr::null::<c_char>(),
                );
            }
            session.check(error)
        }
    }
}

/// Windows 凭据磁盘封套前缀：用于区分 DPAPI 加密密文与历史明文 JSON。
const WINDOWS_DPAPI_PREFIX: &str = "DPAPI_V1:";

/// 凭据落盘封套解码结果；当命中旧版本明文时标记 `needs_upgrade`，供调用方静默重加密迁移。
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, PartialEq, Eq)]
struct DecodedVaultPayload {
    plaintext: String,
    needs_upgrade: bool,
}

/// 生成与安装域绑定的 DPAPI 附加熵，防止同一用户下其他无关数据混淆。
#[cfg(any(target_os = "windows", test))]
fn dpapi_entropy_for_scope(scope: &str) -> Vec<u8> {
    format!("com.xiaomi.interconnect.vault.v1:{scope}").into_bytes()
}

/// 使用给定的加密器将凭据明文封装为 `DPAPI_V1:<base64>` 磁盘格式。
#[cfg(any(target_os = "windows", test))]
fn seal_vault_payload<F>(plaintext: &str, protect: F) -> anyhow::Result<String>
where
    F: FnOnce(&[u8]) -> anyhow::Result<Vec<u8>>,
{
    use base64::Engine;
    let cipher = protect(plaintext.as_bytes())?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(cipher);
    Ok(format!("{WINDOWS_DPAPI_PREFIX}{encoded}"))
}

/// 解封装磁盘上的凭据内容：支持 `DPAPI_V1:` 密文与旧版明文 JSON 自动识别迁移。
#[cfg(any(target_os = "windows", test))]
fn unseal_vault_payload<F>(raw: &str, unprotect: F) -> anyhow::Result<DecodedVaultPayload>
where
    F: FnOnce(&[u8]) -> anyhow::Result<Vec<u8>>,
{
    use base64::Engine;
    let trimmed = raw.trim();
    if let Some(b64) = trimmed.strip_prefix(WINDOWS_DPAPI_PREFIX) {
        let cipher = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|_| anyhow::anyhow!("Windows 凭据密文格式损坏"))?;
        let plain_bytes = unprotect(&cipher)?;
        let plaintext = String::from_utf8(plain_bytes)
            .map_err(|_| anyhow::anyhow!("Windows 凭据解密结果编码无效"))?;
        return Ok(DecodedVaultPayload {
            plaintext,
            needs_upgrade: false,
        });
    }
    // 兼容早期明文 JSON：仅接受结构合法的 JSON 对象并要求调用方立即就地重加密升级。
    if trimmed.starts_with('{') && serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
        return Ok(DecodedVaultPayload {
            plaintext: trimmed.to_owned(),
            needs_upgrade: true,
        });
    }
    anyhow::bail!("Windows 凭据文件格式不受支持或已损坏")
}

#[cfg(target_os = "windows")]
mod windows_dpapi {
    use std::ffi::c_void;
    use std::ptr;

    /// `CRYPTPROTECT_UI_FORBIDDEN`：后台服务严禁弹出交互式系统对话框。
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct CryptIntegerBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            p_data_in: *const CryptIntegerBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const CryptIntegerBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut CryptIntegerBlob,
        ) -> i32;

        fn CryptUnprotectData(
            p_data_in: *const CryptIntegerBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const CryptIntegerBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut CryptIntegerBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    /// 调用 Win32 DPAPI（当前登录用户作用域）加密字节切片，不暴露任何明文到错误消息。
    pub(super) fn protect(plain: &[u8], entropy: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut plain_buf = plain.to_vec();
        let mut entropy_buf = entropy.to_vec();
        let data_in = CryptIntegerBlob {
            cb_data: u32::try_from(plain_buf.len())
                .map_err(|_| anyhow::anyhow!("凭据内容超出 DPAPI 长度上限"))?,
            pb_data: plain_buf.as_mut_ptr(),
        };
        let entropy_blob = CryptIntegerBlob {
            cb_data: u32::try_from(entropy_buf.len())
                .map_err(|_| anyhow::anyhow!("DPAPI 熵长度溢出"))?,
            pb_data: entropy_buf.as_mut_ptr(),
        };
        let mut data_out = CryptIntegerBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        // SAFETY: 所有指针均指向当前栈帧中有效且生命周期覆盖整个调用的缓冲区。
        let ok = unsafe {
            CryptProtectData(
                &data_in,
                ptr::null(),
                &entropy_blob,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut data_out,
            )
        };
        if ok == 0 || data_out.pb_data.is_null() {
            anyhow::bail!("无法使用 Windows DPAPI 加密保存账号凭据");
        }
        // SAFETY: 成功时 `data_out.pb_data` 由 DPAPI 通过 LocalAlloc 分配，长度精确为 `cb_data`。
        let result = unsafe {
            let slice = std::slice::from_raw_parts(data_out.pb_data, data_out.cb_data as usize);
            let out = slice.to_vec();
            LocalFree(data_out.pb_data as *mut c_void);
            out
        };
        Ok(result)
    }

    /// 调用 Win32 DPAPI 解密由当前登录用户加密的凭据密文。
    pub(super) fn unprotect(cipher: &[u8], entropy: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut cipher_buf = cipher.to_vec();
        let mut entropy_buf = entropy.to_vec();
        let data_in = CryptIntegerBlob {
            cb_data: u32::try_from(cipher_buf.len())
                .map_err(|_| anyhow::anyhow!("凭据密文超出 DPAPI 长度上限"))?,
            pb_data: cipher_buf.as_mut_ptr(),
        };
        let entropy_blob = CryptIntegerBlob {
            cb_data: u32::try_from(entropy_buf.len())
                .map_err(|_| anyhow::anyhow!("DPAPI 熵长度溢出"))?,
            pb_data: entropy_buf.as_mut_ptr(),
        };
        let mut data_out = CryptIntegerBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        // SAFETY: 输入缓冲区有效，`ppsz_data_descr` 传空避免额外分配描述串。
        let ok = unsafe {
            CryptUnprotectData(
                &data_in,
                ptr::null_mut(),
                &entropy_blob,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut data_out,
            )
        };
        if ok == 0 || data_out.pb_data.is_null() {
            anyhow::bail!("无法使用 Windows DPAPI 解密账号凭据");
        }
        // SAFETY: 成功时 `data_out.pb_data` 由 DPAPI 分配，复制完成后立刻清零并释放。
        let result = unsafe {
            let slice = std::slice::from_raw_parts_mut(data_out.pb_data, data_out.cb_data as usize);
            let out = slice.to_vec();
            for b in slice.iter_mut() {
                ptr::write_volatile(b, 0);
            }
            LocalFree(data_out.pb_data as *mut c_void);
            out
        };
        Ok(result)
    }
}

#[cfg(target_os = "windows")]
impl SystemSecretStore {
    fn vault_path(&self) -> std::path::PathBuf {
        let scope: String = self
            .scope
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        crate::paths::default_data_directory()
            .join("xiaomi")
            .join(format!("credential_vault_{scope}.json"))
    }

    fn write_sealed_atomically(&self, sealed: &str) -> anyhow::Result<()> {
        let path = self.vault_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp_path = path.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&tmp_path, sealed)?;
        if std::fs::rename(&tmp_path, &path).is_err() {
            // Windows 上目标文件已存在时 rename 可能失败，回退为覆盖写并清理临时文件。
            std::fs::write(&path, sealed)?;
            let _ = std::fs::remove_file(&tmp_path);
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
impl SecretStore for SystemSecretStore {
    fn lookup(&self) -> anyhow::Result<Option<String>> {
        let path = self.vault_path();
        if !path.is_file() {
            return Ok(None);
        }
        let content = std::fs::read_to_string(&path)?;
        if content.trim().is_empty() {
            return Ok(None);
        }
        let entropy = dpapi_entropy_for_scope(&self.scope);
        let decoded = unseal_vault_payload(&content, |cipher| {
            windows_dpapi::unprotect(cipher, &entropy)
        })?;
        // 若读取到历史明文凭据，立即静默升级为 DPAPI 密文落盘。
        if decoded.needs_upgrade {
            if let Ok(sealed) = seal_vault_payload(&decoded.plaintext, |plain| {
                windows_dpapi::protect(plain, &entropy)
            }) {
                let _ = self.write_sealed_atomically(&sealed);
            }
        }
        Ok(Some(decoded.plaintext))
    }

    fn store(&self, secret: &str) -> anyhow::Result<()> {
        let entropy = dpapi_entropy_for_scope(&self.scope);
        let sealed =
            seal_vault_payload(secret, |plain| windows_dpapi::protect(plain, &entropy))?;
        self.write_sealed_atomically(&sealed)
    }

    fn clear(&self) -> anyhow::Result<()> {
        let _ = std::fs::remove_file(self.vault_path());
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl SecretStore for SystemSecretStore {
    fn lookup(&self) -> anyhow::Result<Option<String>> {
        anyhow::bail!("当前平台尚未配置安全凭据存储")
    }
    fn store(&self, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("当前平台尚未配置安全凭据存储")
    }
    fn clear(&self) -> anyhow::Result<()> {
        anyhow::bail!("当前平台尚未配置安全凭据存储")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xor_codec(data: &[u8], key: &[u8]) -> Vec<u8> {
        data.iter()
            .enumerate()
            .map(|(idx, byte)| byte ^ key[idx % key.len()])
            .collect()
    }

    #[test]
    fn dpapi_vault_envelope_roundtrips_and_never_exposes_plaintext() {
        let entropy = dpapi_entropy_for_scope("test-scope");
        let secret = r#"{"user_id":"10001","service_token":"tok_dummy_secret"}"#;
        let sealed = seal_vault_payload(secret, |plain| Ok(xor_codec(plain, &entropy)))
            .expect("seal succeeds");
        assert!(sealed.starts_with(WINDOWS_DPAPI_PREFIX));
        assert!(!sealed.contains("tok_dummy_secret"));

        let decoded = unseal_vault_payload(&sealed, |cipher| Ok(xor_codec(cipher, &entropy)))
            .expect("unseal succeeds");
        assert_eq!(decoded.plaintext, secret);
        assert!(!decoded.needs_upgrade);
    }

    #[test]
    fn dpapi_vault_envelope_marks_legacy_plaintext_json_for_upgrade() {
        let legacy = r#"{"user_id":"10001","pass_token":"legacy_dummy"}"#;
        let decoded = unseal_vault_payload(legacy, |_| {
            panic!("legacy plaintext should not invoke decryptor")
        })
        .expect("legacy plaintext accepted for migration");
        assert_eq!(decoded.plaintext, legacy);
        assert!(decoded.needs_upgrade);
    }

    #[test]
    fn dpapi_vault_envelope_rejects_corrupted_cipher_or_unknown_format() {
        assert!(unseal_vault_payload("DPAPI_V1:%%%not_base64%%%", |_| Ok(Vec::new())).is_err());
        assert!(unseal_vault_payload("plain non-json garbage", |_| Ok(Vec::new())).is_err());
        let sealed = seal_vault_payload("hello", |p| Ok(p.to_vec())).unwrap();
        assert!(unseal_vault_payload(&sealed, |_| anyhow::bail!("dpapi error")).is_err());
    }
}

