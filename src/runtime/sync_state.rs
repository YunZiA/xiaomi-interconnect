//! Xiaomi Continuity client readiness state.
//!
//! Account login, device-certificate enrolment, passive Lyra discovery, and an
//! authenticated MessageCenter transport are separate protocol layers. The
//! state exposed to Flutter keeps those layers distinct and never reports
//! clipboard delivery merely because a phone was visible over mDNS.

use crate::continuity::identity::bootstrap::BootstrapStage;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

pub use crate::continuity::identity::account::XIAOMI_ACCOUNT_SID;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum SyncState {
    DiscoveryOnly {
        observed_devices: usize,
    },
    IdentityBootstrapping {
        observed_devices: usize,
        account_ready: bool,
        stage: BootstrapStage,
    },
    AwaitingTrustedIdentity {
        observed_devices: usize,
        account_ready: bool,
        identity_enrolled: bool,
        reason: String,
    },
    MessageCenterReady {
        trusted_devices: usize,
    },
    Failed {
        observed_devices: usize,
        reason: String,
    },
}

pub struct MilinkClient {
    state: Mutex<SyncState>,
    account_ready: Mutex<bool>,
}

impl MilinkClient {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(SyncState::DiscoveryOnly {
                observed_devices: 0,
            }),
            account_ready: Mutex::new(false),
        }
    }

    pub fn state(&self) -> SyncState {
        self.state.lock().unwrap().clone()
    }

    /// Marks only the Xiaomi account-login prerequisite. A service token is not
    /// a Lyra device certificate and does not imply peer trust.
    pub fn mark_account_ready(&self) {
        *self.account_ready.lock().unwrap() = true;
        let mut state = self.state.lock().unwrap();
        let observed_devices = observed_device_count(&state);
        *state = SyncState::AwaitingTrustedIdentity {
            observed_devices,
            account_ready: true,
            identity_enrolled: false,
            reason: "Xiaomi device identity has not been enrolled".into(),
        };
    }

    /// Clears account-dependent readiness after logout. Passive discovery may
    /// continue, but no Xiaomi identity or authenticated transport remains
    /// ready for the previous account.
    pub fn mark_logged_out(&self) {
        *self.account_ready.lock().unwrap() = false;
        let observed_devices = observed_device_count(&self.state());
        *self.state.lock().unwrap() = SyncState::DiscoveryOnly { observed_devices };
    }

    pub fn mark_identity_bootstrapping(&self, stage: BootstrapStage) {
        *self.account_ready.lock().unwrap() = true;
        let mut state = self.state.lock().unwrap();
        let observed_devices = observed_device_count(&state);
        *state = SyncState::IdentityBootstrapping {
            observed_devices,
            account_ready: true,
            stage,
        };
    }

    pub fn mark_identity_ready(&self) {
        *self.account_ready.lock().unwrap() = true;
        let mut state = self.state.lock().unwrap();
        if matches!(*state, SyncState::MessageCenterReady { .. }) {
            return;
        }
        let observed_devices = observed_device_count(&state);
        *state = SyncState::AwaitingTrustedIdentity {
            observed_devices,
            account_ready: true,
            identity_enrolled: true,
            reason: "Xiaomi certificate identity is ready; authenticated AccountPair/MessageCenter session is pending".into(),
        };
    }

    pub fn mark_identity_failed(&self, reason: impl Into<String>) {
        *self.account_ready.lock().unwrap() = true;
        let mut state = self.state.lock().unwrap();
        let observed_devices = observed_device_count(&state);
        *state = SyncState::Failed {
            observed_devices,
            reason: reason.into(),
        };
    }

    pub fn mark_message_center_ready(&self, trusted_devices: usize) {
        *self.account_ready.lock().unwrap() = true;
        *self.state.lock().unwrap() = SyncState::MessageCenterReady {
            trusted_devices: trusted_devices.max(1),
        };
    }

    pub fn mark_transport_disconnected(&self) {
        let account_ready = *self.account_ready.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        if !matches!(*state, SyncState::MessageCenterReady { .. }) {
            return;
        }
        *state = SyncState::AwaitingTrustedIdentity {
            observed_devices: 0,
            account_ready,
            identity_enrolled: true,
            reason: "Xiaomi identity is ready; waiting for the phone to reconnect to MessageCenter"
                .into(),
        };
    }


}

fn observed_device_count(state: &SyncState) -> usize {
    match state {
        SyncState::DiscoveryOnly { observed_devices }
        | SyncState::IdentityBootstrapping {
            observed_devices, ..
        }
        | SyncState::AwaitingTrustedIdentity {
            observed_devices, ..
        }
        | SyncState::Failed {
            observed_devices, ..
        } => *observed_devices,
        SyncState::MessageCenterReady { trusted_devices } => *trusted_devices,
    }
}

