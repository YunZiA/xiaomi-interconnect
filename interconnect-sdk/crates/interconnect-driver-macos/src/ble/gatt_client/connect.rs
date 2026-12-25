//! 仅在物理连接尚未建立时处理无错误断开，不重放 GATT 订阅或业务请求。

use super::super::scanner::ConnectEvent;
use super::wait_with_admission;
use anyhow::{Result, bail, ensure};
use interconnect_core::driver_api::ConnectionAdmission;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// 两次建连共用一个期限和原有的准入条件，明确错误及再次断开直接结束。
pub(super) async fn establish(
    admission: ConnectionAdmission<'_>,
    mut begin: impl FnMut() -> oneshot::Receiver<ConnectEvent>,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut interrupted = false;
    loop {
        ensure!(admission(), "BLE 连接准入已撤销");
        ensure!(Instant::now() < deadline, "CoreBluetooth 操作超时");
        let rx = begin();
        let remaining = deadline.saturating_duration_since(Instant::now());
        match wait_with_admission(rx, remaining, admission).await? {
            ConnectEvent::Connected => return Ok(()),
            ConnectEvent::Failed(reason) => bail!("CoreBluetooth 连接外设失败: {reason}"),
            ConnectEvent::Interrupted if !interrupted => {
                interrupted = true;
                tracing::info!("CoreBluetooth 在建连时收到无错误断开，重新提交物理连接");
            }
            ConnectEvent::Interrupted => bail!("CoreBluetooth 建连阶段再次断开"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn reply(event: ConnectEvent) -> oneshot::Receiver<ConnectEvent> {
        let (tx, rx) = oneshot::channel();
        assert!(tx.send(event).is_ok());
        rx
    }

    #[tokio::test]
    async fn one_interruption_can_reconnect_before_service_discovery() {
        let mut events = [ConnectEvent::Interrupted, ConnectEvent::Connected].into_iter();
        establish(&|| true, || reply(events.next().unwrap()))
            .await
            .unwrap();
        assert!(events.next().is_none());
    }

    #[tokio::test]
    async fn repeated_interruption_and_explicit_error_are_terminal() {
        for (event, expected) in [
            (ConnectEvent::Interrupted, 2),
            (ConnectEvent::Failed("外设已断开连接".to_owned()), 1),
        ] {
            let mut events = [event, ConnectEvent::Interrupted].into_iter();
            assert!(
                establish(&|| true, || reply(events.next().unwrap()))
                    .await
                    .is_err()
            );
            assert_eq!(2 - events.len(), expected);
        }
    }

    #[tokio::test]
    async fn revoked_admission_never_starts_a_second_connection() {
        let allowed = AtomicBool::new(true);
        let mut count = 0;
        let result = establish(&|| allowed.load(Ordering::Acquire), || {
            count += 1;
            allowed.store(false, Ordering::Release);
            reply(ConnectEvent::Interrupted)
        })
        .await;
        assert!(result.is_err());
        assert_eq!(count, 1);
    }
}
