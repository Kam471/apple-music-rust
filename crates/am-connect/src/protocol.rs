//! Wire protocol types for LAN, Relay, state sync, commands, and playback handoff.

use am_core::{Artwork, SourceQuality, Track};
use serde::{Deserialize, Serialize};

use crate::crypto::HandshakeHello;

/// Form factor / OS of a connected instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevicePlatform {
    Windows,
    Linux,
    MacOs,
    Android,
    TvOs,
    Unknown,
}

impl DevicePlatform {
    pub fn current() -> Self {
        match std::env::consts::OS {
            "windows" => Self::Windows,
            "linux" => Self::Linux,
            "macos" => Self::MacOs,
            "android" => Self::Android,
            "tvos" => Self::TvOs,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::Linux => "Linux",
            Self::MacOs => "macOS",
            Self::Android => "Android",
            Self::TvOs => "Apple TV",
            Self::Unknown => "Device",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportState {
    Idle,
    Playing,
    Paused,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatMode {
    Off,
    All,
    One,
}

/// Compact summary of what a device is currently playing, shown in the Connect list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackSummary {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub artwork: Option<Artwork>,
    pub duration_ms: Option<u64>,
}

impl TrackSummary {
    pub fn from_track(track: &Track) -> Self {
        Self {
            id: track.id.0.clone(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            artwork: track.artwork.clone(),
            duration_ms: track.duration_ms,
        }
    }
}

/// Live presence & status of one peer device shown in the Connect drawer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceSummary {
    pub device_id: String,
    pub name: String,
    pub platform: DevicePlatform,
    pub output_summary: String,
    pub is_playing: bool,
    pub current_track: Option<TrackSummary>,
    pub volume: f32,
    pub bit_perfect: bool,
    pub via_lan: bool,
    pub via_relay: bool,
    pub paired: bool,
    pub same_account: bool,
}

/// Full playback snapshot synchronized between host and active controllers / handoff target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybackSnapshot {
    pub revision: u64,
    pub transfer_epoch: u64,
    pub active_device_id: String,
    pub transport: TransportState,
    pub queue: Vec<Track>,
    pub queue_index: usize,
    pub unshuffled: Option<Vec<Track>>,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub queue_source: Option<String>,
    pub position_ms: u64,
    pub captured_at_unix_ms: u64,
    pub speed: f32,
    pub volume: f32,
    pub active_quality: Option<SourceQuality>,
    pub bit_perfect: bool,
    pub output_summary: String,
}

impl PlaybackSnapshot {
    /// Estimates the live playhead position compensating for elapsed wall-clock time while playing.
    pub fn interpolated_position_ms(&self, now_ms: u64) -> u64 {
        if self.transport != TransportState::Playing {
            return self.position_ms;
        }
        let elapsed = now_ms.saturating_sub(self.captured_at_unix_ms);
        let speed = if self.speed.is_finite() && self.speed > 0.0 {
            f64::from(self.speed)
        } else {
            1.0
        };
        let advance = (elapsed as f64 * speed).round() as u64;
        let est = self.position_ms.saturating_add(advance);
        if let Some(dur) = self.current_track().and_then(|t| t.duration_ms) {
            est.min(dur)
        } else {
            est
        }
    }

    pub fn current_track(&self) -> Option<&Track> {
        self.queue.get(self.queue_index)
    }
}

/// Commands issued by a remote controller to the currently playing host device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum RemoteCommand {
    Play,
    Pause,
    TogglePlay,
    Next,
    Previous,
    Seek {
        position_ms: u64,
    },
    SetVolume {
        volume: f32,
    },
    SetShuffle {
        enabled: bool,
    },
    SetRepeat {
        mode: RepeatMode,
    },
    PlayTracks {
        tracks: Vec<Track>,
        start: usize,
        queue_source: Option<String>,
    },
    Enqueue {
        tracks: Vec<Track>,
    },
    PlayNext {
        tracks: Vec<Track>,
    },
    JumpTo {
        index: usize,
    },
    RemoveQueueItem {
        index: usize,
    },
    MoveQueueItem {
        from: usize,
        to: usize,
    },
    /// Asks the target to broadcast a fresh full PlaybackSnapshot immediately.
    SubscribeState,
}

/// Encrypted application-level peer messages sent inside a `SealedFrame`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireMessage {
    Ping {
        sent_at_ms: u64,
    },
    Pong {
        sent_at_ms: u64,
    },
    Summary {
        summary: Box<DeviceSummary>,
    },
    Snapshot {
        snapshot: Box<PlaybackSnapshot>,
    },
    Command {
        request_id: u64,
        command: RemoteCommand,
    },
    CommandAck {
        request_id: u64,
        ok: bool,
        error: Option<String>,
    },
    TransferHere {
        snapshot: Box<PlaybackSnapshot>,
    },
    TransferAck {
        transfer_epoch: u64,
        ok: bool,
        error: Option<String>,
    },
    RequestHandoff,
    HandoffResponse {
        snapshot: Box<PlaybackSnapshot>,
    },
    HandoffComplete {
        transfer_epoch: u64,
    },
    Error {
        message: String,
    },
}

/// Outer handshake + pairing control messages exchanged over a direct socket or relay forward.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PeerFrame {
    Hello(Box<HandshakeHello>),
    /// Sent by responder when initiator is not yet trusted.
    /// `challenge_pin_hash` is `None` in SAS mode (both sides display 6-digit SAS code and confirm),
    /// or responder creates a random 6-digit PIN shown on responder's screen and sends a commitment.
    PairingChallenge {
        mode: PairingMode,
    },
    /// Initiator submits PIN / confirmation.
    PairingConfirm {
        pin_or_sas: String,
    },
    /// Responder confirms pairing succeeded and peer is now trusted.
    PairingAccepted,
    PairingRejected {
        reason: String,
    },
    /// Base64 ChaCha20-Poly1305 encrypted `WireMessage`.
    Sealed {
        ciphertext: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingMode {
    /// Both devices display the same 6-digit SAS code; user confirms on responder / initiator.
    SasConfirm,
    /// Target device displays a fresh 6-digit PIN; controller enters that PIN.
    PinEntry,
}

/// Outer routing protocol spoken strictly between clients and `am-connect-relay`.
/// The relay never sees Apple credentials, plaintext commands, or track lists.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RelayEnvelope {
    Register {
        room_tag: String,
        device_id: String,
        name: String,
        platform: DevicePlatform,
        public_key: [u8; 32],
    },
    Registered {
        device_id: String,
    },
    PeerList {
        peers: Vec<RelayPeerInfo>,
    },
    PeerJoined(RelayPeerInfo),
    PeerLeft {
        device_id: String,
    },
    Forward {
        to_device_id: String,
        from_device_id: String,
        frame: PeerFrame,
    },
    Ping,
    Pong,
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayPeerInfo {
    pub device_id: String,
    pub name: String,
    pub platform: DevicePlatform,
    pub public_key: [u8; 32],
}
