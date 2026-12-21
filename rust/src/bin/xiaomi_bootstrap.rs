//! Privacy-safe Xiaomi identity bootstrap utility.
//!
//! This binary reads the already persisted `miconnect` credential, migrates the
//! local certificate subject when required, enrols the Xiaomi device certificate,
//! and reports local certificate readiness. It never prints account
//! identifiers, cookies, certificates, keys, or device names.

use anyhow::{bail, Context};
use clipboard_sync_native::{
    continuity::identity::{
        account::{refresh_token_with_report, ServiceToken},
        bootstrap::{bootstrap_account, BootstrapStage},
    },
    host::{config::AppConfig, storage::Database},
};
use std::{path::PathBuf, process::ExitCode};

const CREDENTIAL_KEY: &str = "xiaomi_credential";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("小米身份引导失败：{}", safe_failure_reason(&error));
            ExitCode::FAILURE
        }
    }
}

fn run() -> anyhow::Result<()> {
    let options = parse_options()?;
    let data_dir = options.data_dir;
    let config = AppConfig::load_or_default(data_dir.clone());
    let database = Database::open(&config.db_path()).context("open local application database")?;
    let credential_json = database
        .get_kv(CREDENTIAL_KEY)
        .context("read persisted Xiaomi credential")?
        .context("no persisted Xiaomi miconnect credential")?;
    let mut credential: ServiceToken =
        serde_json::from_str(&credential_json).context("parse persisted Xiaomi credential")?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("create Xiaomi bootstrap runtime")?;
    if options.force_refresh {
        println!("引导阶段：强制刷新小米账号会话");
        let refreshed = runtime
            .block_on(refresh_token_with_report(&credential))
            .context("force-refresh Xiaomi miconnect credential")?;
        println!(
            "加密账号标识来源：{}；本次刷新是否变化：{}。",
            refreshed.c_user_id_source.as_str(),
            if refreshed.c_user_id_changed {
                "是"
            } else {
                "否"
            }
        );
        credential = refreshed.token;
        persist_credential(&database, &credential)?;
        println!("小米账号会话已安全刷新并保存。");
    }

    let result = runtime.block_on(bootstrap_account(
        &credential,
        &data_dir,
        &config.device_name,
        |stage| println!("引导阶段：{}", stage_label(stage)),
    ))?;

    if let Some(refreshed) = result.refreshed_credential {
        let json = serde_json::to_string(&refreshed)
            .context("serialize automatically refreshed Xiaomi credential")?;
        database
            .set_kv(CREDENTIAL_KEY, &json)
            .context("persist automatically refreshed Xiaomi credential")?;
        println!("小米账号会话已安全刷新并保存。");
    }

    if !result.certificate_enrolled {
        bail!("bootstrap completed without an enrolled device certificate");
    }

    println!("小米 PC 设备证书已就绪。");
    Ok(())
}

#[derive(Default)]
struct Options {
    data_dir: PathBuf,
    force_refresh: bool,
}

fn parse_options() -> anyhow::Result<Options> {
    let mut args = std::env::args_os().skip(1);
    let mut selected = None;
    let mut force_refresh = false;
    while let Some(argument) = args.next() {
        if argument == "--data-dir" {
            let value = args.next().context("--data-dir requires a path")?;
            if selected.replace(PathBuf::from(value)).is_some() {
                bail!("--data-dir may be specified only once");
            }
        } else if argument == "--force-refresh" {
            if force_refresh {
                bail!("--force-refresh may be specified only once");
            }
            force_refresh = true;
        } else if argument == "--help" || argument == "-h" {
            println!("用法: xiaomi_bootstrap [--data-dir PATH] [--force-refresh]");
            std::process::exit(0);
        } else {
            bail!("unknown argument");
        }
    }

    let data_dir = match selected {
        Some(path) => path,
        None => {
            let home = std::env::var_os("HOME").context("HOME is not set")?;
            PathBuf::from(home).join(".local/share/clipboard-sync")
        }
    };
    Ok(Options {
        data_dir,
        force_refresh,
    })
}

fn persist_credential(database: &Database, credential: &ServiceToken) -> anyhow::Result<()> {
    let json =
        serde_json::to_string(credential).context("serialize refreshed Xiaomi credential")?;
    database
        .set_kv(CREDENTIAL_KEY, &json)
        .context("persist refreshed Xiaomi credential")
}

fn stage_label(stage: BootstrapStage) -> &'static str {
    match stage {
        BootstrapStage::LoadingLocalIdentity => "检查本机设备身份",
        BootstrapStage::EnrollingCertificate => "注册小米设备证书",
        BootstrapStage::RefreshingCredential => "刷新小米账号会话",
    }
}

fn safe_failure_reason(error: &anyhow::Error) -> String {
    let certificate_stage = error
        .chain()
        .find_map(|cause| match cause.to_string().as_str() {
            "request Xiaomi level-2 certificate" => Some("二级证书"),
            "request Xiaomi level-3 certificate" => Some("设备证书"),
            _ => None,
        });

    for cause in error.chain() {
        let message = cause.to_string();
        const SAFE_REMOTE_PREFIXES: &[&str] = &[
            "Xiaomi IDM HTTP status ",
            "Xiaomi service-login refresh HTTP status ",
            "Xiaomi service-login refresh returned code ",
            "Xiaomi level-2 certificate request returned code ",
            "Xiaomi level-3 certificate request returned code ",
        ];
        if SAFE_REMOTE_PREFIXES
            .iter()
            .any(|prefix| message.starts_with(prefix))
            && message
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b" -(),".contains(&byte))
        {
            return match certificate_stage {
                Some(stage) => format!("{stage}请求被远端服务拒绝（{message}）"),
                None => format!("远端服务拒绝了请求（{message}）"),
            };
        }
    }

    let text = error
        .chain()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();

    let reason = if text.contains("no persisted") {
        "本地没有可用的小米账号凭据，请先在应用中完成登录"
    } else if text.contains("credential") || text.contains("authentication") || text.contains("401")
    {
        "小米账号会话无效或已过期"
    } else if text.contains("certificate") || text.contains("cert") || text.contains("enrol") {
        "小米设备证书注册或校验未通过"
    } else if text.contains("cloud") || text.contains("device-manager") || text.contains("lyra") {
        "无法刷新小米同账号设备记录"
    } else if text.contains("database") || text.contains("sqlite") {
        "无法读取或更新本地安全存储"
    } else if text.contains("network") || text.contains("connect") || text.contains("dns") {
        "网络连接失败"
    } else {
        "本地身份准备或远端服务调用失败"
    };
    reason.to_owned()
}
