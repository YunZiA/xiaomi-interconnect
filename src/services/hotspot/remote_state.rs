//! 手机个人热点（`LyraAccountApService`）远端操作账本、双路回退与 BLE 尝试协调。
//!
//! 职责边界：
//! - 为每次开启/关闭请求分配单调 `HotspotToken`，隔离过期请求与并发重试；
//! - 绑定 WLAN `DeliveryReceipt` 与 `ChannelLeaseKey`，结合 `LogicalChannelFailed` 实现
//!   `52019` 信任等级降级（`0x30 -> 0x28 -> 0x10`）以及 `15021`/未发送时的 BLE GATT 自动回退；
//! - 维护规范化对端 ID 与 UI 设备 ID 的别名映射，并生成系统 Wi-Fi 自动连接动作。

use super::{HotspotDeviceState, HotspotMessage, HotspotPhase, HotspotService, HotspotWifiState};
use crate::host::lock_policy::LatchMutex;
use crate::host::logging::{Operation, Trace};
use interconnect_core::sdk::{ChannelLeaseId, ChannelLeaseKey, DeliveryReceipt, DeliveryState};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 开启热点总等待超时（涵盖 WLAN 协商、信任等级降级及 BLE GATT 回退）。
pub(crate) const HOTSPOT_OPEN_TIMEOUT: Duration = Duration::from_secs(35);
/// 关闭热点在未收到显式回包时的状态收口超时。
pub(crate) const HOTSPOT_CLOSE_TIMEOUT: Duration = Duration::from_secs(4);
/// WLAN 路由尝试的信任等级顺序（默认 `0x30`，遇到 `52019` 时依次降级）。
pub(crate) const WLAN_TRUST_CANDIDATES: [u32; 3] = [0x30, 0x28, 0x10];

/// 单次热点控制操作的唯一令牌。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HotspotToken {
    pub(crate) trace: Trace,
    /// 认证对端短 ID（若尚未解析到认证对端，则与 `target` 相同），统一大写。
    pub(crate) peer: String,
    /// UI 与设备列表使用的目标设备 ID，统一大写。
    pub(crate) target: String,
    /// 单调递增的操作序号。
    pub(crate) id: u64,
}

/// 热点状态机对账后交由 `Runtime` 执行的传输或系统动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HotspotAction {
    /// WLAN 逻辑路由因 `52019` 失败时，用下一信任等级重试开启。
    RetryWlan {
        token: HotspotToken,
        target: String,
        peer: String,
        payload: Vec<u8>,
        trust: u32,
    },
    /// WLAN 不可用、未投递或被手机拒绝时，自动回退至 BLE GATT 通道。
    FallbackBle {
        token: HotspotToken,
        target: String,
        open: bool,
        payload: Vec<u8>,
    },
    /// 收到手机 `OpenSuccess` 后触发本机自动连接热点 Wi-Fi。
    AutoConnectWifi {
        trace: Trace,
        target: String,
        token_id: u64,
        ssid: String,
        password: String,
        encrypt_type: Option<u8>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OperationKind {
    Open,
    Close,
}

struct OperationEntry {
    token: HotspotToken,
    kind: OperationKind,
    payload: Vec<u8>,
    deadline: Instant,
    receipt: Option<DeliveryReceipt>,
    lease: Option<ChannelLeaseKey>,
    wlan_trust_candidates: VecDeque<u32>,
    wlan_submitted: bool,
    ble_attempted: bool,
    need_ble_close: bool,
    last_route_status: Option<u32>,
    last_route_detail: Option<String>,
    active: bool,
}

/// 热点操作账本；统一由 `HotspotService.remote` 持有，并在锁顺序上始终先于 `devices` 获取。
#[derive(Default)]
pub(crate) struct HotspotRemoteBook {
    operations: HashMap<String, OperationEntry>,
    /// 认证对端 ID -> 目标设备 ID（用于别名解析后的入站帧与通道事件回写）。
    peer_to_target: HashMap<String, String>,
    pending_wifi: VecDeque<HotspotAction>,
    sequence: u64,
    status_event_seq: u64,
}

impl HotspotRemoteBook {
    pub(crate) fn next_status_event_id(&mut self) -> u64 {
        self.status_event_seq = self.status_event_seq.wrapping_add(1).max(1);
        self.status_event_seq
    }

    /// 将入站/事件携带的对端 ID 映射回 `devices` 表的键（优先匹配活跃操作目标设备 ID）。
    pub(crate) fn resolve_target_key(&self, peer_or_target: &str) -> String {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_or_target);
        if self.operations.contains_key(&key) {
            return key;
        }
        if let Some(target) = self.peer_to_target.get(&key) {
            return target.clone();
        }
        key
    }

    pub(crate) fn current_token_id(&self, target_key: &str) -> Option<u64> {
        self.operations.get(target_key).map(|entry| entry.token.id)
    }

    pub(crate) fn is_current(&self, token: &HotspotToken) -> bool {
        self.operations
            .get(&token.target)
            .is_some_and(|entry| entry.token.id == token.id && entry.active)
    }

    pub(crate) fn begin_open(
        &mut self,
        target: &str,
        peer: &str,
        payload: Vec<u8>,
        now: Instant,
    ) -> HotspotToken {
        let target = crate::continuity::netbus::peer::canonical_peer_key(target);
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.sequence = self.sequence.wrapping_add(1).max(1);
        if let Some(old) = self.operations.remove(&target) {
            if let Some(receipt) = old.receipt {
                receipt.cancel_queued();
            }
        }
        self.peer_to_target.insert(peer.clone(), target.clone());
        let token = HotspotToken {
            trace: Trace::background(Operation::Hotspot),
            peer: peer.clone(),
            target: target.clone(),
            id: self.sequence,
        };
        self.operations.insert(
            target,
            OperationEntry {
                token: token.clone(),
                kind: OperationKind::Open,
                payload,
                deadline: now + HOTSPOT_OPEN_TIMEOUT,
                receipt: None,
                lease: None,
                wlan_trust_candidates: WLAN_TRUST_CANDIDATES.into_iter().collect(),
                wlan_submitted: false,
                ble_attempted: false,
                need_ble_close: false,
                last_route_status: None,
                last_route_detail: None,
                active: true,
            },
        );
        token
    }

    pub(crate) fn begin_close(
        &mut self,
        target: &str,
        peer: &str,
        payload: Vec<u8>,
        was_active: bool,
        now: Instant,
    ) -> (HotspotToken, bool) {
        let target = crate::continuity::netbus::peer::canonical_peer_key(target);
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.sequence = self.sequence.wrapping_add(1).max(1);
        let prev_submitted = self
            .operations
            .remove(&target)
            .map(|old| {
                let submitted = old.wlan_submitted
                    || old.ble_attempted
                    || old.receipt.as_ref().is_some_and(|r| {
                        matches!(
                            r.snapshot().state,
                            DeliveryState::Claimed | DeliveryState::Submitted
                        )
                    });
                if let Some(receipt) = old.receipt {
                    receipt.cancel_queued();
                }
                submitted
            })
            .unwrap_or(false);
        let need_remote_close = was_active || prev_submitted;
        self.peer_to_target.insert(peer.clone(), target.clone());
        let token = HotspotToken {
            trace: Trace::background(Operation::Hotspot),
            peer,
            target: target.clone(),
            id: self.sequence,
        };
        self.operations.insert(
            target,
            OperationEntry {
                token: token.clone(),
                kind: OperationKind::Close,
                payload,
                deadline: now + HOTSPOT_CLOSE_TIMEOUT,
                receipt: None,
                lease: None,
                wlan_trust_candidates: VecDeque::new(),
                wlan_submitted: false,
                ble_attempted: false,
                need_ble_close: need_remote_close,
                last_route_status: None,
                last_route_detail: None,
                active: need_remote_close,
            },
        );
        (token, need_remote_close)
    }

    pub(crate) fn bind_wlan_delivery(
        &mut self,
        token: &HotspotToken,
        lease: ChannelLeaseId,
        receipt: DeliveryReceipt,
        trust: u32,
    ) -> bool {
        let Some(entry) = self
            .operations
            .get_mut(&token.target)
            .filter(|e| e.token.id == token.id && e.active)
        else {
            receipt.cancel_queued();
            return false;
        };
        entry.wlan_trust_candidates.retain(|&candidate| candidate != trust);
        entry.lease = Some(lease.key());
        entry.receipt = Some(receipt);
        true
    }

    pub(crate) fn mark_ble_attempt(&mut self, token: &HotspotToken) -> bool {
        let Some(entry) = self
            .operations
            .get_mut(&token.target)
            .filter(|e| e.token.id == token.id && e.active)
        else {
            return false;
        };
        entry.ble_attempted = true;
        true
    }

    pub(crate) fn record_logical_channel_failure(
        &mut self,
        peer_id: &str,
        lease: Option<ChannelLeaseKey>,
        trust_level: u32,
        status: Option<u32>,
        detail: String,
    ) -> bool {
        let target = self.resolve_target_key(peer_id);
        let Some(entry) = self.operations.get_mut(&target).filter(|e| e.active) else {
            return false;
        };
        if let (Some(expected), Some(actual)) = (entry.lease, lease) {
            if expected != actual {
                return false;
            }
        }
        entry.wlan_trust_candidates.retain(|&t| t != trust_level);
        entry.last_route_status = status;
        entry.last_route_detail = Some(detail);
        true
    }

    pub(crate) fn last_route_failure(&self, token: &HotspotToken) -> (Option<u32>, Option<String>) {
        self.operations
            .get(&token.target)
            .filter(|e| e.token.id == token.id)
            .map(|e| (e.last_route_status, e.last_route_detail.clone()))
            .unwrap_or((None, None))
    }

    pub(crate) fn mark_completed_open(
        &mut self,
        target_key: &str,
        ssid: String,
        password: String,
        encrypt_type: Option<u8>,
    ) -> Option<u64> {
        let token_id = if let Some(entry) = self.operations.get_mut(target_key) {
            entry.active = false;
            entry.receipt = None;
            entry.token.id
        } else {
            self.sequence = self.sequence.wrapping_add(1).max(1);
            let id = self.sequence;
            self.operations.insert(
                target_key.to_owned(),
                OperationEntry {
                    token: HotspotToken {
                        trace: Trace::background(Operation::Hotspot),
                        peer: target_key.to_owned(),
                        target: target_key.to_owned(),
                        id,
                    },
                    kind: OperationKind::Open,
                    payload: Vec::new(),
                    deadline: Instant::now(),
                    receipt: None,
                    lease: None,
                    wlan_trust_candidates: VecDeque::new(),
                    wlan_submitted: true,
                    ble_attempted: false,
                    need_ble_close: false,
                    last_route_status: None,
                    last_route_detail: None,
                    active: false,
                },
            );
            id
        };
        if !ssid.trim().is_empty() {
            self.pending_wifi.push_back(HotspotAction::AutoConnectWifi {
                trace: self.operations.get(target_key)?.token.trace,
                target: target_key.to_owned(),
                token_id,
                ssid,
                password,
                encrypt_type,
            });
        }
        Some(token_id)
    }

    pub(crate) fn mark_terminal(&mut self, token: &HotspotToken) -> bool {
        let Some(entry) = self
            .operations
            .get_mut(&token.target)
            .filter(|e| e.token.id == token.id && e.active)
        else {
            return false;
        };
        if let Some(receipt) = entry.receipt.take() {
            receipt.cancel_queued();
        }
        entry.active = false;
        true
    }

    pub(crate) fn mark_peer_terminal(&mut self, target_key: &str) {
        if let Some(entry) = self.operations.get_mut(target_key) {
            if let Some(receipt) = entry.receipt.take() {
                receipt.cancel_queued();
            }
            entry.active = false;
        }
    }

    pub(crate) fn reconcile(
        &mut self,
        devices: &mut HashMap<String, HotspotDeviceState>,
        now: Instant,
    ) -> (Vec<HotspotAction>, bool) {
        let mut actions = Vec::new();
        let mut changed = false;

        while let Some(wifi_action) = self.pending_wifi.pop_front() {
            actions.push(wifi_action);
        }

        let keys: Vec<String> = self.operations.keys().cloned().collect();
        for key in keys {
            let Some(entry) = self.operations.get_mut(&key) else {
                continue;
            };
            if !entry.active {
                continue;
            }
            match entry.kind {
                OperationKind::Open => {
                    let receipt_state = entry.receipt.as_ref().map(|r| r.snapshot().state);
                    match receipt_state {
                        Some(DeliveryState::Submitted) => {
                            entry.wlan_submitted = true;
                        }
                        Some(DeliveryState::NotSent) => {
                            entry.receipt = None;
                            entry.lease = None;
                            if entry.last_route_status == Some(52019) {
                                if let Some(next_trust) = entry.wlan_trust_candidates.pop_front() {
                                    actions.push(HotspotAction::RetryWlan {
                                        token: entry.token.clone(),
                                        target: entry.token.target.clone(),
                                        peer: entry.token.peer.clone(),
                                        payload: entry.payload.clone(),
                                        trust: next_trust,
                                    });
                                    continue;
                                }
                            }
                            if !entry.ble_attempted {
                                entry.ble_attempted = true;
                                actions.push(HotspotAction::FallbackBle {
                                    token: entry.token.clone(),
                                    target: entry.token.target.clone(),
                                    open: true,
                                    payload: entry.payload.clone(),
                                });
                                changed = true;
                                continue;
                            }
                            entry.active = false;
                            let status = entry.last_route_status;
                            let message = format_route_failure_message(
                                status,
                                entry.last_route_detail.as_deref(),
                            );
                            let event_id = self.status_event_seq.wrapping_add(1).max(1);
                            self.status_event_seq = event_id;
                            if let Some(dev) = devices.get_mut(&key) {
                                dev.phase = HotspotPhase::Failed;
                                dev.route_status = status;
                                dev.error_message = Some(message.clone());
                                dev.status_event_id = event_id;
                                dev.status_message = Some(message);
                                changed = true;
                            }
                            continue;
                        }
                        _ => {}
                    }
                    if now >= entry.deadline {
                        if let Some(receipt) = entry.receipt.take() {
                            receipt.cancel_queued();
                        }
                        entry.active = false;
                        let status = entry.last_route_status;
                        let message = if status.is_some() || entry.last_route_detail.is_some() {
                            format_route_failure_message(status, entry.last_route_detail.as_deref())
                        } else {
                            "请求手机开启热点超时，请检查手机屏幕或系统热点设置".to_owned()
                        };
                        let event_id = self.status_event_seq.wrapping_add(1).max(1);
                        self.status_event_seq = event_id;
                        if let Some(dev) = devices.get_mut(&key) {
                            dev.phase = HotspotPhase::Failed;
                            dev.route_status = status;
                            dev.error_message = Some(message.clone());
                            dev.status_event_id = event_id;
                            dev.status_message = Some(message);
                            changed = true;
                        }
                    }
                }
                OperationKind::Close => {
                    let receipt_state = entry.receipt.as_ref().map(|r| r.snapshot().state);
                    match receipt_state {
                        Some(DeliveryState::Submitted | DeliveryState::OutcomeUnknown) => {
                            entry.receipt = None;
                            entry.active = false;
                            if let Some(dev) = devices.get_mut(&key) {
                                reset_device_to_idle(dev);
                                changed = true;
                            }
                        }
                        Some(DeliveryState::NotSent) => {
                            entry.receipt = None;
                            entry.lease = None;
                            if !entry.ble_attempted && entry.need_ble_close {
                                entry.ble_attempted = true;
                                actions.push(HotspotAction::FallbackBle {
                                    token: entry.token.clone(),
                                    target: entry.token.target.clone(),
                                    open: false,
                                    payload: entry.payload.clone(),
                                });
                                continue;
                            }
                            entry.active = false;
                            if let Some(dev) = devices.get_mut(&key) {
                                reset_device_to_idle(dev);
                                changed = true;
                            }
                        }
                        _ => {
                            if now >= entry.deadline {
                                if let Some(receipt) = entry.receipt.take() {
                                    receipt.cancel_queued();
                                }
                                entry.active = false;
                                if let Some(dev) = devices.get_mut(&key) {
                                    reset_device_to_idle(dev);
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        (actions, changed)
    }

    pub(crate) fn clear(&mut self) {
        for entry in self.operations.values_mut() {
            if let Some(receipt) = entry.receipt.take() {
                receipt.cancel_queued();
            }
        }
        self.operations.clear();
        self.peer_to_target.clear();
        self.pending_wifi.clear();
    }
}

pub(crate) fn reset_device_to_idle(dev: &mut HotspotDeviceState) {
    dev.phase = HotspotPhase::Idle;
    dev.ssid.clear();
    dev.password.clear();
    dev.battery = None;
    dev.encrypt_type = None;
    dev.frequency_band = None;
    dev.error_status = None;
    dev.error_message = None;
    dev.route_status = None;
    dev.transport = None;
    dev.linked_device_numbers = None;
    dev.wifi_state = HotspotWifiState::Idle;
    dev.wifi_error = None;
}

/// 将底层通道错误码与详情格式化为用户可读的中文热点失败提示。
pub(crate) fn format_route_failure_message(status: Option<u32>, detail: Option<&str>) -> String {
    match status {
        Some(15021) => {
            "手机拒绝热点逻辑通道（status=15021），请确认手机已开启小米互联与个人热点权限"
                .to_owned()
        }
        Some(52019) => {
            "手机拒绝热点认证等级（status=52019），请确认手机与电脑已登录同一小米账号".to_owned()
        }
        Some(code) => format!("手机拒绝热点连接请求（status={code}）"),
        None => detail
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("热点连接失败：{s}"))
            .unwrap_or_else(|| "手机热点通道建立失败，请稍后重试".to_owned()),
    }
}

/// 单次 BLE GATT 热点尝试句柄；支持在开启等待期间被同设备的关闭操作即时唤醒。
pub(crate) struct BleHotspotAttempt {
    service: Arc<HotspotService>,
    initial: HotspotToken,
    close: LatchMutex<Option<HotspotToken>>,
    pub(crate) notify: tokio::sync::Notify,
    attempted: AtomicBool,
    is_open: bool,
    last_route_status: LatchMutex<Option<u32>>,
}

impl BleHotspotAttempt {
    pub(crate) fn new(service: Arc<HotspotService>, token: HotspotToken, is_open: bool) -> Self {
        Self {
            service,
            initial: token,
            close: LatchMutex::new(None),
            notify: tokio::sync::Notify::new(),
            attempted: AtomicBool::new(false),
            is_open,
            last_route_status: LatchMutex::new(None),
        }
    }

    pub(crate) fn request_close(&self, token: HotspotToken) -> bool {
        if !self.is_open || !self.service.is_operation_current(&token) {
            return false;
        }
        self.close.with(|slot| *slot = Some(token));
        self.notify.notify_one();
        true
    }

    pub(crate) fn active(&self) -> bool {
        let token = self
            .close
            .with(|slot| slot.clone())
            .unwrap_or_else(|| self.initial.clone());
        self.service.is_operation_current(&token)
    }

    pub(crate) fn may_connect(&self) -> bool {
        !self.attempted.load(Ordering::Acquire) && self.service.is_operation_current(&self.initial)
    }

    pub(crate) fn has_close_request(&self) -> bool {
        let token = self.close.with(|slot| slot.clone());
        token
            .as_ref()
            .is_some_and(|token| self.service.is_operation_current(token))
    }

    pub(crate) fn begin_send(&self, followup_close: bool) -> bool {
        let token = if followup_close {
            let Some(tok) = self.close.with(|slot| slot.clone()) else {
                return false;
            };
            tok
        } else {
            self.initial.clone()
        };
        if !self.service.is_operation_current(&token) {
            return false;
        }
        self.attempted.store(true, Ordering::Release);
        true
    }

    pub(crate) fn record_route_status(&self, status: u32) {
        self.last_route_status.with(|slot| *slot = Some(status));
    }

    pub(crate) fn record_peer_service(&self, full_service_name: String) {
        self.service
            .record_peer_service(&self.initial.peer, full_service_name.clone());
        self.service
            .record_peer_service(&self.initial.target, full_service_name);
    }

    pub(crate) fn on_inbound_payload(&self, payload: &[u8]) -> anyhow::Result<HotspotMessage> {
        self.service
            .handle_payload_leased(&self.initial.peer, None, payload)
    }

    pub(crate) fn finish(&self, error: Option<String>) {
        if let Some(close_token) = self.close.with(|slot| slot.clone()) {
            self.service.mark_close_finished(&close_token);
            return;
        }
        if !self.is_open {
            self.service.mark_close_finished(&self.initial);
            return;
        }
        if self.service.is_operation_current(&self.initial) {
            let ble_status = self.last_route_status.with(|slot| *slot);
            let (wlan_status, wlan_detail) = self.service.last_route_failure(&self.initial);
            let status = ble_status.or(wlan_status);
            let message = match (status, error) {
                (Some(code), _) => format_route_failure_message(Some(code), None),
                (None, Some(err)) => format!("蓝牙开启热点失败：{err}"),
                (None, None) => format_route_failure_message(None, wlan_detail.as_deref()),
            };
            self.service.mark_open_failed(&self.initial, status, message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::hotspot::{OpenHotspotSuccessPayload, RequestOpenHotspotPayload};
    use interconnect_core::sdk::protocol::session_registry::PluginRoutes;

    #[test]
    fn wlan_52019_retries_lower_trust_levels_then_falls_back_to_ble() {
        let svc = HotspotService::new();
        let routes = PluginRoutes::default();
        let (token, payload) = svc.begin_open("ALIAS_01", "PEER_01", 0, 2);

        // 首次 0x30 租约收到 52019 并被丢弃 -> 应重试 0x28。
        let route_30 = routes.register("PEER_01", "LyraAccountApService");
        let sender_30 = route_30.sender();
        let receipt_30 = sender_30.send_tracked(payload.clone()).unwrap();
        assert!(svc.bind_wlan_delivery(&token, sender_30.lease_id(), receipt_30, 0x30));
        svc.record_logical_channel_failure(
            "PEER_01",
            Some(sender_30.lease_id().key()),
            0x30,
            Some(52019),
            "trust mismatch".into(),
        );
        sender_30.close();
        drop(route_30);
        let (actions, _) = svc.reconcile();
        assert!(matches!(
            actions.as_slice(),
            [HotspotAction::RetryWlan { trust: 0x28, .. }]
        ));

        // 第二次 0x28 收到 52019 -> 应重试 0x10。
        let route_28 = routes.register("PEER_01", "LyraAccountApService");
        let sender_28 = route_28.sender();
        let receipt_28 = sender_28.send_tracked(payload.clone()).unwrap();
        assert!(svc.bind_wlan_delivery(&token, sender_28.lease_id(), receipt_28, 0x28));
        svc.record_logical_channel_failure(
            "PEER_01",
            Some(sender_28.lease_id().key()),
            0x28,
            Some(52019),
            "trust mismatch".into(),
        );
        sender_28.close();
        drop(route_28);
        let (actions, _) = svc.reconcile();
        assert!(matches!(
            actions.as_slice(),
            [HotspotAction::RetryWlan { trust: 0x10, .. }]
        ));

        // 第三次 0x10 仍失败 -> 应回退 BLE。
        let route_10 = routes.register("PEER_01", "LyraAccountApService");
        let sender_10 = route_10.sender();
        let receipt_10 = sender_10.send_tracked(payload).unwrap();
        assert!(svc.bind_wlan_delivery(&token, sender_10.lease_id(), receipt_10, 0x10));
        svc.record_logical_channel_failure(
            "PEER_01",
            Some(sender_10.lease_id().key()),
            0x10,
            Some(52019),
            "trust mismatch".into(),
        );
        sender_10.close();
        drop(route_10);
        let (actions, _) = svc.reconcile();
        assert!(matches!(
            actions.as_slice(),
            [HotspotAction::FallbackBle { open: true, .. }]
        ));
    }

    #[test]
    fn wlan_15021_triggers_ble_fallback_and_preserves_status_on_final_failure() {
        let svc = HotspotService::new();
        let routes = PluginRoutes::default();
        let (token, payload) = svc.begin_open("ALIAS_02", "PEER_02", 0, 0);
        let route = routes.register("PEER_02", "LyraAccountApService");
        let sender = route.sender();
        let receipt = sender.send_tracked(payload).unwrap();
        assert!(svc.bind_wlan_delivery(&token, sender.lease_id(), receipt, 0x30));
        svc.record_logical_channel_failure(
            "PEER_02",
            Some(sender.lease_id().key()),
            0x30,
            Some(15021),
            "对端拒绝逻辑路由 (status=15021)".into(),
        );
        sender.close();
        drop(route);

        let (actions, _) = svc.reconcile();
        assert!(matches!(
            actions.as_slice(),
            [HotspotAction::FallbackBle { open: true, .. }]
        ));

        // 模拟 BLE 也不可用并结束尝试：应进入 Failed 且保留 15021 错误信息。
        let attempt = BleHotspotAttempt::new(Arc::new(svc), token.clone(), true);
        attempt.finish(Some("未找到可用蓝牙连接".into()));
        let state = attempt.service.device_state("ALIAS_02").expect("device state");
        assert_eq!(state.phase, HotspotPhase::Failed);
        assert_eq!(state.route_status, Some(15021));
        assert!(state
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("15021")));
    }

    #[test]
    fn open_success_maps_canonical_peer_to_alias_and_enqueues_wifi_connect() {
        let svc = HotspotService::new();
        let (_token, _payload) = svc.begin_open("UI_ALIAS_1", "CERT_PEER_1", 0, 2);
        let raw = HotspotMessage::OpenSuccess(OpenHotspotSuccessPayload {
            auto_type: 0,
            battery: 90,
            encrypt_type: 2,
            frequency_band: 2,
            ssid: "ExamplePhoneAP".into(),
            password: "fixture-password".into(),
        })
        .encode();
        svc.handle_payload_leased("CERT_PEER_1", None, &raw)
            .expect("decode ok");

        let st = svc.device_state("UI_ALIAS_1").expect("state by UI alias");
        assert_eq!(st.device_id, "UI_ALIAS_1");
        assert_eq!(st.phase, HotspotPhase::Active);
        assert_eq!(st.ssid, "ExamplePhoneAP");

        let (actions, _) = svc.reconcile();
        let token_id = match actions.as_slice() {
            [HotspotAction::AutoConnectWifi {
                target,
                token_id,
                ssid,
                password,
                encrypt_type,
                ..
            }] => {
                assert_eq!(target, "UI_ALIAS_1");
                assert_eq!(ssid, "ExamplePhoneAP");
                assert_eq!(password, "fixture-password");
                assert_eq!(*encrypt_type, Some(2));
                *token_id
            }
            other => panic!("expected AutoConnectWifi action, got {other:?}"),
        };

        assert!(svc.mark_wifi_connecting("UI_ALIAS_1", token_id));
        assert_eq!(
            svc.device_state("UI_ALIAS_1").unwrap().wifi_state,
            HotspotWifiState::Connecting
        );
        svc.mark_wifi_connected("UI_ALIAS_1", token_id, "ExamplePhoneAP");
        assert_eq!(
            svc.device_state("UI_ALIAS_1").unwrap().wifi_state,
            HotspotWifiState::Connected
        );

        // 关闭后立即清空凭据，并使旧 token_id 失效。
        let (close_tok, _, need_remote) = svc.begin_close("UI_ALIAS_1", "CERT_PEER_1");
        assert!(need_remote);
        assert!(!svc.is_wifi_connect_still_valid("UI_ALIAS_1", token_id));
        svc.mark_wifi_failed("UI_ALIAS_1", token_id, "stale".into());
        svc.mark_close_finished(&close_tok);
        let closed = svc.device_state("UI_ALIAS_1").unwrap();
        assert_eq!(closed.phase, HotspotPhase::Idle);
        assert!(closed.ssid.is_empty());
        assert!(closed.password.is_empty());
        assert_eq!(closed.wifi_state, HotspotWifiState::Idle);
        assert!(closed.wifi_error.is_none());
    }

    #[test]
    fn opening_timeout_transitions_to_failed_without_hanging() {
        let mut book = HotspotRemoteBook::default();
        let mut devices = HashMap::new();
        let start = Instant::now();
        let payload = HotspotMessage::RequestOpen(RequestOpenHotspotPayload::default()).encode();
        let _token = book.begin_open("DEV_TIMEOUT", "DEV_TIMEOUT", payload, start);
        devices.insert(
            "DEV_TIMEOUT".to_owned(),
            HotspotDeviceState {
                device_id: "DEV_TIMEOUT".to_owned(),
                phase: HotspotPhase::Opening,
                ..Default::default()
            },
        );
        let (_actions, changed) = book.reconcile(&mut devices, start + HOTSPOT_OPEN_TIMEOUT + Duration::from_secs(1));
        assert!(changed);
        let dev = devices.get("DEV_TIMEOUT").unwrap();
        assert_eq!(dev.phase, HotspotPhase::Failed);
        assert!(dev.error_message.as_deref().is_some_and(|m| m.contains("超时")));
    }
}
