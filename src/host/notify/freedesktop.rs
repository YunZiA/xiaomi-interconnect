//! Linux 通知共用一条长连接，保证 GNOME 不因发送者离线而立即销毁通知来源。
//!
//! 本模块接收宿主构造的标准 hint，每次创建新通知，保留互传通知的点击动作；
//! 同时按正数毫秒超时定时调用 `CloseNotification`，避免 GNOME Shell 忽略 `expire_timeout`
//! 并在键鼠空闲时长期滞留通知横幅。

use crate::host::lock_policy::CacheMutex;
use anyhow::{Context, Result};
use notify_rust::{Notification, Timeout};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::{Message, Type};
use zbus::zvariant::Value;
use zbus::MatchRule;

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
static CONNECTION: LazyLock<CacheMutex<Option<Connection>>> =
    LazyLock::new(|| CacheMutex::new_default("Linux 桌面通知会话连接"));

fn connection() -> Result<Connection> {
    let mut slot = CONNECTION.lock();
    if slot.as_ref().is_none_or(Connection::is_closed) {
        *slot = Some(Connection::session().context("连接桌面通知会话失败")?);
    }
    Ok(slot
        .as_ref()
        .expect("notification connection initialized")
        .clone())
}

type NotifyBody<'a> = (
    &'a str,
    u32,
    &'a str,
    &'a str,
    &'a str,
    &'a Vec<String>,
    HashMap<&'a str, Value<'a>>,
    i32,
);

fn body(notification: &Notification) -> NotifyBody<'_> {
    (
        &notification.appname,
        0,
        &notification.icon,
        &notification.summary,
        &notification.body,
        &notification.actions,
        notification.hints.iter().map(Into::into).collect(),
        i32::from(notification.timeout),
    )
}

pub(super) struct Handle {
    id: u32,
    signals: Option<MessageIterator>,
}

/// 仅当通知指定正数毫秒超时时返回客户端自动关闭延迟；`0`、`Never` 或 `Default` 交由服务端默认策略处理。
fn auto_close_delay(timeout: Timeout) -> Option<Duration> {
    match timeout {
        Timeout::Milliseconds(ms) if ms > 0 => Some(Duration::from_millis(u64::from(ms))),
        Timeout::Milliseconds(_) | Timeout::Never | Timeout::Default => None,
    }
}

/// 在共享异步运行时上按超时调度 `CloseNotification(id)`，确保空闲桌面环境下横幅按时收起并结束未点击动作的等待。
fn schedule_auto_close(connection: &Connection, id: u32, timeout: Timeout) {
    let Some(delay) = auto_close_delay(timeout) else {
        return;
    };
    if id == 0 {
        return;
    }
    let async_conn = connection.inner().clone();
    crate::host::async_rt::spawn(async move {
        tokio::time::sleep(delay).await;
        if async_conn.is_closed() {
            return;
        }
        if let Err(err) = async_conn
            .call_method(
                Some(SERVICE),
                PATH,
                Some(SERVICE),
                "CloseNotification",
                &id,
            )
            .await
        {
            tracing::debug!(id, %err, "自动关闭 Linux 桌面通知失败");
        }
    });
}

/// 使用进程持有的同一个发送者；丢弃返回的通知句柄不会关闭会话连接。
pub(super) fn show(notification: &Notification) -> Result<Handle> {
    let connection = connection()?;
    // 先订阅再发送，避免用户立即点击或服务立即关闭时漏掉动作。
    let signals = if notification.actions.is_empty() {
        None
    } else {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(SERVICE)?
            .interface(SERVICE)?
            .path(PATH)?
            .build();
        Some(MessageIterator::for_match_rule(
            rule,
            &connection,
            Some(64),
        )?)
    };
    let id = connection
        .call_method(
            Some(SERVICE),
            PATH,
            Some(SERVICE),
            "Notify",
            &body(notification),
        )?
        .body()
        .deserialize::<u32>()?;
    schedule_auto_close(&connection, id, notification.timeout);
    Ok(Handle { id, signals })
}

fn response(message: &Message, expected_id: u32) -> Option<String> {
    match message.header().member()?.as_str() {
        "ActionInvoked" => {
            let (id, action) = message.body().deserialize::<(u32, String)>().ok()?;
            (id == expected_id).then_some(action)
        }
        "NotificationClosed" => {
            let (id, _) = message.body().deserialize::<(u32, u32)>().ok()?;
            (id == expected_id).then(|| "__closed".into())
        }
        _ => None,
    }
}

impl Handle {
    /// 仅处理该通知的点击或关闭信号，保持原有互传提示的动作接口。
    pub(super) fn wait_for_action(mut self, callback: impl FnOnce(&str)) {
        let Some(signals) = self.signals.as_mut() else {
            return;
        };
        for message in signals {
            let Ok(message) = message else { break };
            if let Some(action) = response(&message, self.id) {
                callback(&action);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_wire_shape_preserves_icon_hints_actions_and_creates_a_new_item() {
        let mut notification = Notification::new();
        notification
            .appname("示例应用")
            .summary("测试标题")
            .body("测试正文")
            .icon("example-icon")
            .image_path("/example/app-icon.png")
            .action("default", "打开")
            .hint(notify_rust::Hint::DesktopEntry("org.example.app".into()));
        let request = body(&notification);
        assert_eq!(request.1, 0);
        assert_eq!(request.2, "example-icon");
        assert_eq!(request.5, &["default", "打开"]);
        assert!(request.6.contains_key("desktop-entry"));
        assert_eq!(
            request.6.get("image-path"),
            Some(&Value::from("/example/app-icon.png"))
        );
        let message = Message::method_call(PATH, "Notify")
            .unwrap()
            .build(&request)
            .unwrap();
        // zvariant 用结构类型表示整个方法参数元组。
        assert_eq!(message.body().signature().to_string(), "(susssasa{sv}i)");
    }

    #[test]
    fn unrelated_notifications_cannot_trigger_an_open_action() {
        let clicked = Message::signal(PATH, SERVICE, "ActionInvoked")
            .unwrap()
            .build(&(7u32, "default"))
            .unwrap();
        assert_eq!(response(&clicked, 7), Some("default".into()));
        assert_eq!(response(&clicked, 8), None);
        let closed = Message::signal(PATH, SERVICE, "NotificationClosed")
            .unwrap()
            .build(&(7u32, 2u32))
            .unwrap();
        assert_eq!(response(&closed, 7), Some("__closed".into()));
        assert_eq!(response(&closed, 8), None);
    }

    #[test]
    fn auto_close_delay_honors_positive_millisecond_timeouts_only() {
        assert_eq!(
            auto_close_delay(Timeout::Milliseconds(3500)),
            Some(Duration::from_millis(3500))
        );
        assert_eq!(
            auto_close_delay(Timeout::Milliseconds(8000)),
            Some(Duration::from_millis(8000))
        );
        assert_eq!(auto_close_delay(Timeout::Milliseconds(0)), None);
        assert_eq!(auto_close_delay(Timeout::Never), None);
        assert_eq!(auto_close_delay(Timeout::Default), None);
    }

    #[test]
    fn close_notification_wire_shape_encodes_single_u32_id() {
        let message = Message::method_call(PATH, "CloseNotification")
            .unwrap()
            .build(&42u32)
            .unwrap();
        assert_eq!(message.body().signature().to_string(), "u");
        assert_eq!(message.body().deserialize::<u32>().unwrap(), 42);
    }
}
