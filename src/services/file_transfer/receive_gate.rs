//! Express 数据 Socket 的一次性接收准入。数据线程不能因 TCP 已连接就创建文件。

use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};

const PENDING: u8 = 0;
const ACCEPTED: u8 = 1;
const CLOSED: u8 = 2;

#[derive(Default)]
pub(crate) struct ExpressReceiveGate(AtomicU8);

impl ExpressReceiveGate {
    /// 只在本次 StreamSnd 已明确确认、控制回复发送后调用。
    pub(crate) fn accept(&self) -> bool {
        match self
            .0
            .compare_exchange(PENDING, ACCEPTED, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) | Err(ACCEPTED) => true,
            Err(_) => false,
        }
    }

    pub(crate) fn accepted(&self) -> bool {
        self.0.load(Ordering::Acquire) == ACCEPTED
    }

    pub(crate) fn closed(&self) -> bool {
        self.0.load(Ordering::Acquire) == CLOSED
    }

    pub(crate) fn close(&self) {
        self.0.store(CLOSED, Ordering::Release);
    }
}

/// 控制会话退出时撤销数据线程准入，迟到的确认不能重新激活。
pub(crate) struct ExpressReceiveScope {
    gate: Arc<ExpressReceiveGate>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ExpressReceiveScope {
    pub(crate) fn new(gate: Arc<ExpressReceiveGate>) -> Self {
        Self { gate, worker: None }
    }

    pub(crate) fn install_worker(&mut self, worker: std::thread::JoinHandle<()>) {
        debug_assert!(self.worker.is_none());
        self.worker = Some(worker);
    }
}

impl Drop for ExpressReceiveScope {
    fn drop(&mut self) {
        self.gate.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_or_closed_data_socket_cannot_receive_and_late_accept_cannot_reopen() {
        let gate = Arc::new(ExpressReceiveGate::default());
        assert!(!gate.accepted());
        let scope = ExpressReceiveScope::new(gate.clone());
        assert!(gate.accept());
        assert!(gate.accepted());
        drop(scope);
        assert!(gate.closed());
        assert!(!gate.accept());
        assert!(!gate.accepted());
    }

    #[test]
    fn denied_pending_request_never_becomes_accepted() {
        let gate = ExpressReceiveGate::default();
        gate.close();
        assert!(!gate.accept());
    }
}
