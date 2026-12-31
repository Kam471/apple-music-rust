//! Reconnecting WebSocket client for the self-hostable `am-connect-relay` server.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::protocol::{DevicePlatform, PeerFrame, RelayEnvelope, RelayPeerInfo};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayStatus {
    Disabled,
    Connecting,
    Connected,
    Error(String),
}

#[derive(Debug)]
pub enum RelayEvent {
    Status(RelayStatus),
    PeerList(Vec<RelayPeerInfo>),
    PeerJoined(RelayPeerInfo),
    PeerLeft(String),
    IncomingFrame {
        from_device_id: String,
        frame: PeerFrame,
    },
}

#[derive(Debug)]
pub enum RelayOutbound {
    Forward {
        to_device_id: String,
        from_device_id: String,
        frame: PeerFrame,
    },
    Reconfigure {
        url: Option<String>,
        room_tag: String,
        name: String,
    },
}

pub fn spawn_relay_client(
    initial_url: Option<String>,
    room_tag: String,
    device_id: String,
    name: String,
    platform: DevicePlatform,
    public_key: [u8; 32],
    events: mpsc::UnboundedSender<RelayEvent>,
) -> mpsc::UnboundedSender<RelayOutbound> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut current_url = initial_url;
        let mut current_room = room_tag;
        let mut current_name = name;
        let mut backoff = Duration::from_secs(1);

        loop {
            let Some(url_str) = current_url.clone().filter(|s| !s.trim().is_empty()) else {
                let _ = events.send(RelayEvent::Status(RelayStatus::Disabled));
                match rx.recv().await {
                    Some(RelayOutbound::Reconfigure {
                        url,
                        room_tag,
                        name,
                    }) => {
                        current_url = url;
                        current_room = room_tag;
                        current_name = name;
                        backoff = Duration::from_secs(1);
                        continue;
                    }
                    Some(_) => continue,
                    None => break,
                }
            };

            let _ = events.send(RelayEvent::Status(RelayStatus::Connecting));
            match tokio_tungstenite::connect_async(&url_str).await {
                Ok((ws, _)) => {
                    backoff = Duration::from_secs(1);
                    let (mut write, mut read) = ws.split();
                    let reg = RelayEnvelope::Register {
                        room_tag: current_room.clone(),
                        device_id: device_id.clone(),
                        name: current_name.clone(),
                        platform,
                        public_key,
                    };
                    if let Ok(json) = serde_json::to_string(&reg) {
                        if write.send(Message::Text(json.into())).await.is_err() {
                            continue;
                        }
                    }
                    let _ = events.send(RelayEvent::Status(RelayStatus::Connected));

                    let mut ping_interval = tokio::time::interval(Duration::from_secs(25));
                    ping_interval.tick().await;

                    let mut need_reconnect = true;
                    loop {
                        tokio::select! {
                            _ = ping_interval.tick() => {
                                if let Ok(json) = serde_json::to_string(&RelayEnvelope::Ping) {
                                    if write.send(Message::Text(json.into())).await.is_err() {
                                        break;
                                    }
                                }
                            }
                            out = rx.recv() => {
                                match out {
                                    Some(RelayOutbound::Forward { to_device_id, from_device_id, frame }) => {
                                        let env = RelayEnvelope::Forward { to_device_id, from_device_id, frame };
                                        if let Ok(json) = serde_json::to_string(&env) {
                                            if write.send(Message::Text(json.into())).await.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                    Some(RelayOutbound::Reconfigure { url, room_tag, name }) => {
                                        current_url = url;
                                        current_room = room_tag;
                                        current_name = name;
                                        break;
                                    }
                                    None => {
                                        need_reconnect = false;
                                        break;
                                    }
                                }
                            }
                            msg = read.next() => {
                                match msg {
                                    Some(Ok(Message::Text(text))) => {
                                        if let Ok(env) = serde_json::from_str::<RelayEnvelope>(&text) {
                                            match env {
                                                RelayEnvelope::PeerList { peers } => {
                                                    let _ = events.send(RelayEvent::PeerList(peers));
                                                }
                                                RelayEnvelope::PeerJoined(peer) => {
                                                    let _ = events.send(RelayEvent::PeerJoined(peer));
                                                }
                                                RelayEnvelope::PeerLeft { device_id } => {
                                                    let _ = events.send(RelayEvent::PeerLeft(device_id));
                                                }
                                                RelayEnvelope::Forward { from_device_id, frame, .. } => {
                                                    let _ = events.send(RelayEvent::IncomingFrame { from_device_id, frame });
                                                }
                                                RelayEnvelope::Error { message } => {
                                                    let _ = events.send(RelayEvent::Status(RelayStatus::Error(message)));
                                                }
                                                RelayEnvelope::Registered { .. }
                                                | RelayEnvelope::Pong
                                                | RelayEnvelope::Ping
                                                | RelayEnvelope::Register { .. } => {}
                                            }
                                        }
                                    }
                                    Some(Ok(Message::Close(_))) | None => {
                                        break;
                                    }
                                    Some(Ok(_)) => {}
                                    Some(Err(err)) => {
                                        let _ = events.send(RelayEvent::Status(RelayStatus::Error(err.to_string())));
                                        break;
                                    }
                                }
                            }
                        }
                    }

                    if !need_reconnect {
                        break;
                    }
                }
                Err(err) => {
                    let _ = events.send(RelayEvent::Status(RelayStatus::Error(err.to_string())));
                }
            }

            // Wait for backoff or immediate reconfigure.
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                }
                out = rx.recv() => {
                    match out {
                        Some(RelayOutbound::Reconfigure { url, room_tag, name }) => {
                            current_url = url;
                            current_room = room_tag;
                            current_name = name;
                            backoff = Duration::from_secs(1);
                        }
                        Some(_) => {}
                        None => break,
                    }
                }
            }
        }
    });
    tx
}
