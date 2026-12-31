//! Unified Connect session manager coordinating LAN direct sockets, Relay client,
//! Ed25519/X25519 handshakes, 6-digit PIN pairing, state sync, and playback handoff.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::crypto::{EphemeralKeypair, HandshakeHello, PeerCipher};
use crate::error::{ConnectError, Result};
use crate::identity::{
    compute_account_tag, compute_room_tag, default_device_name, generate_random_pin, now_unix_ms,
    short_room_tag, DeviceIdentity, TrustedPeer, TrustedStore,
};
use crate::lan::{LanEvent, LanService};
use crate::protocol::{
    DevicePlatform, DeviceSummary, PairingMode, PeerFrame, PlaybackSnapshot, RemoteCommand,
    TransportState, WireMessage,
};
use crate::relay_client::{spawn_relay_client, RelayEvent, RelayOutbound, RelayStatus};

#[derive(Debug, Clone)]
pub struct ConnectConfig {
    pub data_dir: PathBuf,
    pub enabled: bool,
    pub device_name: String,
    pub lan_discovery: bool,
    pub listen_port: u16,
    pub relay_url: Option<String>,
    pub account_secret: Option<String>,
}

impl ConnectConfig {
    pub fn for_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            enabled: true,
            device_name: default_device_name(),
            lan_discovery: true,
            listen_port: 0,
            relay_url: None,
            account_secret: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ConnectEvent {
    DevicesUpdated(Vec<DeviceSummary>),
    RelayStatus(RelayStatus),
    /// Shown on the target device when a new peer requests pairing: user reads this PIN.
    PairingPinDisplay {
        device_id: String,
        name: String,
        platform: DevicePlatform,
        pin: String,
    },
    /// Shown on the initiating controller: user enters the 6-digit PIN from the target.
    PairingPinPrompt {
        device_id: String,
        name: String,
        platform: DevicePlatform,
    },
    PairingCompleted {
        device_id: String,
        name: String,
    },
    PairingFailed {
        device_id: String,
        reason: String,
    },
    RemoteSnapshot {
        from_device_id: String,
        snapshot: Box<PlaybackSnapshot>,
    },
    IncomingCommand {
        from_device_id: String,
        request_id: u64,
        command: RemoteCommand,
    },
    IncomingTransfer {
        from_device_id: String,
        snapshot: Box<PlaybackSnapshot>,
    },
    TransferConfirmed {
        to_device_id: String,
        transfer_epoch: u64,
        ok: bool,
        error: Option<String>,
    },
    IncomingHandoffRequest {
        from_device_id: String,
    },
    HandoffSnapshot {
        from_device_id: String,
        snapshot: Box<PlaybackSnapshot>,
    },
    HostYieldPlayback {
        transfer_epoch: u64,
    },
}

enum ControlMsg {
    UpdateAccount(Option<String>),
    UpdateConfig {
        enabled: bool,
        device_name: String,
        lan_discovery: bool,
        relay_url: Option<String>,
    },
    UpdateLocalState {
        summary: Box<DeviceSummary>,
        snapshot: Option<Box<PlaybackSnapshot>>,
    },
    ConnectPeer {
        device_id: String,
    },
    ConnectDirectAddr {
        addr: SocketAddr,
    },
    SubmitPin {
        device_id: String,
        pin: String,
    },
    CancelPairing {
        device_id: String,
    },
    UnpairPeer {
        device_id: String,
    },
    SendCommand {
        to_device_id: String,
        request_id: u64,
        command: RemoteCommand,
    },
    SendTransfer {
        to_device_id: String,
        snapshot: Box<PlaybackSnapshot>,
    },
    SendTransferAck {
        to_device_id: String,
        transfer_epoch: u64,
        ok: bool,
        error: Option<String>,
    },
    RequestHandoff {
        from_device_id: String,
    },
    SendHandoffSnapshot {
        to_device_id: String,
        snapshot: Box<PlaybackSnapshot>,
    },
    SendHandoffComplete {
        to_device_id: String,
        transfer_epoch: u64,
    },
    Shutdown,
}

#[derive(Clone)]
pub struct ConnectHandle {
    device_id: String,
    tx: mpsc::UnboundedSender<ControlMsg>,
    trusted_path: PathBuf,
}

impl std::fmt::Debug for ConnectHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectHandle")
            .field("device_id", &self.device_id)
            .finish_non_exhaustive()
    }
}

impl ConnectHandle {
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn update_account(&self, account_secret: Option<String>) {
        let _ = self.tx.send(ControlMsg::UpdateAccount(account_secret));
    }

    pub fn update_config(
        &self,
        enabled: bool,
        device_name: String,
        lan_discovery: bool,
        relay_url: Option<String>,
    ) {
        let _ = self.tx.send(ControlMsg::UpdateConfig {
            enabled,
            device_name,
            lan_discovery,
            relay_url,
        });
    }

    pub fn update_local_state(&self, summary: DeviceSummary, snapshot: Option<PlaybackSnapshot>) {
        let _ = self.tx.send(ControlMsg::UpdateLocalState {
            summary: Box::new(summary),
            snapshot: snapshot.map(Box::new),
        });
    }

    pub fn connect_peer(&self, device_id: impl Into<String>) {
        let _ = self.tx.send(ControlMsg::ConnectPeer {
            device_id: device_id.into(),
        });
    }

    pub fn connect_direct(&self, addr: SocketAddr) {
        let _ = self.tx.send(ControlMsg::ConnectDirectAddr { addr });
    }

    pub fn submit_pin(&self, device_id: impl Into<String>, pin: impl Into<String>) {
        let _ = self.tx.send(ControlMsg::SubmitPin {
            device_id: device_id.into(),
            pin: pin.into(),
        });
    }

    pub fn cancel_pairing(&self, device_id: impl Into<String>) {
        let _ = self.tx.send(ControlMsg::CancelPairing {
            device_id: device_id.into(),
        });
    }

    pub fn unpair_peer(&self, device_id: impl Into<String>) {
        let _ = self.tx.send(ControlMsg::UnpairPeer {
            device_id: device_id.into(),
        });
    }

    pub fn send_command(
        &self,
        to_device_id: impl Into<String>,
        request_id: u64,
        command: RemoteCommand,
    ) {
        let _ = self.tx.send(ControlMsg::SendCommand {
            to_device_id: to_device_id.into(),
            request_id,
            command,
        });
    }

    pub fn send_transfer(&self, to_device_id: impl Into<String>, snapshot: PlaybackSnapshot) {
        let _ = self.tx.send(ControlMsg::SendTransfer {
            to_device_id: to_device_id.into(),
            snapshot: Box::new(snapshot),
        });
    }

    pub fn send_transfer_ack(
        &self,
        to_device_id: impl Into<String>,
        transfer_epoch: u64,
        ok: bool,
        error: Option<String>,
    ) {
        let _ = self.tx.send(ControlMsg::SendTransferAck {
            to_device_id: to_device_id.into(),
            transfer_epoch,
            ok,
            error,
        });
    }

    pub fn request_handoff(&self, from_device_id: impl Into<String>) {
        let _ = self.tx.send(ControlMsg::RequestHandoff {
            from_device_id: from_device_id.into(),
        });
    }

    pub fn send_handoff_snapshot(
        &self,
        to_device_id: impl Into<String>,
        snapshot: PlaybackSnapshot,
    ) {
        let _ = self.tx.send(ControlMsg::SendHandoffSnapshot {
            to_device_id: to_device_id.into(),
            snapshot: Box::new(snapshot),
        });
    }

    pub fn send_handoff_complete(&self, to_device_id: impl Into<String>, transfer_epoch: u64) {
        let _ = self.tx.send(ControlMsg::SendHandoffComplete {
            to_device_id: to_device_id.into(),
            transfer_epoch,
        });
    }

    pub fn trusted_peers(&self) -> Vec<TrustedPeer> {
        TrustedStore::load(self.trusted_path.clone()).list()
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(ControlMsg::Shutdown);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkKind {
    Lan(u64),
    Relay,
}

enum InternalEvent {
    Lan(LanEvent),
    Relay(RelayEvent),
    LanSocketFrame {
        conn_id: u64,
        frame: PeerFrame,
    },
    LanSocketClosed {
        conn_id: u64,
    },
    LanDialed {
        device_id: Option<String>,
        conn_id: u64,
        tx: mpsc::UnboundedSender<PeerFrame>,
    },
    LanDialFailed {
        device_id: Option<String>,
        reason: String,
    },
}

struct PeerRecord {
    summary: DeviceSummary,
    lan_addr: Option<SocketAddr>,
    public_key: Option<[u8; 32]>,
}

enum SessionPhase {
    OutboundWaitingHello {
        eph: EphemeralKeypair,
        queued: Vec<WireMessage>,
    },
    OutboundWaitingPin {
        remote_name: String,
        remote_platform: DevicePlatform,
        remote_pubkey: [u8; 32],
        shared_secret: [u8; 32],
        init_nonce: [u8; 16],
        resp_nonce: [u8; 16],
        queued: Vec<WireMessage>,
    },
    OutboundWaitingAccept {
        remote_name: String,
        remote_platform: DevicePlatform,
        remote_pubkey: [u8; 32],
        shared_secret: [u8; 32],
        init_nonce: [u8; 16],
        resp_nonce: [u8; 16],
        queued: Vec<WireMessage>,
    },
    InboundWaitingPin {
        remote_name: String,
        remote_platform: DevicePlatform,
        remote_pubkey: [u8; 32],
        shared_secret: [u8; 32],
        init_nonce: [u8; 16],
        resp_nonce: [u8; 16],
        expected_pin: String,
        attempts: u8,
    },
    Active {
        cipher: PeerCipher,
    },
}

struct PeerSession {
    link: LinkKind,
    phase: SessionPhase,
}

pub struct ConnectManager;

impl ConnectManager {
    /// Spawns the Connect background tasks on the current Tokio runtime and returns
    /// `(handle, events_rx, local_port)`.
    pub async fn spawn(
        config: ConnectConfig,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<(ConnectHandle, mpsc::UnboundedReceiver<ConnectEvent>, u16)> {
        std::fs::create_dir_all(&config.data_dir)?;
        let identity =
            DeviceIdentity::load_or_create(&config.data_dir.join("connect_identity.dat"))?;
        let trusted_path = config.data_dir.join("connect_peers.dat");
        let trusted = TrustedStore::load(trusted_path.clone());

        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (int_tx, int_rx) = mpsc::unbounded_channel();

        let account_tag = config
            .account_secret
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(compute_account_tag);
        let room_tag = account_tag
            .as_ref()
            .map(compute_room_tag)
            .unwrap_or_else(|| "unauthenticated".to_string());

        let (lan_tx, mut lan_rx) = mpsc::unbounded_channel();
        let lan_service = if config.enabled && config.lan_discovery {
            Some(
                LanService::start(
                    config.listen_port,
                    identity.device_id.clone(),
                    config.device_name.clone(),
                    DevicePlatform::current(),
                    short_room_tag(&room_tag).to_string(),
                    lan_tx,
                )
                .await?,
            )
        } else {
            None
        };
        let local_port = lan_service.as_ref().map_or(0, |s| s.local_port);

        let forward_lan = int_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = lan_rx.recv().await {
                if forward_lan.send(InternalEvent::Lan(ev)).is_err() {
                    break;
                }
            }
        });

        let (relay_ev_tx, mut relay_ev_rx) = mpsc::unbounded_channel();
        let relay_out = spawn_relay_client(
            if config.enabled {
                config.relay_url.clone()
            } else {
                None
            },
            room_tag.clone(),
            identity.device_id.clone(),
            config.device_name.clone(),
            DevicePlatform::current(),
            identity.public_key,
            relay_ev_tx,
        );

        let forward_relay = int_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = relay_ev_rx.recv().await {
                if forward_relay.send(InternalEvent::Relay(ev)).is_err() {
                    break;
                }
            }
        });

        let handle = ConnectHandle {
            device_id: identity.device_id.clone(),
            tx: ctrl_tx,
            trusted_path,
        };

        let actor = Actor {
            config,
            identity,
            trusted,
            account_tag,
            room_tag,
            local_summary: DeviceSummary {
                device_id: String::new(),
                name: String::new(),
                platform: DevicePlatform::current(),
                output_summary: "Shared".into(),
                is_playing: false,
                current_track: None,
                volume: 1.0,
                bit_perfect: false,
                via_lan: true,
                via_relay: false,
                paired: true,
                same_account: true,
            },
            local_snapshot: None,
            lan_service,
            relay_out,
            next_conn_id: 1,
            lan_writers: HashMap::new(),
            lan_peer_by_conn: HashMap::new(),
            peers: HashMap::new(),
            sessions_by_peer: HashMap::new(),
            ev_tx,
            int_tx,
            wake,
        };

        tokio::spawn(actor.run(ctrl_rx, int_rx));
        Ok((handle, ev_rx, local_port))
    }
}

struct Actor {
    config: ConnectConfig,
    identity: DeviceIdentity,
    trusted: TrustedStore,
    account_tag: Option<[u8; 32]>,
    room_tag: String,
    local_summary: DeviceSummary,
    local_snapshot: Option<PlaybackSnapshot>,
    lan_service: Option<LanService>,
    relay_out: mpsc::UnboundedSender<RelayOutbound>,
    next_conn_id: u64,
    lan_writers: HashMap<u64, mpsc::UnboundedSender<PeerFrame>>,
    lan_peer_by_conn: HashMap<u64, String>,
    peers: HashMap<String, PeerRecord>,
    sessions_by_peer: HashMap<String, PeerSession>,
    ev_tx: mpsc::UnboundedSender<ConnectEvent>,
    int_tx: mpsc::UnboundedSender<InternalEvent>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Actor {
    fn emit(&self, ev: ConnectEvent) {
        let _ = self.ev_tx.send(ev);
        if let Some(wake) = &self.wake {
            wake();
        }
    }

    fn emit_devices(&self) {
        let mut list: Vec<DeviceSummary> = self
            .peers
            .values()
            .map(|p| {
                let mut s = p.summary.clone();
                s.paired = p
                    .public_key
                    .is_some_and(|pk| self.trusted.is_trusted(&s.device_id, &pk))
                    || self.trusted.get(&s.device_id).is_some();
                s
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name).then(a.device_id.cmp(&b.device_id)));
        self.emit(ConnectEvent::DevicesUpdated(list));
    }

    async fn run(
        mut self,
        mut ctrl_rx: mpsc::UnboundedReceiver<ControlMsg>,
        mut int_rx: mpsc::UnboundedReceiver<InternalEvent>,
    ) {
        self.local_summary.device_id = self.identity.device_id.clone();
        self.local_summary.name = self.config.device_name.clone();

        loop {
            tokio::select! {
                ctrl = ctrl_rx.recv() => {
                    let Some(msg) = ctrl else { break };
                    if !self.handle_control(msg) {
                        break;
                    }
                }
                ev = int_rx.recv() => {
                    let Some(ev) = ev else { break };
                    self.handle_internal(ev);
                }
            }
        }
        if let Some(mut lan) = self.lan_service.take() {
            lan.shutdown();
        }
    }

    fn handle_control(&mut self, msg: ControlMsg) -> bool {
        match msg {
            ControlMsg::Shutdown => return false,
            ControlMsg::UpdateAccount(secret) => {
                self.account_tag = secret
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(compute_account_tag);
                self.room_tag = self
                    .account_tag
                    .as_ref()
                    .map(compute_room_tag)
                    .unwrap_or_else(|| "unauthenticated".to_string());
                self.sync_transports();
            }
            ControlMsg::UpdateConfig {
                enabled,
                device_name,
                lan_discovery,
                relay_url,
            } => {
                self.config.enabled = enabled;
                self.config.device_name = device_name.clone();
                self.config.lan_discovery = lan_discovery;
                self.config.relay_url = relay_url;
                self.local_summary.name = device_name;
                self.sync_transports();
                self.broadcast_summary();
            }
            ControlMsg::UpdateLocalState { summary, snapshot } => {
                let mut summary = *summary;
                summary.device_id = self.identity.device_id.clone();
                summary.name = self.config.device_name.clone();
                summary.platform = DevicePlatform::current();
                let changed = self.local_summary != summary;
                self.local_summary = summary;
                self.local_snapshot = snapshot.map(|s| *s);
                if changed {
                    self.broadcast_summary();
                }
                if let Some(snap) = self.local_snapshot.clone() {
                    self.broadcast_wire(WireMessage::Snapshot {
                        snapshot: Box::new(snap),
                    });
                }
            }
            ControlMsg::ConnectPeer { device_id } => {
                self.ensure_session(&device_id, Vec::new());
            }
            ControlMsg::ConnectDirectAddr { addr } => {
                self.dial_lan(None, addr);
            }
            ControlMsg::SubmitPin { device_id, pin } => {
                self.handle_submit_pin(&device_id, &pin);
            }
            ControlMsg::CancelPairing { device_id } => {
                self.sessions_by_peer.remove(&device_id);
            }
            ControlMsg::UnpairPeer { device_id } => {
                let _ = self.trusted.remove(&device_id);
                self.sessions_by_peer.remove(&device_id);
                self.emit_devices();
            }
            ControlMsg::SendCommand {
                to_device_id,
                request_id,
                command,
            } => {
                self.send_wire(
                    &to_device_id,
                    WireMessage::Command {
                        request_id,
                        command,
                    },
                );
            }
            ControlMsg::SendTransfer {
                to_device_id,
                snapshot,
            } => {
                self.send_wire(&to_device_id, WireMessage::TransferHere { snapshot });
            }
            ControlMsg::SendTransferAck {
                to_device_id,
                transfer_epoch,
                ok,
                error,
            } => {
                self.send_wire(
                    &to_device_id,
                    WireMessage::TransferAck {
                        transfer_epoch,
                        ok,
                        error,
                    },
                );
            }
            ControlMsg::RequestHandoff { from_device_id } => {
                self.send_wire(&from_device_id, WireMessage::RequestHandoff);
            }
            ControlMsg::SendHandoffSnapshot {
                to_device_id,
                snapshot,
            } => {
                self.send_wire(&to_device_id, WireMessage::HandoffResponse { snapshot });
            }
            ControlMsg::SendHandoffComplete {
                to_device_id,
                transfer_epoch,
            } => {
                self.send_wire(
                    &to_device_id,
                    WireMessage::HandoffComplete { transfer_epoch },
                );
            }
        }
        true
    }

    fn sync_transports(&mut self) {
        if let Some(lan) = &mut self.lan_service {
            lan.update_registration(
                &self.identity.device_id,
                &self.config.device_name,
                DevicePlatform::current(),
                short_room_tag(&self.room_tag),
            );
        }
        let url = if self.config.enabled {
            self.config.relay_url.clone()
        } else {
            None
        };
        let _ = self.relay_out.send(RelayOutbound::Reconfigure {
            url,
            room_tag: self.room_tag.clone(),
            name: self.config.device_name.clone(),
        });
    }

    fn handle_internal(&mut self, ev: InternalEvent) {
        match ev {
            InternalEvent::Lan(LanEvent::PeerUp(peer)) => {
                let id = peer.device_id.clone();
                let entry = self.peers.entry(id.clone()).or_insert_with(|| PeerRecord {
                    summary: DeviceSummary {
                        device_id: id.clone(),
                        name: peer.name.clone(),
                        platform: peer.platform,
                        output_summary: String::new(),
                        is_playing: false,
                        current_track: None,
                        volume: 1.0,
                        bit_perfect: false,
                        via_lan: true,
                        via_relay: false,
                        paired: self.trusted.get(&id).is_some(),
                        same_account: peer.room_preview == short_room_tag(&self.room_tag),
                    },
                    lan_addr: Some(peer.addr),
                    public_key: self.trusted.get(&id).map(|p| p.public_key),
                });
                entry.lan_addr = Some(peer.addr);
                entry.summary.name = peer.name;
                entry.summary.platform = peer.platform;
                entry.summary.via_lan = true;
                entry.summary.same_account = peer.room_preview == short_room_tag(&self.room_tag);
                let trusted = entry.summary.paired;
                self.emit_devices();
                if trusted {
                    self.ensure_session(&id, Vec::new());
                }
            }
            InternalEvent::Lan(LanEvent::PeerDown { device_id }) => {
                let remove = if let Some(entry) = self.peers.get_mut(&device_id) {
                    entry.lan_addr = None;
                    entry.summary.via_lan = false;
                    !entry.summary.via_relay
                } else {
                    false
                };
                if remove {
                    self.peers.remove(&device_id);
                }
                self.emit_devices();
            }
            InternalEvent::Lan(LanEvent::InboundConnection { stream, .. }) => {
                let conn_id = self.next_conn_id;
                self.next_conn_id += 1;
                self.spawn_ws_pump(conn_id, *stream);
            }
            InternalEvent::LanDialed {
                device_id,
                conn_id,
                tx,
            } => {
                self.lan_writers.insert(conn_id, tx);
                if let Some(id) = device_id {
                    self.lan_peer_by_conn.insert(conn_id, id.clone());
                    self.start_outbound_handshake(id, LinkKind::Lan(conn_id), Vec::new());
                } else {
                    // Direct IP dial without knowing peer ID beforehand: send Hello and wait.
                    let eph = EphemeralKeypair::generate();
                    let hello = HandshakeHello::build(
                        &self.identity,
                        &self.config.device_name,
                        DevicePlatform::current(),
                        &eph,
                        self.account_tag.as_ref(),
                    );
                    let placeholder = format!("pending:{conn_id}");
                    self.sessions_by_peer.insert(
                        placeholder.clone(),
                        PeerSession {
                            link: LinkKind::Lan(conn_id),
                            phase: SessionPhase::OutboundWaitingHello {
                                eph,
                                queued: Vec::new(),
                            },
                        },
                    );
                    let _ = self.send_frame(
                        LinkKind::Lan(conn_id),
                        &self.identity.device_id,
                        PeerFrame::Hello(Box::new(hello)),
                    );
                }
            }
            InternalEvent::LanDialFailed { device_id, reason } => {
                if let Some(id) = device_id {
                    if self.peers.get(&id).is_some_and(|p| p.summary.via_relay) {
                        self.start_outbound_handshake(id, LinkKind::Relay, Vec::new());
                    } else {
                        self.emit(ConnectEvent::PairingFailed {
                            device_id: id,
                            reason,
                        });
                    }
                }
            }
            InternalEvent::LanSocketFrame { conn_id, frame } => {
                let peer_id = self
                    .lan_peer_by_conn
                    .get(&conn_id)
                    .cloned()
                    .unwrap_or_else(|| format!("pending:{conn_id}"));
                self.handle_peer_frame(LinkKind::Lan(conn_id), peer_id, frame);
            }
            InternalEvent::LanSocketClosed { conn_id } => {
                self.lan_writers.remove(&conn_id);
                if let Some(peer_id) = self.lan_peer_by_conn.remove(&conn_id) {
                    if self
                        .sessions_by_peer
                        .get(&peer_id)
                        .is_some_and(|s| s.link == LinkKind::Lan(conn_id))
                    {
                        self.sessions_by_peer.remove(&peer_id);
                    }
                }
                self.sessions_by_peer.remove(&format!("pending:{conn_id}"));
            }
            InternalEvent::Relay(RelayEvent::Status(status)) => {
                self.emit(ConnectEvent::RelayStatus(status));
            }
            InternalEvent::Relay(RelayEvent::PeerList(list)) => {
                let incoming_ids: std::collections::HashSet<String> =
                    list.iter().map(|p| p.device_id.clone()).collect();
                self.peers.retain(|id, record| {
                    if !incoming_ids.contains(id) {
                        record.summary.via_relay = false;
                    }
                    record.summary.via_lan || record.summary.via_relay
                });
                for peer in list {
                    if peer.device_id != self.identity.device_id {
                        self.upsert_relay_peer(peer);
                    }
                }
                self.emit_devices();
            }
            InternalEvent::Relay(RelayEvent::PeerJoined(peer)) => {
                if peer.device_id != self.identity.device_id {
                    let id = peer.device_id.clone();
                    self.upsert_relay_peer(peer);
                    self.emit_devices();
                    if self.trusted.get(&id).is_some() {
                        self.ensure_session(&id, Vec::new());
                    }
                }
            }
            InternalEvent::Relay(RelayEvent::PeerLeft(device_id)) => {
                let remove = if let Some(entry) = self.peers.get_mut(&device_id) {
                    entry.summary.via_relay = false;
                    !entry.summary.via_lan
                } else {
                    false
                };
                if remove {
                    self.peers.remove(&device_id);
                }
                if self
                    .sessions_by_peer
                    .get(&device_id)
                    .is_some_and(|s| s.link == LinkKind::Relay)
                {
                    self.sessions_by_peer.remove(&device_id);
                }
                self.emit_devices();
            }
            InternalEvent::Relay(RelayEvent::IncomingFrame {
                from_device_id,
                frame,
            }) => {
                self.handle_peer_frame(LinkKind::Relay, from_device_id, frame);
            }
        }
    }

    fn upsert_relay_peer(&mut self, peer: crate::protocol::RelayPeerInfo) {
        let id = peer.device_id.clone();
        let paired = self.trusted.is_trusted(&id, &peer.public_key);
        let entry = self.peers.entry(id.clone()).or_insert_with(|| PeerRecord {
            summary: DeviceSummary {
                device_id: id,
                name: peer.name.clone(),
                platform: peer.platform,
                output_summary: String::new(),
                is_playing: false,
                current_track: None,
                volume: 1.0,
                bit_perfect: false,
                via_lan: false,
                via_relay: true,
                paired,
                same_account: true,
            },
            lan_addr: None,
            public_key: Some(peer.public_key),
        });
        entry.summary.name = peer.name;
        entry.summary.platform = peer.platform;
        entry.summary.via_relay = true;
        entry.public_key = Some(peer.public_key);
        entry.summary.paired = paired;
    }

    fn spawn_ws_pump(
        &mut self,
        conn_id: u64,
        stream: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ) {
        let tx = start_ws_pump(conn_id, stream, self.int_tx.clone());
        self.lan_writers.insert(conn_id, tx);
    }

    fn dial_lan(&mut self, device_id: Option<String>, addr: SocketAddr) {
        let conn_id = self.next_conn_id;
        self.next_conn_id += 1;
        let int_tx = self.int_tx.clone();
        tokio::spawn(async move {
            let url = format!("ws://{addr}/");
            let dialed = tokio::time::timeout(
                std::time::Duration::from_millis(1500),
                tokio_tungstenite::connect_async(&url),
            )
            .await;
            match dialed {
                Ok(Ok((ws, _))) => {
                    let tx = start_ws_pump(conn_id, ws, int_tx.clone());
                    let _ = int_tx.send(InternalEvent::LanDialed {
                        device_id,
                        conn_id,
                        tx,
                    });
                }
                Ok(Err(err)) => {
                    let _ = int_tx.send(InternalEvent::LanDialFailed {
                        device_id,
                        reason: err.to_string(),
                    });
                }
                Err(_) => {
                    let _ = int_tx.send(InternalEvent::LanDialFailed {
                        device_id,
                        reason: "LAN connection timed out".into(),
                    });
                }
            }
        });
    }

    fn ensure_session(&mut self, device_id: &str, queued: Vec<WireMessage>) {
        if let Some(session) = self.sessions_by_peer.get_mut(device_id) {
            match &mut session.phase {
                SessionPhase::Active { .. } => {
                    // Already active; flush any queued messages directly.
                    for msg in queued {
                        self.send_wire(device_id, msg);
                    }
                    return;
                }
                SessionPhase::OutboundWaitingHello { queued: q, .. }
                | SessionPhase::OutboundWaitingPin { queued: q, .. }
                | SessionPhase::OutboundWaitingAccept { queued: q, .. } => {
                    q.extend(queued);
                    return;
                }
                SessionPhase::InboundWaitingPin { .. } => return,
            }
        }
        let Some(peer) = self.peers.get(device_id) else {
            return;
        };
        if let Some(addr) = peer.lan_addr {
            self.dial_lan(Some(device_id.to_string()), addr);
            if !queued.is_empty() {
                // Store queued messages if user triggers an action while dialing.
                let eph = EphemeralKeypair::generate();
                self.sessions_by_peer.insert(
                    device_id.to_string(),
                    PeerSession {
                        link: LinkKind::Relay,
                        phase: SessionPhase::OutboundWaitingHello { eph, queued },
                    },
                );
            }
            return;
        }
        if peer.summary.via_relay {
            self.start_outbound_handshake(device_id.to_string(), LinkKind::Relay, queued);
        }
    }

    fn start_outbound_handshake(
        &mut self,
        device_id: String,
        link: LinkKind,
        mut queued: Vec<WireMessage>,
    ) {
        if let Some(existing) = self.sessions_by_peer.remove(&device_id) {
            match existing.phase {
                SessionPhase::OutboundWaitingHello { queued: old, .. }
                | SessionPhase::OutboundWaitingPin { queued: old, .. }
                | SessionPhase::OutboundWaitingAccept { queued: old, .. } => {
                    let mut combined = old;
                    combined.append(&mut queued);
                    queued = combined;
                }
                SessionPhase::Active { .. } if existing.link == link => {
                    self.sessions_by_peer.insert(device_id, existing);
                    return;
                }
                _ => {}
            }
        }
        let eph = EphemeralKeypair::generate();
        let hello = HandshakeHello::build(
            &self.identity,
            &self.config.device_name,
            DevicePlatform::current(),
            &eph,
            self.account_tag.as_ref(),
        );
        self.sessions_by_peer.insert(
            device_id.clone(),
            PeerSession {
                link,
                phase: SessionPhase::OutboundWaitingHello { eph, queued },
            },
        );
        let _ = self.send_frame(link, &device_id, PeerFrame::Hello(Box::new(hello)));
    }

    fn handle_peer_frame(&mut self, link: LinkKind, peer_key: String, frame: PeerFrame) {
        match frame {
            PeerFrame::Hello(hello) => {
                if let Err(err) = hello.verify_identity() {
                    let _ = self.send_frame(
                        link,
                        &peer_key,
                        PeerFrame::PairingRejected {
                            reason: err.to_string(),
                        },
                    );
                    return;
                }
                let actual_id = hello.device_id.clone();
                if actual_id == self.identity.device_id {
                    return;
                }
                if let LinkKind::Lan(conn_id) = link {
                    self.lan_peer_by_conn.insert(conn_id, actual_id.clone());
                }

                // Check if we already had an outbound session waiting for this Hello
                // (including under a `pending:<conn_id>` key for direct IP dial).
                let existing = self
                    .sessions_by_peer
                    .remove(&actual_id)
                    .or_else(|| self.sessions_by_peer.remove(&peer_key));

                let same_account = if self.account_tag.is_some() {
                    hello.verify_same_account(self.account_tag.as_ref())
                } else {
                    true
                };

                self.upsert_peer_from_hello(link, &hello, same_account);

                match existing {
                    Some(PeerSession {
                        phase: SessionPhase::OutboundWaitingHello { eph, queued },
                        ..
                    }) => {
                        if !same_account && !self.trusted.is_trusted(&actual_id, &hello.ed25519_pub)
                        {
                            self.emit(ConnectEvent::PairingFailed {
                                device_id: actual_id,
                                reason: "Different Apple Music account".into(),
                            });
                            return;
                        }
                        let shared_secret = eph.diffie_hellman(&hello.x25519_pub);
                        let init_nonce = eph.nonce;
                        let resp_nonce = hello.nonce;
                        if self.trusted.is_trusted(&actual_id, &hello.ed25519_pub) {
                            let cipher =
                                PeerCipher::derive(&shared_secret, &init_nonce, &resp_nonce, true);
                            self.sessions_by_peer.insert(
                                actual_id.clone(),
                                PeerSession {
                                    link,
                                    phase: SessionPhase::Active { cipher },
                                },
                            );
                            self.on_session_active(&actual_id, queued);
                        } else {
                            self.sessions_by_peer.insert(
                                actual_id.clone(),
                                PeerSession {
                                    link,
                                    phase: SessionPhase::OutboundWaitingPin {
                                        remote_name: hello.name,
                                        remote_platform: hello.platform,
                                        remote_pubkey: hello.ed25519_pub,
                                        shared_secret,
                                        init_nonce,
                                        resp_nonce,
                                        queued,
                                    },
                                },
                            );
                        }
                    }
                    _ => {
                        // Inbound handshake from peer.
                        if !same_account && !self.trusted.is_trusted(&actual_id, &hello.ed25519_pub)
                        {
                            let _ = self.send_frame(
                                link,
                                &actual_id,
                                PeerFrame::PairingRejected {
                                    reason: "Different Apple Music account".into(),
                                },
                            );
                            return;
                        }
                        let eph = EphemeralKeypair::generate();
                        let our_hello = HandshakeHello::build(
                            &self.identity,
                            &self.config.device_name,
                            DevicePlatform::current(),
                            &eph,
                            self.account_tag.as_ref(),
                        );
                        let shared_secret = eph.diffie_hellman(&hello.x25519_pub);
                        let init_nonce = hello.nonce;
                        let resp_nonce = eph.nonce;
                        let _ = self.send_frame(
                            link,
                            &actual_id,
                            PeerFrame::Hello(Box::new(our_hello)),
                        );

                        if self.trusted.is_trusted(&actual_id, &hello.ed25519_pub) {
                            self.trusted.touch(&actual_id, &hello.name, hello.platform);
                            let cipher =
                                PeerCipher::derive(&shared_secret, &init_nonce, &resp_nonce, false);
                            self.sessions_by_peer.insert(
                                actual_id.clone(),
                                PeerSession {
                                    link,
                                    phase: SessionPhase::Active { cipher },
                                },
                            );
                            self.on_session_active(&actual_id, Vec::new());
                        } else {
                            let pin = generate_random_pin();
                            let _ = self.send_frame(
                                link,
                                &actual_id,
                                PeerFrame::PairingChallenge {
                                    mode: PairingMode::PinEntry,
                                },
                            );
                            self.emit(ConnectEvent::PairingPinDisplay {
                                device_id: actual_id.clone(),
                                name: hello.name.clone(),
                                platform: hello.platform,
                                pin: pin.clone(),
                            });
                            self.sessions_by_peer.insert(
                                actual_id.clone(),
                                PeerSession {
                                    link,
                                    phase: SessionPhase::InboundWaitingPin {
                                        remote_name: hello.name,
                                        remote_platform: hello.platform,
                                        remote_pubkey: hello.ed25519_pub,
                                        shared_secret,
                                        init_nonce,
                                        resp_nonce,
                                        expected_pin: pin,
                                        attempts: 0,
                                    },
                                },
                            );
                        }
                    }
                }
            }
            PeerFrame::PairingChallenge { .. } => {
                if let Some(PeerSession {
                    phase:
                        SessionPhase::OutboundWaitingPin {
                            remote_name,
                            remote_platform,
                            ..
                        },
                    ..
                }) = self.sessions_by_peer.get(&peer_key)
                {
                    self.emit(ConnectEvent::PairingPinPrompt {
                        device_id: peer_key,
                        name: remote_name.clone(),
                        platform: *remote_platform,
                    });
                }
            }
            PeerFrame::PairingConfirm { pin_or_sas } => {
                let Some(mut session) = self.sessions_by_peer.remove(&peer_key) else {
                    return;
                };
                if let SessionPhase::InboundWaitingPin {
                    remote_name,
                    remote_platform,
                    remote_pubkey,
                    shared_secret,
                    init_nonce,
                    resp_nonce,
                    expected_pin,
                    mut attempts,
                } = session.phase
                {
                    let expected_proof =
                        compute_pin_proof(&shared_secret, &expected_pin, &init_nonce, &resp_nonce);
                    if constant_time_str_eq(&expected_proof, &pin_or_sas) {
                        let _ = self.trusted.upsert(TrustedPeer {
                            device_id: peer_key.clone(),
                            name: remote_name.clone(),
                            platform: remote_platform,
                            public_key: remote_pubkey,
                            paired_at_ms: now_unix_ms(),
                            last_seen_ms: now_unix_ms(),
                        });
                        if let Some(p) = self.peers.get_mut(&peer_key) {
                            p.summary.paired = true;
                        }
                        let _ =
                            self.send_frame(session.link, &peer_key, PeerFrame::PairingAccepted);
                        let cipher =
                            PeerCipher::derive(&shared_secret, &init_nonce, &resp_nonce, false);
                        session.phase = SessionPhase::Active { cipher };
                        self.sessions_by_peer.insert(peer_key.clone(), session);
                        self.emit(ConnectEvent::PairingCompleted {
                            device_id: peer_key.clone(),
                            name: remote_name,
                        });
                        self.emit_devices();
                        self.on_session_active(&peer_key, Vec::new());
                    } else {
                        attempts = attempts.saturating_add(1);
                        if attempts >= 5 {
                            let _ = self.send_frame(
                                session.link,
                                &peer_key,
                                PeerFrame::PairingRejected {
                                    reason: "Incorrect PIN".into(),
                                },
                            );
                            self.emit(ConnectEvent::PairingFailed {
                                device_id: peer_key,
                                reason: "Too many invalid PIN attempts".into(),
                            });
                        } else {
                            let _ = self.send_frame(
                                session.link,
                                &peer_key,
                                PeerFrame::PairingRejected {
                                    reason: "Incorrect PIN".into(),
                                },
                            );
                            session.phase = SessionPhase::InboundWaitingPin {
                                remote_name,
                                remote_platform,
                                remote_pubkey,
                                shared_secret,
                                init_nonce,
                                resp_nonce,
                                expected_pin,
                                attempts,
                            };
                            self.sessions_by_peer.insert(peer_key, session);
                        }
                    }
                }
            }
            PeerFrame::PairingAccepted => {
                let Some(mut session) = self.sessions_by_peer.remove(&peer_key) else {
                    return;
                };
                if let SessionPhase::OutboundWaitingAccept {
                    remote_name,
                    remote_platform,
                    remote_pubkey,
                    shared_secret,
                    init_nonce,
                    resp_nonce,
                    queued,
                } = session.phase
                {
                    let _ = self.trusted.upsert(TrustedPeer {
                        device_id: peer_key.clone(),
                        name: remote_name.clone(),
                        platform: remote_platform,
                        public_key: remote_pubkey,
                        paired_at_ms: now_unix_ms(),
                        last_seen_ms: now_unix_ms(),
                    });
                    if let Some(p) = self.peers.get_mut(&peer_key) {
                        p.summary.paired = true;
                    }
                    let cipher = PeerCipher::derive(&shared_secret, &init_nonce, &resp_nonce, true);
                    session.phase = SessionPhase::Active { cipher };
                    self.sessions_by_peer.insert(peer_key.clone(), session);
                    self.emit(ConnectEvent::PairingCompleted {
                        device_id: peer_key.clone(),
                        name: remote_name,
                    });
                    self.emit_devices();
                    self.on_session_active(&peer_key, queued);
                }
            }
            PeerFrame::PairingRejected { reason } => {
                self.sessions_by_peer.remove(&peer_key);
                self.emit(ConnectEvent::PairingFailed {
                    device_id: peer_key,
                    reason,
                });
            }
            PeerFrame::Sealed { ciphertext } => {
                let wire = {
                    let Some(session) = self.sessions_by_peer.get_mut(&peer_key) else {
                        return;
                    };
                    let SessionPhase::Active { cipher } = &mut session.phase else {
                        return;
                    };
                    let Ok(plain) = cipher.open(&ciphertext) else {
                        tracing::warn!(%peer_key, "failed to decrypt sealed peer frame");
                        return;
                    };
                    match serde_json::from_slice::<WireMessage>(&plain) {
                        Ok(msg) => msg,
                        Err(err) => {
                            tracing::warn!(%peer_key, %err, "invalid wire message JSON");
                            return;
                        }
                    }
                };
                self.handle_wire(&peer_key, wire);
            }
        }
    }

    fn upsert_peer_from_hello(
        &mut self,
        link: LinkKind,
        hello: &HandshakeHello,
        same_account: bool,
    ) {
        let id = hello.device_id.clone();
        let paired = self.trusted.is_trusted(&id, &hello.ed25519_pub);
        let entry = self.peers.entry(id.clone()).or_insert_with(|| PeerRecord {
            summary: DeviceSummary {
                device_id: id,
                name: hello.name.clone(),
                platform: hello.platform,
                output_summary: String::new(),
                is_playing: false,
                current_track: None,
                volume: 1.0,
                bit_perfect: false,
                via_lan: matches!(link, LinkKind::Lan(_)),
                via_relay: matches!(link, LinkKind::Relay),
                paired,
                same_account,
            },
            lan_addr: None,
            public_key: Some(hello.ed25519_pub),
        });
        entry.summary.name = hello.name.clone();
        entry.summary.platform = hello.platform;
        entry.summary.same_account = same_account;
        entry.public_key = Some(hello.ed25519_pub);
        entry.summary.paired = paired;
        match link {
            LinkKind::Lan(_) => entry.summary.via_lan = true,
            LinkKind::Relay => entry.summary.via_relay = true,
        }
    }

    fn handle_submit_pin(&mut self, device_id: &str, pin: &str) {
        let Some(mut session) = self.sessions_by_peer.remove(device_id) else {
            return;
        };
        if let SessionPhase::OutboundWaitingPin {
            remote_name,
            remote_platform,
            remote_pubkey,
            shared_secret,
            init_nonce,
            resp_nonce,
            queued,
        } = session.phase
        {
            let proof = compute_pin_proof(&shared_secret, pin.trim(), &init_nonce, &resp_nonce);
            let _ = self.send_frame(
                session.link,
                device_id,
                PeerFrame::PairingConfirm { pin_or_sas: proof },
            );
            session.phase = SessionPhase::OutboundWaitingAccept {
                remote_name,
                remote_platform,
                remote_pubkey,
                shared_secret,
                init_nonce,
                resp_nonce,
                queued,
            };
            self.sessions_by_peer.insert(device_id.to_string(), session);
        } else {
            self.sessions_by_peer.insert(device_id.to_string(), session);
        }
    }

    fn on_session_active(&mut self, peer_id: &str, queued: Vec<WireMessage>) {
        self.send_wire(
            peer_id,
            WireMessage::Summary {
                summary: Box::new(self.local_summary.clone()),
            },
        );
        if let Some(snap) = &self.local_snapshot {
            if snap.transport == TransportState::Playing || !snap.queue.is_empty() {
                self.send_wire(
                    peer_id,
                    WireMessage::Snapshot {
                        snapshot: Box::new(snap.clone()),
                    },
                );
            }
        }
        for msg in queued {
            self.send_wire(peer_id, msg);
        }
    }

    fn handle_wire(&mut self, peer_id: &str, msg: WireMessage) {
        match msg {
            WireMessage::Ping { sent_at_ms } => {
                self.send_wire(peer_id, WireMessage::Pong { sent_at_ms });
            }
            WireMessage::Pong { .. } => {}
            WireMessage::Summary { summary } => {
                if let Some(record) = self.peers.get_mut(peer_id) {
                    let via_lan = record.summary.via_lan;
                    let via_relay = record.summary.via_relay;
                    let paired = record.summary.paired;
                    let same_account = record.summary.same_account;
                    record.summary = *summary;
                    record.summary.via_lan = via_lan;
                    record.summary.via_relay = via_relay;
                    record.summary.paired = paired;
                    record.summary.same_account = same_account;
                    self.emit_devices();
                }
            }
            WireMessage::Snapshot { snapshot } => {
                self.emit(ConnectEvent::RemoteSnapshot {
                    from_device_id: peer_id.to_string(),
                    snapshot,
                });
            }
            WireMessage::Command {
                request_id,
                command,
            } => {
                if matches!(command, RemoteCommand::SubscribeState) {
                    if let Some(snap) = self.local_snapshot.clone() {
                        self.send_wire(
                            peer_id,
                            WireMessage::Snapshot {
                                snapshot: Box::new(snap),
                            },
                        );
                    }
                } else {
                    self.emit(ConnectEvent::IncomingCommand {
                        from_device_id: peer_id.to_string(),
                        request_id,
                        command,
                    });
                }
            }
            WireMessage::CommandAck { .. } => {}
            WireMessage::TransferHere { snapshot } => {
                self.emit(ConnectEvent::IncomingTransfer {
                    from_device_id: peer_id.to_string(),
                    snapshot,
                });
            }
            WireMessage::TransferAck {
                transfer_epoch,
                ok,
                error,
            } => {
                self.emit(ConnectEvent::TransferConfirmed {
                    to_device_id: peer_id.to_string(),
                    transfer_epoch,
                    ok,
                    error,
                });
            }
            WireMessage::RequestHandoff => {
                self.emit(ConnectEvent::IncomingHandoffRequest {
                    from_device_id: peer_id.to_string(),
                });
            }
            WireMessage::HandoffResponse { snapshot } => {
                self.emit(ConnectEvent::HandoffSnapshot {
                    from_device_id: peer_id.to_string(),
                    snapshot,
                });
            }
            WireMessage::HandoffComplete { transfer_epoch } => {
                self.emit(ConnectEvent::HostYieldPlayback { transfer_epoch });
            }
            WireMessage::Error { message } => {
                tracing::warn!(%peer_id, %message, "remote peer error");
            }
        }
    }

    fn broadcast_summary(&mut self) {
        let ids: Vec<String> = self.sessions_by_peer.keys().cloned().collect();
        let summary = self.local_summary.clone();
        for id in ids {
            self.send_wire(
                &id,
                WireMessage::Summary {
                    summary: Box::new(summary.clone()),
                },
            );
        }
    }

    fn broadcast_wire(&mut self, msg: WireMessage) {
        let ids: Vec<String> = self.sessions_by_peer.keys().cloned().collect();
        for id in ids {
            if matches!(
                self.sessions_by_peer.get(&id).map(|s| &s.phase),
                Some(SessionPhase::Active { .. })
            ) {
                self.send_wire(&id, msg.clone());
            }
        }
    }

    fn send_wire(&mut self, peer_id: &str, msg: WireMessage) {
        let sealed = match self.sessions_by_peer.get_mut(peer_id) {
            Some(PeerSession {
                link,
                phase: SessionPhase::Active { cipher },
                ..
            }) => {
                let Ok(json) = serde_json::to_vec(&msg) else {
                    return;
                };
                match cipher.seal(&json) {
                    Ok(ciphertext) => Some((*link, PeerFrame::Sealed { ciphertext })),
                    Err(_) => None,
                }
            }
            _ => {
                self.ensure_session(peer_id, vec![msg]);
                return;
            }
        };
        if let Some((link, frame)) = sealed {
            let _ = self.send_frame(link, peer_id, frame);
        }
    }

    fn send_frame(&self, link: LinkKind, to_device_id: &str, frame: PeerFrame) -> Result<()> {
        match link {
            LinkKind::Lan(conn_id) => {
                let writer = self
                    .lan_writers
                    .get(&conn_id)
                    .ok_or(ConnectError::ChannelClosed)?;
                writer
                    .send(frame)
                    .map_err(|_| ConnectError::ChannelClosed)?;
            }
            LinkKind::Relay => {
                self.relay_out
                    .send(RelayOutbound::Forward {
                        to_device_id: to_device_id.to_string(),
                        from_device_id: self.identity.device_id.clone(),
                        frame,
                    })
                    .map_err(|_| ConnectError::ChannelClosed)?;
            }
        }
        Ok(())
    }
}

fn start_ws_pump<S>(
    conn_id: u64,
    stream: tokio_tungstenite::WebSocketStream<S>,
    int_tx: mpsc::UnboundedSender<InternalEvent>,
) -> mpsc::UnboundedSender<PeerFrame>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<PeerFrame>();
    let (mut write, mut read) = stream.split();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                out = rx.recv() => {
                    let Some(frame) = out else { break };
                    let Ok(json) = serde_json::to_string(&frame) else { continue };
                    if write.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
                }
                inc = read.next() => {
                    match inc {
                        Some(Ok(Message::Text(text))) => {
                            if let Ok(frame) = serde_json::from_str::<PeerFrame>(&text) {
                                if int_tx.send(InternalEvent::LanSocketFrame { conn_id, frame }).is_err() {
                                    break;
                                }
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => {}
                        Some(Err(_)) => break,
                    }
                }
            }
        }
        let _ = int_tx.send(InternalEvent::LanSocketClosed { conn_id });
    });
    tx
}

fn compute_pin_proof(
    shared_secret: &[u8; 32],
    pin: &str,
    init_nonce: &[u8; 16],
    resp_nonce: &[u8; 16],
) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(shared_secret).expect("hmac key");
    mac.update(b"am-connect-v1-pin\0");
    mac.update(pin.as_bytes());
    mac.update(init_nonce);
    mac.update(resp_nonce);
    let bytes = mac.finalize().into_bytes();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in &bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn constant_time_str_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use am_core::{Id, Track};

    fn dummy_track(id: &str, title: &str) -> Track {
        Track {
            id: Id::new(id),
            title: title.into(),
            artist: "Test Artist".into(),
            album: "Test Album".into(),
            album_id: None,
            artist_id: None,
            artwork: None,
            duration_ms: Some(180_000),
            disc_number: Some(1),
            track_number: Some(1),
            qualities: Vec::new(),
            has_lyrics: false,
            is_favourite: false,
            info: Default::default(),
        }
    }

    #[tokio::test]
    async fn direct_lan_pairing_command_and_transfer_end_to_end() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();

        let mut cfg_a = ConnectConfig::for_dir(dir_a.path().to_path_buf());
        cfg_a.device_name = "Laptop A".into();
        cfg_a.lan_discovery = true;
        cfg_a.account_secret = Some("apple-acct-42".into());

        let mut cfg_b = ConnectConfig::for_dir(dir_b.path().to_path_buf());
        cfg_b.device_name = "Speaker PC B".into();
        cfg_b.lan_discovery = true;
        cfg_b.account_secret = Some("apple-acct-42".into());

        let (handle_a, mut rx_a, _port_a) = ConnectManager::spawn(cfg_a, None).await.unwrap();
        let (handle_b, mut rx_b, port_b) = ConnectManager::spawn(cfg_b, None).await.unwrap();

        // Dial B directly on localhost so test does not depend on OS multicast firewall.
        handle_a.connect_direct(SocketAddr::from(([127, 0, 0, 1], port_b)));

        let mut pin_on_b = None;
        let mut prompted_on_a = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while (pin_on_b.is_none() || !prompted_on_a) && tokio::time::Instant::now() < deadline {
            tokio::select! {
                Some(ev) = rx_b.recv() => {
                    if let ConnectEvent::PairingPinDisplay { pin, .. } = ev {
                        pin_on_b = Some(pin);
                    }
                }
                Some(ev) = rx_a.recv() => {
                    if let ConnectEvent::PairingPinPrompt { .. } = ev {
                        prompted_on_a = true;
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
        let _pin = pin_on_b.expect("B should display pairing PIN");
        assert!(prompted_on_a, "A should prompt for PIN");

        // Wrong PIN is rejected.
        handle_a.submit_pin(handle_b.device_id(), "000000");
        let rejected = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(ev) = rx_a.recv().await {
                if matches!(ev, ConnectEvent::PairingFailed { .. }) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap();
        assert!(rejected);

        // Re-dial and submit the right PIN.
        handle_a.connect_direct(SocketAddr::from(([127, 0, 0, 1], port_b)));
        let mut pin2 = None;
        let mut prompt2 = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while (pin2.is_none() || !prompt2) && tokio::time::Instant::now() < deadline {
            tokio::select! {
                Some(ev) = rx_b.recv() => {
                    if let ConnectEvent::PairingPinDisplay { pin, .. } = ev {
                        pin2 = Some(pin);
                    }
                }
                Some(ev) = rx_a.recv() => {
                    if let ConnectEvent::PairingPinPrompt { .. } = ev {
                        prompt2 = true;
                    }
                }
            }
        }
        handle_a.submit_pin(handle_b.device_id(), pin2.unwrap());

        let mut paired_a = false;
        let mut paired_b = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while (!paired_a || !paired_b) && tokio::time::Instant::now() < deadline {
            tokio::select! {
                Some(ev) = rx_a.recv() => {
                    if matches!(ev, ConnectEvent::PairingCompleted { .. }) {
                        paired_a = true;
                    }
                }
                Some(ev) = rx_b.recv() => {
                    if matches!(ev, ConnectEvent::PairingCompleted { .. }) {
                        paired_b = true;
                    }
                }
            }
        }
        assert!(paired_a && paired_b);

        // Send a command and a playback transfer from A to B.
        handle_a.send_command(
            handle_b.device_id(),
            1,
            RemoteCommand::Seek {
                position_ms: 42_000,
            },
        );
        let snapshot = PlaybackSnapshot {
            revision: 7,
            transfer_epoch: 1,
            active_device_id: handle_b.device_id().to_string(),
            transport: TransportState::Playing,
            queue: vec![dummy_track("100", "Night Call")],
            queue_index: 0,
            unshuffled: None,
            shuffle: false,
            repeat: crate::protocol::RepeatMode::Off,
            queue_source: None,
            position_ms: 42_000,
            captured_at_unix_ms: now_unix_ms(),
            speed: 1.0,
            volume: 0.85,
            active_quality: None,
            bit_perfect: false,
            output_summary: "Shared".into(),
        };
        handle_a.send_transfer(handle_b.device_id(), snapshot);

        let mut got_cmd = false;
        let mut got_transfer = false;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !got_cmd || !got_transfer {
                let Some(ev) = rx_b.recv().await else {
                    break;
                };
                match ev {
                    ConnectEvent::IncomingCommand {
                        command:
                            RemoteCommand::Seek {
                                position_ms: 42_000,
                            },
                        ..
                    } => got_cmd = true,
                    ConnectEvent::IncomingTransfer { snapshot, .. }
                        if snapshot.queue[0].title == "Night Call" =>
                    {
                        got_transfer = true;
                    }
                    _ => {}
                }
            }
        })
        .await;
        assert!(
            got_cmd && got_transfer,
            "got_cmd={got_cmd} got_transfer={got_transfer}"
        );

        handle_a.shutdown();
        handle_b.shutdown();
    }
}
