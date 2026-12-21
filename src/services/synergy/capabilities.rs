//! MIUI+ 能力协商（对应 `com.miui.circulate.api.protocol.miuiplus`）。
//!
//! `MiuiPlusClient` 发现 `com.xiaomi.mirror` Provider 后读取能力项：
//! 键 `"pc"`、值 `"mpa"`（音频流转到 PC）、Provider 版本 `30600`。
//! 对端发现 `mpa` 后会展示“音频流转到 PC”入口，因此 Linux 端仅在音频接收槽就绪后宣告该能力。

/// `MiuiPlusClient.KEY_CAPABILITY`。
pub const CAPABILITY_KEY: &str = "pc";
/// `MiuiPlusClient.VALUE_CAPABILITY`（音频流转到 PC）。
pub const CAPABILITY_AUDIO_TO_PC: &str = "mpa";
/// `MiuiPlusClient.MIUIPLUS_VERSION`。
pub const MIUIPLUS_VERSION: i32 = 30_600;
/// `MiuiPlusClient.SUPPORT_AUDIO_TO_PC_VERSION`（来自 `api/protocol/miuiplus`）。
pub const SUPPORT_AUDIO_TO_PC_VERSION: i32 = 5;

/// 适用于 Linux 桌面的 `CirculateConstants.FunctionType` 枚举值。
pub mod function_type {
    pub const AUDIO_TO_PC: i32 = 5;
}

/// 随设备资料一同宣告的能力集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiuiPlusCapabilities {
    /// 对外宣告的 Provider 版本号。
    pub version: i32,
    /// `pc` 能力值列表（例如 `["mpa"]`）。
    pub capabilities: Vec<String>,
}

impl Default for MiuiPlusCapabilities {
    fn default() -> Self {
        Self {
            version: MIUIPLUS_VERSION,
            capabilities: Vec::new(),
        }
    }
}

impl MiuiPlusCapabilities {
    /// 宣告音频流转到 PC 需同时满足：传入版本不低于 [`SUPPORT_AUDIO_TO_PC_VERSION`] 且具备 `mpa` 能力。
    pub fn with_audio_to_pc(mut self, version: i32) -> Self {
        if version >= SUPPORT_AUDIO_TO_PC_VERSION && !self.supports_audio_to_pc() {
            self.capabilities.push(CAPABILITY_AUDIO_TO_PC.to_owned());
        }
        self
    }

    pub fn supports_audio_to_pc(&self) -> bool {
        self.capabilities
            .iter()
            .any(|value| value == CAPABILITY_AUDIO_TO_PC)
    }

    /// 返回本端应上报的 `FunctionType` 列表。
    pub fn function_types(&self) -> Vec<i32> {
        let mut types = Vec::new();
        if self.supports_audio_to_pc() {
            types.push(function_type::AUDIO_TO_PC);
        }
        types
    }

    /// 返回供 `MiuiPlusClient` 消费的 `(key, value)` 键值对列表。
    pub fn entries(&self) -> Vec<(&'static str, &str)> {
        self.capabilities
            .iter()
            .map(|value| (CAPABILITY_KEY, value.as_str()))
            .collect()
    }
}

