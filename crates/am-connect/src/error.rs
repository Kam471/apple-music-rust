//! Errors for Apple Music Connect.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConnectError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("websocket: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("url: {0}")]
    Url(#[from] url::ParseError),
    #[error("cryptography: {0}")]
    Crypto(String),
    #[error("account verification failed")]
    AccountMismatch,
    #[error("pairing required with device {0}")]
    PairingRequired(String),
    #[error("pairing rejected or invalid PIN")]
    PairingRejected,
    #[error("device `{0}` not found")]
    PeerNotFound(String),
    #[error("device `{0}` is offline")]
    PeerOffline(String),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("channel closed")]
    ChannelClosed,
}

pub type Result<T> = std::result::Result<T, ConnectError>;
