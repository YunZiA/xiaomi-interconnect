//! 跨进程只传随机关联号。任务上下文随 Future 轮询切换，阻塞池和独立线程显式继承。
use serde::{Deserialize, Serialize};
use std::{future::Future, time::Instant};

pub(crate) use crate::application_events::commands::Operation;

/// 会话号标记一次客户端连接，追踪号标记单次请求及其派生工作。二者不含业务标识。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Trace {
    pub(crate) operation: Operation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) command: Option<crate::application_events::commands::CommandName>,
    #[serde(with = "identifier")]
    pub(crate) trace_id: u128,
    #[serde(with = "identifier")]
    pub(crate) session_id: u128,
}

mod identifier {
    use serde::{Deserialize, Deserializer, Serializer};
    pub(super) fn serialize<S: Serializer>(id: &u128, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("{id:032x}"))
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<u128, D::Error> {
        let text = String::deserialize(de)?;
        if text.len() != 32 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(serde::de::Error::custom("无效的日志关联号"));
        }
        u128::from_str_radix(&text, 16).map_err(serde::de::Error::custom)
    }
}

tokio::task_local! {
    static CURRENT: Trace;
    static STEP: Step;
}

const CHILD_CONTEXT: &str = "XI_LOG_CONTEXT";
static CHILD: std::sync::OnceLock<Trace> = std::sync::OnceLock::new();

impl Trace {
    pub(crate) fn new(operation: Operation, session_id: u128) -> Self {
        Self {
            operation,
            command: None,
            trace_id: uuid::Uuid::new_v4().as_u128(),
            session_id,
        }
    }

    pub(crate) fn current() -> Option<Self> {
        CURRENT
            .try_with(|t| *t)
            .ok()
            .or_else(|| CHILD.get().copied())
    }

    /// 独立确认和投屏窗口各自只服务一次操作，可为它们的渲染线程提供进程级兜底。
    pub(crate) fn pass_to(self, command: &mut std::process::Command) {
        if let Ok(json) = serde_json::to_string(&self) {
            command.env(CHILD_CONTEXT, json);
        }
    }

    pub(super) fn receive_child() {
        if let Some(trace) = std::env::var(CHILD_CONTEXT)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
        {
            let _ = CHILD.set(trace);
        }
    }

    pub(crate) fn request(operation: Operation, session_id: u128) -> Self {
        if operation == Operation::Confirm {
            if let Some(trace) = CHILD.get() {
                return *trace;
            }
        }
        Self::new(operation, session_id)
    }

    pub(crate) fn background(operation: Operation) -> Self {
        Self::current().unwrap_or_else(|| Self::new(operation, uuid::Uuid::new_v4().as_u128()))
    }

    pub(crate) fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        CURRENT.scope(self, future)
    }

    pub(crate) fn run<T>(self, work: impl FnOnce() -> T) -> T {
        CURRENT.sync_scope(self, work)
    }

    /// 必须在提交工作时捕获，线程复用时不能从执行工作者上读取上次请求。
    pub(crate) fn inherit<T>(work: impl FnOnce() -> T) -> impl FnOnce() -> T {
        let parent = Self::current();
        move || match parent {
            Some(trace) => trace.run(work),
            None => work(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Reason {
    NotLoggedIn,
    Login,
    Offline,
    Unsupported,
    Permission,
    Disabled,
    Rejected,
    Timeout,
    Cancelled,
    InvalidInput,
    AlreadyExists,
    Internal,
    Unavailable,
    Unconfirmed,
    Authentication,
    Disconnected,
    Backpressure,
    Transport,
    NotFound,
    InvalidState,
}

impl Reason {
    /// 仅允许 SDK 的稳定错误码进入日志，动态错误上下文和对端提供的字符串不透传。
    pub(crate) fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "invalid_argument" => Self::InvalidInput,
            "invalid_state" => Self::InvalidState,
            "not_found" => Self::NotFound,
            "service_unavailable" => Self::Unavailable,
            "not_supported" => Self::Unsupported,
            "authentication_failed" => Self::Authentication,
            "disconnected" => Self::Disconnected,
            "backpressure" => Self::Backpressure,
            "timeout" => Self::Timeout,
            "cancelled" => Self::Cancelled,
            "transport" => Self::Transport,
            "internal" => Self::Internal,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Stage {
    Client,
    Server,
    BatchItem,
    Wlan,
    Express,
    Ble,
    P2p,
    Connect,
    Fallback,
    Publish,
}

/// 只允许已知业务线路组合，避免把设备地址或路由详情写入诊断包。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum FallbackRoute {
    WlanToBle,
    WlanToExpress,
    ExpressToBle,
    P2pToBle,
    P2pToWlan,
}

impl FallbackRoute {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::WlanToBle => "WLAN → BLE",
            Self::WlanToExpress => "WLAN → Express",
            Self::ExpressToBle => "Express → BLE",
            Self::P2pToBle => "P2P → BLE",
            Self::P2pToWlan => "P2P → WLAN",
        }
    }
}

/// 仅阶段结束事件带单调时钟测得的耗时。回退单独计数，不计入失败和平均耗时。
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Step {
    pub(crate) stage: Stage,
    pub(crate) elapsed_ms: Option<u64>,
    pub(crate) reason: Option<Reason>,
    /// 旧版回退记录没有线路信息，读取时保留原始状态。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) route: Option<FallbackRoute>,
}

impl Step {
    pub(super) fn current() -> Option<Self> {
        STEP.try_with(|s| *s).ok()
    }
}

pub(crate) struct Timer(Stage, Instant);

impl Timer {
    pub(crate) fn start(stage: Stage) -> Self {
        let timer = Self(stage, Instant::now());
        STEP.sync_scope(
            Step {
                stage,
                elapsed_ms: None,
                reason: None,
                route: None,
            },
            || {
                if Trace::current().is_some_and(|t| t.operation == Operation::ReadDomain) {
                    tracing::debug!("开始读取领域快照");
                } else {
                    tracing::info!("开始执行");
                }
            },
        );
        timer
    }

    pub(crate) fn finish(self, reason: Option<Reason>) {
        let step = Step {
            stage: self.0,
            elapsed_ms: Some(self.1.elapsed().as_millis() as u64),
            reason,
            route: None,
        };
        STEP.sync_scope(step, || {
            if reason.is_some() {
                tracing::warn!("执行未完成");
            } else if Trace::current().is_some_and(|t| t.operation == Operation::ReadDomain) {
                tracing::debug!("读取领域快照成功");
            } else {
                tracing::info!("执行成功");
            }
        });
    }

    /// 只在业务实际切换线路时调用，避免把被策略拒绝的重试计为回退。
    pub(crate) fn fallback(route: FallbackRoute, reason: Reason) {
        STEP.sync_scope(
            Step {
                stage: Stage::Fallback,
                elapsed_ms: None,
                reason: Some(reason),
                route: Some(route),
            },
            || {
                tracing::info!("切换传输线路");
            },
        );
    }
}
