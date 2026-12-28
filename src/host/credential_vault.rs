//! 系统密钥环凭据存储，支持从旧版 SQLite 明文/键值表平滑迁移与校验。
//! 后端错误消息刻意不携带任何密钥原文或 D-Bus 载荷。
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

impl SecretStore for Box<dyn SecretStore + Send + Sync> {
    fn lookup(&self) -> anyhow::Result<Option<String>> {
        (**self).lookup()
    }

    fn store(&self, secret: &str) -> anyhow::Result<()> {
        (**self).store(secret)
    }

    fn clear(&self) -> anyhow::Result<()> {
        (**self).clear()
    }
}

/// 进程内内存凭据存储，供单元测试与隔离运行时使用，避免触碰宿主系统密钥环。
pub struct MemorySecretStore {
    secret: crate::host::lock_policy::CriticalMutex<Option<String>>,
}

impl Default for MemorySecretStore {
    fn default() -> Self {
        Self::new()
    }
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self {
            secret: crate::host::lock_policy::CriticalMutex::new(None, "内存凭据存储"),
        }
    }
}

impl SecretStore for MemorySecretStore {
    fn lookup(&self) -> anyhow::Result<Option<String>> {
        let guard = self.secret.lock()?;
        Ok(guard.clone())
    }

    fn store(&self, secret: &str) -> anyhow::Result<()> {
        let mut guard = self.secret.lock()?;
        *guard = Some(secret.to_owned());
        Ok(())
    }

    fn clear(&self) -> anyhow::Result<()> {
        let mut guard = self.secret.lock()?;
        *guard = None;
        Ok(())
    }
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
        // 必须在密钥环成功回读校验后，才允许删除唯一可用的旧副本。
        if self.store.lookup()?.as_deref() != Some(secret.as_str()) {
            anyhow::bail!("系统密钥环未能验证保存结果，旧凭据已保留");
        }
        db.delete_kv(LEGACY_KEY)?;
        db.delete_kv(LOGGED_OUT_KEY)?;
        Ok(())
    }

    pub fn load<T: StoredCredential>(&self, db: &Database) -> anyhow::Result<Option<T>> {
        // 若此前清除密钥环失败，绝不能静默把用户重新登录回来。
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
        // 先持久化注销标记，再执行可能在密钥环锁定时失败的删除操作。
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

pub fn system_vault(
    scope: &str,
    data_dir: &std::path::Path,
) -> CredentialVault<Box<dyn SecretStore + Send + Sync>> {
    CredentialVault::new(Box::new(system_secret_store(scope, data_dir)))
}

/// 构造基于进程内内存存储的凭据库，供测试与隔离运行时避免触碰宿主系统密钥环。
pub fn memory_vault() -> CredentialVault<Box<dyn SecretStore + Send + Sync>> {
    CredentialVault::new(Box::new(MemorySecretStore::new()))
}

/// 与账号令牌使用同一系统密钥环后端，但按独立 scope 存取其他敏感凭据。
pub fn system_secret_store(scope: &str, _data_dir: &std::path::Path) -> SystemSecretStore {
    SystemSecretStore {
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        scope: scope.to_owned(),
        #[cfg(target_os = "windows")]
        data_dir: _data_dir.to_path_buf(),
    }
}
pub struct SystemSecretStore {
    /// 按设备身份隔离凭据的安装域标识（Linux 对应 libsecret schema 属性，macOS 对应 Keychain `kSecAttrAccount`）。
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    scope: String,
    #[cfg(target_os = "windows")]
    data_dir: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::ptr;
    use std::time::Duration;

    // 使用不透明指针，将 libsecret/GLib 的 ABI 布局隔离在其自身动态库内。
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
            // SAFETY: 名称均为静态 NUL 结尾字面量；属性类型 `0` 对应 `SECRET_SCHEMA_ATTRIBUTE_STRING`，末尾以空指针哨兵结束。
            let schema = unsafe {
                secret_schema_new(
                    c"com.xiaomi.interconnect.Account".as_ptr(),
                    0,
                    c"installation".as_ptr(),
                    0 as c_int,
                    ptr::null::<c_char>(),
                )
            };
            // SAFETY: `g_cancellable_new` 无前置条件，分配新的 GObject `GCancellable`（引用计数 1），由本对象或下方失败路径释放。
            let cancellable = unsafe { g_cancellable_new() };
            if schema.is_null() || cancellable.is_null() {
                // SAFETY: 仅对非空指针释放一次，避免初始化部分失败时泄漏。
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
            // GCancellable 线程安全；Drop 会先 join 超时线程再 unref，确保超时线程不会解引用已释放的 GObject。
            let pointer = cancellable as usize;
            let timeout = std::thread::spawn(move || {
                if matches!(
                    wait.recv_timeout(Duration::from_secs(8)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    // SAFETY: `GCancellable` 为线程安全 GObject，且 `Session::drop` 先 `join` 本线程再调用 `g_object_unref`，指针必然有效。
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
                // SAFETY: `error` 为 libsecret 失败时通过输出参数分配的 `GError*`，此处仅释放一次。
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
            // SAFETY: 超时线程已 `join` 结束，`self.schema` 与 `self.cancellable` 均由本 `Session` 独占所有权且仅在析构中释放一次。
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
            // SAFETY: `session.schema` 与 `session.cancellable` 有效，键值对均为以 NUL 结尾的有效 C 字符串并以空指针哨兵终止。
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
                // SAFETY: 已确认 `value` 非空，指向 libsecret 分配的以 NUL 结尾的凭据字符串，在下方 `secret_password_free` 前有效。
                let result = unsafe { CStr::from_ptr(value) }.to_str().map(str::to_owned);
                // SAFETY: `value` 由 `secret_password_lookup_sync` 分配，拷贝完成后仅释放一次。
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
            // SAFETY: `session.schema` 与 `session.cancellable` 有效，`secret`、`scope` 与静态标签均为有效 C 字符串且变参列表以空指针终止。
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
            // SAFETY: `session.schema` 与 `session.cancellable` 有效，`scope` 为以 NUL 结尾的有效 C 字符串且变参列表以空指针终止。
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
        self.data_dir
            .join("xiaomi")
            .join(format!("credential_vault_{scope}.json"))
    }

    fn write_sealed_atomically(&self, sealed: &str) -> anyhow::Result<()> {
        crate::host::atomic_file::write(&self.vault_path(), sealed.as_bytes())?;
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

/// macOS Keychain 通用密码项使用的固定服务名。
#[cfg(any(target_os = "macos", test))]
const MACOS_KEYCHAIN_SERVICE: &str = "com.xiaomi.interconnect";

/// macOS Security 框架 `errSecSuccess` 状态码。
#[cfg(any(target_os = "macos", test))]
const MACOS_ERR_SEC_SUCCESS: i32 = 0;

/// macOS Security 框架 `errSecItemNotFound` 状态码。
#[cfg(any(target_os = "macos", test))]
const MACOS_ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

/// 校验 macOS Keychain 账户标识（scope）非空且不含 NUL 控制字符。
#[cfg(any(target_os = "macos", test))]
fn validate_macos_keychain_account(scope: &str) -> anyhow::Result<&str> {
    let trimmed = scope.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        anyhow::bail!("macOS 钥匙串凭据作用域无效");
    }
    Ok(trimmed)
}

/// 将 `SecItemCopyMatching` 返回码映射为是否存在记录，错误消息不携带任何凭据明文。
#[cfg(any(target_os = "macos", test))]
fn classify_macos_lookup_status(status: i32) -> anyhow::Result<bool> {
    match status {
        MACOS_ERR_SEC_SUCCESS => Ok(true),
        MACOS_ERR_SEC_ITEM_NOT_FOUND => Ok(false),
        code => anyhow::bail!("无法从 macOS 钥匙串读取凭据 (status={code})"),
    }
}

/// 将 `SecItemDelete` 返回码归一化为清理结果，未命中记录视为已清理。
#[cfg(any(target_os = "macos", test))]
fn classify_macos_clear_status(status: i32) -> anyhow::Result<()> {
    match status {
        MACOS_ERR_SEC_SUCCESS | MACOS_ERR_SEC_ITEM_NOT_FOUND => Ok(()),
        code => anyhow::bail!("无法从 macOS 钥匙串删除凭据 (status={code})"),
    }
}

#[cfg(target_os = "macos")]
mod macos_keychain {
    use super::*;
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::data::CFData;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::string::CFString;
    use core_foundation_sys::base::CFTypeRef;
    use core_foundation_sys::data::CFDataRef;
    use core_foundation_sys::string::CFStringRef;
    use security_framework_sys::access_control::kSecAttrAccessibleAfterFirstUnlock;
    use security_framework_sys::base::{errSecDuplicateItem, errSecItemNotFound, errSecSuccess};
    use security_framework_sys::item::{
        kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword, kSecMatchLimit,
        kSecReturnData, kSecValueData,
    };
    use security_framework_sys::keychain_item::{
        SecItemAdd, SecItemCopyMatching, SecItemDelete, SecItemUpdate,
    };
    use std::ptr;

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        static kSecAttrAccessible: CFStringRef;
        static kSecMatchLimitOne: CFStringRef;
    }

    /// 借用框架导出的全局 `CFStringRef` 常量。
    unsafe fn cf_const(raw: CFStringRef) -> CFString {
        // SAFETY: `raw` 为系统 Security 框架静态常量指针，符合 Get Rule。
        unsafe { CFString::wrap_under_get_rule(raw) }
    }

    fn base_query_pairs(account: &str) -> Vec<(CFString, CFType)> {
        // SAFETY: Security 框架静态键/值常量在进程生命周期内恒有效。
        unsafe {
            vec![
                (
                    cf_const(kSecClass),
                    cf_const(kSecClassGenericPassword).as_CFType(),
                ),
                (
                    cf_const(kSecAttrService),
                    CFString::new(MACOS_KEYCHAIN_SERVICE).as_CFType(),
                ),
                (cf_const(kSecAttrAccount), CFString::new(account).as_CFType()),
            ]
        }
    }

    impl SecretStore for SystemSecretStore {
        fn lookup(&self) -> anyhow::Result<Option<String>> {
            let account = validate_macos_keychain_account(&self.scope)?;
            let mut pairs = base_query_pairs(account);
            // SAFETY: Security 框架静态键/值常量在进程生命周期内恒有效。
            unsafe {
                pairs.push((cf_const(kSecReturnData), CFBoolean::true_value().as_CFType()));
                pairs.push((
                    cf_const(kSecMatchLimit),
                    cf_const(kSecMatchLimitOne).as_CFType(),
                ));
            }
            let query = CFDictionary::from_CFType_pairs(&pairs);
            let mut result: CFTypeRef = ptr::null();
            // SAFETY: `query` 为有效的 CFDictionaryRef，`result` 为可写输出指针。
            let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
            if !classify_macos_lookup_status(status)? || result.is_null() {
                return Ok(None);
            }
            // SAFETY: `SecItemCopyMatching` 在 `kSecReturnData = true` 且成功时返回新持有的 `CFDataRef`（Create Rule）。
            let data = unsafe { CFData::wrap_under_create_rule(result as CFDataRef) };
            let secret = String::from_utf8(data.bytes().to_vec())
                .map_err(|_| anyhow::anyhow!("macOS 钥匙串凭据编码无效"))?;
            Ok(Some(secret))
        }

        fn store(&self, secret: &str) -> anyhow::Result<()> {
            let account = validate_macos_keychain_account(&self.scope)?;
            let query = CFDictionary::from_CFType_pairs(&base_query_pairs(account));
            let secret_data = CFData::from_buffer(secret.as_bytes());
            // SAFETY: Security 框架静态键/值常量在进程生命周期内恒有效。
            let update_pairs = unsafe {
                vec![
                    (cf_const(kSecValueData), secret_data.as_CFType()),
                    (
                        cf_const(kSecAttrAccessible),
                        cf_const(kSecAttrAccessibleAfterFirstUnlock).as_CFType(),
                    ),
                ]
            };
            let update_attrs = CFDictionary::from_CFType_pairs(&update_pairs);

            // 先尝试原地更新，不存在时再新增；若并发新增命中重复项，回退一次更新。
            // SAFETY: 两个字典均由 `CFDictionary` 在当前作用域内保有有效生命周期。
            let mut status = unsafe {
                SecItemUpdate(
                    query.as_concrete_TypeRef(),
                    update_attrs.as_concrete_TypeRef(),
                )
            };
            if status == errSecItemNotFound {
                let mut add_pairs = base_query_pairs(account);
                add_pairs.extend(update_pairs);
                let add_attrs = CFDictionary::from_CFType_pairs(&add_pairs);
                // SAFETY: `add_attrs` 有效，`result` 传空表示不需要返回引用。
                status = unsafe { SecItemAdd(add_attrs.as_concrete_TypeRef(), ptr::null_mut()) };
                if status == errSecDuplicateItem {
                    // SAFETY: 同上，并发写入竞争时以最新凭据覆盖。
                    status = unsafe {
                        SecItemUpdate(
                            query.as_concrete_TypeRef(),
                            update_attrs.as_concrete_TypeRef(),
                        )
                    };
                }
            }
            if status != errSecSuccess {
                anyhow::bail!("无法保存凭据到 macOS 钥匙串 (status={status})");
            }
            Ok(())
        }

        fn clear(&self) -> anyhow::Result<()> {
            let account = validate_macos_keychain_account(&self.scope)?;
            let query = CFDictionary::from_CFType_pairs(&base_query_pairs(account));
            // SAFETY: `query` 为有效的 CFDictionaryRef。
            let status = unsafe { SecItemDelete(query.as_concrete_TypeRef()) };
            classify_macos_clear_status(status)
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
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

    #[test]
    fn macos_keychain_status_classification_and_account_validation() {
        assert_eq!(MACOS_KEYCHAIN_SERVICE, "com.xiaomi.interconnect");
        assert_eq!(classify_macos_lookup_status(MACOS_ERR_SEC_SUCCESS).unwrap(), true);
        assert_eq!(
            classify_macos_lookup_status(MACOS_ERR_SEC_ITEM_NOT_FOUND).unwrap(),
            false
        );
        let err = classify_macos_lookup_status(-25293).unwrap_err().to_string();
        assert!(err.contains("-25293"));
        assert!(!err.contains("secret"));

        assert!(classify_macos_clear_status(MACOS_ERR_SEC_SUCCESS).is_ok());
        assert!(classify_macos_clear_status(MACOS_ERR_SEC_ITEM_NOT_FOUND).is_ok());
        assert!(classify_macos_clear_status(-25293).is_err());

        assert_eq!(
            validate_macos_keychain_account("  mock-device-scope  ").unwrap(),
            "mock-device-scope"
        );
        assert!(validate_macos_keychain_account("   ").is_err());
        assert!(validate_macos_keychain_account("bad\0scope").is_err());
    }

    #[test]
    fn memory_vault_roundtrips_without_touching_system_keychain() {
        #[derive(Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
        struct DummyCred {
            uid: String,
        }
        impl StoredCredential for DummyCred {
            fn is_valid_credential(&self) -> bool {
                !self.uid.is_empty()
            }
        }

        let dir = std::env::temp_dir().join(format!("memory-vault-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open(&dir.join("vault.db")).unwrap();
        let vault = memory_vault();

        assert_eq!(vault.load::<DummyCred>(&db).unwrap(), None);
        let cred = DummyCred {
            uid: "fixture-uid".into(),
        };
        vault.save(&db, &cred).unwrap();
        assert_eq!(vault.load::<DummyCred>(&db).unwrap(), Some(cred));
        vault.clear(&db).unwrap();
        assert_eq!(vault.load::<DummyCred>(&db).unwrap(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

