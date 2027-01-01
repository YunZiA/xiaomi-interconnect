//! 应用级中英双语（`zh-CN` / `en-US`）单一数据源与零分配静态文案入口。
//!
//! 分层契约：
//! - 零 UI 框架依赖、零异步运行时依赖、零磁盘 I/O，可被 `host`、`daemon`、`ipc`、`runtime`、
//!   `application_api` 与 `gpui_app` 安全共享；
//! - 持久化权威唯一归属 `AppConfig.language`（`config.json`），本模块仅维护进程内只读原子镜像；
//! - 测试环境下通过线程局部覆盖隔离语言切换，避免 `cargo test` 并行用例互相污染。

// 显式传入本进程解析出的语言，避免重复维护语言状态，并保留并行测试的线程隔离。
// 参数按引用传给格式化器，与原生 format! 一样不消耗调用者的值。
macro_rules! tr {
    ($group:ident::$key:ident, $($name:ident = $value:expr),+ $(,)?) => {
        $crate::text::$group::$key::get!($crate::i18n::current_locale(), $($name = &$value),+)
    };
    ($group:ident::$key:ident $(, $value:expr)? $(,)?) => {
        $crate::text::$group::$key::get($crate::i18n::current_locale() $(, &$value)?)
    };
}

pub mod common;
pub mod device;
pub mod errors;
pub mod host;
pub mod os_locale;

pub use crate::Locale;
use serde::{Deserialize, Serialize};

#[cfg(not(test))]
use std::sync::{
    atomic::{AtomicU8, Ordering},
    OnceLock,
};

#[cfg(test)]
use std::cell::Cell;

/// 用户可配置的语言偏好（持久化于 `AppConfig.language`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LanguagePreference {
    /// 跟随操作系统首选语言（`zh*` 解析为简体中文，其余回退 English）。
    #[default]
    #[serde(rename = "system")]
    System,
    /// 固定使用简体中文。
    #[serde(rename = "zh-CN", alias = "zh_CN", alias = "zh")]
    ZhCn,
    /// 固定使用英文。
    #[serde(rename = "en-US", alias = "en_US", alias = "en")]
    EnUs,
}

impl LanguagePreference {
    /// 设置界面展示的全部可选语言偏好（固定顺序）。
    pub const ALL: [Self; 3] = [Self::System, Self::ZhCn, Self::EnUs];

    /// 返回用于配置文件与协议传输的规范编码。
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
        }
    }

    /// 容错解析语言编码，未知值回退为跟随系统。
    pub fn from_code(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "zh" | "zh-cn" | "zh_cn" | "zh-hans" => Self::ZhCn,
            "en" | "en-us" | "en_us" => Self::EnUs,
            _ => Self::System,
        }
    }

    /// 结合宿主系统语言解析实际生效的界面语言。
    pub const fn resolve(self, os_locale: Locale) -> Locale {
        match self {
            Self::System => os_locale,
            Self::ZhCn => Locale::ZhCn,
            Self::EnUs => Locale::EnUs,
        }
    }

    /// 设置页分段按钮标签：语言自称固定原生文字，避免用户误切语言后找不到切回入口。
    pub fn option_label(self) -> &'static str {
        match self {
            Self::System => tr!(common::system),
            Self::ZhCn => "简体中文",
            Self::EnUs => "English",
        }
    }

    #[cfg(not(test))]
    const fn to_u8(self) -> u8 {
        match self {
            Self::System => 0,
            Self::ZhCn => 1,
            Self::EnUs => 2,
        }
    }

    #[cfg(not(test))]
    const fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::ZhCn,
            2 => Self::EnUs,
            _ => Self::System,
        }
    }
}

impl Locale {
    /// 当前是否为英文界面。
    pub const fn is_en(self) -> bool {
        matches!(self, Self::EnUs)
    }
}

#[cfg(not(test))]
static CURRENT_PREF: AtomicU8 = AtomicU8::new(0);

#[cfg(not(test))]
static DETECTED_OS_LOCALE: OnceLock<Locale> = OnceLock::new();

#[cfg(test)]
thread_local! {
    /// 测试线程局部语言状态：`(偏好, 模拟的系统语言)`，默认 `(System, ZhCn)` 以确保并发测试确定性。
    static TEST_STATE: Cell<(LanguagePreference, Locale)> =
        const { Cell::new((LanguagePreference::System, Locale::ZhCn)) };
}

/// 读取当前宿主系统语言（生产环境探测一次并缓存；测试环境默认返回确定性 `ZhCn`）。
pub fn os_locale() -> Locale {
    #[cfg(not(test))]
    {
        *DETECTED_OS_LOCALE.get_or_init(os_locale::detect_host_os_locale)
    }
    #[cfg(test)]
    {
        TEST_STATE.with(|cell| cell.get().1)
    }
}

/// 更新当前进程生效的语言偏好镜像（权威写入仍由 `AppConfig` / `Runtime` 负责）。
pub fn set_language_preference(pref: LanguagePreference) {
    #[cfg(not(test))]
    {
        CURRENT_PREF.store(pref.to_u8(), Ordering::Release);
    }
    #[cfg(test)]
    {
        TEST_STATE.with(|cell| {
            let (_, os) = cell.get();
            cell.set((pref, os));
        });
    }
}

/// 读取当前进程生效的语言偏好。
pub fn current_language_preference() -> LanguagePreference {
    #[cfg(not(test))]
    {
        LanguagePreference::from_u8(CURRENT_PREF.load(Ordering::Acquire))
    }
    #[cfg(test)]
    {
        TEST_STATE.with(|cell| cell.get().0)
    }
}

/// 读取当前进程实际生效的界面语言。
#[inline]
pub fn current_locale() -> Locale {
    current_language_preference().resolve(os_locale())
}

/// 测试辅助：在当前线程作用域内临时切换有效语言，退出或 panic 时自动恢复。
#[cfg(test)]
pub(crate) fn with_test_locale<R>(locale: Locale, f: impl FnOnce() -> R) -> R {
    let pref = match locale {
        Locale::ZhCn => LanguagePreference::ZhCn,
        Locale::EnUs => LanguagePreference::EnUs,
    };
    with_test_preference(pref, locale, f)
}

/// 测试辅助：在当前线程作用域内同时指定语言偏好与模拟的宿主系统语言。
#[cfg(test)]
pub(crate) fn with_test_preference<R>(
    pref: LanguagePreference,
    simulated_os: Locale,
    f: impl FnOnce() -> R,
) -> R {
    struct Restore((LanguagePreference, Locale));
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_STATE.with(|cell| cell.set(self.0));
        }
    }
    let prev = TEST_STATE.with(|cell| {
        let old = cell.get();
        cell.set((pref, simulated_os));
        old
    });
    let _guard = Restore(prev);
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_preference_code_and_serde_roundtrip() {
        for pref in LanguagePreference::ALL {
            assert_eq!(LanguagePreference::from_code(pref.as_code()), pref);
            let encoded = serde_json::to_string(&pref).unwrap();
            let decoded: LanguagePreference = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, pref);
        }
        assert_eq!(
            serde_json::from_str::<LanguagePreference>("\"zh_CN\"").unwrap(),
            LanguagePreference::ZhCn
        );
        assert_eq!(
            serde_json::from_str::<LanguagePreference>("\"en\"").unwrap(),
            LanguagePreference::EnUs
        );
        assert_eq!(
            LanguagePreference::from_code("unknown"),
            LanguagePreference::System
        );
    }

    #[test]
    fn preference_resolves_system_and_explicit_locales() {
        assert_eq!(
            LanguagePreference::System.resolve(Locale::ZhCn),
            Locale::ZhCn
        );
        assert_eq!(
            LanguagePreference::System.resolve(Locale::EnUs),
            Locale::EnUs
        );
        assert_eq!(LanguagePreference::ZhCn.resolve(Locale::EnUs), Locale::ZhCn);
        assert_eq!(LanguagePreference::EnUs.resolve(Locale::ZhCn), Locale::EnUs);
    }

    #[test]
    fn localized_messages_follow_preference_and_keep_arguments_literal() {
        with_test_preference(LanguagePreference::System, Locale::EnUs, || {
            assert_eq!(common::relative_time(3600), "1 hr ago");
            assert_eq!(common::relative_time(7200), "2 hrs ago");
            assert_eq!(common::relative_time(86400), "1 day ago");
            assert_eq!(common::relative_time(172800), "2 days ago");
            assert_eq!(host::notify_media_received("图片"), "Image Received");
            assert_eq!(
                host::notify_mishare_sent_body("{name}"),
                "{name} sent successfully"
            );
            set_language_preference(LanguagePreference::ZhCn);
            assert_eq!(common::relative_time(3599), "59 分钟前");
            assert_eq!(common::relative_time(3600), "1 小时前");
            assert_eq!(host::notify_media_received("图片"), "收到图片");
            assert_eq!(
                host::notify_mishare_sent_body("{name}"),
                "{name} 已成功传输"
            );
            assert_eq!(
                host::windows_sendto_shortcut_file_for(Locale::EnUs),
                "Xiaomi MiShare.lnk"
            );
        });
    }

    #[test]
    fn test_locale_guard_isolates_and_restores_state() {
        assert_eq!(current_locale(), Locale::ZhCn);
        assert_eq!(LanguagePreference::System.option_label(), "跟随系统");
        assert_eq!(LanguagePreference::ZhCn.option_label(), "简体中文");
        assert_eq!(LanguagePreference::EnUs.option_label(), "English");

        with_test_locale(Locale::EnUs, || {
            assert_eq!(current_locale(), Locale::EnUs);
            assert_eq!(LanguagePreference::System.option_label(), "System");
            assert_eq!(LanguagePreference::ZhCn.option_label(), "简体中文");
            assert_eq!(LanguagePreference::EnUs.option_label(), "English");
            assert_eq!(common::app_name(), "Xiaomi Interconnect");
        });

        assert_eq!(current_locale(), Locale::ZhCn);
    }
}
