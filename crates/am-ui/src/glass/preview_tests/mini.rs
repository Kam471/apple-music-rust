use super::*;
use rust_glass::context::HostCommand;
use rust_glass::input::{Event, Key, Modifiers};

fn told(ctx: &mut Context) -> Vec<Option<Vec2>> {
    let commands = std::mem::take(&mut ctx.host_commands);
    let sizes = commands.into_iter().filter_map(|command| match command {
        HostCommand::Mini(size) => Some(size),
        _ => None,
    });
    sizes.collect()
}

fn step(app: &mut GlassApp, ctx: &mut Context, width: f32, events: &[Event]) {
    ctx.begin_frame(vec2(width, 700.0), 1.0, 0.0, events);
    app.follow_mini(ctx);
    ctx.end_frame();
}

#[tokio::test]
async fn the_keys_open_and_close_the_mini_player() {
    if !super::super::mini::OFFERED {
        return;
    }
    let services = services().await;
    let mut app = preview_app(services.clone());
    let mut ctx = Context::new();
    let held = Modifiers {
        command: true,
        shift: true,
        ..Default::default()
    };
    let keys = [
        Event::Modifiers(held),
        Event::Key(Key::Char('m')),
        Event::Modifiers(Modifiers::default()),
    ];
    step(&mut app, &mut ctx, 1200.0, &keys);
    assert!(app.is_mini());
    assert!(matches!(told(&mut ctx)[..], [Some(_)]));
    step(&mut app, &mut ctx, 320.0, &keys);
    assert_eq!(told(&mut ctx), [None]);
    // Its size is not saved as the one of the window until that is back.
    step(&mut app, &mut ctx, 320.0, &[]);
    assert!(app.is_mini());
    step(&mut app, &mut ctx, 1200.0, &[]);
    assert!(!app.is_mini());
    services.engine.shutdown();
}

#[tokio::test]
async fn the_mini_player_waits_for_the_full_screen_to_end() {
    if !super::super::mini::OFFERED {
        return;
    }
    let services = services().await;
    let mut app = preview_app(services.clone());
    let mut ctx = Context::new();
    app.enter_full_screen(&mut ctx);
    app.open_mini(&mut ctx);
    assert!(!app.fills_screen() && !app.is_mini());
    assert!(told(&mut ctx).is_empty(), "not while the window comes back");
    services.engine.shutdown();
}

#[tokio::test]
#[ignore = "requires a GPU; writes visual previews under target/ui-previews"]
async fn a_double_click_changes_the_form_of_the_mini_player() {
    if !super::super::mini::OFFERED {
        return;
    }
    let services = services().await;
    for dark in [true, false] {
        let mut app = preview_app(services.clone());
        app.app.lock().dark = dark;
        let look = if dark { "dark" } else { "light" };
        for (name, width, height) in [("bar", 320, 72), ("cover", 240, 340)] {
            let mut host = Headless::new(width * 2, height * 2, 2.0).expect("GPU renderer");
            host.ctx.set_accessibility(true);
            app.setup(&mut host.ctx);
            let cover = host.ctx.add_image(256, 256, cover_pixels());
            app.covers = Default::default();
            app.covers
                .insert("preview://cover/800/800".into(), cover, None);
            if name == "bar" {
                app.open_mini(&mut host.ctx);
            }
            let on_text = if name == "bar" {
                vec2(120.0, 40.0)
            } else {
                vec2(120.0, 120.0)
            };
            host.step(&mut app, 1.0 / 60.0, &[Event::PointerMoved(on_text)]);
            host.settle(&mut app, 1.0);
            save_preview(&host, width * 2, height * 2, &format!("mini-{name}-{look}"));
            let labels: Vec<_> = host
                .ctx
                .access_nodes()
                .iter()
                .map(|n| n.label.clone())
                .collect();
            for label in ["Show Window", "Play", "Next", "Add to Favourites"] {
                assert!(labels.iter().any(|l| l == tr(label)), "{label} in {name}");
            }
            told(&mut host.ctx);
            for _ in 0..2 {
                for event in [Event::PointerDown, Event::PointerUp] {
                    host.step(&mut app, 1.0 / 60.0, &[event]);
                }
            }
            assert!(matches!(told(&mut host.ctx)[..], [Some(_)]), "{name}");
        }
    }
    services.engine.shutdown();
}
