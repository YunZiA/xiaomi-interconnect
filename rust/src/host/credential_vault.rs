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
        scope: scope.to_owned(),
    })
}
pub struct SystemSecretStore {
    #[allow(dead_code)]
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

#[cfg(not(target_os = "linux"))]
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
    use std::cell::RefCell;
    struct FakeStore {
        value: RefCell<Option<String>>,
        fail: bool,
    }
    impl SecretStore for FakeStore {
        fn lookup(&self) -> anyhow::Result<Option<String>> {
            Ok(self.value.borrow().clone())
        }
        fn store(&self, secret: &str) -> anyhow::Result<()> {
            if self.fail {
                anyhow::bail!("locked");
            }
            *self.value.borrow_mut() = Some(secret.to_owned());
            Ok(())
        }
        fn clear(&self) -> anyhow::Result<()> {
            if self.fail {
                anyhow::bail!("locked");
            }
            self.value.borrow_mut().take();
            Ok(())
        }
    }
    #[derive(serde::Serialize, serde::Deserialize)]
    struct TestCredential {
        sid: String,
        user_id: String,
    }
    impl StoredCredential for TestCredential {
        fn is_valid_credential(&self) -> bool {
            self.sid == "miconnect" && !self.user_id.is_empty()
        }
    }
    fn token() -> TestCredential {
        TestCredential {
            sid: "miconnect".into(),
            user_id: "test".into(),
        }
    }
    fn database() -> (Database, std::path::PathBuf) {
        let directory =
            std::env::temp_dir().join(format!("clipboard-vault-test-{}", uuid::Uuid::new_v4()));
        let db = Database::open(&directory.join("clipboard.db")).unwrap();
        (db, directory)
    }
    #[test]
    fn migrates_only_after_verified_keyring_storage() {
        let (db, directory) = database();
        db.set_kv(LEGACY_KEY, &serde_json::to_string(&token()).unwrap())
            .unwrap();
        let vault = CredentialVault::new(FakeStore {
            value: RefCell::new(None),
            fail: false,
        });
        assert!(vault.load::<TestCredential>(&db).unwrap().is_some());
        assert!(db.get_kv(LEGACY_KEY).unwrap().is_none());
        assert!(vault.store.lookup().unwrap().is_some());
        drop(db);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn failed_migration_preserves_legacy_copy() {
        let (db, directory) = database();
        db.set_kv(LEGACY_KEY, &serde_json::to_string(&token()).unwrap())
            .unwrap();
        let vault = CredentialVault::new(FakeStore {
            value: RefCell::new(None),
            fail: true,
        });
        assert!(vault.load::<TestCredential>(&db).is_err());
        assert!(db.get_kv(LEGACY_KEY).unwrap().is_some());
        drop(db);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn failed_keyring_delete_cannot_resurrect_logged_out_account() {
        let (db, directory) = database();
        let vault = CredentialVault::new(FakeStore {
            value: RefCell::new(Some(serde_json::to_string(&token()).unwrap())),
            fail: true,
        });
        assert!(vault.clear(&db).is_err());
        assert!(vault.load::<TestCredential>(&db).unwrap().is_none());
        drop(db);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
