//! 控制通道请求队列、授权回调与数据通道接收。

use super::*;

/// 将手机端 `onNotifyEvent` 协议事件映射为静态脱敏日志点与稳定状态码，避免对端任意文本进入落盘日志。
fn log_notify_event(device_id: &str, event: &str) {
    match event {
        "authIng" | "authing" => {
            info!(%device_id, %event, status = 1i64, "收到手机 DistributedFile onNotifyEvent: authIng");
        }
        "authBind" => {
            info!(%device_id, %event, status = 2i64, "收到手机 DistributedFile onNotifyEvent: authBind");
        }
        "authPcBind" => {
            info!(%device_id, %event, status = 3i64, "收到手机 DistributedFile onNotifyEvent: authPcBind");
        }
        "authPcPin" => {
            info!(%device_id, %event, status = 4i64, "收到手机 DistributedFile onNotifyEvent: authPcPin");
        }
        "authTipPhonePin" => {
            info!(%device_id, %event, status = 5i64, "收到手机 DistributedFile onNotifyEvent: authTipPhonePin");
        }
        "authTipPCPin" => {
            info!(%device_id, %event, status = 6i64, "收到手机 DistributedFile onNotifyEvent: authTipPCPin");
        }
        "authGuide" => {
            warn!(%device_id, %event, status = 10i64, code = "authentication_failed", "收到手机 DistributedFile onNotifyEvent: authGuide");
        }
        "authReject" => {
            warn!(%device_id, %event, status = 11i64, code = "authentication_failed", "收到手机 DistributedFile onNotifyEvent: authReject");
        }
        "userReject" => {
            warn!(%device_id, %event, status = 12i64, code = "authentication_failed", "收到手机 DistributedFile onNotifyEvent: userReject");
        }
        "authFail" => {
            warn!(%device_id, %event, status = 13i64, code = "authentication_failed", "收到手机 DistributedFile onNotifyEvent: authFail");
        }
        "authFailPin" => {
            warn!(%device_id, %event, status = 14i64, code = "authentication_failed", "收到手机 DistributedFile onNotifyEvent: authFailPin");
        }
        "authRiskChange" => {
            warn!(%device_id, %event, status = 15i64, "收到手机 DistributedFile onNotifyEvent: authRiskChange");
        }
        "authRiskTimeout" => {
            warn!(%device_id, %event, status = 16i64, code = "timeout", "收到手机 DistributedFile onNotifyEvent: authRiskTimeout");
        }
        "authPcPopPinError" => {
            warn!(%device_id, %event, status = 17i64, code = "authentication_failed", "收到手机 DistributedFile onNotifyEvent: authPcPopPinError");
        }
        "serverDead" => {
            warn!(%device_id, %event, status = 20i64, code = "disconnected", "收到手机 DistributedFile onNotifyEvent: serverDead");
        }
        _ => {
            info!(%device_id, %event, status = -1i64, "收到手机 DistributedFile onNotifyEvent: 未知事件");
        }
    }
}

impl RemoteFileService {
    /// 绑定出站 RPC 入队唤醒回调，在释放状态锁后唤醒业务循环及时发包。
    pub(crate) fn set_business_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.business_wake.with(|slot| *slot = Some(wake));
    }

    fn wake_outbound(&self) {
        if let Some(wake) = self.business_wake.with(|slot| slot.clone()) {
            wake();
        }
    }

    pub(crate) fn has_outbound_rpc(&self) -> bool {
        let Ok(session) = self.session.read() else {
            return false;
        };
        session
            .devices
            .values()
            .any(|ctx| !ctx.outbound_rpc.is_empty())
    }

    pub fn enqueue_rpc(&self, raw_device_id: &str, packet: Vec<u8>) {
        let device_id = canonical_peer_key(raw_device_id);
        if device_id.is_empty() {
            return;
        }
        if let Ok(mut session) = self.session.write() {
            session.device_mut(&device_id).outbound_rpc.push_back(packet);
        }
        self.wake_outbound();
    }

    pub fn drain_outbound_rpc(&self, raw_device_id: &str) -> Vec<Vec<u8>> {
        let device_id = canonical_peer_key(raw_device_id);
        let Ok(mut session) = self.session.write() else {
            return Vec::new();
        };
        session
            .devices
            .get_mut(&device_id)
            .map(|ctx| ctx.outbound_rpc.drain(..).collect())
            .unwrap_or_default()
    }

    pub(crate) fn requeue_outbound_rpc(&self, raw_device_id: &str, packets: Vec<Vec<u8>>) {
        if packets.is_empty() { return; }
        let device_id = canonical_peer_key(raw_device_id);
        let Ok(mut session) = self.session.write() else {
            return;
        };
        let queue = &mut session.device_mut(&device_id).outbound_rpc;
        for packet in packets.into_iter().rev() {
            queue.push_front(packet);
        }
    }

    /// 构造控制通道刚建连时发送的前置 RPC（不依赖 `DistributedFileServer` 数据通道）：
    /// `getPathInfo` 查询存储容量 + `init` 初始化 `FSServer`。
    pub fn build_initial_control_rpcs(&self) -> Vec<Vec<u8>> {
        let local_id = self.local_device_id();
        vec![
            build_rpc_get_path_info(self.next_request_id(), &local_id),
            build_rpc_init(self.next_request_id(), &local_id),
        ]
    }

    /// 构造请求手机生成并推送 MediaStore SQLite 快照的 `generateDb` RPC。
    pub fn build_generate_db_rpc(&self) -> Vec<u8> {
        let local_id = self.local_device_id();
        build_rpc_generate_db(self.next_request_id(), &local_id)
    }

    /// 构造会话建连时的初始化握手序列：
    /// 1. `getPathInfo` 获取 `/sdcard` 容量；
    /// 2. `init` 请求拉起手机端 `IMiDfs` (`smbd`) 并获取 `SambaUserInfo`；
    /// 3. `generateDb` 请求手机推送 MediaStore SQLite 数据库快照；
    /// 4. `queryTypeDb(1..=5)` 请求手机推送图片/视频/文档/音频/压缩包分类清单。
    pub fn build_session_bootstrap_rpcs(&self) -> Vec<Vec<u8>> {
        let local_id = self.local_device_id();
        vec![
            build_rpc_get_path_info(self.next_request_id(), &local_id),
            build_rpc_init(self.next_request_id(), &local_id),
            build_rpc_generate_db(self.next_request_id(), &local_id),
        ]
    }
    /// 处理 `com.milink.service:DistributedFile` 控制通道收到的 JSON-RPC 响应或反向回调。
    /// 若收到手机发来的 `serverstatuslistener@1.*` 回调请求，返回必须立刻回发的 JSON-RPC `result: null` 应答帧。
    pub fn handle_rpc_packet(&self, raw_device_id: &str, payload: &[u8]) -> Option<Vec<u8>> {
        let device_id_owned = canonical_peer_key(raw_device_id);
        let device_id = device_id_owned.as_str();
        let val: Value = serde_json::from_slice(payload).ok()?;
        // 1. 手机调用客户端注册的回调接口（带有 `method` 字段）
        if let Some(method) = val.get("method").and_then(Value::as_str) {
            let req_id = val.get("id").cloned().unwrap_or(Value::Null);
            let params = val.get("params");
            self.handle_server_callback(device_id, method, params);
            if !req_id.is_null() {
                return serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": Value::Null,
                }))
                .ok();
            }
            return None;
        }

        // 2. 手机返回 JSON-RPC error 响应
        if let Some(err_val) = val.get("error") {
            let code = err_val.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let msg = err_val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("未知 RPC 错误");
            warn!(%device_id, status = code, msg, "DistributedFile RPC 返回错误");
            self.record_channel_error(device_id, format!("远程文件服务 RPC 错误 ({code}): {msg}"));
            return None;
        }

        // 3. 手机对客户端请求的响应（带有 `result` 字段）
        if let Some(result) = val.get("result") {
            if let Ok(paths) = serde_json::from_value::<Vec<RemoteStoragePathInfo>>(result.clone())
            {
                if !paths.is_empty() {
                    let Ok(_cache) = self.cache_lock.lock() else {
                        return None;
                    };
                    let Ok(mut session) = self.session.write() else {
                        return None;
                    };
                    let state = &mut session.device_mut(device_id).state;
                    state.storage_info = paths.clone();
                    state.updated_at_ms = unix_ms_i64();
                    info!(
                        %device_id,
                        volumes = state.storage_info.len(),
                        "Updated remote storage PathInfo from DistributedFile RPC"
                    );
                    drop(session);
                    let cache_dir = &self.cache_dir;
                    if std::fs::create_dir_all(&cache_dir).is_ok() {
                        if let Ok(bytes) = serde_json::to_vec(&paths) {
                            let _ = crate::host::atomic_file::write(
                                &cache_dir.join(format!("storage_{device_id}.json")),
                                &bytes,
                            );
                        }
                    }
                }
            }
        }
        None
    }

    pub(super) fn handle_server_callback(
        &self,
        device_id: &str,
        method: &str,
        params: Option<&Value>,
    ) {
        let short_method = method.rsplit('.').next().unwrap_or(method);
        let arr = params.and_then(Value::as_array);
        match short_method {
            "onInitResult" => {
                let code = arr
                    .and_then(|a| a.get(1))
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                let raw_samba_val = arr.and_then(|a| a.get(2)).cloned().unwrap_or(Value::Null);
                let samba_val = match raw_samba_val {
                    Value::String(ref text) => {
                        serde_json::from_str::<Value>(text.trim()).unwrap_or(raw_samba_val)
                    }
                    other => other,
                };
                let samba_keys: Vec<String> = samba_val
                    .as_object()
                    .map(|obj| obj.keys().cloned().collect())
                    .unwrap_or_default();
                let samba_info: Option<RemoteSambaUserInfo> = serde_json::from_value(samba_val)
                    .ok()
                    .filter(|s: &RemoteSambaUserInfo| {
                        !s.user_name.is_empty() && !s.password.is_empty()
                    });
                let mut peer_ip = String::new();
                #[cfg(target_os = "windows")]
                let mut should_unmount_windows = false;
                {
                    let Ok(mut session) = self.session.write() else {
                        return;
                    };
                    let ctx = session.device_mut(device_id);
                    #[cfg(target_os = "windows")]
                    let prev_samba = ctx.state.samba_info.clone();
                    let state = &mut ctx.state;
                    if code == 0 {
                        if let Some(info) = &samba_info {
                            state.local_mount_path = None;
                            state.auth_status = "authorized".to_string();
                            state.samba_info = Some(info.clone());
                            state.active_engine = Some(RemoteFileEngineKind::MiDfsSmb);
                            state.last_error = None;
                            peer_ip = state.peer_ip.clone();
                            #[cfg(target_os = "windows")]
                            if prev_samba.as_ref() != Some(info) {
                                ctx.smb_backend = None;
                                should_unmount_windows = prev_samba.is_some();
                            }
                        } else {
                            state.local_mount_path = None;
                            state.samba_info = None;
                            state.auth_status = "error".to_string();
                            state.last_error = Some(
                                "手机端文件服务已初始化，但未返回有效的 SMB 凭据".to_string(),
                            );
                            #[cfg(target_os = "windows")]
                            {
                                ctx.smb_backend = None;
                                should_unmount_windows = true;
                            }
                            warn!(
                                %device_id,
                                status = code,
                                ?samba_keys,
                                "DistributedFile onInitResult 返回 code=0 但缺少有效的 SambaUserInfo"
                            );
                        }
                    } else {
                        state.local_mount_path = None;
                        state.samba_info = None;
                        #[cfg(target_os = "windows")]
                        {
                            ctx.smb_backend = None;
                            should_unmount_windows = true;
                        }
                        // 若本次连接周期中 `onNotifyEvent` 已记录终态拒绝/错误原因（如 `authGuide` / `authReject`），保留该原因；
                        // 收到非 0 `onInitResult` 时本次 `init` 已结束，不再滞留 `waiting_phone_confirm`。
                        let has_specific_notify_error = state.last_error.is_some()
                            && matches!(state.auth_status.as_str(), "rejected" | "error");
                        if !has_specific_notify_error {
                            state.auth_status = format!("rejected({code})");
                            state.last_error = Some(format!(
                                "手机端 SMB 文件服务未就绪 (code={code})，已自动使用索引通道"
                            ));
                        }
                        warn!(%device_id, status = code, auth_status = %state.auth_status, "DistributedFile onInitResult 返回非成功状态");
                    }
                    Self::recompute_engines(state);
                    state.updated_at_ms = unix_ms_i64();
                }
                #[cfg(target_os = "windows")]
                if should_unmount_windows {
                    self.notify_mount_disconnect(device_id);
                }
                if let Some(info) = &samba_info {
                    info!(
                        %device_id,
                        status = 0i64,
                        user = %info.user_name,
                        port = info.effective_port(),
                        share = %info.effective_share_name(),
                        "Received MiDFS SambaUserInfo from phone!"
                    );
                    // Windows 仅默认 445 端口允许原生 net use 预挂载；动态端口统一由原生 SMB2 数据面直连。
                    if !peer_ip.is_empty() && (!cfg!(windows) || info.effective_port() == 445) {
                        // 在独立线程中异步预挂载，避免阻塞 RPC ACK 回传和单测流程。
                        #[cfg(not(test))]
                        {
                            let session = Arc::clone(&self.session);
                            let peer_id = device_id.to_string();
                            let ip = peer_ip;
                            let info = info.clone();
                            let _ = std::thread::Builder::new()
                                .name("remote-file-premount".into())
                                .spawn(move || match RemoteFileService::try_mount_smb_native(&ip, &info) {
                                    Ok(mount_path) => {
                                        if let Ok(mut guard) = session.write() {
                                            if let Some(ctx) = guard.devices.get_mut(&peer_id) {
                                                if ctx.state.peer_ip == ip
                                                    && ctx.state.samba_info.as_ref() == Some(&info)
                                                {
                                                    ctx.state.local_mount_path = Some(mount_path);
                                                }
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let safe_err = RemoteFileService::redact_mount_secret(
                                            &err.to_string(),
                                            &info.password,
                                        );
                                        warn!(%peer_id, error = %safe_err, "收到 SambaUserInfo 后后台预挂载失败（保留凭据待重试）");
                                    }
                                });
                        }
                    }
                }
            }
            "onDiskConnect" => {
                if let Some(paths_val) = arr.and_then(|a| a.get(1)) {
                    if let Ok(paths) =
                        serde_json::from_value::<Vec<RemoteStoragePathInfo>>(paths_val.clone())
                    {
                        if let Ok(mut session) = self.session.write() {
                            if let Some(ctx) = session.devices.get_mut(device_id) {
                                ctx.state.storage_info = paths;
                                ctx.state.updated_at_ms = unix_ms_i64();
                            }
                        }
                    }
                }
            }
            "onNotifyEvent" => {
                let event = arr
                    .and_then(|a| a.get(1))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                log_notify_event(device_id, event);
                let Ok(mut session) = self.session.write() else {
                    return;
                };
                let ctx = session.device_mut(device_id);
                #[cfg(target_os = "windows")]
                let should_unmount = matches!(
                    event,
                    "authGuide"
                        | "authReject"
                        | "userReject"
                        | "authFail"
                        | "authFailPin"
                        | "authRiskTimeout"
                        | "serverDead"
                );
                #[cfg(target_os = "windows")]
                if should_unmount {
                    ctx.smb_backend = None;
                }
                let state = &mut ctx.state;
                match event {
                    "authIng" | "authing" => {
                        state.auth_status = "waiting_phone_confirm".to_string();
                        state.last_error =
                            Some("手机端需要确认文件访问，请在手机上点击允许".to_string());
                    }
                    "authBind" | "authPcBind" | "authPcPin" => {
                        state.auth_status = "waiting_phone_confirm".to_string();
                        state.last_error =
                            Some("手机端正在校验跨设备信任绑定，请按手机提示完成确认".to_string());
                    }
                    "authTipPhonePin" | "authTipPCPin" => {
                        if state.auth_status == "waiting_phone_confirm" {
                            state.auth_status = "connecting".to_string();
                            state.last_error = None;
                        }
                    }
                    "authGuide" => {
                        state.auth_status = "rejected".to_string();
                        state.samba_info = None;
                        state.last_error = Some(
                            "请在手机「设置 → 更多连接 → 小米互联互通」中开启互联服务与隐私权限"
                                .to_string(),
                        );
                        Self::recompute_engines(state);
                    }
                    "authReject" | "userReject" => {
                        state.auth_status = "rejected".to_string();
                        state.samba_info = None;
                        state.last_error =
                            Some("手机端拒绝了文件访问，请检查手机端互联权限设置".to_string());
                        Self::recompute_engines(state);
                    }
                    "authFail" | "authFailPin" | "authRiskTimeout" => {
                        state.auth_status = "rejected".to_string();
                        state.samba_info = None;
                        state.last_error = Some("手机端跨设备信任校验失败，请重试连接".to_string());
                        Self::recompute_engines(state);
                    }
                    "serverDead" => {
                        state.samba_info = None;
                        Self::recompute_engines(state);
                    }
                    _ => {}
                }
                state.updated_at_ms = unix_ms_i64();
                drop(session);
                #[cfg(target_os = "windows")]
                if should_unmount {
                    self.notify_mount_disconnect(device_id);
                }
            }
            _ => {
                debug!(%device_id, %method, "Unhandled DistributedFile ServerStatusListener callback");
            }
        }
    }

    /// 处理 `com.milink.service:DistributedFileServer` 数据通道收到的文件包：
    /// - `android_DB`：手机端推送的完整 MediaStore SQLite 数据库文件；
    /// - `android_type_DB`：`MediaTools.cursor2Json` 生成的分类文件 JSON 数组；
    /// - `search_result_type`：跨端搜索结果 JSON；
    /// - `android_type_media_change`：实时文件增删通知 JSON 数组。
    pub fn handle_data_channel_packet(
        &self,
        raw_device_id: &str,
        tag_json: &str,
        data: &[u8],
    ) -> usize {
        let device_id_owned = canonical_peer_key(raw_device_id);
        let device_id = device_id_owned.as_str();
        let tag_val: Value = serde_json::from_str(tag_json).unwrap_or(Value::Null);
        let file_type = tag_val
            .get("file_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        match file_type {
            "android_DB" => {
                let count = self.ingest_sqlite_media_db(device_id, data).unwrap_or(0);
                if count > 0 {
                    info!(
                        %device_id,
                        count = count as u64,
                        bytes = data.len() as u64,
                        "已同步手机 DistributedFile 文件索引"
                    );
                }
                count
            }
            "android_type_DB" => {
                let text = String::from_utf8_lossy(data);
                let count = self.ingest_type_db_json(device_id, &text).unwrap_or(0);
                if count > 0 {
                    info!(
                        %device_id,
                        count = count as u64,
                        bytes = data.len() as u64,
                        "已同步手机 DistributedFile 文件索引"
                    );
                }
                count
            }
            "search_result_type" => {
                let text = String::from_utf8_lossy(data);
                self.ingest_search_result_json(device_id, &text)
                    .unwrap_or(0)
            }
            "android_type_media_change" => {
                let text = String::from_utf8_lossy(data);
                self.ingest_media_change_json(device_id, &text).unwrap_or(0)
            }
            _ => {
                // 如果无 tag 但头部是 SQLite 格式 ("SQLite format 3\0")，按 SQLite 解析
                if data.starts_with(b"SQLite format 3") {
                    self.ingest_sqlite_media_db(device_id, data).unwrap_or(0)
                } else {
                    let text = String::from_utf8_lossy(data);
                    self.ingest_type_db_json(device_id, &text).unwrap_or(0)
                }
            }
        }
    }
}
