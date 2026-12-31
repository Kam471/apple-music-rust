//! Lightweight zero-knowledge WebSocket room relay for `am-connect`.
//!
//! Devices register under an opaque `room_tag` (truncated hash of the user's account tag)
//! and route end-to-end encrypted `PeerFrame`s between each other. The relay never sees
//! Apple credentials, track lists, or plaintext commands.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use am_connect::{RelayEnvelope, RelayPeerInfo};
use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, RwLock};
use tokio_tungstenite::tungstenite::Message;
use tracing_subscriber::EnvFilter;

const MAX_PEERS_PER_ROOM: usize = 32;
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone)]
struct ClientSlot {
    info: RelayPeerInfo,
    tx: mpsc::UnboundedSender<RelayEnvelope>,
}

type Rooms = Arc<RwLock<HashMap<String, HashMap<String, ClientSlot>>>>;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let bind = parse_bind_addr();
    let (addr, _task) = start_relay(&bind).await?;
    tracing::info!(%addr, "am-connect-relay listening");

    tokio::signal::ctrl_c().await?;
    tracing::info!("shutting down relay");
    Ok(())
}

fn parse_bind_addr() -> String {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--listen" || a == "-l") {
        if let Some(addr) = args.get(pos + 1) {
            return addr.clone();
        }
    }
    std::env::var("AM_RELAY_LISTEN").unwrap_or_else(|_| "0.0.0.0:8787".to_string())
}

pub async fn start_relay(
    bind_addr: &str,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>), std::io::Error> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    let rooms: Rooms = Arc::new(RwLock::new(HashMap::new()));

    let task = tokio::spawn(async move {
        while let Ok((stream, remote_addr)) = listener.accept().await {
            let rooms = rooms.clone();
            tokio::spawn(async move {
                if let Err(err) = handle_connection(stream, remote_addr, rooms).await {
                    tracing::debug!(%remote_addr, %err, "relay client disconnected");
                }
            });
        }
    });

    Ok((local_addr, task))
}

async fn handle_connection(
    stream: TcpStream,
    remote_addr: SocketAddr,
    rooms: Rooms,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let ws = tokio_tungstenite::accept_async(stream).await?;
    let (mut write, mut read) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<RelayEnvelope>();

    let writer = tokio::spawn(async move {
        while let Some(env) = out_rx.recv().await {
            let Ok(json) = serde_json::to_string(&env) else {
                continue;
            };
            if write.send(Message::Text(json.into())).await.is_err() {
                break;
            }
        }
    });

    let mut registered: Option<(String, String)> = None;

    while let Some(msg) = read.next().await {
        let msg = match msg {
            Ok(m) => m,
            Err(_) => break,
        };
        let text = match msg {
            Message::Text(t) => t,
            Message::Close(_) => break,
            _ => continue,
        };
        if text.len() > MAX_MESSAGE_BYTES {
            let _ = out_tx.send(RelayEnvelope::Error {
                message: "message exceeds size limit".into(),
            });
            continue;
        }
        let Ok(env) = serde_json::from_str::<RelayEnvelope>(&text) else {
            continue;
        };
        match env {
            RelayEnvelope::Register {
                room_tag,
                device_id,
                name,
                platform,
                public_key,
            } => {
                if room_tag.trim().is_empty() || device_id.trim().is_empty() {
                    let _ = out_tx.send(RelayEnvelope::Error {
                        message: "missing room_tag or device_id".into(),
                    });
                    continue;
                }
                if let Some((old_room, old_id)) = registered.take() {
                    remove_client(&rooms, &old_room, &old_id).await;
                }

                let info = RelayPeerInfo {
                    device_id: device_id.clone(),
                    name,
                    platform,
                    public_key,
                };
                let existing_peers = {
                    let mut guard = rooms.write().await;
                    let room = guard.entry(room_tag.clone()).or_default();
                    if !room.contains_key(&device_id) && room.len() >= MAX_PEERS_PER_ROOM {
                        let _ = out_tx.send(RelayEnvelope::Error {
                            message: "room peer limit reached".into(),
                        });
                        continue;
                    }
                    for slot in room.values() {
                        if slot.info.device_id != device_id {
                            let _ = slot.tx.send(RelayEnvelope::PeerJoined(info.clone()));
                        }
                    }
                    room.insert(
                        device_id.clone(),
                        ClientSlot {
                            info: info.clone(),
                            tx: out_tx.clone(),
                        },
                    );
                    room.values()
                        .filter(|slot| slot.info.device_id != device_id)
                        .map(|slot| slot.info.clone())
                        .collect::<Vec<_>>()
                };

                registered = Some((room_tag, device_id.clone()));
                let _ = out_tx.send(RelayEnvelope::Registered { device_id });
                let _ = out_tx.send(RelayEnvelope::PeerList {
                    peers: existing_peers,
                });
                tracing::debug!(%remote_addr, "registered relay client");
            }
            RelayEnvelope::Forward {
                to_device_id,
                frame,
                ..
            } => {
                let Some((room_tag, from_device_id)) = &registered else {
                    let _ = out_tx.send(RelayEnvelope::Error {
                        message: "must register first".into(),
                    });
                    continue;
                };
                let target_tx = {
                    let guard = rooms.read().await;
                    guard
                        .get(room_tag)
                        .and_then(|room| room.get(&to_device_id))
                        .map(|slot| slot.tx.clone())
                };
                if let Some(tx) = target_tx {
                    let _ = tx.send(RelayEnvelope::Forward {
                        to_device_id,
                        from_device_id: from_device_id.clone(),
                        frame,
                    });
                }
            }
            RelayEnvelope::Ping => {
                let _ = out_tx.send(RelayEnvelope::Pong);
            }
            _ => {}
        }
    }

    if let Some((room_tag, device_id)) = registered {
        remove_client(&rooms, &room_tag, &device_id).await;
    }
    writer.abort();
    Ok(())
}

async fn remove_client(rooms: &Rooms, room_tag: &str, device_id: &str) {
    let mut guard = rooms.write().await;
    if let Some(room) = guard.get_mut(room_tag) {
        room.remove(device_id);
        for slot in room.values() {
            let _ = slot.tx.send(RelayEnvelope::PeerLeft {
                device_id: device_id.to_string(),
            });
        }
        if room.is_empty() {
            guard.remove(room_tag);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use am_connect::{ConnectConfig, ConnectEvent, ConnectManager, RemoteCommand};

    #[tokio::test]
    async fn relay_routes_encrypted_pairing_and_commands() {
        let (addr, relay_task) = start_relay("127.0.0.1:0").await.unwrap();
        let relay_url = format!("ws://{addr}/");

        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();

        let mut cfg_a = ConnectConfig::for_dir(dir_a.path().to_path_buf());
        cfg_a.device_name = "Phone A".into();
        cfg_a.lan_discovery = false;
        cfg_a.relay_url = Some(relay_url.clone());
        cfg_a.account_secret = Some("shared-apple-id".into());

        let mut cfg_b = ConnectConfig::for_dir(dir_b.path().to_path_buf());
        cfg_b.device_name = "Desktop B".into();
        cfg_b.lan_discovery = false;
        cfg_b.relay_url = Some(relay_url);
        cfg_b.account_secret = Some("shared-apple-id".into());

        let (handle_a, mut rx_a, _) = ConnectManager::spawn(cfg_a, None).await.unwrap();
        let (handle_b, mut rx_b, _) = ConnectManager::spawn(cfg_b, None).await.unwrap();

        // Wait until A sees B via Relay.
        let saw_b = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(ev) = rx_a.recv().await {
                if let ConnectEvent::DevicesUpdated(list) = ev {
                    if list
                        .iter()
                        .any(|d| d.device_id == handle_b.device_id() && d.via_relay)
                    {
                        return true;
                    }
                }
            }
            false
        })
        .await
        .unwrap();
        assert!(saw_b);

        handle_a.connect_peer(handle_b.device_id());

        let mut pin = None;
        let mut prompted = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while (pin.is_none() || !prompted) && tokio::time::Instant::now() < deadline {
            tokio::select! {
                Some(ev) = rx_b.recv() => {
                    if let ConnectEvent::PairingPinDisplay { pin: p, .. } = ev {
                        pin = Some(p);
                    }
                }
                Some(ev) = rx_a.recv() => {
                    if let ConnectEvent::PairingPinPrompt { .. } = ev {
                        prompted = true;
                    }
                }
            }
        }
        handle_a.submit_pin(handle_b.device_id(), pin.unwrap());

        let mut paired = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !paired && tokio::time::Instant::now() < deadline {
            if let Some(ConnectEvent::PairingCompleted { .. }) = rx_a.recv().await {
                paired = true;
            }
        }
        assert!(paired);

        handle_a.send_command(handle_b.device_id(), 9, RemoteCommand::TogglePlay);
        let got_cmd = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(ev) = rx_b.recv().await {
                if matches!(
                    ev,
                    ConnectEvent::IncomingCommand {
                        command: RemoteCommand::TogglePlay,
                        ..
                    }
                ) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap();
        assert!(got_cmd);

        handle_a.shutdown();
        handle_b.shutdown();
        relay_task.abort();
    }
}
