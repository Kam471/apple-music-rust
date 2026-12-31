//! Spotify Connect-style multi-device remote control and playback handoff for `am-ui`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use am_audio::Transport;
use am_connect::identity::now_unix_ms;
use am_connect::{
    ConnectConfig, ConnectEvent, ConnectHandle, ConnectManager, DevicePlatform, DeviceSummary,
    PlaybackSnapshot, RelayStatus, RemoteCommand, RepeatMode, TrackSummary, TransportState,
    TrustedPeer,
};
use rust_glass::icon::Icon;
use tokio::sync::mpsc;

use crate::lang::{fill, tr};
use crate::{App, Message, Repeat, Task};

#[derive(Debug, Clone)]
pub enum ConnectAction {
    /// Clicked a peer device in the Connect drawer.
    /// If idle, transfers playback there (and enters Remote Controller Mode).
    /// If already playing, attaches as Remote Controller.
    SelectDevice(String),
    /// Explicitly transfers current playback to `device_id`.
    TransferTo(String),
    /// Explicitly attaches as Remote Controller without moving audio.
    ControlDevice(String),
    /// Pulls playback from the active remote device back onto this device.
    PullPlaybackHere,
    /// Leaves Remote Controller Mode without stopping playback on the remote device.
    DisconnectRemote,
    /// Submits the 6-digit pairing PIN typed by the user.
    SubmitPin,
    PinInputChanged(String),
    CancelPairing,
    DismissPinDisplay,
    Unpair(String),
    SetEnabled(bool),
    SetDeviceName(String),
    SetLanDiscovery(bool),
    SetRelayUrl(String),
    /// Internal task message carrying the spawned Connect manager.
    Started {
        handle: ConnectHandle,
        events: Arc<parking_lot::Mutex<Option<mpsc::UnboundedReceiver<ConnectEvent>>>>,
    },
    StartFailed(String),
}

#[derive(Debug, Clone)]
pub struct PinDisplay {
    pub name: String,
    pub pin: String,
}

#[derive(Debug, Clone)]
pub struct PinPrompt {
    pub device_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingPeerAction {
    Transfer,
    Control,
}

pub(crate) struct ConnectState {
    pub starting: bool,
    pub start_error: Option<String>,
    pub handle: Option<ConnectHandle>,
    pub events: Option<mpsc::UnboundedReceiver<ConnectEvent>>,
    pub devices: Vec<DeviceSummary>,
    pub relay_status: RelayStatus,
    pub active_remote: Option<String>,
    pub remote_snapshot: Option<PlaybackSnapshot>,
    pub pin_display: Option<PinDisplay>,
    pub pin_prompt: Option<PinPrompt>,
    pub pin_input: String,
    pub pin_error: Option<String>,
    pub pending_actions: HashMap<String, PendingPeerAction>,
    pub pending_transfer_to: Option<String>,
    pub pending_handoff_from: Option<String>,
    pub local_revision: u64,
    pub transfer_epoch: u64,
    pub next_request_id: u64,
    pub last_broadcast: Option<Instant>,
    pub last_summary_key: Option<(String, bool, String, u32)>,
    pub last_account_secret: Option<String>,
    pub last_synced_remote_track: Option<String>,
    pub waker: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for ConnectState {
    fn default() -> Self {
        Self {
            starting: false,
            start_error: None,
            handle: None,
            events: None,
            devices: Vec::new(),
            relay_status: RelayStatus::Disabled,
            active_remote: None,
            remote_snapshot: None,
            pin_display: None,
            pin_prompt: None,
            pin_input: String::new(),
            pin_error: None,
            pending_actions: HashMap::new(),
            pending_transfer_to: None,
            pending_handoff_from: None,
            local_revision: 1,
            transfer_epoch: 1,
            next_request_id: 1,
            last_broadcast: None,
            last_summary_key: None,
            last_account_secret: None,
            last_synced_remote_track: None,
            waker: None,
        }
    }
}

impl ConnectState {
    pub fn local_device_name(&self, cfg: &am_config::ConnectConfig) -> String {
        cfg.device_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(am_connect::default_device_name)
    }

    pub fn trusted_peers(&self) -> Vec<TrustedPeer> {
        self.handle
            .as_ref()
            .map(ConnectHandle::trusted_peers)
            .unwrap_or_default()
    }

    pub fn active_remote_device(&self) -> Option<&DeviceSummary> {
        let id = self.active_remote.as_deref()?;
        self.devices.iter().find(|d| d.device_id == id)
    }

    pub(crate) fn ui_fingerprint(
        &self,
    ) -> (usize, Option<String>, bool, bool, Option<String>, bool) {
        (
            self.devices.len(),
            self.active_remote.clone(),
            self.pin_display.is_some(),
            self.pin_prompt.is_some(),
            self.pin_error.clone(),
            matches!(self.relay_status, RelayStatus::Connected),
        )
    }
}

pub(crate) fn account_secret_from_session(
    session: Option<&am_applemusic::Session>,
) -> Option<String> {
    let session = session?;
    if let Some(store) = &session.store {
        if !store.dsid.trim().is_empty() {
            return Some(format!("dsid:{}", store.dsid.trim()));
        }
    }
    if !session.user_token.trim().is_empty() {
        return Some(format!("mut:{}", session.user_token.trim()));
    }
    None
}

fn to_transport_state(transport: Transport) -> TransportState {
    match transport {
        Transport::Idle => TransportState::Idle,
        Transport::Playing => TransportState::Playing,
        Transport::Paused => TransportState::Paused,
        Transport::Ended => TransportState::Ended,
    }
}

fn from_transport_state(transport: TransportState) -> Transport {
    match transport {
        TransportState::Idle => Transport::Idle,
        TransportState::Playing => Transport::Playing,
        TransportState::Paused => Transport::Paused,
        TransportState::Ended => Transport::Ended,
    }
}

fn to_repeat_mode(repeat: Repeat) -> RepeatMode {
    match repeat {
        Repeat::Off => RepeatMode::Off,
        Repeat::All => RepeatMode::All,
        Repeat::One => RepeatMode::One,
    }
}

fn from_repeat_mode(repeat: RepeatMode) -> Repeat {
    match repeat {
        RepeatMode::Off => Repeat::Off,
        RepeatMode::All => Repeat::All,
        RepeatMode::One => Repeat::One,
    }
}

impl App {
    pub(crate) fn is_remote_controlling(&self) -> bool {
        self.connect.active_remote.is_some()
    }

    pub(crate) fn ensure_connect_started(&mut self) -> Task<Message> {
        if self.connect.handle.is_some() || self.connect.starting {
            return Task::none();
        }
        let cfg = self.services.config.lock().connect.clone();
        if !cfg.enabled {
            return Task::none();
        }
        self.connect.starting = true;
        let data_dir = self.services.paths.data_dir.clone();
        let device_name = self.connect.local_device_name(&cfg);
        let account_secret = account_secret_from_session(self.services.session.load().as_ref());
        self.connect.last_account_secret = account_secret.clone();
        let waker = self.connect.waker.clone();

        let connect_cfg = ConnectConfig {
            data_dir,
            enabled: cfg.enabled,
            device_name,
            lan_discovery: cfg.lan_discovery,
            listen_port: cfg.port,
            relay_url: cfg.relay_url,
            account_secret,
        };

        Task::perform(
            async move {
                ConnectManager::spawn(connect_cfg, waker)
                    .await
                    .map_err(|e| e.to_string())
            },
            |result| match result {
                Ok((handle, rx, _port)) => Message::Connect(ConnectAction::Started {
                    handle,
                    events: Arc::new(parking_lot::Mutex::new(Some(rx))),
                }),
                Err(err) => Message::Connect(ConnectAction::StartFailed(err)),
            },
        )
    }

    pub(crate) fn sync_connect_account(&mut self) {
        let secret = account_secret_from_session(self.services.session.load().as_ref());
        if secret == self.connect.last_account_secret {
            return;
        }
        self.connect.last_account_secret = secret.clone();
        if let Some(handle) = &self.connect.handle {
            handle.update_account(secret);
        }
    }

    pub(crate) fn sync_connect_config(&mut self) {
        let cfg = self.services.config.lock().connect.clone();
        let name = self.connect.local_device_name(&cfg);
        if let Some(handle) = &self.connect.handle {
            handle.update_config(cfg.enabled, name, cfg.lan_discovery, cfg.relay_url);
        }
    }

    pub(crate) fn local_output_summary(&self) -> (String, bool) {
        let bp = self.path.is_bit_perfect();
        let summary = if let Some(sink) = &self.path.sink {
            sink.clone()
        } else if let Some(fmt) = &self.path.sink_format {
            if bp {
                format!("Bit-perfect · {} kHz", fmt.sample_rate as f32 / 1000.0)
            } else {
                format!("{} kHz", fmt.sample_rate as f32 / 1000.0)
            }
        } else if self.services.config.lock().audio.output_mode == am_config::OutputMode::Exclusive
        {
            "Bit-perfect".into()
        } else {
            "Shared".into()
        };
        (summary, bp)
    }

    pub(crate) fn build_connect_summary(&self) -> DeviceSummary {
        let cfg = self.services.config.lock().connect.clone();
        let (output_summary, bit_perfect) = self.local_output_summary();
        let device_id = self
            .connect
            .handle
            .as_ref()
            .map(|h| h.device_id().to_string())
            .unwrap_or_default();
        let is_playing = !self.is_remote_controlling() && self.transport == Transport::Playing;
        let current_track = if self.is_remote_controlling() {
            None
        } else {
            self.now.as_ref().map(TrackSummary::from_track)
        };
        DeviceSummary {
            device_id,
            name: self.connect.local_device_name(&cfg),
            platform: DevicePlatform::current(),
            output_summary,
            is_playing,
            current_track,
            volume: self.volume,
            bit_perfect,
            via_lan: true,
            via_relay: false,
            paired: true,
            same_account: true,
        }
    }

    pub(crate) fn build_connect_snapshot(&mut self) -> PlaybackSnapshot {
        self.connect.local_revision = self.connect.local_revision.saturating_add(1);
        let (output_summary, bit_perfect) = self.local_output_summary();
        let active_device_id = self
            .connect
            .handle
            .as_ref()
            .map(|h| h.device_id().to_string())
            .unwrap_or_default();
        PlaybackSnapshot {
            revision: self.connect.local_revision,
            transfer_epoch: self.connect.transfer_epoch,
            active_device_id,
            transport: to_transport_state(self.transport),
            queue: self.queue.clone(),
            queue_index: self.queue_index,
            unshuffled: self.unshuffled.clone(),
            shuffle: self.shuffle,
            repeat: to_repeat_mode(self.repeat),
            queue_source: self.queue_source.clone(),
            position_ms: self.position_ms(),
            captured_at_unix_ms: now_unix_ms(),
            speed: self.effect().speed,
            volume: self.volume,
            active_quality: self.path.source,
            bit_perfect,
            output_summary,
        }
    }

    pub(crate) fn broadcast_connect_state_if_due(&mut self, force: bool) {
        if self.connect.handle.is_none() {
            return;
        }
        let now_id = if self.is_remote_controlling() {
            String::new()
        } else {
            self.now
                .as_ref()
                .map(|t| t.id.0.clone())
                .unwrap_or_default()
        };
        let is_playing = !self.is_remote_controlling() && self.transport == Transport::Playing;
        let vol_bucket = (self.volume * 100.0).round() as u32;
        let (out_sum, _) = self.local_output_summary();
        let key = (now_id, is_playing, out_sum, vol_bucket);

        let key_changed = self.connect.last_summary_key.as_ref() != Some(&key);
        let periodic_due = !self.is_remote_controlling()
            && self.transport == Transport::Playing
            && self
                .connect
                .last_broadcast
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));

        if !force && !key_changed && !periodic_due {
            return;
        }
        self.connect.last_summary_key = Some(key);
        self.connect.last_broadcast = Some(Instant::now());

        let summary = self.build_connect_summary();
        let snapshot = if self.is_remote_controlling() {
            None
        } else {
            Some(self.build_connect_snapshot())
        };
        if let Some(handle) = &self.connect.handle {
            handle.update_local_state(summary, snapshot);
        }
    }

    pub(crate) fn send_remote_command(&mut self, command: RemoteCommand) -> bool {
        let Some(target) = self.connect.active_remote.clone() else {
            return false;
        };
        let Some(handle) = self.connect.handle.clone() else {
            return false;
        };
        let req_id = self.connect.next_request_id;
        self.connect.next_request_id = self.connect.next_request_id.saturating_add(1);
        handle.send_command(target, req_id, command);
        true
    }

    pub(crate) fn poll_connect(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        if self.connect.handle.is_none() && !self.connect.starting {
            let start = self.ensure_connect_started();
            tasks.push(start);
        }
        self.sync_connect_account();

        // Smooth playhead interpolation while controlling a playing remote device.
        if self.connect.active_remote.is_some() && self.scrubbing.is_none() {
            if let Some(snap) = &self.connect.remote_snapshot {
                self.position_ms = snap.interpolated_position_ms(now_unix_ms());
            }
        }

        let drained: Vec<ConnectEvent> = match &mut self.connect.events {
            Some(rx) => {
                let mut out = Vec::new();
                while let Ok(ev) = rx.try_recv() {
                    out.push(ev);
                    if out.len() >= 64 {
                        break;
                    }
                }
                out
            }
            None => Vec::new(),
        };

        for ev in drained {
            tasks.push(self.handle_connect_event(ev));
        }

        self.broadcast_connect_state_if_due(false);
        Task::batch(tasks)
    }

    fn handle_connect_event(&mut self, ev: ConnectEvent) -> Task<Message> {
        match ev {
            ConnectEvent::DevicesUpdated(devices) => {
                self.connect.devices = devices;
                if let Some(active) = self.connect.active_remote.clone() {
                    if !self.connect.devices.iter().any(|d| d.device_id == active) {
                        self.detach_remote();
                        self.notify(Icon::Info, tr("Remote device disconnected"));
                    }
                }
            }
            ConnectEvent::RelayStatus(status) => {
                self.connect.relay_status = status;
            }
            ConnectEvent::PairingPinDisplay { name, pin, .. } => {
                self.connect.pin_display = Some(PinDisplay { name, pin });
            }
            ConnectEvent::PairingPinPrompt {
                device_id, name, ..
            } => {
                self.connect.pin_input.clear();
                self.connect.pin_error = None;
                self.connect.pin_prompt = Some(PinPrompt { device_id, name });
            }
            ConnectEvent::PairingCompleted { device_id, name } => {
                self.connect.pin_display = None;
                self.connect.pin_prompt = None;
                self.connect.pin_input.clear();
                self.connect.pin_error = None;
                self.notify(Icon::Check, fill("Paired with {0}", &[&name]));
                if let Some(action) = self.connect.pending_actions.remove(&device_id) {
                    return match action {
                        PendingPeerAction::Transfer => {
                            self.update_connect(ConnectAction::TransferTo(device_id))
                        }
                        PendingPeerAction::Control => {
                            self.update_connect(ConnectAction::ControlDevice(device_id))
                        }
                    };
                }
            }
            ConnectEvent::PairingFailed { device_id, reason } => {
                if self
                    .connect
                    .pin_prompt
                    .as_ref()
                    .is_some_and(|p| p.device_id == device_id)
                {
                    self.connect.pin_error = Some(reason.clone());
                } else {
                    self.connect.pin_display = None;
                    self.connect.pending_actions.remove(&device_id);
                    self.error = Some(reason);
                }
            }
            ConnectEvent::RemoteSnapshot {
                from_device_id,
                snapshot,
            } => {
                if self.connect.active_remote.as_deref() == Some(&from_device_id) {
                    return self.apply_remote_snapshot(*snapshot);
                }
            }
            ConnectEvent::IncomingCommand {
                from_device_id: _,
                request_id: _,
                command,
            } => {
                let task = self.execute_incoming_command(command);
                self.broadcast_connect_state_if_due(true);
                return task;
            }
            ConnectEvent::IncomingTransfer {
                from_device_id,
                snapshot,
            } => {
                let task = self.apply_incoming_transfer(*snapshot);
                if let Some(handle) = &self.connect.handle {
                    handle.send_transfer_ack(
                        from_device_id,
                        self.connect.transfer_epoch,
                        true,
                        None,
                    );
                }
                self.broadcast_connect_state_if_due(true);
                return task;
            }
            ConnectEvent::TransferConfirmed {
                to_device_id,
                transfer_epoch: _,
                ok,
                error,
            } => {
                if self.connect.pending_transfer_to.as_deref() == Some(&to_device_id) {
                    self.connect.pending_transfer_to = None;
                    if ok {
                        self.stop_local_for_handoff();
                        self.connect.active_remote = Some(to_device_id.clone());
                        if let Some(handle) = &self.connect.handle {
                            handle.send_command(to_device_id, 0, RemoteCommand::SubscribeState);
                        }
                        let name = self
                            .connect
                            .active_remote_device()
                            .map(|d| d.name.clone())
                            .unwrap_or_else(|| tr("Remote device").into());
                        self.notify(Icon::Check, fill("Playing on {0}", &[&name]));
                    } else if let Some(err) = error {
                        self.error = Some(err);
                    }
                }
            }
            ConnectEvent::IncomingHandoffRequest { from_device_id } => {
                let snapshot = self.build_connect_snapshot();
                if let Some(handle) = &self.connect.handle {
                    handle.send_handoff_snapshot(from_device_id, snapshot);
                }
            }
            ConnectEvent::HandoffSnapshot {
                from_device_id,
                snapshot,
            } => {
                if self.connect.pending_handoff_from.as_deref() == Some(&from_device_id) {
                    self.connect.pending_handoff_from = None;
                    let epoch = snapshot.transfer_epoch;
                    self.connect.active_remote = None;
                    self.connect.remote_snapshot = None;
                    let task = self.apply_incoming_transfer(*snapshot);
                    if let Some(handle) = &self.connect.handle {
                        handle.send_handoff_complete(from_device_id, epoch);
                    }
                    self.broadcast_connect_state_if_due(true);
                    return task;
                }
            }
            ConnectEvent::HostYieldPlayback { transfer_epoch: _ } => {
                self.stop_local_for_handoff();
                self.broadcast_connect_state_if_due(true);
            }
        }
        Task::none()
    }

    pub(crate) fn update_connect(&mut self, action: ConnectAction) -> Task<Message> {
        match action {
            ConnectAction::Started { handle, events } => {
                self.connect.starting = false;
                self.connect.start_error = None;
                self.connect.handle = Some(handle);
                self.connect.events = events.lock().take();
                self.broadcast_connect_state_if_due(true);
            }
            ConnectAction::StartFailed(err) => {
                self.connect.starting = false;
                self.connect.start_error = Some(err);
            }
            ConnectAction::SelectDevice(device_id) => {
                let Some(device) = self
                    .connect
                    .devices
                    .iter()
                    .find(|d| d.device_id == device_id)
                    .cloned()
                else {
                    return Task::none();
                };
                if device.is_playing {
                    return self.update_connect(ConnectAction::ControlDevice(device_id));
                }
                return self.update_connect(ConnectAction::TransferTo(device_id));
            }
            ConnectAction::TransferTo(device_id) => {
                let Some(device) = self
                    .connect
                    .devices
                    .iter()
                    .find(|d| d.device_id == device_id)
                    .cloned()
                else {
                    return Task::none();
                };
                let Some(handle) = self.connect.handle.clone() else {
                    return Task::none();
                };
                if !device.paired {
                    self.connect
                        .pending_actions
                        .insert(device_id.clone(), PendingPeerAction::Transfer);
                    handle.connect_peer(device_id);
                    return Task::none();
                }
                self.connect.transfer_epoch = self.connect.transfer_epoch.saturating_add(1);
                let mut snapshot = self.build_connect_snapshot();
                snapshot.active_device_id = device_id.clone();
                self.connect.pending_transfer_to = Some(device_id.clone());
                handle.send_transfer(device_id, snapshot);
            }
            ConnectAction::ControlDevice(device_id) => {
                let Some(device) = self
                    .connect
                    .devices
                    .iter()
                    .find(|d| d.device_id == device_id)
                    .cloned()
                else {
                    return Task::none();
                };
                let Some(handle) = self.connect.handle.clone() else {
                    return Task::none();
                };
                if !device.paired {
                    self.connect
                        .pending_actions
                        .insert(device_id.clone(), PendingPeerAction::Control);
                    handle.connect_peer(device_id);
                    return Task::none();
                }
                self.stop_local_for_handoff();
                self.connect.active_remote = Some(device_id.clone());
                self.connect.remote_snapshot = None;
                self.connect.last_synced_remote_track = None;
                handle.send_command(device_id, 0, RemoteCommand::SubscribeState);
            }
            ConnectAction::PullPlaybackHere => {
                let Some(remote_id) = self.connect.active_remote.clone() else {
                    return Task::none();
                };
                let Some(handle) = self.connect.handle.clone() else {
                    return Task::none();
                };
                self.connect.pending_handoff_from = Some(remote_id.clone());
                handle.request_handoff(remote_id);
            }
            ConnectAction::DisconnectRemote => {
                self.detach_remote();
            }
            ConnectAction::PinInputChanged(val) => {
                let digits: String = val.chars().filter(|c| c.is_ascii_digit()).take(6).collect();
                self.connect.pin_input = digits;
                self.connect.pin_error = None;
            }
            ConnectAction::SubmitPin => {
                let Some(prompt) = &self.connect.pin_prompt else {
                    return Task::none();
                };
                if self.connect.pin_input.len() != 6 {
                    self.connect.pin_error = Some(tr("Enter the 6-digit code").into());
                    return Task::none();
                }
                if let Some(handle) = &self.connect.handle {
                    handle.submit_pin(prompt.device_id.clone(), self.connect.pin_input.clone());
                }
            }
            ConnectAction::CancelPairing => {
                if let Some(prompt) = self.connect.pin_prompt.take() {
                    self.connect.pending_actions.remove(&prompt.device_id);
                    if let Some(handle) = &self.connect.handle {
                        handle.cancel_pairing(prompt.device_id);
                    }
                }
                self.connect.pin_input.clear();
                self.connect.pin_error = None;
            }
            ConnectAction::DismissPinDisplay => {
                self.connect.pin_display = None;
            }
            ConnectAction::Unpair(device_id) => {
                if self.connect.active_remote.as_deref() == Some(&device_id) {
                    self.detach_remote();
                }
                if let Some(handle) = &self.connect.handle {
                    handle.unpair_peer(device_id);
                }
            }
            ConnectAction::SetEnabled(enabled) => {
                self.services.config.lock().connect.enabled = enabled;
                self.sync_connect_config();
                if enabled && self.connect.handle.is_none() {
                    return self.ensure_connect_started();
                }
            }
            ConnectAction::SetDeviceName(name) => {
                let trimmed = name.trim().to_string();
                self.services.config.lock().connect.device_name =
                    (!trimmed.is_empty()).then_some(trimmed);
                self.sync_connect_config();
            }
            ConnectAction::SetLanDiscovery(on) => {
                self.services.config.lock().connect.lan_discovery = on;
                self.sync_connect_config();
            }
            ConnectAction::SetRelayUrl(url) => {
                let trimmed = url.trim().to_string();
                self.services.config.lock().connect.relay_url =
                    (!trimmed.is_empty()).then_some(trimmed);
                self.sync_connect_config();
            }
        }
        Task::none()
    }

    fn stop_local_for_handoff(&mut self) {
        self.cancel_restore();
        self.loading.leave();
        self.services.engine.pause();
        self.services.engine.silence();
        self.transport = Transport::Paused;
    }

    fn detach_remote(&mut self) {
        self.connect.active_remote = None;
        self.connect.remote_snapshot = None;
        self.connect.last_synced_remote_track = None;
        self.transport = Transport::Idle;
        self.now = None;
        self.queue.clear();
        self.queue_index = 0;
        self.position_ms = 0;
        self.duration_ms = None;
        self.lyrics.clear();
        self.path = am_audio::PathReport::empty();
    }

    fn apply_remote_snapshot(&mut self, snapshot: PlaybackSnapshot) -> Task<Message> {
        if let Some(prev) = &self.connect.remote_snapshot {
            if snapshot.revision < prev.revision && snapshot.transfer_epoch == prev.transfer_epoch {
                return Task::none();
            }
        }
        self.queue = snapshot.queue.clone();
        self.queue_index = snapshot.queue_index;
        self.unshuffled = snapshot.unshuffled.clone();
        self.shuffle = snapshot.shuffle;
        self.repeat = from_repeat_mode(snapshot.repeat);
        self.queue_source = snapshot.queue_source.clone();
        self.transport = from_transport_state(snapshot.transport);
        self.volume = snapshot.volume;
        self.position_ms = snapshot.interpolated_position_ms(now_unix_ms());
        self.path = am_audio::PathReport::empty();
        self.path.source = snapshot.active_quality;
        self.path.sink = Some(snapshot.output_summary.clone());
        if snapshot.bit_perfect {
            self.path.caps = Some(am_output::SinkCaps {
                format_matches_source: true,
                path_untouched: true,
                exclusive: true,
                open_mode: am_output::OpenMode::Exclusive,
            });
        }

        let current = self.queue.get(self.queue_index).cloned();
        let track_changed = current.as_ref().map(|t| t.id.0.as_str())
            != self.connect.last_synced_remote_track.as_deref();
        self.connect.remote_snapshot = Some(snapshot);

        if let Some(track) = current {
            self.duration_ms = track.duration_ms;
            if track_changed {
                self.connect.last_synced_remote_track = Some(track.id.0.clone());
                return self.show_song(&track);
            }
            self.now = Some(track);
        } else {
            self.connect.last_synced_remote_track = None;
            self.now = None;
            self.duration_ms = None;
        }
        Task::none()
    }

    fn execute_incoming_command(&mut self, command: RemoteCommand) -> Task<Message> {
        if self.is_remote_controlling() {
            // Host commands supersede remote-controller mode on this machine.
            self.connect.active_remote = None;
            self.connect.remote_snapshot = None;
        }
        match command {
            RemoteCommand::Play => {
                if self.transport == Transport::Paused {
                    self.services.engine.play();
                    Task::none()
                } else {
                    self.update(Message::TogglePlay)
                }
            }
            RemoteCommand::Pause => self.update(Message::Pause),
            RemoteCommand::TogglePlay => self.update(Message::TogglePlay),
            RemoteCommand::Next => self.update(Message::Next),
            RemoteCommand::Previous => self.update(Message::Previous),
            RemoteCommand::Seek { position_ms } => self.update(Message::Seek(position_ms as f32)),
            RemoteCommand::SetVolume { volume } => self.update(Message::SetVolume(volume)),
            RemoteCommand::SetShuffle { enabled } => {
                if self.shuffle != enabled {
                    self.toggle_shuffle();
                }
                Task::none()
            }
            RemoteCommand::SetRepeat { mode } => {
                self.repeat = from_repeat_mode(mode);
                self.sync_preloader();
                Task::none()
            }
            RemoteCommand::PlayTracks {
                tracks,
                start,
                queue_source,
            } => {
                let task = self.play_tracks(tracks, start);
                self.queue_source = queue_source;
                task
            }
            RemoteCommand::Enqueue { tracks } => {
                self.enqueue(tracks);
                Task::none()
            }
            RemoteCommand::PlayNext { tracks } => {
                for track in tracks.into_iter().rev() {
                    self.enqueue_first(track);
                }
                Task::none()
            }
            RemoteCommand::JumpTo { index } => self.update(Message::PlayQueued(index)),
            RemoteCommand::RemoveQueueItem { index } => {
                if let Some(track) = self.queue.get(index) {
                    let id = track.id.0.clone();
                    return self.update(Message::QueueRemove(id));
                }
                Task::none()
            }
            RemoteCommand::MoveQueueItem { from, to } => {
                self.update(Message::MoveQueued { from, to })
            }
            RemoteCommand::SubscribeState => Task::none(),
        }
    }

    fn apply_incoming_transfer(&mut self, mut snapshot: PlaybackSnapshot) -> Task<Message> {
        self.connect.active_remote = None;
        self.connect.remote_snapshot = None;
        self.connect.transfer_epoch = self
            .connect
            .transfer_epoch
            .max(snapshot.transfer_epoch)
            .saturating_add(1);

        // Remap or mark unavailable any local-only tracks from another machine.
        let mut skipped_local = 0usize;
        for track in &mut snapshot.queue {
            if am_catalog::is_local(&track.id.0) {
                if let Some(matched) = self
                    .library
                    .local_tracks
                    .iter()
                    .find(|local| Self::same_song(local, track))
                {
                    track.id = matched.id.clone();
                } else {
                    track.info.unavailable = true;
                    skipped_local += 1;
                }
            }
        }
        if skipped_local > 0 {
            self.notify(
                Icon::Info,
                tr("Some local files from the other device aren’t on this computer"),
            );
        }

        self.queue = snapshot.queue.clone();
        self.unshuffled = snapshot.unshuffled.clone();
        self.shuffle = snapshot.shuffle;
        self.repeat = from_repeat_mode(snapshot.repeat);
        self.queue_source = snapshot.queue_source.clone();
        self.queue_index = snapshot.queue_index.min(self.queue.len().saturating_sub(1));

        let target_pos = snapshot.interpolated_position_ms(now_unix_ms());
        let wanted_transport = match snapshot.transport {
            TransportState::Playing => crate::session::SessionTransport::Playing,
            TransportState::Paused | TransportState::Idle | TransportState::Ended => {
                crate::session::SessionTransport::Paused
            }
        };

        let Some(mut track) = self.queue.get(self.queue_index).cloned() else {
            return Task::none();
        };
        if track.info.unavailable {
            if let Some((idx, playable)) = self
                .queue
                .iter()
                .enumerate()
                .skip(self.queue_index)
                .find(|(_, t)| !t.info.unavailable)
            {
                self.queue_index = idx;
                track = playable.clone();
            } else {
                return Task::none();
            }
        }

        self.pending_restore = Some(crate::PendingRestore {
            track_id: track.id.0.clone(),
            position_ms: target_pos,
            transport: wanted_transport,
            started: true,
        });
        self.position_ms = target_pos;
        self.transport = wanted_transport.into();
        self.play_inner(track)
    }
}
