//! Privacy-safe probe for Xiaomi's Lyra DeviceManager endpoint.
//!
//! This isolates the common Passport cookie/encryption/signature transport from
//! certificate enrolment. It never prints account identifiers, device IDs,
//! cloud records, cookies, request bodies, or cryptographic material.

use anyhow::{bail, Context};
use clipboard_sync_native::{
    continuity::identity::{
        account::ServiceToken,
        bootstrap::BootstrapPaths,
        device_registry::{DeviceManagerClient, PullType},
        idm_http::PassportAuth,
        profile::{LinuxDeviceProfile, LinuxHardwareDescriptor},
    },
    host::{config::AppConfig, storage::Database},
};
use std::{path::PathBuf, process::ExitCode};

const CREDENTIAL_KEY: &str = "xiaomi_credential";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("小米云通道探测失败：{}", safe_failure_reason(&error));
            ExitCode::FAILURE
        }
    }
}

fn run() -> anyhow::Result<()> {
    let data_dir = parse_data_dir()?;
    let config = AppConfig::load_or_default(data_dir.clone());
    let database = Database::open(&config.db_path()).context("open local application database")?;
    let credential_json = database
        .get_kv(CREDENTIAL_KEY)
        .context("read persisted Xiaomi credential")?
        .context("no persisted Xiaomi miconnect credential")?;
    let credential: ServiceToken =
        serde_json::from_str(&credential_json).context("parse persisted Xiaomi credential")?;

    let bootstrap_paths = BootstrapPaths::for_data_dir(&data_dir);
    let profile = LinuxDeviceProfile::load_or_create(
        &bootstrap_paths.profile,
        &LinuxHardwareDescriptor::detect(),
    )
    .context("load Linux Xiaomi device profile")?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("create Xiaomi cloud probe runtime")?;
    let devices = runtime.block_on(async {
        let client = DeviceManagerClient::online(PassportAuth::from_token(&credential))?;
        client
            .pull_devices(&profile.device_id_hash_base64(), 100, PullType::Default)
            .await
    })?;

    println!("小米 DeviceManager 加密鉴权通道可用。");
    println!("同账号云设备记录数量：{}。", devices.len());
    Ok(())
}

fn parse_data_dir() -> anyhow::Result<PathBuf> {
    let mut args = std::env::args_os().skip(1);
    let mut selected = None;
    while let Some(argument) = args.next() {
        if argument == "--data-dir" {
            let value = args.next().context("--data-dir requires a path")?;
            if selected.replace(PathBuf::from(value)).is_some() {
                bail!("--data-dir may be specified only once");
            }
        } else if argument == "--help" || argument == "-h" {
            println!("用法: xiaomi_cloud_probe [--data-dir PATH]");
            std::process::exit(0);
        } else {
            bail!("unknown argument");
        }
    }

    match selected {
        Some(path) => Ok(path),
        None => {
            let home = std::env::var_os("HOME").context("HOME is not set")?;
            Ok(PathBuf::from(home).join(".local/share/clipboard-sync"))
        }
    }
}

fn safe_failure_reason(error: &anyhow::Error) -> String {
    for cause in error.chain() {
        let message = cause.to_string();
        if message.starts_with("Xiaomi IDM HTTP status ")
            && message
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b" -(),".contains(&byte))
        {
            return format!("远端服务拒绝了请求（{message}）");
        }
    }

    let text = error
        .chain()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let reason = if text.contains("no persisted") {
        "本地没有可用的小米账号凭据"
    } else if text.contains("credential") || text.contains("authentication") {
        "小米账号凭据不可用"
    } else if text.contains("profile") || text.contains("device") {
        "本机小米设备身份不可用"
    } else if text.contains("database") || text.contains("sqlite") {
        "无法读取本地安全存储"
    } else if text.contains("network") || text.contains("connect") || text.contains("dns") {
        "网络连接失败"
    } else {
        "DeviceManager 请求失败"
    };
    reason.to_owned()
}
