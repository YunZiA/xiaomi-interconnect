//! 系统托盘、桌面通知与手机来源应用显示名双语文案。

use super::{current_locale, tr, Locale};

pub fn tray_open() -> &'static str {
    tr("打开小米互联", "Open Xiaomi Interconnect")
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn tray_compat_render() -> &'static str {
    tr("图形兼容模式", "Graphics Compatibility Mode")
}

pub fn tray_quit() -> &'static str {
    tr("退出", "Quit")
}

pub fn tray_tooltip() -> &'static str {
    super::common::app_name()
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn windows_context_menu_label() -> &'static str {
    tr("使用小米互传发送", "Send with Xiaomi MiShare")
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub const fn windows_sendto_shortcut_file_for(locale: Locale) -> &'static str {
    match locale {
        Locale::ZhCn => "小米互传.lnk",
        Locale::EnUs => "Xiaomi MiShare.lnk",
    }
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
    tr("收到剪贴板", "Clipboard Received")
}

pub fn notify_media_received(media_kind: &str) -> String {
    let kind = localize_media_kind(media_kind);
    match current_locale() {
        Locale::ZhCn => format!("收到{kind}"),
        Locale::EnUs => format!("{kind} Received"),
    }
}

pub fn notify_media_receiving(media_kind: &str) -> String {
    let kind = localize_media_kind(media_kind);
    match current_locale() {
        Locale::ZhCn => format!("正在接收{kind}"),
        Locale::EnUs => format!("Receiving {kind}"),
    }
}

fn localize_media_kind(kind: &str) -> &str {
    match kind {
        "图片" => tr("图片", "Image"),
        "文件" => tr("文件", "File"),
        "视频" => tr("视频", "Video"),
        "音频" => tr("音频", "Audio"),
        other => other,
    }
}

pub fn notify_mishare_receiving() -> &'static str {
    tr("隔空互传 · 正在接收", "MiShare · Receiving")
}

pub fn notify_mishare_received_title() -> &'static str {
    tr("隔空互传 · 接收完成", "MiShare · Received")
}

pub fn notify_mishare_received_body(file_name: &str) -> String {
    match current_locale() {
        Locale::ZhCn => format!("{file_name} 已保存至「下载」目录"),
        Locale::EnUs => format!("{file_name} saved to Downloads"),
    }
}

pub fn notify_mishare_sending_title() -> &'static str {
    tr("隔空互传 · 正在发送", "MiShare · Sending")
}

pub fn notify_mishare_sent_title() -> &'static str {
    tr("隔空互传 · 发送完成", "MiShare · Sent")
}

pub fn notify_mishare_sent_body(file_name: &str) -> String {
    match current_locale() {
        Locale::ZhCn => format!("{file_name} 已成功传输"),
        Locale::EnUs => format!("{file_name} sent successfully"),
    }
}

pub fn notify_ringfind_title() -> &'static str {
    tr("正在查找此设备（响铃中）", "Finding This Device (Ringing)")
}

pub fn notify_ringfind_body() -> &'static str {
    tr("已在电脑端播放响铃提示音", "Playing ringtone on this computer")
}

pub fn notify_ringfind_default_caller() -> &'static str {
    tr("小米互联设备", "Xiaomi Device")
}

pub fn notify_action_open_mishare() -> &'static str {
    tr("打开互传窗口", "Open MiShare")
}

pub fn notify_action_show_file() -> &'static str {
    tr("查看文件", "Show File")
}

pub fn notify_phone_fallback_title() -> &'static str {
    tr("手机通知", "Phone Notification")
}

pub fn notify_verify_code_only(code: &str) -> String {
    match current_locale() {
        Locale::ZhCn => format!("验证码 {code}"),
        Locale::EnUs => format!("Code {code}"),
    }
}

pub fn notify_verify_code_suffix(code: &str) -> String {
    match current_locale() {
        Locale::ZhCn => format!(" [验证码: {code}]"),
        Locale::EnUs => format!(" [Code: {code}]"),
    }
}

/// 已知 Android 包名的双语显示名称；未知包名原样保留。
pub fn app_display_name(package_name: &str) -> &str {
    match package_name.trim() {
        "com.android.incallui" => tr("电话", "Phone"),
        "com.android.mms" | "com.miui.mms" => tr("短信", "Messages"),
        "com.tencent.mm" => tr("微信", "WeChat"),
        "com.tencent.mobileqq" => "QQ",
        "com.tencent.wework" => tr("企业微信", "WeCom"),
        "com.alibaba.android.rimet" => tr("钉钉", "DingTalk"),
        "com.ss.android.lark" => tr("飞书", "Feishu"),
        "com.xingin.xhs" => tr("小红书", "Xiaohongshu"),
        "com.coolapk.market" | "com.Coolapk.market" => tr("酷安", "CoolApk"),
        "com.eg.android.AlipayGphone" => tr("支付宝", "Alipay"),
        "com.sankuai.meituan" => tr("美团", "Meituan"),
        "com.jingdong.app.mall" => tr("京东", "JD.com"),
        "com.taobao.taobao" => tr("淘宝", "Taobao"),
        "tv.danmaku.bili" => tr("哔哩哔哩", "Bilibili"),
        "" => tr("系统通知", "System Notification"),
        other => other,
    }
}
