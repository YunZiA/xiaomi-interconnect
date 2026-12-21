//! Xiaomi Continuity client readiness state.
//!
//! Account login, device-certificate enrolment, passive Lyra discovery, and an
//! authenticated MessageCenter transport are separate protocol layers. The
//! state exposed to Flutter keeps those layers distinct and never reports
//! clipboard delivery merely because a phone was visible over mDNS.

use crate::continuity::identity::bootstrap::BootstrapStage;
use crate::services::clipboard::topic_payload::TopicMessage;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

pub const UNIVERSAL_CLIPBOARD_TOPIC: &str = "topic.name:universalClipboard";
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
    device_id: String,
    device_name: String,
    state: Mutex<SyncState>,
    sequence_id: Mutex<u8>,
    account_ready: Mutex<bool>,
}

impl MilinkClient {
    pub fn new(device_id: &str, device_name: &str) -> Self {
        Self {
            device_id: device_id.to_string(),
            device_name: device_name.to_string(),
            state: Mutex::new(SyncState::DiscoveryOnly {
                observed_devices: 0,
            }),
            sequence_id: Mutex::new(0),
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

    pub fn note_discovery_count(&self, count: usize) {
        let account_ready = *self.account_ready.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        match &mut *state {
            SyncState::DiscoveryOnly { observed_devices }
            | SyncState::IdentityBootstrapping {
                observed_devices, ..
            }
            | SyncState::AwaitingTrustedIdentity {
                observed_devices, ..
            }
            | SyncState::Failed {
                observed_devices, ..
            } => *observed_devices = count,
            SyncState::MessageCenterReady { .. } => {}
        }

        if matches!(*state, SyncState::DiscoveryOnly { .. }) && account_ready {
            *state = SyncState::AwaitingTrustedIdentity {
                observed_devices: count,
                account_ready: true,
                identity_enrolled: false,
                reason: "Devices are visible over Lyra mDNS, but Xiaomi identity enrolment is incomplete"
                    .into(),
            };
        }
    }

    /// Validates the exact `baseData`/`extendData` payload, then refuses to
    /// pretend it was delivered while the trusted MessageCenter transport is
    /// unavailable.
    pub fn send_clipboard(&self, text: &str) -> anyhow::Result<()> {
        let sequence_id = {
            let mut sequence = self.sequence_id.lock().unwrap();
            let current = *sequence;
            *sequence = (*sequence + 1) % 127;
            current
        };
        let payload = TopicMessage::new_text(sequence_id, text).to_message_data()?;
        debug_assert!(!payload.base_data.is_empty());

        let state = self.state();
        if !matches!(state, SyncState::MessageCenterReady { .. }) {
            anyhow::bail!(
                "Xiaomi clipboard transport is not authenticated; passive discovery cannot publish {}",
                UNIVERSAL_CLIPBOARD_TOPIC
            );
        }

        // The ready state is not entered until the actual transport is wired.
        // Keeping this branch explicit prevents accidental false-success if a
        // caller mutates state while that implementation is incomplete.
        anyhow::bail!("Xiaomi MessageCenter sender is not installed")
    }

    pub fn state_json(&self) -> String {
        serde_json::to_string(&self.state()).unwrap_or_else(|_| {
            r#"{"phase":"failed","observed_devices":0,"reason":"state serialization failed"}"#
                .into()
        })
    }

    pub fn local_device_summary(&self) -> (&str, &str) {
        (&self.device_id, &self.device_name)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_never_claims_message_center_readiness() {
        let client = MilinkClient::new("local", "Linux");
        client.note_discovery_count(2);
        assert_eq!(
            client.state(),
            SyncState::DiscoveryOnly {
                observed_devices: 2
            }
        );

        client.mark_account_ready();
        assert!(matches!(
            client.state(),
            SyncState::AwaitingTrustedIdentity {
                observed_devices: 2,
                account_ready: true,
                identity_enrolled: false,
                ..
            }
        ));
    }

    #[test]
    fn identity_progress_survives_discovery_updates() {
        let client = MilinkClient::new("local", "Linux");
        client.mark_identity_bootstrapping(BootstrapStage::EnrollingCertificate);
        client.note_discovery_count(3);
        assert_eq!(
            client.state(),
            SyncState::IdentityBootstrapping {
                observed_devices: 3,
                account_ready: true,
                stage: BootstrapStage::EnrollingCertificate,
            }
        );

        client.mark_identity_ready();
        client.note_discovery_count(2);
        assert!(matches!(
            client.state(),
            SyncState::AwaitingTrustedIdentity {
                observed_devices: 2,
                identity_enrolled: true,
                ..
            }
        ));
    }

    #[test]
    fn authenticated_transport_state_can_disconnect_cleanly() {
        let client = MilinkClient::new("local", "Linux");
        client.mark_message_center_ready(1);
        assert_eq!(
            client.state(),
            SyncState::MessageCenterReady { trusted_devices: 1 }
        );
        client.mark_transport_disconnected();
        assert!(matches!(
            client.state(),
            SyncState::AwaitingTrustedIdentity {
                identity_enrolled: true,
                ..
            }
        ));
    }

    #[test]
    fn completed_identity_bootstrap_cannot_downgrade_authenticated_transport() {
        let client = MilinkClient::new("local", "Linux");
        client.mark_message_center_ready(2);

        client.mark_identity_ready();

        assert_eq!(
            client.state(),
            SyncState::MessageCenterReady { trusted_devices: 2 }
        );
    }

    #[test]
    fn logout_clears_account_readiness_without_losing_discovery_count() {
        let client = MilinkClient::new("local", "Linux");
        client.mark_account_ready();
        client.note_discovery_count(3);

        client.mark_logged_out();

        assert_eq!(
            client.state(),
            SyncState::DiscoveryOnly {
                observed_devices: 3,
            }
        );
    }

    #[test]
    fn send_fails_closed_before_authenticated_transport() {
        let client = MilinkClient::new("local", "Linux");
        let error = client.send_clipboard("hello").unwrap_err().to_string();
        assert!(error.contains("not authenticated"));
    }
}
