//! One side of the process-level compatibility check in tests/interop.py.
//! This module is excluded from production, and smoke builds cannot connect
//! to non-loopback addresses or open real input, capture or audio devices.
use super::*;
use std::io::{self, Write};

fn report(line: &str) {
    println!("{line}");
    io::stdout().flush().unwrap();
}

pub fn run(host: bool, prefer_nvenc: bool) -> Result<(), Box<dyn std::error::Error>> {
    let ui = App::new()?;
    session::install(&ui);
    ui.set_hardware(prefer_nvenc);
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.show()?;
    ui.invoke_start(host, "127.0.0.1".into(), ShareKind::Ip);
    let (permit, approved) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        if io::stdin().read_line(&mut line).is_ok() {
            let _ = permit.send(line.trim().to_owned());
        }
    });
    let weak = ui.as_weak();
    let mut listening = false;
    let mut compared = false;
    let mut verified = false;
    let mut ended = false;
    let start = std::time::Instant::now();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(40),
        move || {
            let app = weak.unwrap();
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "timeout at stage {}",
                app.get_stage()
            );
            match app.get_stage() {
                1 if host && !listening && app.get_families().contains("IPv4") => {
                    report("LISTEN");
                    listening = true;
                }
                2 => {
                    if !compared {
                        assert!(!app.get_grant() && !app.get_sound_grant());
                        report(&format!("COMPARE {}", app.get_code()));
                        compared = true;
                    }
                    if let Ok(code) = approved.try_recv() {
                        assert_eq!(code, app.get_code().as_str());
                        assert!(RECEIVED.lock().unwrap().is_empty());
                        assert_eq!(audio::TEST_PACKETS.load(Ordering::Acquire), 0);
                        assert_eq!(app.get_frame().size().width, 0);
                        if host {
                            app.set_grant(true);
                            app.set_sound_grant(true);
                        }
                        app.invoke_confirm();
                    }
                }
                4 if host && !verified => {
                    let received = RECEIVED.lock().unwrap();
                    if received.len() >= 3 {
                        assert_eq!(
                            *received,
                            [
                                Event::Move(32768, 65535),
                                Event::Button(1, true),
                                Event::Release
                            ]
                        );
                        app.invoke_stop_control();
                        app.invoke_sound_action();
                        verified = true;
                        report("REVOKED");
                    }
                }
                4 if !host && !verified && app.get_stats().contains("FPS") => {
                    assert!(app.get_interactive() && app.get_audio_on());
                    assert_eq!(app.get_frame().size().width, 320);
                    let packets = audio::TEST_PACKETS.load(Ordering::Acquire);
                    assert!(packets >= 3);
                    report(&format!("RECEIVED {} Opus {packets}", app.get_stats()));
                    app.invoke_point(0.5, 1.0);
                    app.invoke_button(1, true);
                    app.invoke_release_input();
                    verified = true;
                }
                4 if !host
                    && verified
                    && !ended
                    && !app.get_interactive()
                    && !app.get_audio_on() =>
                {
                    assert!(!app.get_audio_failed());
                    app.invoke_stop();
                    ended = true;
                }
                0 => {
                    assert!(
                        verified && (host || ended),
                        "unexpected disconnect: {}",
                        app.get_message()
                    );
                    assert!(!app.get_grant() && !app.get_sound_grant());
                    assert_eq!(app.get_frame().size().width, 0);
                    report("PASS interop");
                    slint::quit_event_loop().unwrap();
                }
                _ => {}
            }
        },
    );
    slint::run_event_loop_until_quit()?;
    Ok(())
}
