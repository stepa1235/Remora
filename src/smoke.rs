//! Two isolated clients, synthetic RGB and audio, and an in-memory input sink.
//! Never expose a real capture or input device from this feature.
mod peer;
use super::*;
use events::Event;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicI32, Ordering},
    },
    time::Duration,
};

static RECEIVED: Mutex<Vec<Event>> = Mutex::new(Vec::new());
pub fn observe(event: Event) {
    RECEIVED.lock().unwrap().push(event);
}

fn snapshot(app: &App, label: &str) {
    if let Some(dir) = std::env::var_os("REMORA_SNAPSHOTS") {
        let path = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&path).unwrap();
        let image = app.window().take_snapshot().unwrap();
        if label == "view" && app.get_frame().size().width == 320 {
            // A 320 px test image must also cover the left side of a
            // larger viewport, where the synthetic purple background is.
            let x = image.width() / 4;
            let y = image.height() / 2;
            let pixel = image.as_slice()[(y * image.width() + x) as usize];
            assert!(pixel.b > 30, "frame did not scale up to the input area");
        }
        image::save_buffer(
            path.join(format!("{label}.png")),
            image.as_bytes(),
            image.width(),
            image.height(),
            image::ColorType::Rgba8,
        )
        .unwrap();
    }
}

fn check_toolbar(app: &App) {
    use slint::platform::{Key, WindowEvent};
    let initial = app.get_tools_open();
    for expected in [!initial, initial] {
        app.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::F8.into(),
        });
        app.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::F8.into(),
        });
        assert_eq!(
            app.get_tools_open(),
            expected,
            "F8 should toggle the toolbar locally"
        );
    }
}

// Exercise the hit target itself. Calling the callback directly misses
// regressions where the keyboard focus scope consumes the first press.
fn click(app: &App, x: f32, y: f32) {
    use slint::platform::{PointerEventButton, WindowEvent::*};
    let position = slint::LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    for event in [
        PointerMoved { position },
        PointerPressed { position, button },
        PointerReleased { position, button },
    ] {
        app.window().dispatch_event(event);
    }
}

/// Exercise the actual Slint event handlers on the synthetic image. Lose and
/// regain focus in one turn, while a key is held. No OS input is generated.
fn exercise_focus(app: &App) {
    use slint::platform::{PointerEventButton, WindowEvent::*};
    let window = app.window();
    let size = window.size().to_logical(window.scale_factor());
    let position = slint::LogicalPosition::new(size.width / 2., size.height / 2.);
    let button = PointerEventButton::Left;
    for event in [
        WindowActiveChanged(true),
        PointerPressed { position, button },
        PointerReleased { position, button },
        PointerMoved {
            position: slint::LogicalPosition::new(position.x + 12., position.y),
        },
        KeyPressed { text: "w".into() },
        WindowActiveChanged(false),
        WindowActiveChanged(true),
        // Restoring focus alone must not reactivate control.
        KeyReleased { text: "w".into() },
        KeyPressed { text: "z".into() },
        KeyReleased { text: "z".into() },
        PointerMoved { position },
    ] {
        window.dispatch_event(event);
    }
}

fn check_input(received: &[Event], control: bool) {
    use Event::*;
    if !control {
        assert!(received.is_empty());
        return;
    }
    let [
        Move(x, _),
        Button(1, true),
        Move(..),
        Button(1, false),
        moves @ ..,
        Key(key, true),
        Release,
        Move(32768, 65535),
        Button(1, true),
        Key(direct, true),
        Scroll(-1),
        Release,
    ] = received
    else {
        panic!("unexpected input events: {received:?}");
    };
    assert_eq!(key, "w");
    assert_eq!(direct, "a");
    // Slint also issues a hover refresh on button-up. The network queue
    // may coalesce it with the subsequent unpressed pointer movement.
    assert!(moves.iter().all(|e| matches!(e, Move(..))));
    assert!(matches!(moves.last(), Some(Move(next, _)) if next > x));
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let flag = |name: &str| std::env::args().any(|a| a == name);
    if flag("--peer-host") || flag("--peer-viewer") {
        return peer::run(flag("--peer-host"), flag("--nvenc"));
    }
    let portal = flag("--portal");
    let requested = flag("--control");
    let partial = flag("--portal-view-only");
    let cancel_picker = flag("--portal-cancel");
    assert!(!partial || (portal && requested));
    assert!(!cancel_picker || portal);
    let control = requested && !partial;
    let invite = flag("--invite");
    let by_id = flag("--id");
    assert!(!(invite && by_id));
    let quic = flag("--quic");
    assert!(!quic || by_id, "--quic requires --id");
    let blocked = flag("--udp-blocked");
    assert!(!blocked || quic, "--udp-blocked requires --quic");
    let method = if by_id {
        ShareKind::Id
    } else if invite {
        ShareKind::Link
    } else {
        ShareKind::Ip
    };
    let audio = flag("--audio");
    let early_reject = flag("--early-reject");
    let withdraw = flag("--withdraw");
    let reject = flag("--reject") || early_reject || withdraw;
    let panel = if flag("--panel=1") {
        1
    } else if flag("--panel=2") {
        2
    } else {
        0
    };
    let nvenc = flag("--nvenc");
    let extended = flag("--extended");
    let limit = if extended { 300 } else { 200 };
    let (profile, width) = if flag("--game") {
        (1, 1920)
    } else if flag("--detail") {
        (2, 2560)
    } else {
        (0, 320)
    };
    let ip = if flag("--ipv6") { "::1" } else { "127.0.0.1" };
    let host = App::new()?;
    let viewer = App::new()?;
    for app in [&host, &viewer] {
        session::install(app);
        app.set_hardware(nvenc);
        app.set_system_ru(!flag("--english"));
        app.set_panel(panel);
        app.set_profile(profile);
        app.set_version(env!("CARGO_PKG_VERSION").into());
        app.set_addresses(
            std::rc::Rc::new(slint::VecModel::from(vec![
                "192.0.2.10".into(),
                "2001:db8::1234".into(),
            ]))
            .into(),
        );
        app.show()?;
    }
    let h = host.as_weak();
    let v = viewer.as_weak();
    let state = Arc::new(AtomicI32::new(0));
    std::thread::spawn(move || {
        for tick in 1..=limit {
            std::thread::sleep(Duration::from_millis(100));
            let (h, v, step) = (h.clone(), v.clone(), state.clone());
            if slint::invoke_from_event_loop(move || {
                let (Some(host), Some(viewer)) = (h.upgrade(), v.upgrade()) else {
                    return;
                };
                match tick {
                    2 => {
                        snapshot(&viewer, "home");
                        // Sidebar: 12 px padding, 58 px header, 6 px gaps
                        // and three 40 px actions. Coordinates are logical.
                        click(&viewer, 64., 188.);
                        assert_eq!(viewer.get_page(), 2, "first click must activate Settings");
                    }
                    3 => {
                        snapshot(&viewer, "settings");
                        viewer.set_page(1);
                    }
                    4 => {
                        snapshot(&viewer, "addresses");
                        viewer.set_checked(true);
                        viewer.set_no_releases(true);
                        viewer.set_page(3);
                        if invite {
                            host.set_addresses(
                                std::rc::Rc::new(slint::VecModel::from(vec![ip.into()])).into(),
                            );
                        }
                        host.invoke_start(true, "".into(), method);
                    }
                    5 => {
                        snapshot(&viewer, "updates");
                        viewer.set_page(0);
                    }
                    7 => {
                        snapshot(&host, "listen");
                        let address = if invite || by_id {
                            use slint::Model;
                            assert_eq!(host.get_by_link(), invite);
                            assert_eq!(host.get_by_id(), by_id);
                            assert_eq!(host.get_udp_available(), quic);
                            host.get_listen_targets()
                                .row_data(0)
                                .expect("missing invitation")
                        } else {
                            ip.into()
                        };
                        viewer.invoke_start(false, address, ShareKind::Ip);
                    }
                    _ => {}
                }
                let stages = (host.get_stage(), viewer.get_stage());
                assert!(
                    tick < limit,
                    "timeout {stages:?} {} {}",
                    host.get_message(),
                    viewer.get_message()
                );
                let set = |n| step.store(n, Ordering::Relaxed);
                let count = audio::TEST_PACKETS.load(Ordering::Acquire);
                match (step.load(Ordering::Relaxed), stages) {
                    (0, (2, 2)) => {
                        use slint::Model;
                        assert_eq!(host.get_listen_targets().row_count(), 0);
                        assert_eq!(viewer.get_by_link(), invite);
                        assert_eq!(viewer.get_by_id(), by_id);
                        assert_eq!(host.get_code(), viewer.get_code());
                        let expected = if quic && !blocked { "QUIC" } else { "TCP" };
                        assert_eq!(host.get_protocol(), expected);
                        assert_eq!(viewer.get_protocol(), expected);
                        println!("PASS direct {expected}");
                        assert_eq!(viewer.get_code().len(), 14);
                        assert!(!host.get_grant() && !host.get_sound_grant());
                        assert_eq!(host.get_portal_mode(), portal);
                        host.set_grant(requested);
                        host.set_sound_grant(audio);
                        snapshot(&host, "confirm");
                        if early_reject {
                            host.invoke_stop();
                            set(-2);
                        } else {
                            if withdraw {
                                viewer.invoke_confirm();
                            } else {
                                host.invoke_confirm();
                            }
                            set(tick + 4);
                        }
                    }
                    (deadline, (3, 2) | (2, 3)) if deadline > 0 && tick >= deadline => {
                        assert_eq!(count, 0);
                        assert_eq!(viewer.get_frame().size().width, 0);
                        assert!(RECEIVED.lock().unwrap().is_empty());
                        if reject {
                            viewer.invoke_stop();
                            set(-2);
                        } else {
                            viewer.invoke_confirm();
                            set(-1);
                        }
                    }
                    (-1, (5, 5)) => {
                        assert!(portal);
                        assert_eq!(count, 0);
                        assert!(RECEIVED.lock().unwrap().is_empty());
                        assert_eq!(viewer.get_frame().size().width, 0);
                        assert!(!host.get_interactive() && !viewer.get_interactive());
                        snapshot(&host, "picker");
                        println!("PASS waiting for system permission");
                        if cancel_picker {
                            viewer.invoke_stop();
                            set(-2);
                        } else {
                            set(-6);
                        }
                    }
                    (phase @ (-6 | -1), (4, 4)) if viewer.get_frame().size().width == width => {
                        assert_eq!(phase == -6, portal);
                        assert!(!cancel_picker);
                        assert_eq!(host.get_interactive(), control);
                        assert_eq!(host.get_grant(), requested);
                        assert_eq!(viewer.get_tools_open(), panel != 2);
                        check_toolbar(&viewer);
                        assert_eq!(viewer.get_interactive(), control);
                        assert_eq!(viewer.get_audio_on(), audio);
                        assert!(
                            viewer
                                .get_stats()
                                .contains(if nvenc { "NVENC" } else { "OpenH264" }),
                            "{}",
                            viewer.get_stats()
                        );
                        exercise_focus(&viewer);
                        viewer.invoke_point(0.5, 1.0);
                        viewer.invoke_button(1, true);
                        viewer.invoke_keyboard("a".into(), true);
                        viewer.invoke_wheel(-1);
                        viewer.invoke_release_input();
                        set(if extended {
                            -tick - 170
                        } else if profile == 0 {
                            -3
                        } else {
                            -tick - 60
                        });
                    }
                    (deadline, (4, 4)) if deadline < -60 => {
                        if tick % 10 == 0 {
                            println!(
                                "STATS sender {} | viewer {}",
                                host.get_stats(),
                                viewer.get_stats()
                            );
                            println!(
                                "LINK response_ms={} target_kbps={} frames={} adapted={}",
                                host.get_response_ms(),
                                host.get_target_kbps(),
                                host.get_window_frames(),
                                host.get_adapted()
                            );
                        }
                        if tick >= -deadline {
                            set(-3);
                        }
                    }
                    (-3, (4, 4))
                        if viewer.get_stats().contains("FPS")
                            && host.get_response_ms() > 0
                            && (!audio || count >= 3)
                            && (!control
                                || RECEIVED
                                    .lock()
                                    .unwrap()
                                    .ends_with(&[Event::Scroll(-1), Event::Release])) =>
                    {
                        let received = RECEIVED.lock().unwrap();
                        check_input(&received, control);
                        assert!((2..=12).contains(&host.get_window_frames()));
                        assert!(host.get_target_kbps() > 0);
                        println!(
                            "PASS {ip}, events={}, opus={count}, {}",
                            received.len(),
                            viewer.get_stats()
                        );
                        snapshot(&host, "sharing");
                        snapshot(&viewer, "view");
                        if control {
                            host.invoke_stop_control();
                            assert!(!host.get_interactive());
                        }
                        if audio {
                            viewer.invoke_sound_action();
                            assert!(viewer.get_muted());
                            viewer.invoke_sound_action();
                            assert!(!viewer.get_muted());
                            host.invoke_sound_action();
                        } else {
                            assert_eq!(count, 0);
                        }
                        set(-4);
                    }
                    (-4, (4, 4)) if !viewer.get_audio_on() && !viewer.get_interactive() => {
                        assert!(!viewer.get_audio_failed());
                        assert!(!host.get_audio_on());
                        viewer.invoke_keyboard("b".into(), true);
                        viewer.invoke_point(0.7, 0.9);
                        set(-5);
                    }
                    (-5, (4, 4)) => {
                        check_input(&RECEIVED.lock().unwrap(), control);
                        let size = viewer.get_frame().size();
                        assert!(
                            size.width == width
                                || (profile != 0 && matches!(size.width, 1280 | 640))
                        );
                        assert_eq!(size.width * 9, size.height * 16);
                        snapshot(&viewer, "revoked");
                        host.invoke_stop();
                        set(-2);
                    }
                    (-2, (0, 0)) => {
                        assert_eq!(viewer.get_frame().size().width, 0);
                        assert!(!host.get_grant() && !host.get_sound_grant());
                        for app in [&host, &viewer] {
                            assert!(app.get_peer().is_empty() && app.get_code().is_empty());
                            let message = app.get_message();
                            assert!(
                                message.is_empty()
                                    || message.starts_with("Собеседник завершил")
                                    || message.starts_with("The other device ended"),
                                "unexpected session end: {message}"
                            );
                        }
                        if reject || cancel_picker {
                            assert_eq!(count, 0);
                            assert!(RECEIVED.lock().unwrap().is_empty());
                        }
                        println!("PASS approval, stop, clear (reject={reject})");
                        slint::quit_event_loop().unwrap();
                    }
                    _ => {}
                }
            })
            .is_err()
            {
                break;
            }
        }
    });
    slint::run_event_loop_until_quit()?;
    Ok(())
}
