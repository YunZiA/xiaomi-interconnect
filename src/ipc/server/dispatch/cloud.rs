//! 云服务领域 RPC 分发。

use std::sync::Arc;

use crate::application_api::{AppClient, AppResult};
use crate::ipc::protocol::{CloudRpc, CloudSimpleOp, RpcResponse};

use super::run_blocking_rpc;

pub(super) async fn handle(
    client: AppClient,
    cloud_writer_epoch: u64,
    req: CloudRpc,
) -> AppResult<RpcResponse> {
    match req {
        CloudRpc::LoadSnapshot { uid } => {
            let snapshot = run_blocking_rpc(move || Ok(client.cloud().load_snapshot(&uid))).await?;
            Ok(RpcResponse::CloudSnapshotOpt(snapshot))
        }
        CloudRpc::SaveSnapshot {
            uid,
            generation,
            write_seq,
            snapshot,
        } => {
            run_blocking_rpc(move || {
                client
                    .cloud()
                    .session_with_generation(&uid, generation)
                    .save_snapshot_with_order(Arc::new(snapshot), cloud_writer_epoch, write_seq);
                Ok(())
            })
            .await?;
            Ok(RpcResponse::Unit)
        }
        CloudRpc::Authorize {
            uid,
            generation,
            action,
        } => {
            let models = client
                .cloud()
                .session_with_generation(&uid, generation)
                .authorize(action)
                .await?;
            Ok(RpcResponse::CloudAuthorized(models))
        }
        CloudRpc::Sync {
            uid,
            generation,
            previous,
        } => {
            let snapshot = client
                .cloud()
                .session_with_generation(&uid, generation)
                .sync(previous)
                .await?;
            Ok(RpcResponse::CloudSnapshot(snapshot))
        }
        CloudRpc::SendFindCommand {
            uid,
            generation,
            device,
            command,
        } => {
            client
                .cloud()
                .session_with_generation(&uid, generation)
                .send_find_command(device, command)
                .await?;
            Ok(RpcResponse::Unit)
        }
        CloudRpc::RefreshFindDevice {
            uid,
            generation,
            device,
        } => {
            let updated = client
                .cloud()
                .session_with_generation(&uid, generation)
                .refresh_find_device(device)
                .await?;
            Ok(RpcResponse::CloudFindDevice(updated))
        }
        CloudRpc::SaveNote {
            scope,
            uid,
            generation,
            existing,
            subject,
            content,
            folder_id,
        } => {
            let note = client
                .cloud()
                .session_with_generation(&uid, generation)
                .with_content_scope(scope)
                .save_note(existing, subject, content, folder_id)
                .await?;
            Ok(RpcResponse::CloudNote(note))
        }
        CloudRpc::UpdateTodo {
            scope,
            uid,
            generation,
            item,
            title,
            done,
        } => {
            let todo = client
                .cloud()
                .session_with_generation(&uid, generation)
                .with_content_scope(scope)
                .update_todo(item, title, done)
                .await?;
            Ok(RpcResponse::CloudTodo(todo))
        }
        CloudRpc::DownloadMedia {
            scope,
            uid,
            generation,
            media,
            dir,
        } => {
            let (path, task) = client
                .cloud()
                .session_with_generation(&uid, generation)
                .with_content_scope(scope)
                .download_media(media, dir)
                .await?;
            Ok(RpcResponse::CloudDownloadedMedia { path, task })
        }
        CloudRpc::UploadMedia {
            scope,
            uid,
            generation,
            paths,
            album_id,
        } => {
            let (tasks, albums, media) = client
                .cloud()
                .session_with_generation(&uid, generation)
                .with_content_scope(scope)
                .upload_media(paths, album_id)
                .await?;
            Ok(RpcResponse::CloudUploadedMedia {
                tasks,
                albums,
                media,
            })
        }
        CloudRpc::SimpleCommand {
            scope,
            uid,
            generation,
            op,
        } => {
            let session = client
                .cloud()
                .session_with_generation(&uid, generation)
                .with_content_scope(scope);
            match op {
                CloudSimpleOp::CreateAlbum { name } => {
                    Ok(RpcResponse::CloudAlbum(session.create_album(name).await?))
                }
                CloudSimpleOp::DeleteAlbum { id, tag } => {
                    session.delete_album(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::DeleteMedia { id, tag } => {
                    session.delete_media(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::RecoverMedia { id, tag } => {
                    session.recover_media(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::PurgeMedia { id, tag } => {
                    session.purge_media(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::GetNoteDetail { id } => {
                    Ok(RpcResponse::CloudNote(session.get_note_detail(id).await?))
                }
                CloudSimpleOp::GetNoteImage { id } => {
                    Ok(RpcResponse::Text(session.get_note_image(id).await?))
                }
                CloudSimpleOp::GetMediaThumbnail { id } => {
                    Ok(RpcResponse::Text(session.get_media_thumbnail(id).await?))
                }
                CloudSimpleOp::UploadNoteImage { data } => {
                    Ok(RpcResponse::Text(session.upload_note_image(data).await?))
                }
                CloudSimpleOp::DeleteNoteOrFolder { id, tag } => {
                    session.delete_note_or_folder(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::CreateNoteFolder { name } => Ok(RpcResponse::CloudNoteFolder(
                    session.create_note_folder(name).await?,
                )),
                CloudSimpleOp::RestoreNote { id } => {
                    session.restore_note(id).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::PurgeNoteOrFolder { id, tag } => {
                    session.purge_note_or_folder(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::CreateTodo { title } => {
                    Ok(RpcResponse::CloudTodo(session.create_todo(title).await?))
                }
                CloudSimpleOp::DeleteTodo { id, tag } => {
                    session.delete_todo(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
            }
        }
    }
}
