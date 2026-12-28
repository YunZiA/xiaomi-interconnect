//! 投屏业务状态的唯一记录。设备别名只索引同一实例，媒体工作者通过代次凭据上报状态。

use super::{CastSessionState, RtspPhase};
use crate::host::lock_policy::{CriticalMutex, LatchMutex};
use crate::services::mirror::protocol::MirrorScreenKey;
use interconnect_core::driver_api::StopToken;
use std::{
    collections::HashMap,
    sync::{atomic::AtomicBool, Arc},
};

struct OperationState {
    phase: CastSessionState,
    media_generation: u64,
    endpoint: Option<String>,
}

pub(super) struct CastOperation {
    pub(super) trace: crate::host::logging::Trace,
    observer: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(super) screen: std::sync::OnceLock<MirrorScreenKey>,
    pub(super) aspect_ratio: LatchMutex<Option<f32>>,
    /// 已分配屏幕和其 RTSP 工作者共享控制位，同设备的其他操作不会继承。
    pub(super) audio_enabled: Arc<AtomicBool>,
    pub(super) idr_requested: Arc<AtomicBool>,
    pub(super) token: Arc<StopToken>,
    pub(super) media_start: CriticalMutex<()>,
    state: CriticalMutex<OperationState>,
}

impl CastOperation {
    pub(super) fn new(parent: &StopToken, observer: Option<Arc<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        Arc::new(Self {
            trace: crate::host::logging::Trace::background(crate::host::logging::Operation::Cast),
            observer,
            screen: Default::default(),
            aspect_ratio: LatchMutex::new(None),
            audio_enabled: Arc::new(AtomicBool::new(true)),
            idr_requested: Arc::default(),
            token: Arc::new(parent.child()),
            media_start: CriticalMutex::new((), "投屏媒体启动串行锁"),
            state: CriticalMutex::new(
                OperationState {
                    phase: CastSessionState::Negotiating,
                    media_generation: 0,
                    endpoint: None,
                },
                "投屏操作状态",
            ),
        })
    }

    pub(super) fn phase(&self) -> CastSessionState {
        let Ok(mut state) = self.state.lock() else {
            return CastSessionState::Terminated;
        };
        if self.token.is_stopped() {
            state.phase = CastSessionState::Terminated;
        }
        state.phase
    }

    pub(super) fn is_active(&self) -> bool {
        matches!(
            self.phase(),
            CastSessionState::Negotiating | CastSessionState::Streaming | CastSessionState::Paused
        )
    }

    pub(super) fn endpoint(&self) -> Option<String> {
        self.state.lock().ok()?.endpoint.clone()
    }

    fn snapshot(&self) -> (CastSessionState, Option<String>) {
        let Ok(mut state) = self.state.lock() else {
            return (CastSessionState::Terminated, None);
        };
        if self.token.is_stopped() {
            state.phase = CastSessionState::Terminated;
        }
        (state.phase, state.endpoint.clone())
    }

    pub(super) fn changed(&self) {
        if let Some(observer) = &self.observer {
            observer();
        }
    }

    pub(super) fn stop(&self) {
        let mut changed = false;
        self.state.teardown(|state| {
            changed = state.phase != CastSessionState::Terminated;
            state.phase = CastSessionState::Terminated;
        });
        self.token.request_stop();
        if changed {
            self.changed();
        }
    }

    pub(super) fn report_synchronous_sink(&self, endpoint: &str, streaming: bool) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if self.token.is_stopped() || state.phase == CastSessionState::Terminated {
            return;
        }
        state.endpoint = Some(endpoint.into());
        state.phase = if streaming {
            CastSessionState::Streaming
        } else {
            CastSessionState::Negotiating
        };
        drop(state);
        self.changed();
    }

    /// 新媒体工作者必须领取代次；旧 RTSP 线程即使晚退出也不能覆盖接管后的状态。
    pub(super) fn attach_media(self: &Arc<Self>, endpoint: &str) -> Option<MediaTicket> {
        let mut state = self.state.lock().ok()?;
        if self.token.is_stopped() || state.phase == CastSessionState::Terminated {
            return None;
        }
        state.media_generation = state.media_generation.wrapping_add(1);
        state.endpoint = Some(endpoint.into());
        state.phase = CastSessionState::Negotiating;
        let ticket = MediaTicket {
            operation: self.clone(),
            generation: state.media_generation,
        };
        drop(state);
        self.changed();
        Some(ticket)
    }
}

#[derive(Clone)]
pub(crate) struct MediaTicket {
    operation: Arc<CastOperation>,
    generation: u64,
}

impl MediaTicket {
    pub(crate) fn screen_audio_enabled(&self) -> Option<bool> {
        self.screen()?;
        self.is_current().then(|| self.operation.audio_enabled.load(std::sync::atomic::Ordering::Acquire))
    }

    pub(crate) fn screen(&self) -> Option<&MirrorScreenKey> {
        self.operation.screen.get()
    }

    pub(crate) fn port(&self) -> Option<u16> {
        self.operation
            .endpoint()?
            .parse::<std::net::SocketAddr>()
            .ok()
            .map(|socket| socket.port())
    }

    pub(crate) fn is_current(&self) -> bool {
        let Ok(state) = self.operation.state.lock() else {
            return false;
        };
        state.media_generation == self.generation
            && state.phase != CastSessionState::Terminated
            && !self.operation.token.is_stopped()
    }

    pub(super) fn phase(&self) -> CastSessionState {
        let Ok(state) = self.operation.state.lock() else {
            return CastSessionState::Terminated;
        };
        if self.operation.token.is_stopped() || state.media_generation != self.generation {
            CastSessionState::Terminated
        } else {
            state.phase
        }
    }

    pub(super) fn report_rtsp(&self, phase: RtspPhase) {
        if phase == RtspPhase::Teardown {
            self.finish();
            return;
        }
        let Ok(mut state) = self.operation.state.lock() else {
            return;
        };
        if state.media_generation != self.generation
            || self.operation.token.is_stopped()
            || state.phase == CastSessionState::Terminated
        {
            return;
        }
        let next = match phase {
            RtspPhase::Playing => CastSessionState::Streaming,
            RtspPhase::Paused => CastSessionState::Paused,
            _ => CastSessionState::Negotiating,
        };
        if state.phase != next {
            state.phase = next;
            drop(state);
            self.operation.changed();
        }
    }

    pub(super) fn finish(&self) {
        self.finish_with(|| {});
    }

    pub(super) fn belongs_to(&self, operation: &Arc<CastOperation>) -> bool {
        Arc::ptr_eq(&self.operation, operation)
    }

    /// 窗口关闭必须以实际媒体代次结算，不能仅凭设备或操作令牌关闭换端点后的新流。
    pub(super) fn finish_with(&self, before_stop: impl FnOnce()) -> bool {
        let changed = {
            let Ok(mut state) = self.operation.state.lock() else {
                return false;
            };
            if state.media_generation != self.generation
                || state.phase == CastSessionState::Terminated
                || self.operation.token.is_stopped()
            {
                false
            } else {
                state.phase = CastSessionState::Terminated;
                true
            }
        };
        if changed {
            before_stop();
            self.operation.token.request_stop();
            self.operation.changed();
        }
        changed
    }
}

/// 单一索引持有共享操作记录；全局停止门禁只约束无操作的入站请求，并不是第二份业务阶段。
#[derive(Default)]
pub(super) struct OperationBook {
    pub(super) observer: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(super) screens: HashMap<MirrorScreenKey, ScreenOperation>,
    pub(super) aliases: HashMap<String, Arc<CastOperation>>,
    pub(super) admission_closed: bool,
}

pub(super) struct ScreenOperation {
    /// 只在本地使用。即使手机复用会话号，更换端口也会生成新的操作身份。
    pub(super) id: uuid::Uuid,
    pub(super) parent: Option<Arc<CastOperation>>,
    pub(super) operation: Arc<CastOperation>,
    pub(super) ip: String,
    pub(super) port: u16,
}

impl OperationBook {
    fn key(target: &str) -> String {
        target.trim().to_ascii_uppercase()
    }

    fn keys(target: &str) -> Vec<String> {
        let key = Self::key(target);
        let bare = Self::key(super::CastSession::strip_port(target));
        if key == bare {
            vec![key]
        } else {
            vec![key, bare]
        }
    }

    pub(super) fn get(&self, target: &str) -> Option<Arc<CastOperation>> {
        let key = Self::key(target);
        if let Some(operation) = self.aliases.get(&key) {
            return Some(operation.clone());
        }
        let bare = Self::key(super::CastSession::strip_port(target));
        let operation = self.aliases.get(&bare)?;
        // 明确给出不同端口不是同一次媒体操作，即使 IP 相同也不能误认。
        if key != bare
            && operation
                .endpoint()
                .is_some_and(|endpoint| Self::key(&endpoint) != key)
        {
            return None;
        }
        Some(operation.clone())
    }

    pub(super) fn by_token(&self, token: &Arc<StopToken>) -> Option<Arc<CastOperation>> {
        self.aliases
            .values()
            .chain(self.screens.values().map(|s| &s.operation))
            .find(|operation| Arc::ptr_eq(&operation.token, token))
            .cloned()
    }

    pub(super) fn begin(
        &mut self,
        targets: &[&str],
        parent: &StopToken,
    ) -> (Arc<CastOperation>, Vec<Arc<CastOperation>>) {
        let operation = CastOperation::new(parent, self.observer.clone());
        let mut replaced = Vec::new();
        self.admission_closed = false;
        for (index, key) in targets
            .iter()
            .filter(|target| !target.trim().is_empty())
            .flat_map(|target| Self::keys(target))
            .enumerate()
        {
            if let Some(old) = self.aliases.get(&key) {
                if Arc::ptr_eq(old, &operation) {
                    continue;
                }
                if index != 0
                    && old.is_active()
                    && !replaced.iter().any(|entry| Arc::ptr_eq(entry, old))
                {
                    continue;
                }
                if !replaced.iter().any(|entry| Arc::ptr_eq(entry, old)) {
                    replaced.push(old.clone());
                }
            }
            self.aliases.insert(key, operation.clone());
        }
        operation.changed();
        (operation, replaced)
    }

    pub(super) fn bind(&mut self, operation: &Arc<CastOperation>, target: &str) {
        if operation.screen.get().is_some() {
            return;
        }
        if target.trim().is_empty() || !operation.is_active() {
            return;
        }
        for key in Self::keys(target) {
            if self
                .aliases
                .get(&key)
                .is_some_and(|other| !Arc::ptr_eq(other, operation) && other.is_active())
            {
                continue;
            }
            self.aliases.insert(key, operation.clone());
        }
    }

    pub(super) fn stopped_for(&self, target: &str) -> bool {
        self.admission_closed
            || self
                .get(target)
                .is_some_and(|operation| !operation.is_active())
    }

    pub(super) fn prepare_inbound(&mut self, peer: &str, endpoint: Option<&str>) -> bool {
        if self
            .get(peer)
            .is_some_and(|operation| operation.is_active())
        {
            return false;
        }
        if !self.stopped_for(peer) && !endpoint.is_some_and(|ip| self.stopped_for(ip)) {
            return false;
        }
        if let Some(previous) = self.get(peer) {
            self.aliases
                .retain(|_, operation| !Arc::ptr_eq(operation, &previous));
        }
        if let Some(ip) = endpoint {
            for key in Self::keys(ip) {
                if self
                    .aliases
                    .get(&key)
                    .is_some_and(|operation| !operation.is_active())
                {
                    self.aliases.remove(&key);
                }
            }
        }
        self.admission_closed = false;
        true
    }

    pub(super) fn admit_display(
        &mut self,
        peer: &str,
        endpoint: &str,
    ) -> Option<Arc<CastOperation>> {
        if self.stopped_for(peer) {
            return None;
        }
        let operation = if let Some(current) = self.get(peer) {
            current
        } else {
            if self.stopped_for(endpoint) {
                return None;
            }
            let operation = CastOperation::new(&StopToken::default(), self.observer.clone());
            self.bind(&operation, peer);
            operation.changed();
            operation
        };
        self.bind(&operation, endpoint);
        Some(operation)
    }

    pub(super) fn stop_device(&mut self, target: &str) -> Arc<CastOperation> {
        if let Some(operation) = self.get(target) {
            operation.stop();
            operation
        } else {
            let operation = CastOperation::new(&StopToken::default(), self.observer.clone());
            operation.stop();
            self.aliases.insert(Self::key(target), operation.clone());
            operation
        }
    }

    pub(super) fn phases(&self) -> HashMap<String, CastSessionState> {
        // 一次快照内同一实例只读一次，所有别名具有相同业务阶段。
        let mut snapshots = HashMap::new();
        let mut phases: HashMap<_, _> = self
            .aliases
            .iter()
            .map(|(key, operation)| {
                let phase = snapshots
                    .entry(Arc::as_ptr(operation))
                    .or_insert_with(|| operation.snapshot())
                    .0;
                (key.clone(), phase)
            })
            .collect();
        for (phase, endpoint) in snapshots.into_values() {
            if let Some(endpoint) = endpoint {
                phases.entry(Self::key(&endpoint)).or_insert(phase);
            }
        }
        for (key, screen) in &self.screens {
            let phase = screen.operation.phase();
            if let Some(parent) = &screen.parent {
                for (alias, record) in &self.aliases {
                    if Arc::ptr_eq(parent, record) {
                        let previous = phases.entry(alias.clone()).or_insert(phase);
                        if rank(phase) > rank(*previous) {
                            *previous = phase;
                        }
                    }
                }
            }
            for target in [
                Self::key(&key.peer_id),
                Self::key(&screen.ip),
                Self::key(&format!("{}:{}", screen.ip, screen.port)),
            ] {
                let previous = phases.entry(target).or_insert(phase);
                if rank(phase) > rank(*previous) {
                    *previous = phase;
                }
            }
        }
        phases
    }

    pub(super) fn aggregate(&self) -> CastSessionState {
        self.aggregate_phases(&self.phases())
    }

    pub(super) fn aggregate_phases(
        &self,
        phases: &HashMap<String, CastSessionState>,
    ) -> CastSessionState {
        phases
            .values()
            .copied()
            .max_by_key(|phase| rank(*phase))
            .unwrap_or(if self.admission_closed {
                CastSessionState::Terminated
            } else {
                CastSessionState::Idle
            })
    }

    pub(super) fn active_identifiers(&self) -> Vec<String> {
        Self::active_from_phases(&self.phases())
    }

    pub(super) fn active_from_phases(phases: &HashMap<String, CastSessionState>) -> Vec<String> {
        let mut identifiers: Vec<_> = phases
            .iter()
            .filter_map(|(key, phase)| {
                matches!(
                    phase,
                    CastSessionState::Negotiating
                        | CastSessionState::Streaming
                        | CastSessionState::Paused
                )
                .then(|| key.clone())
            })
            .collect();
        identifiers.sort();
        identifiers
    }
}

pub(super) fn rank(phase: CastSessionState) -> u8 {
    match phase {
        CastSessionState::Streaming => 4,
        CastSessionState::Paused => 3,
        CastSessionState::Negotiating => 2,
        CastSessionState::Terminated => 1,
        CastSessionState::Idle => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_ignores_duplicate_phases_and_replaced_media() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let count = Arc::new(AtomicUsize::new(0));
        let observed = count.clone();
        let mut book = OperationBook {
            observer: Some(Arc::new(move || { observed.fetch_add(1, Ordering::Relaxed); })),
            ..Default::default()
        };
        let (operation, _) = book.begin(&["fixture-peer"], &StopToken::default());
        let old = operation.attach_media("fixture-a").unwrap();
        let next = operation.attach_media("fixture-b").unwrap();
        count.store(0, Ordering::Relaxed);
        old.finish();
        old.report_rtsp(RtspPhase::Playing);
        for _ in 0..1000 {
            next.report_rtsp(RtspPhase::Playing);
        }
        assert_eq!(count.load(Ordering::Relaxed), 1);
        next.finish();
        assert_eq!(count.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn media_callbacks_update_the_only_operation_and_old_worker_cannot_finish_replacement() {
        let mut book = OperationBook::default();
        let (operation, _) = book.begin(&["ABCDEF01", "192.0.2.1"], &StopToken::default());
        let first = operation.attach_media("192.0.2.1:7236").unwrap();
        assert_eq!(book.aggregate(), CastSessionState::Negotiating);
        first.report_rtsp(RtspPhase::Playing);
        assert_eq!(book.phases()["ABCDEF01"], CastSessionState::Streaming);
        assert_eq!(book.phases()["192.0.2.1"], CastSessionState::Streaming);
        let next = operation.attach_media("192.0.2.1:7237").unwrap();
        assert!(!first.finish_with(|| panic!("迟到的窗口关闭不能执行新媒体的停止副作用")));
        assert_eq!(book.aggregate(), CastSessionState::Negotiating);
        next.report_rtsp(RtspPhase::Paused);
        assert_eq!(book.aggregate(), CastSessionState::Paused);
        next.finish();
        assert_eq!(book.aggregate(), CastSessionState::Terminated);
        assert!(operation.token.is_stopped());
    }

    #[test]
    fn stopping_one_device_and_parent_revocation_are_isolated() {
        let mut book = OperationBook::default();
        let parent = StopToken::default();
        let (first, _) = book.begin(&["ABCDEF01", "192.0.2.1"], &parent);
        let (second, _) = book.begin(&["ABCDEF02", "192.0.2.1"], &parent);
        let a = first.attach_media("192.0.2.1:7236").unwrap();
        let b = second.attach_media("192.0.2.1:7237").unwrap();
        book.bind(&first, "192.0.2.1:7236");
        book.bind(&second, "192.0.2.1:7237");
        a.report_rtsp(RtspPhase::Playing);
        b.report_rtsp(RtspPhase::Playing);
        book.stop_device("ABCDEF01");
        assert_eq!(book.phases()["ABCDEF01"], CastSessionState::Terminated);
        assert_eq!(book.phases()["ABCDEF02"], CastSessionState::Streaming);
        assert_eq!(
            book.get("192.0.2.1:7237").unwrap().phase(),
            CastSessionState::Streaming
        );
        parent.request_stop();
        assert_eq!(book.aggregate(), CastSessionState::Terminated);
    }
}
