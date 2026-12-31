//! MiShare 批量发送任务准备与后台执行；外部控制面和 GPUI 共用相同入口。
use super::{CommandError, CommandResult, Runtime};
use crate::host::device_profile::MiShareSendMode;
use crate::host::logging::{Operation, Reason, Stage, Timer, Trace};
use interconnect_core::sdk::host_adapter::HostAdapter;
use std::{path::PathBuf, sync::Arc};

/// 发起前是否计算并校验整文件 SHA-256。
///
/// 暂设为 `false`：点发送即开始传输，请求中的摘要字段留空，发送链路对空摘要跳过本地一致性断言。
/// 恢复校验时改为 `true`，后台发送线程会先补算摘要（「正在校验文件」阶段，可取消）再发起传输。
const VERIFY_OUTBOUND_DIGEST: bool = false;

pub(crate) struct MishareSendBatch {
    pub(crate) transfer_id: String,
    pub(crate) transfer_ids: Vec<String>,
    pub(crate) file_name: String,
    pub(crate) file_size: i64,
    pub(crate) target: String,
    pub(crate) is_ble_only: bool,
}

impl Runtime {
    /// 为整批文件登记传输任务并启动串行发送线程，返回已登记的任务，不表示发送完成。
    pub(crate) fn send_mishare_files(
        self: &Arc<Self>,
        paths: &[PathBuf],
        target: &str,
        mode: MiShareSendMode,
    ) -> CommandResult<MishareSendBatch> {
        self.require_cross_device_flow()?;
        // 计算文件摘要和等待前一批任务都可能跨越一次身份切换。
        let account_generation = self.account_session_generation();
        let revision = self.sdk_host.snapshot().identity_revision;
        if paths.is_empty() {
            return Err(CommandError::new(
                "invalid_params",
                "Missing 'path' or 'paths' parameter",
            ));
        }
        // 在读取大文件摘要之前检查直连条件。临时许可只随这一批任务进入串行队列。
        let direct = match mode {
            MiShareSendMode::Auto => None,
            MiShareSendMode::P2pOnly { device_mode, account_generation: selected } => {
                if selected != account_generation {
                    return Err(CommandError::new("cancelled", "账号已变更，请重新选择直连设备"));
                }
                Some(self.prepare_mishare_direct(target, device_mode, revision)
                    .map_err(|reason| CommandError::new("mishare_direct_unavailable", reason))?)
            }
        };
        // 发起阶段只读文件属性做轻量登记；整文件 SHA-256 留给后台发送线程计算，避免阻塞发送请求。
        let sender = self.mishare_sender();
        let mut tasks = Vec::with_capacity(paths.len());
        for path in paths {
            if direct.as_ref().is_some_and(|request| request.revoked()) {
                return Err(CommandError::new("cancelled", "本次直连授权已撤销"));
            }
            let path = path.clone();
            let transfer_id = uuid::Uuid::new_v4().to_string();
            let meta =
                match crate::services::file_transfer::FileTransferEngine::prepare_outbound_meta_shell(
                    &path,
                    &transfer_id,
                ) {
                    Ok(m) => m,
                    Err(err) => {
                        return Err(CommandError::new(
                            "meta_failed",
                            format!("准备互传文件失败：{err}"),
                        ));
                    }
                };
            tasks.push((path, meta));
        }
        let visible = self.current_visible_discovered_devices();
        let matched_dev = match crate::runtime::sync::select_mishare_target(&visible, target) {
            Ok(Some(device)) if !device.capabilities().file_transfer => {
                return Err(CommandError::new(
                    "device_not_supported",
                    "该设备不支持文件互传",
                ));
            }
            Ok(Some(device)) => Some(device),
            Ok(None) if target.trim().is_empty() => {
                return Err(CommandError::new(
                    "no_eligible_device",
                    "没有可自动选择的手机或平板",
                ));
            }
            Ok(None) => None,
            Err(error) => return Err(CommandError::new("ambiguous_device", error.to_string())),
        };
        if direct.is_some() && !matched_dev.is_some_and(|device| device.device_id.eq_ignore_ascii_case(target)) {
            return Err(CommandError::new("device_offline", "直连目标已离线，请重新选择设备"));
        }
        let sender = sender.map_err(|error| CommandError::new("device_offline", error.to_string()))?;
        let is_ble_only = !sender.wlan_only() && direct.is_none() && matched_dev
            .as_ref()
            .is_some_and(|d| d.ip_addresses.is_empty() || d.kcp_port.is_none());
        let target_display = matched_dev
            .as_ref()
            .map(|d| d.device_name.clone())
            .unwrap_or_else(|| target.to_string());
        let tgt = matched_dev
            .as_ref()
            .map(|d| d.device_id.clone())
            .unwrap_or_else(|| target.to_owned());
        if self.account_session_generation() != account_generation
            || self.sdk_host.snapshot().identity_revision != revision
            || sender.revoked(self)
            || direct.as_ref().is_some_and(|request| request.revoked())
        {
            return Err(CommandError::new("cancelled", "设备身份已切换，请重新选择接收设备"));
        }
        // 先把记录登记上：传输在建立连接前就被取消或失败时，列表里也要能看到。
        for (path, meta) in &tasks {
            self.file_transfer.begin_outbound_progress(meta);
            self.file_transfer.set_transfer_context(
                &meta.transfer_id,
                &target_display,
                "",
                Some(path),
            );
        }
        let first = tasks[0].1.clone();
        let transfer_ids: Vec<_> = tasks
            .iter()
            .map(|(_, meta)| meta.transfer_id.clone())
            .collect();
        let display = target_display.clone();
        let owner = Arc::clone(self);
        let ft = Arc::clone(&self.file_transfer);
        let trace = Trace::background(Operation::SendFiles);
        let spawned = std::thread::Builder::new()
            .name("mishare-send-batch".into())
            .spawn(move || trace.run(|| {
                let _serial = match owner.mishare_send_lock.lock() {
                    Ok(guard) => guard,
                    Err(error) => {
                        tracing::error!(%error, "互传发送串行锁已中毒，中止本批发送");
                        for (_, meta) in tasks {
                            ft.mark_failed(&meta.transfer_id, format!("互传发送串行锁已异常中断：{error}"));
                        }
                        return;
                    }
                };
                for (path_buf, mut meta) in tasks {
                    let tid = meta.transfer_id.clone();
                    let timer = Timer::start(Stage::BatchItem);
                    tracing::info!(%tid, "开始处理互传文件");
                    let fname = meta.file_name.clone();
                    // 摘要计算按块反复复查取消与身份状态；身份 revision 检查读数较重，只在摘要前后各查一次。
                    let still_valid = || {
                        !ft.is_cancelled(&tid)
                            && owner.cross_device_flow_enabled()
                            && owner.account_session_generation() == account_generation
                            && !sender.revoked(&owner)
                            && !direct.as_ref().is_some_and(|request| request.revoked())
                    };
                    if !still_valid()
                        || owner.sdk_host.snapshot().identity_revision != revision
                    {
                        ft.request_cancel(&tid);
                        timer.finish(Some(Reason::Cancelled));
                        continue;
                    }
                    // 后台补算整文件摘要：发起请求已毫秒级返回，任务在「正在校验文件」阶段即可见且可取消。
                    if VERIFY_OUTBOUND_DIGEST {
                        ft.set_transfer_phase(&tid, crate::services::file_transfer::engine::TransferPhase::Preparing);
                        let digest_started = std::time::Instant::now();
                        let digest =
                            crate::services::file_transfer::FileTransferEngine::compute_outbound_digest(
                                &path_buf,
                                meta.file_size,
                                || still_valid(),
                                |_processed| {},
                            );
                        match digest {
                            Ok(Some(hash)) => {
                                meta.sha256_hash = hash;
                                tracing::info!(
                                    %tid,
                                    bytes = meta.file_size,
                                    elapsed_ms = digest_started.elapsed().as_millis() as u64,
                                    "互传文件摘要计算完成"
                                );
                            }
                            Ok(None) => {
                                if !ft.is_cancelled(&tid) {
                                    ft.request_cancel(&tid);
                                }
                                timer.finish(Some(Reason::Cancelled));
                                continue;
                            }
                            Err(err) => {
                                timer.finish(Some(Reason::Unavailable));
                                tracing::warn!(%tid, ?err, "互传文件摘要计算失败");
                                owner.set_last_error(format!("准备互传文件失败：{err:#}"));
                                ft.mark_failed(&tid, format!("准备互传文件失败：{err:#}"));
                                continue;
                            }
                        }
                        // 摘要完成后回到常规连接阶段，建连与介质回退判定与摘要前移时保持一致。
                        ft.set_transfer_phase(&tid, crate::services::file_transfer::engine::TransferPhase::Connecting);
                    }
                    if !still_valid()
                        || owner.sdk_host.snapshot().identity_revision != revision
                    {
                        ft.request_cancel(&tid);
                        timer.finish(Some(Reason::Cancelled));
                        continue;
                    }
                    let size_str = crate::services::file_transfer::engine::format_bytes_human(meta.file_size);
                    let size_with_hint = if is_ble_only { format!("{size_str} · 连接同一 Wi-Fi 更快") } else { size_str };
                    crate::host::notify::mishare_sending(&fname, &size_with_hint, (!display.is_empty()).then_some(display.as_str()), Some(&path_buf));
                    match owner.send_bound_mishare(&sender, &path_buf, &meta, &tgt, direct.as_ref()) {
                Ok((target_name, transport)) => {
                    if ft.is_cancelled(&tid) || owner.account_session_generation() != account_generation {
                        timer.finish(Some(Reason::Cancelled));
                        continue;
                    }
                    if !ft.get_progress(&tid).is_some_and(|p| p.phase == crate::services::file_transfer::engine::TransferPhase::Completed) {
                        ft.mark_outcome_unknown(&tid, "传输已退出，但尚未获得业务完成确认");
                        timer.finish(Some(Reason::Unconfirmed));
                        continue;
                    }
                    timer.finish(None);
                    tracing::info!(%tid, %target_name, %transport, "MiShare background transfer completed");
                    crate::host::notify::mishare_sent(
                        &fname,
                        (!target_name.is_empty()).then_some(target_name.as_str()),
                        Some(&path_buf),
                    );
                }
                Err(err) => {
                    if ft.is_cancelled(&tid) {
                        timer.finish(Some(Reason::Cancelled));
                        tracing::info!(%tid, "MiShare transfer cancelled by user");
                    } else {
                        timer.finish(Some(Reason::Unavailable));
                        tracing::warn!(%tid, ?err, "MiShare background transfer failed");
                        owner.set_last_error(format!("隔空互传发送失败: {err}"));
                        if ft.get_progress(&tid).is_some_and(|p| matches!(p.phase,
                            crate::services::file_transfer::engine::TransferPhase::AwaitingAcceptance
                            | crate::services::file_transfer::engine::TransferPhase::Transferring
                            | crate::services::file_transfer::engine::TransferPhase::AwaitingConfirmation)) {
                            ft.mark_outcome_unknown(&tid, format!("远端结果未确认：{err:#}"));
                        } else {
                            ft.mark_failed(&tid, format!("{err:#}"));
                        }
                    }
                }
                    }
                }
            }));
        if let Err(error) = spawned {
            for id in &transfer_ids {
                self.file_transfer
                    .mark_failed(id, format!("无法启动发送任务：{error}"));
            }
            return Err(CommandError::new("send_failed", "无法启动互传任务"));
        }
        Ok(MishareSendBatch {
            transfer_id: first.transfer_id,
            transfer_ids,
            file_name: first.file_name,
            file_size: first.file_size,
            target: target_display,
            is_ble_only,
        })
    }
}
