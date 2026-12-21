use super::*;
use interconnect_core::sdk::protocol::session::client_auth::{ClientAuthSession, ClientAuthError};

pub(super) struct LogicalClientState(ClientAuthSession);

impl std::ops::Deref for LogicalClientState {
    type Target = ClientAuthSession;
    fn deref(&self) -> &Self::Target { &self.0 }
}

impl LogicalClientState {
    pub(super) fn new(
        identity: &DeviceIdentity,
        trusted_peer: Option<crate::continuity::auth::trusted_auth::TrustedPeerCredential>,
    ) -> Result<Self, AttemptFailure> {
        Ok(Self(ClientAuthSession::new(identity, trusted_peer)?))
    }

    pub(super) fn initial_private_data(&mut self, account_uid: &str) -> Result<Vec<u8>, AttemptFailure> {
        Ok(self.0.initial_private_data(account_uid)?)
    }

    pub(super) fn handle_logical(&mut self, session: &mut XiaomiKcpSession, logical: LogiConnFrame, account_uid: &str) -> Result<(), AttemptFailure> {
        Ok(self.0.handle_logical(session, logical, account_uid)?)
    }
}

impl From<ClientAuthError> for AttemptFailure {
    fn from(error: ClientAuthError) -> Self {
        use ClientAuthError::*;
        match error {
            EncodeBootstrap => Self::EncodeBootstrap,
            LogicalRouteMismatch => Self::LogicalRouteMismatch,
            DecodeLogical => Self::DecodeLogical,
            UnexpectedLogicalFrame(kind) => Self::UnexpectedLogicalFrame(kind),
            PeerSyncAccountMismatch => Self::PeerSyncAccountMismatch,
            PeerKeyIndexChanged => Self::PeerKeyIndexChanged,
            HandshakeAlert(code) => Self::HandshakeAlert(code),
            HandshakeValidationFailed(phase, kind) => Self::HandshakeValidationFailed(phase, kind),
            SendAuthPayload => Self::SendAuthPayload,
        }
    }
}

