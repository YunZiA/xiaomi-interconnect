//! 本机 X25519 设备密钥对，持久化在数据目录下。
//!
//! 私钥在 Unix 上以 0600 落盘；Windows 依赖用户配置目录自身的 ACL。

use std::{fs, path::Path};

use x25519_dalek::{PublicKey, StaticSecret};

pub struct KeyManager {
    secret: StaticSecret,
    public: PublicKey,
}

impl KeyManager {
    fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(&mut rand::rng());
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    pub fn load_or_generate(key_path: &Path) -> anyhow::Result<Self> {
        let secret_path = key_path.join("secret_key");
        let public_path = key_path.join("public_key");

        if secret_path.exists() && public_path.exists() {
            let secret_bytes = hex::decode(fs::read_to_string(&secret_path)?.trim())?;
            let bytes: [u8; 32] = secret_bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid device key length"))?;
            let secret = StaticSecret::from(bytes);
            let public = PublicKey::from(&secret);
            return Ok(Self { secret, public });
        }

        let km = Self::generate();
        fs::create_dir_all(key_path)?;
        fs::write(&secret_path, hex::encode(km.secret.as_bytes()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&secret_path, fs::Permissions::from_mode(0o600))?;
        }
        fs::write(&public_path, hex::encode(km.public.as_bytes()))?;
        Ok(km)
    }

    pub fn public_key_hex(&self) -> String {
        hex::encode(self.public.as_bytes())
    }
}
