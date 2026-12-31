//! GPUI 文本渲染模式与界面字体单源初始化模块。
//!
//! 统一收口三端（Windows / Linux / macOS）的文本抗锯齿模式选择、字体可用性实测探测、
//! 兜底回退链与脱敏启动诊断，避免以下导致“全界面无文字（含纯英文/数字）”的静默失效路径：
//! - Windows D3D11 与 Linux wgpu 的 Subpixel 双源混合（`SRC1_COLOR` / `Src1`）在虚拟显卡、
//!   ARM64、部分核显驱动、RDP 或第三方 D3D11 Overlay 下使全部字形变透明；
//! - Windows ClearType 3×1 纹理与点阵字体 `ALIASED` 模式冲突；
//! - 损坏或可变字体（如部分版本的 `MiSans VF`）或被定制/损坏的系统默认界面字体在
//!   DirectWrite `layout_line` 中静默返回空行，或在 `bounding_box` 异常时被裁剪剔除。

use std::sync::Arc;

use gpui::{px, App, Font, FontWeight, Global, SharedString, TextRenderingMode, TextSystem, Window};

const TEXT_MODE_ENV: &str = "XIAOMI_INTERCONNECT_TEXT_MODE";
const UI_FONT_ENV: &str = "XIAOMI_INTERCONNECT_UI_FONT";
const FONT_PROBE_SIZE_PX: f32 = 14.0;
const PROBE_WEIGHTS: [FontWeight; 3] = [
    FontWeight::NORMAL,
    FontWeight::MEDIUM,
    FontWeight::SEMIBOLD,
];
#[cfg(target_os = "windows")]
const PREFERRED_BRAND_FONTS: &[&str] = &[];
#[cfg(not(target_os = "windows"))]
const PREFERRED_BRAND_FONTS: &[&str] = &["MiSans", "MiSans VF"];

/// Windows 默认优先使用系统标准界面字体，避开本机可能安装的异常可变字体（如 `MiSans VF`）
/// 以及可能被美化工具改坏的 `SPI_GETICONTITLELOGFONT`（`.SystemUIFont`）。
#[cfg(target_os = "windows")]
const PLATFORM_STANDARD_FONTS: &[&str] = &[
    "Microsoft YaHei UI",
    "Segoe UI",
    "微软雅黑",
    "Microsoft YaHei",
];
#[cfg(not(target_os = "windows"))]
const PLATFORM_STANDARD_FONTS: &[&str] = &[];

#[cfg(target_os = "windows")]
const PLATFORM_FALLBACK_FONTS: &[&str] = &[
    "Microsoft YaHei UI",
    "微软雅黑",
    "Microsoft YaHei",
    "Segoe UI",
    "SimHei",
    "黑体",
    "DengXian",
    "等线",
    "Arial",
];

#[cfg(target_os = "macos")]
const PLATFORM_FALLBACK_FONTS: &[&str] = &[
    "PingFang SC",
    "Hiragino Sans GB",
    "Helvetica Neue",
    "Helvetica",
    "Arial",
];

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const PLATFORM_FALLBACK_FONTS: &[&str] = &[
    "Noto Sans CJK SC",
    "Noto Sans SC",
    "Source Han Sans SC",
    "WenQuanYi Micro Hei",
    "Ubuntu",
    "Adwaita Sans",
    "Cantarell",
    "Noto Sans",
    "DejaVu Sans",
];

/// 界面字体解析来源，用于区分正常命中与降级回退并输出脱敏状态码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiFontSource {
    /// 通过环境变量 `XIAOMI_INTERCONNECT_UI_FONT` 显式指定并通过实测。
    EnvOverride,
    /// 命中系统已安装且通过多字重/中英文实测的优先品牌字体（非 Windows 平台，如 `MiSans`）。
    BrandFont,
    /// 命中平台首选标准界面字体（如 Windows 下的 `Microsoft YaHei UI` / `Segoe UI`）。
    PlatformStandard,
    /// 保持 GPUI 默认的 `.SystemUIFont`（已通过多字重/中英文实测）。
    SystemDefault,
    /// 默认系统字体探测失败后，自动切换到通过实测的平台兜底字体。
    PlatformFallback,
    /// 系统缺少可用中文字体或仅 ASCII 探测通过时的降级回退。
    DegradedAsciiOnly,
}

/// 挂在 GPUI `App` 上的文本渲染与字体运行态单源配置，供主窗口与独立弹窗共享。
#[derive(Clone, Debug)]
pub(crate) struct UiTextRuntimeConfig {
    pub(crate) rendering_mode: TextRenderingMode,
    pub(crate) ui_font: Option<SharedString>,
    pub(crate) font_source: UiFontSource,
    pub(crate) available_font_count: usize,
}

impl Global for UiTextRuntimeConfig {}

/// 解析文本渲染模式环境变量；未设置或无效值一律收敛为 `Grayscale`。
///
/// `Grayscale` 走单色纹理 + 标准 Alpha 混合，三端行为一致且避开双源混合驱动兼容问题；
/// 排障或显式需要 ClearType 亚像素时可通过 `XIAOMI_INTERCONNECT_TEXT_MODE=subpixel|platform` 切换。
pub(crate) fn parse_text_rendering_mode(raw: Option<&str>) -> TextRenderingMode {
    let normalized = raw.map(str::trim).filter(|value| !value.is_empty());
    match normalized.map(str::to_ascii_lowercase).as_deref() {
        Some("subpixel") => TextRenderingMode::Subpixel,
        Some("platform" | "default") => TextRenderingMode::PlatformDefault,
        _ => TextRenderingMode::Grayscale,
    }
}

fn resolve_text_rendering_mode() -> TextRenderingMode {
    parse_text_rendering_mode(std::env::var(TEXT_MODE_ENV).ok().as_deref())
}

/// 对候选字体执行真实排版与度量探测：覆盖界面常用字重，校验 `units_per_em`、`bounding_box`
/// 与 `layout_width` 均为有限正值，避免命中在 DirectWrite/CoreText/CosmicText 中静默空绘的字体。
fn probe_font_family(
    text_system: &Arc<TextSystem>,
    family: &str,
    require_direct_match: bool,
    require_cjk: bool,
) -> bool {
    let probe_size = px(FONT_PROBE_SIZE_PX);
    for weight in PROBE_WEIGHTS {
        let font = Font {
            family: SharedString::from(family.to_owned()),
            weight,
            ..Font::default()
        };
        let font_id = text_system.resolve_font(&font);
        if require_direct_match
            && !text_system
                .get_font_for_id(font_id)
                .is_some_and(|resolved| resolved.family.as_ref() == family)
        {
            return false;
        }
        if text_system.units_per_em(font_id) == 0 {
            return false;
        }
        let bbox = text_system.bounding_box(font_id, probe_size);
        let bbox_w = f32::from(bbox.size.width);
        let bbox_h = f32::from(bbox.size.height);
        if !bbox_w.is_finite() || bbox_w <= 0.0 || !bbox_h.is_finite() || bbox_h <= 0.0 {
            return false;
        }
        for ch in ['A', '0'] {
            let width = f32::from(text_system.layout_width(font_id, probe_size, ch));
            if !width.is_finite() || width <= 0.0 {
                return false;
            }
        }
        if require_cjk {
            let width = f32::from(text_system.layout_width(font_id, probe_size, '中'));
            if !width.is_finite() || width <= 0.0 {
                return false;
            }
        }
    }
    true
}

fn probe_candidate_list<F>(
    available_fonts: &[String],
    candidates: &[&str],
    require_cjk: bool,
    probe: &mut F,
) -> Option<SharedString>
where
    F: FnMut(&str, bool, bool) -> bool,
{
    // 优先探测系统字体表中已枚举出的候选，再尝试其余候选（兼容本地化家族名别名）。
    for present_only in [true, false] {
        for &candidate in candidates {
            let is_present = available_fonts.iter().any(|name| name == candidate);
            if is_present != present_only {
                continue;
            }
            if probe(candidate, true, require_cjk) {
                return Some(SharedString::from(candidate.to_owned()));
            }
        }
    }
    None
}

fn select_ui_font_with_probe<F>(
    available_fonts: &[String],
    env_override: Option<&str>,
    brand_fonts: &[&str],
    standard_fonts: &[&str],
    platform_fallbacks: &[&str],
    mut probe: F,
) -> (Option<SharedString>, UiFontSource)
where
    F: FnMut(&str, bool, bool) -> bool,
{
    if let Some(override_name) = env_override.map(str::trim).filter(|name| !name.is_empty()) {
        if probe(override_name, true, true) || probe(override_name, true, false) {
            return (
                Some(SharedString::from(override_name.to_owned())),
                UiFontSource::EnvOverride,
            );
        }
    }

    for &brand in brand_fonts {
        if available_fonts.iter().any(|name| name == brand) && probe(brand, true, true) {
            return (
                Some(SharedString::from(brand.to_owned())),
                UiFontSource::BrandFont,
            );
        }
    }

    if let Some(standard) = probe_candidate_list(available_fonts, standard_fonts, true, &mut probe)
    {
        return (Some(standard), UiFontSource::PlatformStandard);
    }

    if probe(".SystemUIFont", false, true) {
        return (None, UiFontSource::SystemDefault);
    }

    if let Some(fallback) =
        probe_candidate_list(available_fonts, platform_fallbacks, true, &mut probe)
    {
        return (Some(fallback), UiFontSource::PlatformFallback);
    }

    if let Some(standard) = probe_candidate_list(available_fonts, standard_fonts, false, &mut probe)
    {
        return (Some(standard), UiFontSource::DegradedAsciiOnly);
    }

    if probe(".SystemUIFont", false, false) {
        return (None, UiFontSource::DegradedAsciiOnly);
    }

    if let Some(fallback) =
        probe_candidate_list(available_fonts, platform_fallbacks, false, &mut probe)
    {
        return (Some(fallback), UiFontSource::DegradedAsciiOnly);
    }

    (None, UiFontSource::DegradedAsciiOnly)
}

/// 将渲染模式与字体来源编码为不含任何隐私字符串的紧凑状态码（`mode * 10 + source`）。
const fn encode_text_setup_status(mode: TextRenderingMode, source: UiFontSource) -> i64 {
    let mode_code = match mode {
        TextRenderingMode::PlatformDefault => 0,
        TextRenderingMode::Grayscale => 1,
        TextRenderingMode::Subpixel => 2,
    };
    let source_code = match source {
        UiFontSource::EnvOverride => 1,
        UiFontSource::BrandFont => 2,
        UiFontSource::SystemDefault => 3,
        UiFontSource::PlatformFallback => 4,
        UiFontSource::DegradedAsciiOnly => 5,
        UiFontSource::PlatformStandard => 6,
    };
    mode_code * 10 + source_code
}

/// 在 GPUI 应用启动阶段统一配置文本渲染模式与已验证界面字体，并写入 `App` 全局状态。
pub(crate) fn configure_text_setup(cx: &mut App) -> UiTextRuntimeConfig {
    let rendering_mode = resolve_text_rendering_mode();
    cx.set_text_rendering_mode(rendering_mode);

    let text_system = cx.text_system().clone();
    let available_fonts = text_system.all_font_names();
    let env_override = std::env::var(UI_FONT_ENV).ok();
    let (ui_font, font_source) = select_ui_font_with_probe(
        &available_fonts,
        env_override.as_deref(),
        PREFERRED_BRAND_FONTS,
        PLATFORM_STANDARD_FONTS,
        PLATFORM_FALLBACK_FONTS,
        |family, direct, cjk| probe_font_family(&text_system, family, direct, cjk),
    );

    let config = UiTextRuntimeConfig {
        rendering_mode,
        ui_font,
        font_source,
        available_font_count: available_fonts.len(),
    };
    cx.set_global(config.clone());

    let status = encode_text_setup_status(config.rendering_mode, config.font_source);
    tracing::info!(
        status,
        count = config.available_font_count as u64,
        "已初始化界面文本渲染与字体探测"
    );
    if crate::host::ui_prefs::is_direct_composition_disabled_in_env() {
        tracing::info!(status = 1_i64, "已启用图形兼容模式（禁用 DirectComposition）");
    }
    #[cfg(not(test))]
    if config.available_font_count == 0 {
        tracing::warn!(count = 0u64, "系统字体枚举为空，界面可能缺少可用字体");
    }
    if matches!(
        config.font_source,
        UiFontSource::PlatformFallback | UiFontSource::DegradedAsciiOnly
    ) {
        tracing::warn!(status, "默认界面字体探测失败，已切换到兼容回退字体");
    }

    config
}

/// 读取当前 `App` 已验证的界面字体；若测试环境未调用 `configure_text_setup`，则按需现场探测。
pub(crate) fn ui_font_for_app(cx: &App) -> Option<SharedString> {
    if let Some(config) = cx.try_global::<UiTextRuntimeConfig>() {
        return config.ui_font.clone();
    }
    let text_system = cx.text_system().clone();
    let available_fonts = text_system.all_font_names();
    let env_override = std::env::var(UI_FONT_ENV).ok();
    let (ui_font, _) = select_ui_font_with_probe(
        &available_fonts,
        env_override.as_deref(),
        PREFERRED_BRAND_FONTS,
        PLATFORM_STANDARD_FONTS,
        PLATFORM_FALLBACK_FONTS,
        |family, direct, cjk| probe_font_family(&text_system, family, direct, cjk),
    );
    ui_font
}

/// 记录窗口图形设备是否处于软件模拟态（`0` 硬件加速、`1` 软件模拟、`2` 不可用），不记录设备型号字符串。
pub(crate) fn log_window_gpu_diagnostics(window: &Window) {
    let status = match window.gpu_specs() {
        Some(specs) if specs.is_software_emulated => 1i64,
        Some(_) => 0i64,
        None => 2i64,
    };
    tracing::info!(status, "已获取界面窗口图形后端状态");
    if status == 1 {
        tracing::warn!(status, "界面窗口运行在软件模拟图形设备上");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_text_rendering_mode_defaults_to_grayscale_and_supports_overrides() {
        assert_eq!(parse_text_rendering_mode(None), TextRenderingMode::Grayscale);
        assert_eq!(
            parse_text_rendering_mode(Some("")),
            TextRenderingMode::Grayscale
        );
        assert_eq!(
            parse_text_rendering_mode(Some("  grayscale ")),
            TextRenderingMode::Grayscale
        );
        assert_eq!(
            parse_text_rendering_mode(Some("unknown")),
            TextRenderingMode::Grayscale
        );
        assert_eq!(
            parse_text_rendering_mode(Some("Subpixel")),
            TextRenderingMode::Subpixel
        );
        assert_eq!(
            parse_text_rendering_mode(Some("platform")),
            TextRenderingMode::PlatformDefault
        );
        assert_eq!(
            parse_text_rendering_mode(Some("DEFAULT")),
            TextRenderingMode::PlatformDefault
        );
    }

    #[test]
    fn select_ui_font_prefers_verified_misans_and_rejects_broken_misans_vf() {
        let available = vec!["MiSans".to_string(), "MiSans VF".to_string()];
        let (font, source) = select_ui_font_with_probe(
            &available,
            None,
            &["MiSans", "MiSans VF"],
            &[],
            &["PingFang SC", "Helvetica Neue"],
            |family, _, _| family == "MiSans" || family == ".SystemUIFont",
        );
        assert_eq!(font.as_deref(), Some("MiSans"));
        assert_eq!(source, UiFontSource::BrandFont);

        let only_vf = vec!["MiSans VF".to_string()];
        let (font, source) = select_ui_font_with_probe(
            &only_vf,
            None,
            &["MiSans", "MiSans VF"],
            &[],
            &["PingFang SC", "Helvetica Neue"],
            |family, _, _| family == ".SystemUIFont",
        );
        assert_eq!(font, None);
        assert_eq!(source, UiFontSource::SystemDefault);
    }

    #[test]
    fn select_ui_font_windows_policy_prefers_standard_windows_fonts_over_misans_and_system_default()
    {
        let windows_standard = &[
            "Microsoft YaHei UI",
            "Segoe UI",
            "微软雅黑",
            "Microsoft YaHei",
        ];
        let windows_fallback = &[
            "Microsoft YaHei UI",
            "微软雅黑",
            "Microsoft YaHei",
            "Segoe UI",
            "Arial",
        ];
        let available = vec![
            "MiSans".to_string(),
            "MiSans VF".to_string(),
            "Microsoft YaHei UI".to_string(),
            "Segoe UI".to_string(),
        ];

        // 即使本机安装了 MiSans / MiSans VF 且 .SystemUIFont 探测通过，Windows 策略也优先用标准 Windows 字体。
        let (font, source) = select_ui_font_with_probe(
            &available,
            None,
            &[],
            windows_standard,
            windows_fallback,
            |_, _, _| true,
        );
        assert_eq!(font.as_deref(), Some("Microsoft YaHei UI"));
        assert_eq!(source, UiFontSource::PlatformStandard);

        // 缺少 Microsoft YaHei UI 时优先切到 Segoe UI。
        let en_windows = vec!["MiSans VF".to_string(), "Segoe UI".to_string()];
        let (font, source) = select_ui_font_with_probe(
            &en_windows,
            None,
            &[],
            windows_standard,
            windows_fallback,
            |family, _, _| family == "Segoe UI" || family == "MiSans VF" || family == ".SystemUIFont",
        );
        assert_eq!(font.as_deref(), Some("Segoe UI"));
        assert_eq!(source, UiFontSource::PlatformStandard);

        // 环境变量显式覆盖仍保持最高优先级。
        let (font, source) = select_ui_font_with_probe(
            &available,
            Some("MiSans"),
            &[],
            windows_standard,
            windows_fallback,
            |_, _, _| true,
        );
        assert_eq!(font.as_deref(), Some("MiSans"));
        assert_eq!(source, UiFontSource::EnvOverride);
    }

    #[test]
    fn select_ui_font_falls_back_when_system_default_fails_probe() {
        let available = vec!["Segoe UI".to_string(), "Microsoft YaHei UI".to_string()];
        let (font, source) = select_ui_font_with_probe(
            &available,
            None,
            &["MiSans", "MiSans VF"],
            &[],
            &["Microsoft YaHei UI", "Segoe UI", "Arial"],
            |family, _, _| family == "Microsoft YaHei UI",
        );
        assert_eq!(font.as_deref(), Some("Microsoft YaHei UI"));
        assert_eq!(source, UiFontSource::PlatformFallback);
    }

    #[test]
    fn select_ui_font_degrades_to_ascii_when_cjk_unavailable() {
        let available = vec!["DejaVu Sans".to_string()];
        let (font, source) = select_ui_font_with_probe(
            &available,
            None,
            &["MiSans", "MiSans VF"],
            &[],
            &["Noto Sans CJK SC", "DejaVu Sans"],
            |family, _, require_cjk| family == "DejaVu Sans" && !require_cjk,
        );
        assert_eq!(font.as_deref(), Some("DejaVu Sans"));
        assert_eq!(source, UiFontSource::DegradedAsciiOnly);
    }

    #[test]
    fn select_ui_font_honors_valid_env_override_and_ignores_broken_override() {
        let available = vec!["MiSans".to_string()];
        let (font, source) = select_ui_font_with_probe(
            &available,
            Some("  Custom Sans  "),
            &["MiSans", "MiSans VF"],
            &[],
            &["Segoe UI"],
            |family, _, _| family == "Custom Sans" || family == "MiSans",
        );
        assert_eq!(font.as_deref(), Some("Custom Sans"));
        assert_eq!(source, UiFontSource::EnvOverride);

        let (font, source) = select_ui_font_with_probe(
            &available,
            Some("Broken Font"),
            &["MiSans", "MiSans VF"],
            &[],
            &["Segoe UI"],
            |family, _, _| family == "MiSans",
        );
        assert_eq!(font.as_deref(), Some("MiSans"));
        assert_eq!(source, UiFontSource::BrandFont);
    }

    #[gpui::test]
    fn configure_text_setup_sets_grayscale_mode_and_global_config(cx: &mut gpui::TestAppContext) {
        let config = cx.update(configure_text_setup);
        if std::env::var_os(TEXT_MODE_ENV).is_none() {
            assert_eq!(config.rendering_mode, TextRenderingMode::Grayscale);
            cx.update(|cx| {
                assert_eq!(cx.text_rendering_mode(), TextRenderingMode::Grayscale);
            });
        }
        let resolved = cx.update(|cx| ui_font_for_app(cx));
        assert_eq!(resolved, config.ui_font);
    }
}
