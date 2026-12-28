//! Windows 防火墙入站规则只读探测与提权配置。
//!
//! - 非 Windows 平台返回 `supported = false` 的安全占位快照，不触发任何系统调用。
//! - Windows 平台通过 `INetFwPolicy2` COM 接口只读检查当前可执行文件在专用/公用网络下的
//!   入站放行状态，并提供幂等写入（`--configure-firewall`）与 UAC 提权封装。
//! - 规则匹配与路径规范化逻辑抽离为平台无关纯函数，保证全平台可单测验证。

use serde::{Deserialize, Serialize};

/// 本应用写入 Windows 防火墙的固定入站规则名称（幂等覆盖）。
pub const FIREWALL_RULE_NAME: &str = "Xiaomi Interconnect (Inbound)";

/// Windows 防火墙配置文件位掩码常量（与 `NET_FW_PROFILE2_*` 一致）。
#[allow(dead_code)]
pub(crate) const NET_FW_PROFILE2_DOMAIN: i32 = 1;
pub(crate) const NET_FW_PROFILE2_PRIVATE: i32 = 2;
pub(crate) const NET_FW_PROFILE2_PUBLIC: i32 = 4;
#[allow(dead_code)]
pub(crate) const NET_FW_PROFILE2_ALL: i32 = 0x7fff_ffff;

/// Windows 防火墙协议编号常量（与 `NET_FW_IP_PROTOCOL_*` 一致）。
pub(crate) const NET_FW_IP_PROTOCOL_TCP: i32 = 6;
pub(crate) const NET_FW_IP_PROTOCOL_UDP: i32 = 17;
pub(crate) const NET_FW_IP_PROTOCOL_ANY: i32 = 256;

/// 当前可执行文件在系统防火墙中的入站放行状态快照。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FirewallProfileSnapshot {
    /// 当前平台是否需要并支持系统防火墙入站检测（仅 Windows 为 `true`）。
    pub supported: bool,
    /// 本次探测是否成功完成；失败时为 `false`，避免误报拦截。
    pub probe_ok: bool,
    /// 专用网络（Private）是否已放行本程序入站（或防火墙已关闭）。
    pub private_allowed: bool,
    /// 公用网络（Public）是否已放行本程序入站（或防火墙已关闭）。
    pub public_allowed: bool,
    /// 面向诊断页展示的中文摘要。
    pub summary: String,
}

impl FirewallProfileSnapshot {
    /// 返回是否需要提示用户执行一键放行。
    pub fn needs_remediation(&self) -> bool {
        self.supported && self.probe_ok && (!self.private_allowed || !self.public_allowed)
    }
}

/// 从系统防火墙规则表提取的平台无关规则投影，供纯函数评估与单元测试使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedFwRule {
    pub enabled: bool,
    pub direction_inbound: bool,
    pub action_allow: bool,
    pub application_name: Option<String>,
    pub protocol: i32,
    pub profiles: i32,
}

/// 规范化 Windows 可执行文件路径：去引号、剥离 `\\?\` 扩展前缀、统一斜杠为 `\` 并转为 ASCII 小写。
pub(crate) fn normalize_windows_exe_path(path: &str) -> String {
    let trimmed = path.trim().trim_matches('"');
    let stripped = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix("//?/"))
        .unwrap_or(trimmed);
    stripped.replace('/', "\\").to_ascii_lowercase()
}

/// 评估目标可执行文件在专用与公用网络配置文件下是否已放行入站流量。
///
/// 判定规则：
/// - 某配置文件的系统防火墙本身已关闭时，直接视为已放行（`true`）。
/// - 否则需存在指向 `target_exe_norm` 的已启用入站放行规则，且协议覆盖 `ANY (256)`，
///   或同时覆盖 `TCP (6)` 与 `UDP (17)`。
pub(crate) fn evaluate_exe_inbound_rules(
    private_fw_enabled: bool,
    public_fw_enabled: bool,
    target_exe_norm: &str,
    rules: &[ParsedFwRule],
) -> (bool, bool) {
    let mut priv_any = false;
    let mut priv_tcp = false;
    let mut priv_udp = false;

    let mut pub_any = false;
    let mut pub_tcp = false;
    let mut pub_udp = false;

    if !target_exe_norm.is_empty() {
        for rule in rules {
            if !rule.enabled || !rule.direction_inbound || !rule.action_allow {
                continue;
            }
            let Some(app_name) = rule.application_name.as_deref() else {
                continue;
            };
            if app_name.trim().is_empty()
                || normalize_windows_exe_path(app_name) != target_exe_norm
            {
                continue;
            }

            let applies_private = (rule.profiles & NET_FW_PROFILE2_PRIVATE) != 0;
            let applies_public = (rule.profiles & NET_FW_PROFILE2_PUBLIC) != 0;

            match rule.protocol {
                NET_FW_IP_PROTOCOL_ANY => {
                    if applies_private {
                        priv_any = true;
                    }
                    if applies_public {
                        pub_any = true;
                    }
                }
                NET_FW_IP_PROTOCOL_TCP => {
                    if applies_private {
                        priv_tcp = true;
                    }
                    if applies_public {
                        pub_tcp = true;
                    }
                }
                NET_FW_IP_PROTOCOL_UDP => {
                    if applies_private {
                        priv_udp = true;
                    }
                    if applies_public {
                        pub_udp = true;
                    }
                }
                _ => {}
            }
        }
    }

    let private_allowed = !private_fw_enabled || priv_any || (priv_tcp && priv_udp);
    let public_allowed = !public_fw_enabled || pub_any || (pub_tcp && pub_udp);
    (private_allowed, public_allowed)
}

/// 根据专用/公用网络防火墙开关与放行评估结果生成中文诊断摘要。
#[allow(dead_code)]
pub(crate) fn format_firewall_summary(
    private_fw_enabled: bool,
    public_fw_enabled: bool,
    private_allowed: bool,
    public_allowed: bool,
) -> String {
    if private_allowed && public_allowed {
        if !private_fw_enabled && !public_fw_enabled {
            "系统防火墙未开启".to_owned()
        } else {
            "专用与公用网络入站均已放行".to_owned()
        }
    } else if !private_allowed && !public_allowed {
        "专用与公用网络均未放行入站规则".to_owned()
    } else if !public_allowed {
        "公用网络未放行入站规则（Wi-Fi Direct 虚拟网卡默认属公用网络）".to_owned()
    } else {
        "专用网络未放行入站规则".to_owned()
    }
}

#[cfg(target_os = "windows")]
mod platform_impl {
    use super::*;
    use crate::host::lock_policy::CacheMutex;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::LazyLock;
    use std::time::{Duration, Instant};
    use windows::core::{w, Interface, BSTR, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_CANCELLED, HANDLE, RPC_E_CHANGED_MODE, VARIANT_TRUE, WAIT_OBJECT_0,
    };
    use windows::Win32::NetworkManagement::WindowsFirewall::{
        INetFwPolicy2, INetFwRule, NetFwPolicy2, NetFwRule, NET_FW_ACTION_ALLOW,
        NET_FW_PROFILE2_DOMAIN as WIN_PROFILE_DOMAIN,
        NET_FW_PROFILE2_PRIVATE as WIN_PROFILE_PRIVATE,
        NET_FW_PROFILE2_PUBLIC as WIN_PROFILE_PUBLIC, NET_FW_RULE_DIR_IN,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IDispatch, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::Ole::IEnumVARIANT;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::System::Variant::{VariantClear, VARIANT};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    /// 只读探测结果的短周期缓存（3 秒），避免高频刷新重复遍历系统防火墙规则表。
    const CACHE_TTL: Duration = Duration::from_secs(3);

    static FIREWALL_CACHE: LazyLock<CacheMutex<Option<(Instant, FirewallProfileSnapshot)>>> =
        LazyLock::new(|| CacheMutex::new(None, "Windows 防火墙规则缓存"));

    /// COM STA 初始化 RAII 守卫；仅在本守卫实际初始化成功时才在析构中调用 `CoUninitialize`。
    struct ComAptGuard {
        should_uninit: bool,
    }

    impl ComAptGuard {
        fn init() -> anyhow::Result<Self> {
            // SAFETY: 在当前线程初始化 COM STA 套间；若已初始化为其他模式返回 `RPC_E_CHANGED_MODE`，析构时不会错误调用 `CoUninitialize`。
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            if hr == RPC_E_CHANGED_MODE {
                return Ok(Self {
                    should_uninit: false,
                });
            }
            if hr.is_err() {
                return Err(anyhow::anyhow!("COM 初始化失败: {hr:?}"));
            }
            Ok(Self {
                should_uninit: true,
            })
        }
    }

    impl Drop for ComAptGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: 仅在同线程 `CoInitializeEx` 成功递增初始化计数时配对调用一次 `CoUninitialize`。
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    /// `VARIANT` 显式清理守卫，确保每次枚举迭代结束时可靠释放底层 COM 引用。
    struct VariantGuard(VARIANT);

    impl VariantGuard {
        fn new() -> Self {
            Self(VARIANT::default())
        }
    }

    impl Drop for VariantGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` 为本守卫独占的有效 `VARIANT`，在析构时仅清理一次以释放内部 COM 引用。
            unsafe {
                let _ = VariantClear(&mut self.0);
            }
        }
    }

    /// Win32 内核句柄 RAII 守卫，保证等待提权子进程后无泄漏关闭。
    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` 由 `HandleGuard` 独占所有权且已判非无效，仅在析构时关闭一次。
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub fn invalidate_firewall_cache() {
        let mut guard = FIREWALL_CACHE.lock();
        *guard = None;
    }

    pub fn inspect_current_exe_firewall() -> FirewallProfileSnapshot {
        {
            let guard = FIREWALL_CACHE.lock();
            if let Some((captured_at, snapshot)) = guard.as_ref() {
                if captured_at.elapsed() < CACHE_TTL {
                    return snapshot.clone();
                }
            }
        }

        let snapshot = match probe_current_exe_firewall_uncached() {
            Ok(snap) => snap,
            Err(err) => {
                tracing::debug!(error = %err, "Windows 防火墙规则探测失败");
                FirewallProfileSnapshot {
                    supported: true,
                    probe_ok: false,
                    private_allowed: false,
                    public_allowed: false,
                    summary: "防火墙状态探测失败".to_owned(),
                }
            }
        };

        let mut guard = FIREWALL_CACHE.lock();
        *guard = Some((Instant::now(), snapshot.clone()));
        snapshot
    }

    fn probe_current_exe_firewall_uncached() -> anyhow::Result<FirewallProfileSnapshot> {
        let exe_path = std::env::current_exe()
            .map_err(|err| anyhow::anyhow!("无法获取当前可执行文件路径: {err}"))?;
        let target_exe_norm = normalize_windows_exe_path(&exe_path.to_string_lossy());

        let _com = ComAptGuard::init()?;
        // SAFETY: 当前线程已通过 `_com` 完成 COM 套间初始化，`NetFwPolicy2` 为系统标准进程内 COM 类。
        let policy: INetFwPolicy2 =
            unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)? };

        // SAFETY: `policy` 为有效 COM 接口指针且处于已初始化的当前线程 COM 套间内。
        let private_fw_enabled =
            unsafe { policy.get_FirewallEnabled(WIN_PROFILE_PRIVATE)? } == VARIANT_TRUE;
        // SAFETY: `policy` 为有效 COM 接口指针且处于当前线程 COM 套间内。
        let public_fw_enabled =
            unsafe { policy.get_FirewallEnabled(WIN_PROFILE_PUBLIC)? } == VARIANT_TRUE;

        let mut parsed_rules = Vec::new();
        if private_fw_enabled || public_fw_enabled {
            // SAFETY: `policy` 为有效 COM 接口指针，返回的 `INetFwRules` 由智能指针托管引用计数。
            let rules = unsafe { policy.Rules()? };
            // SAFETY: `rules` 为有效 COM 接口指针，返回的枚举器 `IUnknown` 由智能指针托管。
            let enum_unk = unsafe { rules._NewEnum()? };
            let enum_var: IEnumVARIANT = enum_unk.cast()?;

            loop {
                let mut guard = VariantGuard::new();
                let mut fetched = 0u32;
                // SAFETY: `enum_var` 为有效 COM 枚举器，传入长度为 1 的可写 `VARIANT` 切片与有效 `&mut fetched`，结果由 `VariantGuard` 析构清理。
                let hr = unsafe {
                    enum_var.Next(std::slice::from_mut(&mut guard.0), &mut fetched)
                };
                if hr.is_err() || fetched == 0 {
                    break;
                }

                let rule_res: windows::core::Result<INetFwRule> =
                    IDispatch::try_from(&guard.0)
                        .and_then(|disp| disp.cast::<INetFwRule>())
                        .or_else(|_| {
                            windows::core::IUnknown::try_from(&guard.0)
                                .and_then(|unk| unk.cast::<INetFwRule>())
                        });
                let Ok(rule) = rule_res else {
                    continue;
                };

                // SAFETY: `rule` 为有效的 `INetFwRule` COM 接口指针，以下各只读属性查询均在同线程 COM 套间内执行。
                let enabled = unsafe { rule.Enabled() }.is_ok_and(|v| v == VARIANT_TRUE);
                // SAFETY: `rule` 为有效 COM 接口指针，只读查询规则方向。
                let direction_inbound =
                    unsafe { rule.Direction() }.is_ok_and(|d| d == NET_FW_RULE_DIR_IN);
                // SAFETY: `rule` 为有效 COM 接口指针，只读查询规则动作。
                let action_allow =
                    unsafe { rule.Action() }.is_ok_and(|a| a == NET_FW_ACTION_ALLOW);
                // SAFETY: `rule` 为有效 COM 接口指针，返回的 `BSTR` 由 `windows::core::BSTR` RAII 管理释放。
                let application_name = unsafe { rule.ApplicationName() }
                    .ok()
                    .map(|bstr| bstr.to_string())
                    .filter(|s| !s.is_empty());
                // SAFETY: `rule` 为有效 COM 接口指针，只读查询协议号。
                let protocol = unsafe { rule.Protocol() }.unwrap_or(0);
                // SAFETY: `rule` 为有效 COM 接口指针，只读查询适用配置文件位掩码。
                let profiles = unsafe { rule.Profiles() }.unwrap_or(0);

                parsed_rules.push(ParsedFwRule {
                    enabled,
                    direction_inbound,
                    action_allow,
                    application_name,
                    protocol,
                    profiles,
                });
            }
        }

        let (private_allowed, public_allowed) = evaluate_exe_inbound_rules(
            private_fw_enabled,
            public_fw_enabled,
            &target_exe_norm,
            &parsed_rules,
        );
        let summary = format_firewall_summary(
            private_fw_enabled,
            public_fw_enabled,
            private_allowed,
            public_allowed,
        );

        Ok(FirewallProfileSnapshot {
            supported: true,
            probe_ok: true,
            private_allowed,
            public_allowed,
            summary,
        })
    }

    pub fn configure_current_exe_firewall() -> anyhow::Result<()> {
        let exe_path = std::env::current_exe()
            .map_err(|err| anyhow::anyhow!("无法获取当前可执行文件路径: {err}"))?;
        let exe_str = exe_path.to_string_lossy();
        let exe_clean = exe_str.strip_prefix(r"\\?\").unwrap_or(&exe_str);

        {
            let _com = ComAptGuard::init()?;
            // SAFETY: 当前线程已通过 `_com` 完成 COM 套间初始化，`NetFwPolicy2` 为系统进程内 COM 类。
            let policy: INetFwPolicy2 =
                unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)? };
            // SAFETY: `policy` 为有效 COM 接口指针，在当前线程套间内获取规则集合。
            let rules = unsafe { policy.Rules()? };

            let rule_name = BSTR::from(FIREWALL_RULE_NAME);
            // `INetFwRules::Remove` 在规则不存在时仍返回 S_OK，须先用 `Item` 检查存在性并限制循环上限。
            for _ in 0..16 {
                // SAFETY: `rules` 与 `rule_name` 均有效，按名称查询已有规则。
                if unsafe { rules.Item(&rule_name) }.is_err() {
                    break;
                }
                // SAFETY: `rules` 与 `rule_name` 均有效，删除同名旧规则以实现幂等覆盖。
                unsafe { rules.Remove(&rule_name)? };
            }

            // SAFETY: 当前线程已初始化 COM，`NetFwRule` 为系统进程内 COM 类。
            let rule: INetFwRule =
                unsafe { CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)? };
            // SAFETY: `rule`、`rules` 与所有临时 `BSTR` 均在当前同步调用块内有效，且处于已初始化的 COM 套间。
            unsafe {
                rule.SetName(&rule_name)?;
                rule.SetDescription(&BSTR::from(
                    "允许小米互联接收局域网与 Wi-Fi Direct 互传及投屏入站连接",
                ))?;
                rule.SetApplicationName(&BSTR::from(exe_clean))?;
                rule.SetProtocol(NET_FW_IP_PROTOCOL_ANY)?;
                rule.SetDirection(NET_FW_RULE_DIR_IN)?;
                rule.SetAction(NET_FW_ACTION_ALLOW)?;
                rule.SetProfiles(
                    WIN_PROFILE_PRIVATE.0 | WIN_PROFILE_PUBLIC.0 | WIN_PROFILE_DOMAIN.0,
                )?;
                rule.SetEnabled(VARIANT_TRUE)?;
                rules.Add(&rule)?;
            }
        }

        invalidate_firewall_cache();
        let verified = inspect_current_exe_firewall();
        if verified.probe_ok && (!verified.private_allowed || !verified.public_allowed) {
            anyhow::bail!("已添加防火墙规则，但复核仍显示未完全放行：{}", verified.summary);
        }
        Ok(())
    }

    pub fn elevate_and_configure_current_exe_firewall() -> anyhow::Result<FirewallProfileSnapshot> {
        let exe_path = std::env::current_exe()
            .map_err(|err| anyhow::anyhow!("无法获取当前可执行文件路径: {err}"))?;
        let exe_wide: Vec<u16> = exe_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(exe_wide.as_ptr()),
            lpParameters: w!("--configure-firewall"),
            nShow: SW_HIDE.0,
            ..Default::default()
        };

        // SAFETY: `&mut sei` 已正确填充 `cbSize`，`lpVerb`/`lpFile`/`lpParameters` 均指向当前栈帧存活的以 NUL 结尾 UTF-16 字符串；成功返回的 `hProcess` 立即交由 `HandleGuard` 管理。
        if let Err(err) = unsafe { ShellExecuteExW(&mut sei) } {
            if err.code() == ERROR_CANCELLED.to_hresult() {
                anyhow::bail!("已取消管理员授权，未修改 Windows 防火墙规则");
            }
            anyhow::bail!("请求管理员权限失败：{err}");
        }

        let _proc_guard = HandleGuard(sei.hProcess);
        if !sei.hProcess.is_invalid() {
            // SAFETY: `sei.hProcess` 已判非无效且在 `_proc_guard` 存活期内有效。
            let wait_result = unsafe { WaitForSingleObject(sei.hProcess, 15_000) };
            if wait_result != WAIT_OBJECT_0 {
                anyhow::bail!("等待管理员防火墙配置进程超时");
            }
            let mut exit_code = 1u32;
            // SAFETY: `sei.hProcess` 仍有效，`&mut exit_code` 为有效可写栈变量指针。
            unsafe { GetExitCodeProcess(sei.hProcess, &mut exit_code)? };
            if exit_code != 0 {
                anyhow::bail!("防火墙配置子进程执行失败（退出码 {exit_code}）");
            }
        }

        invalidate_firewall_cache();
        Ok(inspect_current_exe_firewall())
    }
}

#[cfg(not(target_os = "windows"))]
mod platform_impl {
    use super::*;

    pub fn invalidate_firewall_cache() {}

    pub fn inspect_current_exe_firewall() -> FirewallProfileSnapshot {
        FirewallProfileSnapshot {
            supported: false,
            probe_ok: true,
            private_allowed: true,
            public_allowed: true,
            summary: String::new(),
        }
    }

    pub fn configure_current_exe_firewall() -> anyhow::Result<()> {
        Ok(())
    }

    pub fn elevate_and_configure_current_exe_firewall() -> anyhow::Result<FirewallProfileSnapshot> {
        Ok(inspect_current_exe_firewall())
    }
}

pub use platform_impl::{
    configure_current_exe_firewall, elevate_and_configure_current_exe_firewall,
    inspect_current_exe_firewall, invalidate_firewall_cache,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(app: &str, protocol: i32, profiles: i32) -> ParsedFwRule {
        ParsedFwRule {
            enabled: true,
            direction_inbound: true,
            action_allow: true,
            application_name: Some(app.to_owned()),
            protocol,
            profiles,
        }
    }

    #[test]
    fn normalize_windows_exe_path_strips_extended_prefix_and_normalizes_case_and_slashes() {
        assert_eq!(
            normalize_windows_exe_path(r"\\?\C:\Program Files\Xiaomi\Xiaomi_Interconnect.EXE"),
            r"c:\program files\xiaomi\xiaomi_interconnect.exe"
        );
        assert_eq!(
            normalize_windows_exe_path(r#""//?/D:/Apps/Xiaomi/xiaomi_interconnect.exe""#),
            r"d:\apps\xiaomi\xiaomi_interconnect.exe"
        );
    }

    #[test]
    fn disabled_firewall_profiles_count_as_allowed_without_rules() {
        let target = normalize_windows_exe_path(r"C:\Apps\xiaomi_interconnect.exe");
        assert_eq!(evaluate_exe_inbound_rules(false, false, &target, &[]), (true, true));
        assert_eq!(evaluate_exe_inbound_rules(true, false, &target, &[]), (false, true));
        assert_eq!(evaluate_exe_inbound_rules(false, true, &target, &[]), (true, false));
    }

    #[test]
    fn any_protocol_rule_covers_matching_profiles_including_all_mask() {
        let target = normalize_windows_exe_path(r"\\?\C:\Apps\Xiaomi\xiaomi_interconnect.exe");
        let rules = vec![rule(
            r"c:/apps/xiaomi/xiaomi_interconnect.exe",
            NET_FW_IP_PROTOCOL_ANY,
            NET_FW_PROFILE2_ALL,
        )];
        assert_eq!(
            evaluate_exe_inbound_rules(true, true, &target, &rules),
            (true, true)
        );
    }

    #[test]
    fn combined_tcp_and_udp_rules_satisfy_profile_but_single_protocol_does_not() {
        let target = normalize_windows_exe_path(r"C:\Apps\xiaomi_interconnect.exe");
        let only_tcp = vec![rule(
            r"C:\Apps\xiaomi_interconnect.exe",
            NET_FW_IP_PROTOCOL_TCP,
            NET_FW_PROFILE2_PRIVATE | NET_FW_PROFILE2_PUBLIC,
        )];
        assert_eq!(
            evaluate_exe_inbound_rules(true, true, &target, &only_tcp),
            (false, false)
        );

        let tcp_and_udp = vec![
            rule(
                r"C:\Apps\xiaomi_interconnect.exe",
                NET_FW_IP_PROTOCOL_TCP,
                NET_FW_PROFILE2_PRIVATE | NET_FW_PROFILE2_PUBLIC,
            ),
            rule(
                r"C:\Apps\xiaomi_interconnect.exe",
                NET_FW_IP_PROTOCOL_UDP,
                NET_FW_PROFILE2_PRIVATE,
            ),
        ];
        assert_eq!(
            evaluate_exe_inbound_rules(true, true, &target, &tcp_and_udp),
            (true, false)
        );
    }

    #[test]
    fn ignores_disabled_outbound_block_and_other_exe_rules() {
        let target = normalize_windows_exe_path(r"C:\Apps\xiaomi_interconnect.exe");
        let mut disabled = rule(
            r"C:\Apps\xiaomi_interconnect.exe",
            NET_FW_IP_PROTOCOL_ANY,
            NET_FW_PROFILE2_ALL,
        );
        disabled.enabled = false;

        let mut outbound = rule(
            r"C:\Apps\xiaomi_interconnect.exe",
            NET_FW_IP_PROTOCOL_ANY,
            NET_FW_PROFILE2_ALL,
        );
        outbound.direction_inbound = false;

        let mut block = rule(
            r"C:\Apps\xiaomi_interconnect.exe",
            NET_FW_IP_PROTOCOL_ANY,
            NET_FW_PROFILE2_ALL,
        );
        block.action_allow = false;

        let other_exe = rule(
            r"C:\Apps\other_app.exe",
            NET_FW_IP_PROTOCOL_ANY,
            NET_FW_PROFILE2_ALL,
        );

        assert_eq!(
            evaluate_exe_inbound_rules(true, true, &target, &[disabled, outbound, block, other_exe]),
            (false, false)
        );
    }

    #[test]
    fn snapshot_needs_remediation_reflects_supported_probe_and_profile_flags() {
        let unsupported = FirewallProfileSnapshot {
            supported: false,
            probe_ok: true,
            private_allowed: false,
            public_allowed: false,
            summary: String::new(),
        };
        assert!(!unsupported.needs_remediation());

        let probe_failed = FirewallProfileSnapshot {
            supported: true,
            probe_ok: false,
            private_allowed: false,
            public_allowed: false,
            summary: "防火墙状态探测失败".to_owned(),
        };
        assert!(!probe_failed.needs_remediation());

        let public_blocked = FirewallProfileSnapshot {
            supported: true,
            probe_ok: true,
            private_allowed: true,
            public_allowed: false,
            summary: format_firewall_summary(true, true, true, false),
        };
        assert!(public_blocked.needs_remediation());
        assert!(public_blocked.summary.contains("公用网络"));

        let all_ok = FirewallProfileSnapshot {
            supported: true,
            probe_ok: true,
            private_allowed: true,
            public_allowed: true,
            summary: format_firewall_summary(true, true, true, true),
        };
        assert!(!all_ok.needs_remediation());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn non_windows_inspect_returns_unsupported_allowed_snapshot() {
        let snap = inspect_current_exe_firewall();
        assert_eq!(
            snap,
            FirewallProfileSnapshot {
                supported: false,
                probe_ok: true,
                private_allowed: true,
                public_allowed: true,
                summary: String::new(),
            }
        );
        assert!(!snap.needs_remediation());
    }
}
