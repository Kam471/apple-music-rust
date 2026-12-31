//! The Windows Mini Player borrows the main window. The page, its scroll
//! state and playback stay in the same app while only the transport is drawn.
use super::{chrome, player, shell, GlassApp};
use crate::lang::tr;
use crate::{widgets, App, Screen};
use rust_glass::accessibility::Role;
use rust_glass::input::{Input, Key};
use rust_glass::prelude::*;
use rust_glass::winit::{
    dpi::{LogicalSize, PhysicalPosition},
    monitor::MonitorHandle,
    platform::windows::MonitorHandleExtWindows,
    window::{Window, WindowLevel},
};
use std::sync::Weak;
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};

const MIN: (f32, f32) = (320., 108.);
const START: (f32, f32) = (368., 112.);
const MAX: (f32, f32) = (600., 160.);

#[derive(Clone, Copy)]
struct Bounds {
    position: PhysicalPosition<i32>,
    size: LogicalSize<f32>,
}

impl Bounds {
    fn read(window: &Window) -> Option<Self> {
        Some(Self {
            position: window.outer_position().ok()?,
            size: window.inner_size().to_logical(window.scale_factor()),
        })
    }

    fn apply(self, window: &Window) {
        // The window may have moved to a different DPI, or the monitor may
        // have been unplugged. Keep signed desktop coordinates.
        let monitor = window
            .available_monitors()
            .find(|m| {
                let at = m.position();
                let size = m.size();
                let x = self.position.x + 24 - at.x;
                let y = self.position.y + 24 - at.y;
                (0..size.width as i32).contains(&x) && (0..size.height as i32).contains(&y)
            })
            .or_else(|| window.current_monitor());
        let scale = monitor
            .as_ref()
            .map_or_else(|| window.scale_factor(), MonitorHandle::scale_factor);
        let mut size = self.size.to_physical::<u32>(scale);
        if let Some(monitor) = monitor {
            let work = work_area(&monitor);
            let outer = window.outer_size();
            let inner = window.inner_size();
            let (x, width) = fit(
                self.position.x,
                work.0,
                work.2,
                size.width,
                outer.width.saturating_sub(inner.width),
            );
            let (y, height) = fit(
                self.position.y,
                work.1,
                work.3,
                size.height,
                outer.height.saturating_sub(inner.height),
            );
            size.width = width;
            size.height = height;
            window.set_outer_position(PhysicalPosition::new(x, y));
        }
        let _ = window.request_inner_size(size);
    }
}

// Returning from a disconnected ultrawide must leave the caption in reach.
fn fit(origin: i32, start: i32, end: i32, client: u32, frame: u32) -> (i32, u32) {
    let span = end.saturating_sub(start).max(1) as u32;
    let room = span.saturating_sub(frame).max(1);
    let size = client.clamp(1, room);
    (origin.clamp(start, start + (room - size) as i32), size)
}

fn work_area(monitor: &MonitorHandle) -> (i32, i32, i32, i32) {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: winit supplies the monitor handle. GetMonitorInfoW writes to
    // this initialized structure only for the duration of the call.
    if unsafe { GetMonitorInfoW(monitor.hmonitor() as _, &mut info) } != 0 {
        let r = info.rcWork;
        (r.left, r.top, r.right, r.bottom)
    } else {
        let at = monitor.position();
        let size = monitor.size();
        (
            at.x,
            at.y,
            at.x + size.width as i32,
            at.y + size.height as i32,
        )
    }
}

struct Restore {
    bounds: Bounds,
    maximized: bool,
    page: Screen,
    login: u64,
}

#[derive(Default)]
pub(super) struct Mini {
    pub(super) window: Weak<Window>,
    normal_min: (f32, f32),
    restore: Option<Restore>,
    last: Option<Bounds>,
    requested: bool,
    pinned: bool,
}

impl Mini {
    pub(super) fn new(normal_min: (f32, f32)) -> Self {
        Self {
            normal_min,
            ..Self::default()
        }
    }

    pub(super) fn active(&self) -> bool {
        self.restore.is_some()
    }

    pub(super) fn normal_size(&self) -> Option<(f32, f32)> {
        let size = self.restore.as_ref()?.bounds.size;
        Some((size.width, size.height))
    }

    pub(super) fn menu_item(&mut self, ui: &mut Ui, menu: Id) {
        let item = MenuItem::new(tr("Switch to Mini Player"))
            .icon(Icon::Window)
            .shortcut("Ctrl+Shift+M");
        if ui.add(item).clicked() {
            self.requested = true;
            ui.ctx.set_popup(menu, false);
        }
    }

    fn enter(&mut self, page: Screen, login: u64, zoom: f32) -> bool {
        let Some(window) = self.window.upgrade() else {
            return false;
        };
        let maximized = window.is_maximized();
        if maximized {
            // On Windows this restores the underlying normal bounds.
            window.set_maximized(false);
        }
        let Some(bounds) = Bounds::read(&window) else {
            if maximized {
                window.set_maximized(true);
            }
            return false;
        };
        self.restore = Some(Restore {
            bounds,
            maximized,
            page,
            login,
        });
        let scaled = |(w, h): (f32, f32)| LogicalSize::new(w * zoom, h * zoom);
        window.set_min_inner_size(Some(scaled(MIN)));
        window.set_max_inner_size(Some(scaled(MAX)));
        let target = self.last.unwrap_or(Bounds {
            position: bounds.position,
            size: scaled(START),
        });
        target.apply(&window);
        true
    }

    fn toggle_pin(&mut self) {
        if let Some(window) = self.window.upgrade() {
            self.pinned = !self.pinned;
            window.set_window_level(if self.pinned {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            });
        }
    }

    fn leave(&mut self) {
        let Some(saved) = self.restore.take() else {
            return;
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if std::mem::take(&mut self.pinned) {
            window.set_window_level(WindowLevel::Normal);
        }
        let enlarged = window.is_maximized();
        if enlarged {
            window.set_maximized(false);
        }
        self.last = Bounds::read(&window);
        window.set_max_inner_size(None::<LogicalSize<f32>>);
        window.set_min_inner_size(Some(LogicalSize::new(self.normal_min.0, self.normal_min.1)));
        saved.bounds.apply(&window);
        if saved.maximized || enlarged {
            window.set_maximized(true);
        }
    }
}

fn shortcut(input: &mut Input) -> bool {
    let key = Key::Char('m');
    if input.preedit.is_some()
        || !input
            .keys
            .iter()
            .any(|(k, m)| *k == key && m.command && m.shift && !m.alt)
    {
        return false;
    }
    let fresh = input.key_once(key);
    input.take_key(key);
    fresh
}

// Keep a continuous drag target between the two controls and the window
// buttons. When a translation is too wide, its icon keeps the same action.
fn title_controls(
    ctx: &mut Context,
    style: am_config::WindowButtons,
    pinned: bool,
) -> (bool, bool) {
    let (left, right) = shell::title_insets(style);
    let x = left + 8.;
    let width = (ctx.screen.width() - x - right - 60.).max(64.);
    let title = rect(x, 7., width, 33.);
    let (expand, pin) = region(ctx, "mini-title", title, |ui| {
        let label = tr("Full Player");
        let text = ui.layout_text(label, &TextStyle::new(12.).weight(Weight::Semibold));
        let show_text = text.size.x + 43. + 6. + ui.ctx.theme.control_height * 0.8 <= width;
        let expand = if show_text {
            Button::new(label).icon(Icon::Window)
        } else {
            Button::icon_only(Icon::Window)
        };
        ui.spacing = 6.;
        ui.horizontal(|ui| {
            let back = ui.add(expand.small().plain());
            let pin = ui.add(
                Button::icon_only(Icon::Pin)
                    .small()
                    .plain()
                    .selected(pinned),
            );
            for (button, name) in [(&back, label), (&pin, tr("Keep on Top"))] {
                ui.ctx.access_label(button.id, name);
                if button.hovered {
                    tooltip(ui.ctx, button.id, button.rect, name);
                }
                if ui.ctx.shows_focus(button.id) {
                    ui.ctx.input.take_key(Key::Space);
                }
            }
            (back, pin)
        })
    });
    chrome::set_title_bar_insets((pin.rect.max.x + 4.) * ctx.zoom, right * ctx.zoom);
    (expand.clicked(), pin.clicked())
}

impl GlassApp {
    pub(super) fn enter_desktop_mini(&mut self, ctx: &mut Context) -> bool {
        let requested = std::mem::take(&mut self.desktop_mini.requested);
        if !requested && (self.text_editing || ctx.popup_shown() || !shortcut(&mut ctx.input)) {
            return false;
        }
        if self.big_player.open
            || self.big_player.risen
            || self.big_player.fullscreen
            || self.track_drag.is_some()
        {
            return false;
        }
        let (page, login) = {
            let app = self.app.lock();
            (app.screen.clone(), app.library_cache.login)
        };
        // Below 1x the native drag strip would reach into the transport.
        let zoom = ctx.zoom.max(1.);
        if !self.desktop_mini.enter(page, login, zoom) {
            return false;
        }
        ctx.zoom = zoom;
        self.window_maximized = false;
        self.suspend_motion();
        self.card_motion.stop_all(ctx);
        ctx.set_focus(None);
        ctx.request_repaint();
        true
    }

    pub(super) fn show_desktop_mini(&mut self, ctx: &mut Context) {
        let shared = self.app.clone();
        let app = shared.lock();
        let dark = app.dark;
        let saved = self.desktop_mini.restore.as_ref().unwrap();
        let navigation = ctx
            .input
            .keys
            .iter()
            .any(|(k, m)| m.command && matches!(k, Key::Char(',' | 'f' | 'l')));
        let leave = saved.page != app.screen
            || saved.login != app.library_cache.login
            || app.video.open.is_some()
            || self.window_maximized
            || navigation
            || shortcut(&mut ctx.input)
            || ctx.input.take_key(Key::Escape);
        // Keep a complete final frame while Windows restores the client area.
        let (expand, pin) = self.mini_content(ctx, &app);
        drop(app);
        if leave || expand {
            self.desktop_mini.leave();
            ctx.zoom = self.chosen_zoom;
            ctx.set_focus(None);
            ctx.request_repaint();
            if !navigation {
                return;
            }
        } else {
            if pin {
                self.desktop_mini.toggle_pin();
                ctx.request_repaint();
            }
            self.draw_window_buttons(ctx, dark);
        }
        self.handle_keyboard(ctx);
    }

    fn mini_content(&mut self, ctx: &mut Context, app: &App) -> (bool, bool) {
        ctx.theme.dark = app.dark;
        self.draw_glow(ctx, app);
        let width = ctx.screen.width();
        let actions = title_controls(ctx, self.window_buttons, self.desktop_mini.pinned);
        let top = chrome::TITLE_BAR;

        let area = rect(
            8.,
            top + 2.,
            (width - 16.).max(1.),
            (ctx.screen.height() - top - 10.).max(1.),
        );
        let show = app.services.config.lock().ui.player_buttons;
        let controls = player::controls::transport_width(show, false);
        Panel::new("desktop-mini-player", area)
            .corner(Corner::Radius(16.))
            .material(player::bar_material(app.dark, 0.))
            .padding(0.)
            .adaptive()
            .show(ctx, |ui| {
                let mid = area.center().y;
                let cover = rect(area.min.x + 7., mid - 22., 44., 44.);
                let image = self.artwork(app.now.as_ref().and_then(|t| t.artwork.as_ref()));
                widgets::cover(ui, cover, image, 9., app.dark);
                let buttons = rect(area.max.x - controls - 9., mid - 16., controls, 32.);
                let x = cover.max.x + 10.;
                let width = (buttons.min.x - x - 6.).max(1.);
                let (title, artist) = app
                    .now
                    .as_ref()
                    .map_or(("Apple Music", tr("Choose a song to start")), |t| {
                        (t.title.as_str(), t.artist.as_str())
                    });
                let caption = ui.make_id("mini-caption");
                if let Some(node) = ui.access(caption, Role::Label, rect(x, mid - 19., width, 38.))
                {
                    node.label(format!("{title}, {artist}"));
                }
                let text = TextStyle::new(14.).weight(Weight::Semibold).truncate(width);
                let title = ui.layout_text(title, &text);
                let artist = ui.layout_text(artist, &TextStyle::new(12.).truncate(width));
                let ink = ui.surface.text_color();
                let muted = ui.surface.secondary_color();
                ui.painter().text(vec2(x, mid - 18.), &title, ink);
                ui.painter().text(vec2(x, mid + 1.), &artist, muted);
                ui.row_in_rect("mini-transport", buttons, |ui| {
                    ui.spacing = 4.;
                    self.transport_buttons(ui, app, show.previous, show.next);
                });
            });
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_glass::input::{Event, Modifiers};

    #[test]
    fn placement_keeps_negative_origins_and_clamps_to_the_work_area() {
        assert_eq!(fit(-1540, -1920, 0, 368, 0), (-1540, 368));
        assert_eq!(fit(-80, -1920, 0, 368, 0), (-368, 368));
        assert_eq!(fit(-1540, 0, 1920, 368, 0), (0, 368));
        assert_eq!(fit(870, 0, 1040, 224, 32), (784, 224));
        assert_eq!(fit(-2900, 24, 1944, 5120, 16), (24, 1904));
    }

    #[test]
    fn the_pin_has_its_own_shortcut_target_and_leaves_space_to_drag() {
        use am_config::WindowButtons;
        let mut ctx = Context::new();
        ctx.set_accessibility(true);
        let mut time = 0.;
        for style in [
            WindowButtons::Windows,
            WindowButtons::Mac,
            WindowButtons::System,
        ] {
            let mut draw = |ctx: &mut Context, events: &[Event]| {
                time += 1. / 60.;
                ctx.begin_frame(vec2(MIN.0, MIN.1), 1.25, time, events);
                let actions = title_controls(ctx, style, false);
                ctx.end_frame();
                actions
            };
            assert_eq!(draw(&mut ctx, &[]), (false, false));
            let pin = ctx
                .access_nodes()
                .iter()
                .find(|node| node.label == tr("Keep on Top"))
                .unwrap();
            let right = shell::title_insets(style).1;
            assert!(MIN.0 - right - pin.rect.max.x >= 54.);
            ctx.move_focus_to(pin.id);
            assert_eq!(draw(&mut ctx, &[Event::Key(Key::Space)]), (false, true));
            assert!(!ctx.input.take_key(Key::Space));
        }
    }

    #[test]
    fn toggling_the_mini_player_is_distinct_from_mute_and_key_repeat() {
        let key = Key::Char('m');
        let held = Modifiers {
            command: true,
            shift: true,
            ..Default::default()
        };
        let pressed = |events: &[Event]| {
            let mut ctx = Context::new();
            ctx.begin_frame(vec2(360., 112.), 1., 0., events);
            shortcut(&mut ctx.input)
        };
        assert!(!pressed(&[Event::Key(key)]));
        assert!(!pressed(&[Event::Modifiers(held), Event::KeyRepeat(key)]));
        assert!(pressed(&[
            Event::Modifiers(held),
            Event::Key(key),
            Event::Modifiers(Modifiers::default())
        ]));
    }
}
