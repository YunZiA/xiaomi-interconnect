//! 账号领域 RPC 分发。

use std::collections::HashMap;
use std::sync::Arc;

use crate::application_api::{AppClient, AppError, AppResult, LoginSession};
use crate::host::lock_policy::LatchMutex;
use crate::ipc::protocol::{AccountRpc, RpcResponse};

use super::super::{ConnectionQrSessions, ServerState};
use super::run_blocking_rpc;

pub(super) async fn handle(
    state: Arc<ServerState>,
    client: AppClient,
    login_sessions: Arc<LatchMutex<HashMap<u64, LoginSession>>>,
    qr_sessions: Arc<LatchMutex<ConnectionQrSessions>>,
    req: AccountRpc,
) -> AppResult<RpcResponse> {
    match req {
        AccountRpc::Snapshot => Ok(RpcResponse::AccountState(client.account().snapshot())),
        AccountRpc::RefreshProfile => {
            run_blocking_rpc(move || {
                client.account().refresh_profile();
                Ok(())
            })
            .await?;
            Ok(RpcResponse::Unit)
        }
        AccountRpc::Logout => {
            client.account().logout().await?;
            let (account_generation, current_uid, _, _, _) = state.state_sync_fields();
            Ok(RpcResponse::AccountLoggedOut {
                account_generation,
                current_uid,
            })
        }
        AccountRpc::LoginSubmit {
            session_id,
            generation,
            action,
            account,
            secret,
            remember,
        } => {
            if generation != client.account().generation() {
                return Err(AppError::Cancelled);
            }
            let session = login_sessions.with(|guard| {
                guard
                    .entry(session_id)
                    .or_insert_with(|| client.account().login_session())
                    .clone()
            });
            let outcome = session.submit(action, account, secret, remember).await?;
            let (account_generation, current_uid, _, _, _) = state.state_sync_fields();
            Ok(RpcResponse::LoginOutcome {
                outcome,
                account_generation,
                current_uid,
            })
        }
        AccountRpc::QrLoginStart {
            session_id,
            generation,
        } => {
            if generation != client.account().generation() {
                return Err(AppError::Cancelled);
            }
            let session = Arc::new(client.account().qr_login_session());
            let registered = qr_sessions
                .with(|sessions| sessions.register_start(session_id, Arc::clone(&session)));
            if !registered {
                return Err(AppError::Cancelled);
            }
            match session.start().await {
                Ok(challenge) => Ok(RpcResponse::QrCodeChallenge {
                    image_bytes: challenge.image_bytes.to_vec(),
                    image_format: challenge.image_format,
                    expires_in: challenge.expires_in,
                }),
                Err(err) => {
                    qr_sessions.with(|sessions| sessions.finish(session_id));
                    Err(err)
                }
            }
        }
        AccountRpc::QrLoginWait {
            session_id,
            generation,
        } => {
            if generation != client.account().generation() {
                qr_sessions.with(|sessions| sessions.cancel(session_id));
                return Err(AppError::Cancelled);
            }
            let Some(session) = qr_sessions.with(|sessions| sessions.get(session_id)) else {
                return Err(AppError::Cancelled);
            };
            let result = session.wait_for_authentication().await;
            qr_sessions.with(|sessions| sessions.finish(session_id));
            let outcome = result?;
            let (account_generation, current_uid, _, _, _) = state.state_sync_fields();
            Ok(RpcResponse::QrWaitOutcome {
                outcome,
                account_generation,
                current_uid,
            })
        }
        AccountRpc::QrLoginCancel { session_id } => {
            qr_sessions.with(|sessions| sessions.cancel(session_id));
            Ok(RpcResponse::Unit)
        }
        AccountRpc::MigrateSavedLogin => {
            client.account().migrate_saved_login().await?;
            Ok(RpcResponse::Unit)
        }
        AccountRpc::LoadSavedLoginMetadata => {
            let (account, remember) =
                run_blocking_rpc(move || Ok(client.account().load_saved_login_metadata())).await?;
            Ok(RpcResponse::SavedLoginMetadata { account, remember })
        }
        AccountRpc::LoadSavedLoginCredentials => {
            let (account, secret, remember) =
                client.account().load_saved_login_credentials().await?;
            Ok(RpcResponse::SavedLoginCredentials {
                account,
                secret,
                remember,
            })
        }
        AccountRpc::ForgetSavedPassword { account } => {
            client.account().forget_saved_password(account).await?;
            Ok(RpcResponse::Unit)
        }
    }
}
