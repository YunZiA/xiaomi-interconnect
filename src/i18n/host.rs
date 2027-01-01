//! 系统托盘、桌面通知与手机来源应用显示名双语文案。

use super::{current_locale, Locale};

pub fn tray_open() -> &'static str {
    tr!(host::open_xiaomi_interconnect)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn tray_compat_render() -> &'static str {
    tr!(host::graphics_compatibility_mode)
}

pub fn tray_quit() -> &'static str {
    tr!(host::quit)
}

pub fn tray_tooltip() -> &'static str {
    super::common::app_name()
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn windows_context_menu_label() -> &'static str {
    tr!(host::send_with_xiaomi_mishare)
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub const fn windows_sendto_shortcut_file_for(locale: Locale) -> &'static str {
    crate::text::host::sendto_filename::get(locale)
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub fn windows_sendto_shortcut_file() -> &'static str {
    windows_sendto_shortcut_file_for(current_locale())
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub const ALL_WINDOWS_SENDTO_SHORTCUT_FILES: &[&str] = &[
    windows_sendto_shortcut_file_for(Locale::ZhCn),
    windows_sendto_shortcut_file_for(Locale::EnUs),
];

pub fn notify_clipboard_received() -> &'static str {
    tr!(host::clipboard_received)
}

pub fn notify_media_received(media_kind: &str) -> String {
    let kind = localize_media_kind(media_kind);
    tr!(host::media_received, kind)
}

pub fn notify_media_receiving(media_kind: &str) -> String {
    let kind = localize_media_kind(media_kind);
    tr!(host::media_receiving, kind)
}

fn localize_media_kind(kind: &str) -> &str {
    match kind {
        "图片" => tr!(host::image),
        "文件" => tr!(common::file),
        "视频" => tr!(common::video),
        "音频" => tr!(common::audio),
        other => other,
    }
}

pub fn notify_mishare_receiving() -> &'static str {
    tr!(host::mishare_receiving)
}

pub fn notify_mishare_received_title() -> &'static str {
    tr!(host::mishare_received)
}

pub fn notify_mishare_received_body(file_name: &str) -> String {
    tr!(host::file_saved, file_name)
}

pub fn notify_mishare_sending_title() -> &'static str {
    tr!(host::mishare_sending)
}

pub fn notify_mishare_sent_title() -> &'static str {
    tr!(host::mishare_sent)
}

pub fn notify_mishare_sent_body(file_name: &str) -> String {
    tr!(host::file_sent, file_name)
}

pub fn notify_ringfind_title() -> &'static str {
    tr!(host::finding_this_device_ringing)
}

pub fn notify_ringfind_body() -> &'static str {
    tr!(host::playing_ringtone_on_this_computer)
}

pub fn notify_ringfind_default_caller() -> &'static str {
    tr!(common::interconnect_device)
}

pub fn notify_action_open_mishare() -> &'static str {
    tr!(host::open_mishare)
}

pub fn notify_action_show_file() -> &'static str {
    tr!(host::show_file)
}

pub fn notify_phone_fallback_title() -> &'static str {
    tr!(host::phone_notification)
}

pub fn notify_verify_code_only(code: &str) -> String {
    tr!(host::code, code)
}

pub fn notify_verify_code_suffix(code: &str) -> String {
    tr!(host::code_suffix, code)
}

/// 已知 Android 包名的双语显示名称；未知包名原样保留。
pub fn app_display_name(package_name: &str) -> &str {
    match package_name.trim() {
        "com.android.incallui" => tr!(host::phone),
        "com.android.mms" | "com.miui.mms" => tr!(host::messages),
        "com.tencent.mm" => tr!(host::wechat),
        "com.tencent.mobileqq" => "QQ",
        "com.tencent.wework" => tr!(host::wecom),
        "com.alibaba.android.rimet" => tr!(host::dingtalk),
        "com.ss.android.lark" => tr!(host::feishu),
        "com.xingin.xhs" => tr!(host::xiaohongshu),
        "com.coolapk.market" | "com.Coolapk.market" => tr!(host::coolapk),
        "com.eg.android.AlipayGphone" => tr!(host::alipay),
        "com.sankuai.meituan" => tr!(host::meituan),
        "com.jingdong.app.mall" => tr!(host::jd_com),
        "com.taobao.taobao" => tr!(host::taobao),
        "tv.danmaku.bili" => tr!(host::bilibili),
        "" => tr!(host::system_notification),
        other => other,
    }
}
