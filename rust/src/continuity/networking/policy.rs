//! `INetworkingManager` policy / networking-type surface.
//!
//! Mirrors `com.xiaomi.continuity.networking.NetworkingServiceImpl` constants
//! and the `updateNetworkingPolicy(+V2/V3)` / `setNetworkAbility` methods.
//! Xiaomi only carries these as Binder calls; the wire effect is the
//! `MediumType` mask the peer advertises and the discovery/advertising gating
//! applied by the static-config processes.

use crate::bluetooth::constants::netbus_medium;
use crate::continuity::netbus::options::runtime_state_mask;

/// `NetworkingServiceImpl` supported networking types.
pub mod networking_type {
    pub const NONE: u32 = 0;
    pub const BLE: u32 = 2;
    pub const NFC: u32 = 8;
    pub const WLAN: u32 = 128;
    pub const USB: u32 = 2_097_152;
}

/// Mediums this Linux peer can actually carry today: mDNS discovery, BLE GATT
/// and the WLAN (KCP/TCP) realtime channel.
pub fn local_networking_type() -> u32 {
    netbus_medium::BLE | netbus_medium::MDNS | netbus_medium::WIFI_LAN
}

/// `updateNetworkingPolicy` — restrict discovery/connection to `allowed`.
/// Unknown/unsupported bits are dropped rather than advertised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkingPolicy {
    pub allowed_mediums: u32,
    pub required_runtime_state: u32,
}

impl Default for NetworkingPolicy {
    fn default() -> Self {
        Self {
            allowed_mediums: local_networking_type(),
            required_runtime_state: 0,
        }
    }
}

impl NetworkingPolicy {
    pub fn new(allowed_mediums: u32) -> Self {
        Self {
            allowed_mediums: allowed_mediums & netbus_medium::IMPLEMENTED,
            ..Self::default()
        }
    }

    /// `updateNetworkingPolicyV2` — only advertise once the runtime reached
    /// the required state (`FETCH_CERT`, `LOGIN_ACCOUNT`).
    pub fn with_required_state(mut self, state: u32) -> Self {
        self.required_runtime_state = state;
        self
    }

    pub fn allows(&self, medium: u32) -> bool {
        self.allowed_mediums & medium != 0
    }

    /// `startAdvertisingOptionsV2.mWaitForEnvSatisfied` gate.
    pub fn environment_satisfied(&self, runtime_state: u32) -> bool {
        self.required_runtime_state == 0
            || runtime_state & self.required_runtime_state == self.required_runtime_state
    }
}

/// `setNetworkAbility` — per-medium enable/disable applied on top of policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkAbility {
    pub ble_enabled: bool,
    pub wlan_enabled: bool,
    pub nfc_enabled: bool,
    pub usb_enabled: bool,
}

impl NetworkAbility {
    pub fn all_supported() -> Self {
        Self {
            ble_enabled: true,
            wlan_enabled: true,
            nfc_enabled: false,
            usb_enabled: false,
        }
    }

    pub fn effective_mediums(&self) -> u32 {
        let mut mask = 0;
        if self.ble_enabled {
            mask |= netbus_medium::BLE;
        }
        if self.wlan_enabled {
            mask |= netbus_medium::WIFI_LAN | netbus_medium::MDNS;
        }
        if self.nfc_enabled {
            mask |= netbus_medium::NFC;
        }
        if self.usb_enabled {
            mask |= netbus_medium::USB;
        }
        mask & netbus_medium::IMPLEMENTED
    }
}

/// Runtime-state helper mirroring `RuntimeStateMask` transitions: a peer is
/// discoverable only after certificate enrolment (and, for account-scoped
/// services, account login).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuntimeState {
    mask: u32,
}

impl RuntimeState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_certificate(mut self) -> Self {
        self.mask |= runtime_state_mask::FETCH_CERT as u32;
        self
    }

    pub fn with_account(mut self) -> Self {
        self.mask |= runtime_state_mask::LOGIN_ACCOUNT as u32;
        self
    }

    pub fn mask(&self) -> u32 {
        self.mask
    }

    pub fn is_cert_ready(&self) -> bool {
        self.mask & runtime_state_mask::FETCH_CERT as u32 != 0
    }

    pub fn is_account_ready(&self) -> bool {
        self.mask & runtime_state_mask::LOGIN_ACCOUNT as u32 != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_drops_unimplemented_mediums() {
        let policy = NetworkingPolicy::new(
            netbus_medium::WIFI_P2P | netbus_medium::USB | netbus_medium::WIFI_LAN,
        );
        assert!(policy.allows(netbus_medium::WIFI_LAN));
        assert!(!policy.allows(netbus_medium::WIFI_P2P));
        assert!(!policy.allows(netbus_medium::USB));
    }

    #[test]
    fn environment_gate_requires_runtime_state() {
        let policy = NetworkingPolicy::default()
            .with_required_state(runtime_state_mask::FETCH_CERT as u32 | runtime_state_mask::LOGIN_ACCOUNT as u32);
        assert!(!policy.environment_satisfied(RuntimeState::new().with_certificate().mask()));
        assert!(!policy.environment_satisfied(RuntimeState::new().mask()));
        assert!(policy.environment_satisfied(
            RuntimeState::new().with_certificate().with_account().mask()
        ));
    }

    #[test]
    fn network_ability_masks_only_implemented_mediums() {
        let ability = NetworkAbility {
            ble_enabled: true,
            wlan_enabled: false,
            nfc_enabled: true,
            usb_enabled: true,
        };
        assert_eq!(ability.effective_mediums(), netbus_medium::BLE);
    }
}
