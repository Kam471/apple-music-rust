//! LAN discovery (mDNS `_applemusicrust._tcp.local.`) and direct WebSocket transport.

use std::collections::HashMap;
use std::net::SocketAddr;

use futures_util::{SinkExt, StreamExt};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::error::Result;
use crate::protocol::{DevicePlatform, PeerFrame};

const SERVICE_TYPE: &str = "_applemusicrust._tcp.local.";

#[derive(Debug, Clone)]
pub struct LanDiscoveredPeer {
    pub device_id: String,
    pub name: String,
    pub platform: DevicePlatform,
    pub addr: SocketAddr,
    pub room_preview: String,
}

#[derive(Debug)]
pub enum LanEvent {
    PeerUp(LanDiscoveredPeer),
    PeerDown {
        device_id: String,
    },
    InboundConnection {
        remote_addr: SocketAddr,
        stream: Box<WebSocketStream<TcpStream>>,
    },
}

pub struct LanService {
    daemon: Option<ServiceDaemon>,
    fullname: Option<String>,
    pub local_port: u16,
}

impl LanService {
    /// Starts the local WebSocket listener and registers mDNS discovery (best-effort if mDNS fails).
    pub async fn start(
        bind_port: u16,
        device_id: String,
        device_name: String,
        platform: DevicePlatform,
        room_preview: String,
        events: mpsc::UnboundedSender<LanEvent>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", bind_port)).await?;
        let local_port = listener.local_addr()?.port();

        let accept_events = events.clone();
        tokio::spawn(async move {
            while let Ok((tcp, remote_addr)) = listener.accept().await {
                let tx = accept_events.clone();
                tokio::spawn(async move {
                    match tokio_tungstenite::accept_async(tcp).await {
                        Ok(ws) => {
                            let _ = tx.send(LanEvent::InboundConnection {
                                remote_addr,
                                stream: Box::new(ws),
                            });
                        }
                        Err(err) => {
                            tracing::debug!(%remote_addr, %err, "LAN websocket handshake failed");
                        }
                    }
                });
            }
        });

        let (daemon, fullname) = start_mdns(
            local_port,
            &device_id,
            &device_name,
            platform,
            &room_preview,
            events,
        );

        Ok(Self {
            daemon,
            fullname,
            local_port,
        })
    }

    pub fn update_registration(
        &mut self,
        device_id: &str,
        device_name: &str,
        platform: DevicePlatform,
        room_preview: &str,
    ) {
        let Some(daemon) = &self.daemon else {
            return;
        };
        if let Some(old) = self.fullname.take() {
            let _ = daemon.unregister(&old);
        }
        if let Some(fullname) = register_service(
            daemon,
            self.local_port,
            device_id,
            device_name,
            platform,
            room_preview,
        ) {
            self.fullname = Some(fullname);
        }
    }

    pub fn shutdown(&mut self) {
        if let (Some(daemon), Some(fullname)) = (self.daemon.take(), self.fullname.take()) {
            let _ = daemon.unregister(&fullname);
            let _ = daemon.shutdown();
        } else if let Some(daemon) = self.daemon.take() {
            let _ = daemon.shutdown();
        }
    }
}

impl Drop for LanService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn start_mdns(
    port: u16,
    device_id: &str,
    device_name: &str,
    platform: DevicePlatform,
    room_preview: &str,
    events: mpsc::UnboundedSender<LanEvent>,
) -> (Option<ServiceDaemon>, Option<String>) {
    let daemon = match ServiceDaemon::new() {
        Ok(d) => d,
        Err(err) => {
            tracing::warn!(%err, "mDNS daemon unavailable; LAN auto-discovery disabled");
            return (None, None);
        }
    };
    let fullname = register_service(
        &daemon,
        port,
        device_id,
        device_name,
        platform,
        room_preview,
    );
    let receiver = match daemon.browse(SERVICE_TYPE) {
        Ok(rx) => rx,
        Err(err) => {
            tracing::warn!(%err, "mDNS browse failed");
            return (Some(daemon), fullname);
        }
    };
    let own_id = device_id.to_string();
    std::thread::Builder::new()
        .name("am-connect-mdns".into())
        .spawn(move || {
            let mut by_fullname: HashMap<String, String> = HashMap::new();
            while let Ok(ev) = receiver.recv() {
                match ev {
                    ServiceEvent::ServiceResolved(info) => {
                        let Some(id) = info.get_property_val_str("id").map(str::to_string) else {
                            continue;
                        };
                        if id == own_id {
                            continue;
                        }
                        let Some(ip) = info
                            .get_addresses_v4()
                            .into_iter()
                            .next()
                            .map(|ip| std::net::IpAddr::V4(*ip))
                            .or_else(|| info.get_addresses().iter().next().copied())
                        else {
                            continue;
                        };
                        let name = info
                            .get_property_val_str("name")
                            .unwrap_or("Apple Music Device")
                            .to_string();
                        let platform = parse_platform(info.get_property_val_str("plat"));
                        let room_preview = info
                            .get_property_val_str("acct")
                            .unwrap_or_default()
                            .to_string();
                        let addr = SocketAddr::new(ip, info.get_port());
                        by_fullname.insert(info.get_fullname().to_string(), id.clone());
                        if events
                            .send(LanEvent::PeerUp(LanDiscoveredPeer {
                                device_id: id,
                                name,
                                platform,
                                addr,
                                room_preview,
                            }))
                            .is_err()
                        {
                            break;
                        }
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        if let Some(id) = by_fullname.remove(&fullname) {
                            if events.send(LanEvent::PeerDown { device_id: id }).is_err() {
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            }
        })
        .ok();

    (Some(daemon), fullname)
}

fn register_service(
    daemon: &ServiceDaemon,
    port: u16,
    device_id: &str,
    device_name: &str,
    platform: DevicePlatform,
    room_preview: &str,
) -> Option<String> {
    let instance_name = format!("am-{}", &device_id[..device_id.len().min(8)]);
    let host_label = format!("{instance_name}.local.");
    let plat = match platform {
        DevicePlatform::Windows => "windows",
        DevicePlatform::Linux => "linux",
        DevicePlatform::MacOs => "macos",
        DevicePlatform::Android => "android",
        DevicePlatform::TvOs => "tvos",
        DevicePlatform::Unknown => "unknown",
    };
    let props = [
        ("id", device_id),
        ("name", device_name),
        ("plat", plat),
        ("acct", room_preview),
        ("ver", "1"),
    ];
    let info = ServiceInfo::new(
        SERVICE_TYPE,
        &instance_name,
        &host_label,
        "",
        port,
        &props[..],
    )
    .ok()?
    .enable_addr_auto();
    let fullname = info.get_fullname().to_string();
    if let Err(err) = daemon.register(info) {
        tracing::warn!(%err, "failed to register mDNS service");
        return None;
    }
    Some(fullname)
}

fn parse_platform(raw: Option<&str>) -> DevicePlatform {
    match raw {
        Some("windows") => DevicePlatform::Windows,
        Some("linux") => DevicePlatform::Linux,
        Some("macos") => DevicePlatform::MacOs,
        Some("android") => DevicePlatform::Android,
        Some("tvos") => DevicePlatform::TvOs,
        _ => DevicePlatform::Unknown,
    }
}

pub async fn send_frame<S>(sink: &mut S, frame: &PeerFrame) -> Result<()>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let json = serde_json::to_string(frame)?;
    sink.send(Message::Text(json.into())).await?;
    Ok(())
}

pub async fn recv_frame<S>(stream: &mut S) -> Option<PeerFrame>
where
    S: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    while let Some(msg) = stream.next().await {
        match msg {
            Ok(Message::Text(text)) => {
                if let Ok(frame) = serde_json::from_str::<PeerFrame>(&text) {
                    return Some(frame);
                }
            }
            Ok(Message::Close(_)) => return None,
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
    None
}
