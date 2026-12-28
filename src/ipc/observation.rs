//! 只映射强类型操作与错误分类，禁止序列化或调试输出请求参数、应答和内部错误文本。
use super::protocol::RpcRequest;
use crate::{
    application_api::{AppError, AppResult},
    application_events::commands::{command_names, CommandName},
    host::logging::{Operation, Reason, Stage, Timer, Trace},
};

macro_rules! identify_command {
    ($($group:ident => [$($name:ident),*]),*) => {
        fn identity(&self) -> (Operation, CommandName) {
            match self {
                $($(Self::$name { .. } => (Operation::$group, CommandName::$name),)*)*
            }
        }
    };
}

impl RpcRequest {
    command_names!(identify_command);

    pub(super) fn trace(&self, session_id: u128) -> Trace {
        let (operation, command) = self.identity();
        Trace {
            operation,
            command: Some(command),
            ..Trace::request(operation, session_id)
        }
    }

    /// 对端只决定关联号，事件名称以接收到的实际指令为准。
    pub(super) fn received_trace(&self, peer: Option<Trace>, session_id: u128) -> Trace {
        let (operation, command) = self.identity();
        Trace {
            operation,
            command: Some(command),
            ..peer.unwrap_or_else(|| Trace::new(operation, session_id))
        }
    }
}

fn classify(error: &AppError) -> Reason {
    match error {
        AppError::NotLoggedIn => Reason::NotLoggedIn,
        AppError::Login(_) => Reason::Login,
        AppError::DeviceOffline => Reason::Offline,
        AppError::UnsupportedDevice => Reason::Unsupported,
        AppError::PermissionDenied => Reason::Permission,
        AppError::ServiceDisabled => Reason::Disabled,
        AppError::TransferRejected => Reason::Rejected,
        AppError::Timeout => Reason::Timeout,
        AppError::Cancelled => Reason::Cancelled,
        AppError::InvalidInput => Reason::InvalidInput,
        AppError::FileAlreadyExists => Reason::AlreadyExists,
        AppError::PreconditionFailed(_) => Reason::InvalidState,
        AppError::CloudAuthorizationRequired(_) => Reason::Permission,
        AppError::RemoteFileConnectFailed(_) => Reason::Unavailable,
        AppError::Internal(_) => Reason::Internal,
    }
}

/// 取消 Future 时仍结算对应阶段，不把请求成功和异步业务完成混在一起。
pub(super) struct RequestTimer(Trace, Option<Timer>);

impl RequestTimer {
    pub(super) fn start(trace: Trace, stage: Stage) -> Self {
        Self(trace, Some(trace.run(|| Timer::start(stage))))
    }

    pub(super) fn finish<T>(mut self, result: AppResult<T>) -> AppResult<T> {
        if let Some(timer) = self.1.take() {
            self.0
                .run(|| timer.finish(result.as_ref().err().map(classify)));
        }
        result
    }
}

impl Drop for RequestTimer {
    fn drop(&mut self) {
        if let Some(timer) = self.1.take() {
            self.0.run(|| timer.finish(Some(Reason::Cancelled)));
        }
    }
}
