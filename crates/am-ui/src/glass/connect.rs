//! Liquid Glass Connect device switcher, PIN pairing modals, and Settings controls.

use am_connect::{DevicePlatform, RelayStatus};
use rust_glass::input::Key;
use rust_glass::prelude::*;

use super::player::bare_button;
use super::settings::{group, row, switch};
use super::{form, icons, GlassApp};
use crate::connect::ConnectAction;
use crate::lang::{fill, tr};
use crate::theme::colors;
use crate::{widgets, App, Message};

const POPUP_WIDTH: f32 = 356.0;

fn platform_icon(platform: DevicePlatform) -> Icon {
    match platform {
        DevicePlatform::Android => Icon::Phone,
        DevicePlatform::TvOs => Icon::Speaker,
        _ => Icon::Window,
    }
}

fn format_pin(pin: &str) -> String {
    if pin.len() == 6 {
        format!("{} {}", &pin[..3], &pin[3..])
    } else {
        pin.to_string()
    }
}

impl GlassApp {
    /// Connect / Devices button in the player bar and immersive bar.
    pub(super) fn connect_button(&mut self, ui: &mut Ui, app: &App, key: &str) {
        let label = tr("Connect");
        let (area, base_color, clicked) = bare_button(ui, label, true);
        let id = Id::new("player-connect").with(key);
        let active = app.is_remote_controlling();
        let has_peers = !app.connect.devices.is_empty();
        let color = if active {
            crate::song_tone::accent(colors::SYSTEM_BLUE)
        } else if has_peers {
            base_color.lerp(crate::song_tone::accent(colors::SYSTEM_BLUE), 0.35)
        } else {
            base_color
        };
        icons::CONNECT.draw(ui, area.center(), color);
        if active || has_peers {
            let dot = rect(area.max.x - 7.0, area.max.y - 7.0, 5.0, 5.0);
            let dot_color = if active {
                colors::CONTENT_GREEN
            } else {
                crate::song_tone::accent(colors::SYSTEM_BLUE)
            };
            ui.painter().fill(dot, Corner::Capsule, dot_color);
        }
        if clicked {
            ui.ctx.toggle_popup(id);
        }
        popup(ui.ctx, id, area, POPUP_WIDTH, |ui| {
            self.connect_panel(ui, app, id);
        });
    }

    fn connect_panel(&mut self, ui: &mut Ui, app: &App, popup_id: Id) {
        let ink = ui.surface.text_color();
        let soft = ui.surface.secondary_color();
        let accent = crate::song_tone::accent(colors::SYSTEM_BLUE);
        let green = colors::CONTENT_GREEN;
        let width = ui.available_width();

        // Header row
        let head = ui.allocate(vec2(width, 26.0));
        widgets::text(ui, head.min, tr("Connect"), 16.0, Weight::Bold, ink);
        let status_label = match &app.connect.relay_status {
            RelayStatus::Connected => tr("Wi-Fi & Relay"),
            RelayStatus::Connecting => tr("Connecting Relay…"),
            RelayStatus::Error(_) => tr("Relay Offline"),
            RelayStatus::Disabled => tr("Same Wi-Fi"),
        };
        let pill_layout =
            ui.layout_text(status_label, &TextStyle::new(11.0).weight(Weight::Medium));
        let pill_w = pill_layout.size.x + 14.0;
        let pill_rect = rect(head.max.x - pill_w, head.min.y + 2.0, pill_w, 20.0);
        ui.painter()
            .fill(pill_rect, Corner::Capsule, ink.alpha(0.08));
        ui.painter().text(
            vec2(
                pill_rect.min.x + 7.0,
                pill_rect.center().y - pill_layout.size.y * 0.5,
            ),
            &pill_layout,
            soft,
        );

        ui.space(6.0);

        // Current active playback card
        let local_cfg = app.services.config.lock().connect.clone();
        let local_name = app.connect.local_device_name(&local_cfg);
        let (local_out, _) = app.local_output_summary();
        let active_remote = app.connect.active_remote_device().cloned();

        let card_h = if active_remote.is_some() { 94.0 } else { 58.0 };
        let card = ui.allocate(vec2(width, card_h));
        ui.painter()
            .fill(card, Corner::Radius(12.0), green.alpha(0.14));
        let icon_pos = vec2(card.min.x + 22.0, card.min.y + 26.0);
        let active_icon = active_remote
            .as_ref()
            .map(|d| platform_icon(d.platform))
            .unwrap_or_else(|| platform_icon(DevicePlatform::current()));
        ui.painter().icon(icon_pos, 18.0, active_icon, green);

        if let Some(remote) = &active_remote {
            let headline = fill("Listening on {0}", &[&remote.name]);
            widgets::text(
                ui,
                vec2(card.min.x + 44.0, card.min.y + 10.0),
                &headline,
                14.0,
                Weight::Semibold,
                green,
            );
            let sub = if remote.output_summary.is_empty() {
                remote.platform.label().to_string()
            } else {
                format!("{} · {}", remote.platform.label(), remote.output_summary)
            };
            widgets::text(
                ui,
                vec2(card.min.x + 44.0, card.min.y + 30.0),
                &sub,
                12.0,
                Weight::Regular,
                soft,
            );
            let btn_row = rect(card.min.x + 12.0, card.min.y + 52.0, width - 24.0, 30.0);
            ui.row_in_rect("connect-remote-actions", btn_row, |ui| {
                ui.spacing = 8.0;
                let half = (btn_row.width() - 8.0) * 0.5;
                if ui
                    .add(
                        Button::new(tr("Play Here"))
                            .kind(ButtonKind::Prominent)
                            .width(half),
                    )
                    .clicked()
                {
                    self.send(Message::Connect(ConnectAction::PullPlaybackHere));
                    ui.ctx.set_popup(popup_id, false);
                }
                if ui
                    .add(Button::new(tr("Stop Control")).width(half))
                    .clicked()
                {
                    self.send(Message::Connect(ConnectAction::DisconnectRemote));
                }
            });
        } else {
            widgets::text(
                ui,
                vec2(card.min.x + 44.0, card.min.y + 11.0),
                &local_name,
                14.0,
                Weight::Semibold,
                green,
            );
            widgets::text(
                ui,
                vec2(card.min.x + 44.0, card.min.y + 30.0),
                &format!("{} · {}", tr("This device"), local_out),
                12.0,
                Weight::Regular,
                soft,
            );
        }

        ui.space(10.0);
        widgets::divider(ui);
        ui.space(8.0);

        let others: Vec<_> = app
            .connect
            .devices
            .iter()
            .filter(|d| app.connect.active_remote.as_deref() != Some(d.device_id.as_str()))
            .cloned()
            .collect();

        if others.is_empty() {
            let empty = ui.allocate(vec2(width, 22.0));
            widgets::text(
                ui,
                empty.min,
                tr("No other devices found"),
                13.5,
                Weight::Semibold,
                ink,
            );
            ui.space(4.0);
            for (icon, title, desc) in [
                (
                    Icon::Search,
                    tr("Check your Wi-Fi"),
                    tr("Open Apple Music Rust on another device on the same network."),
                ),
                (
                    Icon::Music,
                    tr("Or connect over the internet"),
                    tr("Set an Internet Relay URL in Connect Settings to reach home PCs anywhere."),
                ),
            ] {
                let style = TextStyle::new(11.5).wrap((width - 42.0).max(40.0));
                let layout = ui.layout_text(desc, &style);
                let row_h = (22.0 + layout.size.y).max(46.0);
                let row_rect = ui.allocate(vec2(width, row_h));
                ui.painter().icon(
                    vec2(row_rect.min.x + 14.0, row_rect.min.y + 18.0),
                    16.0,
                    icon,
                    soft,
                );
                widgets::text(
                    ui,
                    vec2(row_rect.min.x + 36.0, row_rect.min.y + 2.0),
                    title,
                    12.5,
                    Weight::Semibold,
                    ink,
                );
                ui.painter().text(
                    vec2(row_rect.min.x + 36.0, row_rect.min.y + 20.0),
                    &layout,
                    soft,
                );
                ui.space(4.0);
            }
        } else {
            let heading = ui.allocate(vec2(width, 18.0));
            widgets::text(
                ui,
                heading.min,
                tr("Select a device"),
                12.5,
                Weight::Semibold,
                soft,
            );
            ui.space(4.0);
            for device in others {
                let row_h = if device.current_track.is_some() {
                    58.0
                } else {
                    46.0
                };
                let row_rect = ui.allocate(vec2(width, row_h));
                let resp = ui.interact(
                    ui.make_id(("connect-peer", &device.device_id)),
                    row_rect,
                    Sense::Click,
                );
                if resp.hovered {
                    ui.ctx.cursor = rust_glass::context::Cursor::Pointer;
                    ui.painter()
                        .fill(row_rect, Corner::Radius(10.0), ink.alpha(0.08));
                }
                ui.painter().icon(
                    vec2(row_rect.min.x + 18.0, row_rect.center().y),
                    17.0,
                    platform_icon(device.platform),
                    if device.is_playing { accent } else { ink },
                );

                widgets::text(
                    ui,
                    vec2(row_rect.min.x + 40.0, row_rect.min.y + 6.0),
                    &device.name,
                    13.5,
                    Weight::Medium,
                    ink,
                );

                let via = match (device.via_lan, device.via_relay) {
                    (true, true) => tr("Wi-Fi & Relay"),
                    (true, false) => tr("Wi-Fi"),
                    (false, true) => tr("Relay"),
                    (false, false) => device.platform.label(),
                };
                let badge = if device.paired {
                    via.to_string()
                } else {
                    format!("{via} · {}", tr("PIN required"))
                };

                let sub = if let Some(track) = &device.current_track {
                    format!("{} — {} · {}", track.title, track.artist, badge)
                } else {
                    badge
                };
                widgets::text(
                    ui,
                    vec2(row_rect.min.x + 40.0, row_rect.min.y + 25.0),
                    &sub,
                    11.5,
                    Weight::Regular,
                    soft,
                );

                if resp.clicked() {
                    self.send(Message::Connect(ConnectAction::SelectDevice(
                        device.device_id.clone(),
                    )));
                    if device.paired {
                        ui.ctx.set_popup(popup_id, false);
                    }
                }
                ui.space(2.0);
            }
        }

        ui.space(6.0);
        widgets::divider(ui);
        if ui
            .add(Button::new(tr("Connect Settings")).plain())
            .clicked()
        {
            ui.ctx.set_popup(popup_id, false);
            self.big_player.open = false;
            self.send(Message::OpenSettings(
                crate::preferences::Page::Integrations,
                Some("Connect"),
            ));
        }
    }

    /// Modal shown for 6-digit PIN pairing (either displaying a code or prompting for input).
    pub(super) fn draw_connect_pairing(&mut self, ctx: &mut Context, app: &App) -> bool {
        if let Some(display) = &app.connect.pin_display {
            let mut open = true;
            let width = 360.0_f32.min(ctx.screen.width() - 24.0);
            let mut dismiss = false;
            modal(
                ctx,
                Id::new("connect-pin-display"),
                &mut open,
                width,
                |ui| {
                    ui.subheading(tr("Pair New Device"));
                    let subtitle = fill(
                        "Enter this code on “{0}” to allow remote playback:",
                        &[&display.name],
                    );
                    ui.secondary(&subtitle);
                    ui.space(8.0);
                    let box_w = ui.available_width();
                    let box_rect = ui.allocate(vec2(box_w, 58.0));
                    let ink = ui.surface.text_color();
                    ui.painter()
                        .fill(box_rect, Corner::Radius(12.0), ink.alpha(0.08));
                    let code = format_pin(&display.pin);
                    let style = TextStyle::new(28.0).weight(Weight::Bold);
                    let layout = ui.layout_text(&code, &style);
                    let pos = box_rect.center() - layout.size * 0.5;
                    ui.painter().text(pos, &layout, ink);
                    ui.space(8.0);
                    if ui.add(Button::new(tr("Dismiss")).width(box_w)).clicked() {
                        dismiss = true;
                    }
                },
            );
            if dismiss || !open {
                self.send(Message::Connect(ConnectAction::DismissPinDisplay));
            }
            return true;
        }

        if let Some(prompt) = &app.connect.pin_prompt {
            let mut open = true;
            let width = 360.0_f32.min(ctx.screen.width() - 24.0);
            let mut pin = app.connect.pin_input.clone();
            let mut submit = false;
            let mut cancel = false;
            modal(ctx, Id::new("connect-pin-prompt"), &mut open, width, |ui| {
                ui.subheading(tr("Enter Pairing Code"));
                let subtitle = fill("Type the 6-digit code shown on “{0}”:", &[&prompt.name]);
                ui.secondary(&subtitle);
                let field = form::number(ui, tr("6-digit code"), &mut pin, 6);
                self.text_editing |= field.focused;
                let entered = field.focused && ui.ctx.input.take_key(Key::Enter);
                if let Some(err) = &app.connect.pin_error {
                    ui.secondary(err);
                }
                ui.space(4.0);
                let w = ui.available_width();
                let ready = pin.len() == 6;
                let clicked = ui.add_enabled(ready, |ui| {
                    ui.add(Button::new(tr("Pair")).kind(ButtonKind::Prominent).width(w))
                        .clicked()
                });
                if ready && (clicked || entered) {
                    submit = true;
                }
                if ui.add(Button::new(tr("Cancel")).width(w)).clicked() {
                    cancel = true;
                }
            });
            if pin != app.connect.pin_input {
                self.send(Message::Connect(ConnectAction::PinInputChanged(pin)));
            }
            if submit {
                self.send(Message::Connect(ConnectAction::SubmitPin));
            } else if cancel || !open {
                self.send(Message::Connect(ConnectAction::CancelPairing));
            }
            return true;
        }

        false
    }

    /// Connect preferences section under Settings → Integrations.
    pub(super) fn connect_settings(&mut self, ui: &mut Ui, app: &App) {
        let cfg = app.services.config.lock().connect.clone();
        if !self.connect_synced {
            self.connect_name = app.connect.local_device_name(&cfg);
            self.connect_relay = cfg.relay_url.clone().unwrap_or_default();
            self.connect_synced = true;
        }

        group(ui, "Connect", |ui| {
            if switch(
                ui,
                tr("Enable Connect"),
                tr("Allow your other Apple Music Rust devices to discover and control this player."),
                cfg.enabled,
            ) {
                self.send(Message::Connect(ConnectAction::SetEnabled(!cfg.enabled)));
            }
            if switch(
                ui,
                tr("Same Wi-Fi Discovery"),
                tr("Find other devices on your local network automatically via mDNS."),
                cfg.lan_discovery,
            ) {
                self.send(Message::Connect(ConnectAction::SetLanDiscovery(
                    !cfg.lan_discovery,
                )));
            }

            let saved_name = app.connect.local_device_name(&cfg);
            row(
                ui,
                tr("Device Name"),
                tr("Name shown to your other devices."),
                275.0,
                |ui, width| {
                    ui.row_in_rect("connect-name-row", ui.max_rect, |ui| {
                        ui.spacing = 8.0;
                        let btn_w = 68.0;
                        let field_w = (width - btn_w - ui.spacing).max(80.0);
                        let mut name = self.connect_name.clone();
                        let resp = ui.add(TextEdit::new(&mut name).width(field_w));
                        if resp.focused {
                            self.text_editing = true;
                        }
                        let entered = resp.focused && ui.ctx.input.take_key(Key::Enter);
                        self.connect_name = name;
                        let dirty = self.connect_name.trim() != saved_name;
                        let clicked = ui.add_enabled(dirty, |ui| {
                            ui.add(Button::new(tr("Save")).width(btn_w)).clicked()
                        });
                        if dirty && (clicked || entered) {
                            self.send(Message::Connect(ConnectAction::SetDeviceName(
                                self.connect_name.clone(),
                            )));
                        }
                    });
                },
            );

            let relay_sub = match &app.connect.relay_status {
                RelayStatus::Connected => tr("Relay status: Connected"),
                RelayStatus::Connecting => tr("Relay status: Connecting…"),
                RelayStatus::Error(_) => tr("Relay status: Connection error"),
                RelayStatus::Disabled => tr("Optional WebSocket relay URL (e.g. wss://connect.example.com) for remote access outside Wi-Fi."),
            };
            let saved_relay = cfg.relay_url.clone().unwrap_or_default();
            row(
                ui,
                tr("Internet Relay URL"),
                relay_sub,
                275.0,
                |ui, width| {
                    ui.row_in_rect("connect-relay-row", ui.max_rect, |ui| {
                        ui.spacing = 8.0;
                        let btn_w = 68.0;
                        let field_w = (width - btn_w - ui.spacing).max(80.0);
                        let mut relay = self.connect_relay.clone();
                        let resp =
                            ui.add(TextEdit::new(&mut relay).hint("wss://...").width(field_w));
                        if resp.focused {
                            self.text_editing = true;
                        }
                        let entered = resp.focused && ui.ctx.input.take_key(Key::Enter);
                        self.connect_relay = relay;
                        let dirty = self.connect_relay.trim() != saved_relay.trim();
                        let clicked = ui.add_enabled(dirty, |ui| {
                            ui.add(Button::new(tr("Save")).width(btn_w)).clicked()
                        });
                        if dirty && (clicked || entered) {
                            self.send(Message::Connect(ConnectAction::SetRelayUrl(
                                self.connect_relay.clone(),
                            )));
                        }
                    });
                },
            );

            let peers = app.connect.trusted_peers();
            if peers.is_empty() {
                row(
                    ui,
                    tr("Paired Devices"),
                    tr("Devices you pair with a 6-digit code will appear here."),
                    0.0,
                    |_, _| {},
                );
            } else {
                for peer in peers {
                    let sub = format!("{} · {}", peer.platform.label(), tr("Paired"));
                    if super::settings::button(ui, &peer.name, &sub, tr("Unpair")) {
                        self.send(Message::Connect(ConnectAction::Unpair(peer.device_id)));
                    }
                }
            }
        });
    }
}
