//! MIUI+ capability negotiation (`com.miui.circulate.api.protocol.miuiplus`).
//!
//! `MiuiPlusClient` discovers the `com.xiaomi.mirror` provider and reads one
//! capability entry: key `"pc"`, value `"mpa"` (audio-to-PC), provider version
//! `30600`. Peers that see `mpa` offer the "音频流转到 PC" entry, so the Linux
//! peer only advertises it once an audio sink is actually wired.

/// `MiuiPlusClient.KEY_CAPABILITY`.
pub const CAPABILITY_KEY: &str = "pc";
/// `MiuiPlusClient.VALUE_CAPABILITY` — audio-to-PC.
pub const CAPABILITY_AUDIO_TO_PC: &str = "mpa";
/// `MiuiPlusClient.MIUIPLUS_VERSION`.
pub const MIUIPLUS_VERSION: i32 = 30_600;
/// `MiuiPlusClient.MIUIPLUS_PACKAGE`.
pub const MIUIPLUS_PACKAGE: &str = "com.xiaomi.mirror";
/// `MiuiPlusClient.SUPPORT_AUDIO_TO_PC_VERSION` (from `api/protocol/miuiplus`).
pub const SUPPORT_AUDIO_TO_PC_VERSION: i32 = 5;

/// `CirculateConstants.FunctionType` values relevant to a Linux desktop.
pub mod function_type {
    pub const AUDIO_TO_PC: i32 = 5;
}

/// Capability set advertised alongside the device profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiuiPlusCapabilities {
    /// Provider version mirrored into the profile.
    pub version: i32,
    /// `pc` values (e.g. `["mpa"]`).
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
    /// Audio-to-PC advertising requires both the `mpa` value and a version at
    /// least [`SUPPORT_AUDIO_TO_PC_VERSION`].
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

    /// Profile `FunctionType` list this peer should report.
    pub fn function_types(&self) -> Vec<i32> {
        let mut types = Vec::new();
        if self.supports_audio_to_pc() {
            types.push(function_type::AUDIO_TO_PC);
        }
        types
    }

    /// `(key, value)` pairs as read by `MiuiPlusClient` consumers.
    pub fn entries(&self) -> Vec<(&'static str, &str)> {
        self.capabilities
            .iter()
            .map(|value| (CAPABILITY_KEY, value.as_str()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_to_pc_requires_supported_version() {
        let old = MiuiPlusCapabilities::default().with_audio_to_pc(4);
        assert!(!old.supports_audio_to_pc());
        assert!(old.function_types().is_empty());

        let new = MiuiPlusCapabilities::default().with_audio_to_pc(SUPPORT_AUDIO_TO_PC_VERSION);
        assert!(new.supports_audio_to_pc());
        assert_eq!(new.function_types(), [function_type::AUDIO_TO_PC]);
        assert_eq!(new.entries(), [(CAPABILITY_KEY, CAPABILITY_AUDIO_TO_PC)]);
        // Idempotent.
        assert_eq!(new.clone().with_audio_to_pc(9), new);
    }
}
