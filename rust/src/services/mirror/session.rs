//! Cast session coordination for the `cast_protocol` values the APK reports.
//!
//! `MirrorCastManager` never negotiates media over a Xiaomi protobuf: it
//! records `cast_protocol` (`"lyra_lan"`, `"miplay"`, AirPlay, Miracast,
//! DLNA — the bundled hpplay SDK and `_airplay._tcp`/`_rakan._tcp` discovery)
//! and hands the session to the matching receiver. The Linux peer therefore
//! models the protocol selection and session state, and requires a real sink
//! backend ([`CastSink`]) before it can start a cast. Without one, start
//! attempts fail with [`CastError::NoSink`] instead of pretending to stream.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::Result;

/// `cast_protocol` values observed in `MirrorCastManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastProtocol {
    /// Xiaomi LYRA LAN transport (`"lyra_lan"`).
    LyraLan,
    /// Xiaomi MiPlay (`"miplay"`).
    MiPlay,
    /// Apple AirPlay (`_airplay._tcp`, `_raop._tcp`; hpplay SDK).
    AirPlay,
    /// Wi-Fi Display / Miracast.
    Miracast,
    /// DLNA/UPnP (`_airkan._tcp`, `_miplay_lan._tcp`).
    Dlna,
    /// A protocol this peer does not know.
    Unknown,
}

impl CastProtocol {
    /// Parse the APK's `cast_protocol` string.
    pub fn from_str(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "lyra_lan" | "lyra" => Self::LyraLan,
            "miplay" | "miplay_lan" => Self::MiPlay,
            "airplay" | "raop" => Self::AirPlay,
            "miracast" | "wfd" => Self::Miracast,
            "dlna" | "airkan" => Self::Dlna,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LyraLan => "lyra_lan",
            Self::MiPlay => "miplay",
            Self::AirPlay => "airplay",
            Self::Miracast => "miracast",
            Self::Dlna => "dlna",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the protocol has an open specification a Linux sink can
    /// implement directly. `LyraLan`/`MiPlay` are Xiaomi-private.
    pub fn is_open_standard(self) -> bool {
        matches!(self, Self::AirPlay | Self::Miracast | Self::Dlna)
    }
}

/// Why a cast could not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CastError {
    /// No receiver backend was injected by the host.
    NoSink,
    /// The backend rejected the session.
    Sink(String),
}

impl std::fmt::Display for CastError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSink => write!(f, "no cast receiver backend is configured"),
            Self::Sink(error) => write!(f, "cast receiver error: {error}"),
        }
    }
}

impl std::error::Error for CastError {}

/// A real cast receiver (AirPlay/Miracast/DLNA/Lyra) wired by the host.
pub trait CastSink: Send + Sync {
    fn protocol(&self) -> CastProtocol;
    /// Start receiving `device_key`'s stream.
    fn start(&self, device_key: &str) -> Result<(), CastError>;
    fn stop(&self) -> Result<(), CastError>;
    /// Whether media is actually flowing.
    fn is_streaming(&self) -> bool;
}

/// Active status of a cast session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastSessionState {
    Idle,
    Negotiating,
    Streaming,
    Paused,
    Terminated,
}

/// Cast session coordinator.
pub struct CastSession {
    state: RwLock<CastSessionState>,
    sink: RwLock<Option<Arc<dyn CastSink>>>,
    active_device: RwLock<Option<String>>,
    stop_requested: AtomicBool,
}

impl Default for CastSession {
    fn default() -> Self {
        Self::new()
    }
}

impl CastSession {
    pub fn new() -> Self {
        Self {
            state: RwLock::new(CastSessionState::Idle),
            sink: RwLock::new(None),
            active_device: RwLock::new(None),
            stop_requested: AtomicBool::new(false),
        }
    }

    /// Wire the receiver backend (AirPlay/Miracast/DLNA/Lyra).
    pub fn set_sink(&self, sink: Arc<dyn CastSink>) {
        *self.sink.write().unwrap() = Some(sink);
    }

    pub fn sink(&self) -> Option<Arc<dyn CastSink>> {
        self.sink.read().unwrap().clone()
    }

    /// `cast_protocol` of the configured backend.
    pub fn protocol(&self) -> Option<CastProtocol> {
        self.sink().map(|sink| sink.protocol())
    }

    /// `MirrorCastManager` start path: no backend means no cast.
    pub fn start_cast(&self, device_key: &str) -> Result<(), CastError> {
        let sink = self.sink().ok_or(CastError::NoSink)?;
        {
            let mut state = self.state.write().unwrap();
            *state = CastSessionState::Negotiating;
        }
        match sink.start(device_key) {
            Ok(()) => {
                *self.active_device.write().unwrap() = Some(device_key.to_owned());
                *self.state.write().unwrap() = CastSessionState::Streaming;
                self.stop_requested.store(false, Ordering::SeqCst);
                Ok(())
            }
            Err(error) => {
                *self.state.write().unwrap() = CastSessionState::Idle;
                Err(error)
            }
        }
    }

    pub fn stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        if let Some(sink) = self.sink() {
            let _ = sink.stop();
        }
        *self.active_device.write().unwrap() = None;
        *self.state.write().unwrap() = CastSessionState::Terminated;
    }

    pub fn current_state(&self) -> CastSessionState {
        // A backend that died on its own is no longer streaming.
        let observed = *self.state.read().unwrap();
        if observed == CastSessionState::Streaming {
            if let Some(sink) = self.sink() {
                if !sink.is_streaming() {
                    return CastSessionState::Paused;
                }
            }
        }
        observed
    }

    pub fn active_device(&self) -> Option<String> {
        self.active_device.read().unwrap().clone()
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.current_state(),
            CastSessionState::Streaming | CastSessionState::Paused
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct FakeSink {
        protocol: CastProtocol,
        streaming: AtomicBool,
        starts: AtomicUsize,
    }

    impl CastSink for FakeSink {
        fn protocol(&self) -> CastProtocol {
            self.protocol
        }
        fn start(&self, _device_key: &str) -> Result<(), CastError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.streaming.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn stop(&self) -> Result<(), CastError> {
            self.streaming.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn is_streaming(&self) -> bool {
            self.streaming.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn protocol_strings_match_apk_values() {
        for (wire, protocol) in [
            ("lyra_lan", CastProtocol::LyraLan),
            ("miplay", CastProtocol::MiPlay),
            ("airplay", CastProtocol::AirPlay),
            ("miracast", CastProtocol::Miracast),
            ("dlna", CastProtocol::Dlna),
        ] {
            assert_eq!(CastProtocol::from_str(wire), protocol);
            assert_eq!(protocol.as_str(), wire);
        }
        assert!(CastProtocol::AirPlay.is_open_standard());
        assert!(!CastProtocol::LyraLan.is_open_standard());
    }

    #[test]
    fn cast_requires_a_real_sink() {
        let session = CastSession::new();
        assert_eq!(session.start_cast("tv-1"), Err(CastError::NoSink));
        assert!(!session.is_active());
        assert_eq!(session.current_state(), CastSessionState::Idle);
    }

    #[test]
    fn sink_drives_session_state() {
        let session = CastSession::new();
        let sink = Arc::new(FakeSink {
            protocol: CastProtocol::Miracast,
            streaming: AtomicBool::new(false),
            starts: AtomicUsize::new(0),
        });
        session.set_sink(sink.clone());
        assert_eq!(session.protocol(), Some(CastProtocol::Miracast));

        session.start_cast("tv-1").unwrap();
        assert_eq!(session.current_state(), CastSessionState::Streaming);
        assert_eq!(session.active_device().as_deref(), Some("tv-1"));
        assert!(session.is_active());

        // Backend stops on its own → Paused, still considered active.
        sink.streaming.store(false, Ordering::SeqCst);
        assert_eq!(session.current_state(), CastSessionState::Paused);

        session.stop();
        assert_eq!(session.current_state(), CastSessionState::Terminated);
        assert!(!session.is_active());
        assert_eq!(sink.starts.load(Ordering::SeqCst), 1);
    }
}
