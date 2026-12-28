//! 跨平台操作系统首选语言探测。
//!
//! - macOS：优先通过 CoreFoundation `CFLocaleCopyPreferredLanguages` 读取系统首选语言，
//!   解决 `.app` 从访达或 LaunchAgent 启动时未注入 `LANG` 环境变量的问题；
//! - Windows：优先调用 `kernel32!GetUserDefaultUILanguage` 读取系统 UI 语言；
//! - Linux 及回退路径：依次读取 `LC_ALL`、`LC_MESSAGES`、`LANGUAGE`、`LANG`。

use super::Locale;

/// 解析标准语言标签（如 `zh-Hans-CN`、`zh_CN.UTF-8`、`en_US.UTF-8`），
/// 中文标签归为 `ZhCn`，其他有效语言标签归为 `EnUs`，空值与 `C`/`POSIX` 返回 `None`。
pub fn parse_locale_tag(tag: &str) -> Option<Locale> {
    let trimmed = tag.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_encoding = trimmed.split('.').next().unwrap_or(trimmed);
    let without_modifier = without_encoding
        .split('@')
        .next()
        .unwrap_or(without_encoding)
        .trim();
    if without_modifier.is_empty()
        || without_modifier.eq_ignore_ascii_case("c")
        || without_modifier.eq_ignore_ascii_case("posix")
    {
        return None;
    }
    let primary = without_modifier
        .split(['-', '_'])
        .next()
        .unwrap_or(without_modifier);
    if primary.eq_ignore_ascii_case("zh") {
        Some(Locale::ZhCn)
    } else if !primary.is_empty() {
        Some(Locale::EnUs)
    } else {
        None
    }
}

/// 探测宿主操作系统首选界面语言；无法识别时保守回退为 `Locale::EnUs`。
#[cfg_attr(test, allow(dead_code))]
pub fn detect_host_os_locale() -> Locale {
    if let Some(locale) = detect_platform_locale() {
        return locale;
    }
    if let Some(locale) = detect_env_locale() {
        return locale;
    }
    Locale::EnUs
}

#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
fn detect_platform_locale() -> Option<Locale> {
    use core_foundation::array::CFArray;
    use core_foundation::base::TCFType;
    use core_foundation::string::CFString;
    use core_foundation_sys::locale::CFLocaleCopyPreferredLanguages;

    // SAFETY: `CFLocaleCopyPreferredLanguages` 返回遵循 Create Rule 的 `CFArrayRef<CFStringRef>`。
    let raw = unsafe { CFLocaleCopyPreferredLanguages() };
    if raw.is_null() {
        return None;
    }
    // SAFETY: 已确认 `raw` 非空且由 `CFLocaleCopyPreferredLanguages` 按 Create Rule 分配，所有权安全转移给 `CFArray<CFString>`。
    let languages: CFArray<CFString> = unsafe { CFArray::wrap_under_create_rule(raw) };
    for idx in 0..languages.len() {
        if let Some(lang) = languages.get(idx) {
            if let Some(parsed) = parse_locale_tag(&lang.to_string()) {
                return Some(parsed);
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
#[cfg_attr(test, allow(dead_code))]
fn detect_platform_locale() -> Option<Locale> {
    // Win32 `LANG_CHINESE` 主语言 ID 为 0x04（覆盖简体与繁体中文区域）。
    const PRIMARY_LANG_CHINESE: u16 = 0x04;
    unsafe extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    // SAFETY: `GetUserDefaultUILanguage` 为无参数、无指针依赖的只读 Win32 `kernel32` 查询调用。
    let lang_id = unsafe { GetUserDefaultUILanguage() };
    if lang_id == 0 {
        return None;
    }
    if (lang_id & 0x03ff) == PRIMARY_LANG_CHINESE {
        Some(Locale::ZhCn)
    } else {
        Some(Locale::EnUs)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[cfg_attr(test, allow(dead_code))]
fn detect_platform_locale() -> Option<Locale> {
    None
}

#[cfg_attr(test, allow(dead_code))]
fn detect_env_locale() -> Option<Locale> {
    for key in ["LC_ALL", "LC_MESSAGES", "LANGUAGE", "LANG"] {
        if let Ok(raw) = std::env::var(key) {
            if key == "LANGUAGE" {
                for entry in raw.split(':') {
                    if let Some(locale) = parse_locale_tag(entry) {
                        return Some(locale);
                    }
                }
            } else if let Some(locale) = parse_locale_tag(&raw) {
                return Some(locale);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_and_posix_locale_tags() {
        for zh in ["zh", "zh-CN", "zh_CN.UTF-8", "zh-Hans-CN", "zh-Hant-TW", "ZH_HK@euro"] {
            assert_eq!(parse_locale_tag(zh), Some(Locale::ZhCn), "tag={zh}");
        }
        for en in ["en", "en-US", "en_US.UTF-8", "en_GB", "ja_JP.UTF-8", "fr-FR"] {
            assert_eq!(parse_locale_tag(en), Some(Locale::EnUs), "tag={en}");
        }
        for none in ["", "   ", "C", "C.UTF-8", "POSIX"] {
            assert_eq!(parse_locale_tag(none), None, "tag={none}");
        }
    }
}
