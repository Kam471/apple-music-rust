//! Spotify Connect-style remote playback control and seamless handoff for `apple-music-rust`.
//!
//! Devices on the same LAN discover each other via mDNS (`_applemusicrust._tcp.local.`) and
//! talk over direct WebSockets; devices across the internet connect through a lightweight
//! self-hostable `am-connect-relay`. All control messages and playback snapshots are
//! end-to-end encrypted (X25519 + ChaCha20-Poly1305) and authenticated with per-device
//! Ed25519 identities, account verification, and 6-digit PIN pairing.

pub mod crypto;
pub mod error;
pub mod identity;
pub mod lan;
pub mod manager;
pub mod protocol;
pub mod relay_client;

pub use error::{ConnectError, Result};
pub use identity::{compute_account_tag, compute_room_tag, default_device_name, TrustedPeer};
pub use manager::{ConnectConfig, ConnectEvent, ConnectHandle, ConnectManager};
pub use protocol::{
    DevicePlatform, DeviceSummary, PairingMode, PlaybackSnapshot, RelayEnvelope, RelayPeerInfo,
    RemoteCommand, RepeatMode, TrackSummary, TransportState,
};
pub use relay_client::RelayStatus;
