use super::*;
use events::Event;
static RECEIVED: std::sync::Mutex<Vec<Event>> = std::sync::Mutex::new(Vec::new());
pub fn observe(event: Event) {
    RECEIVED.lock().unwrap().push(event);
}
use std::time::Duration;
pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let control = std::env::args().any(|a| a == "--control");
    let host = App::new()?;
    let viewer = App::new()?;
    for app in [&host, &viewer] {
        session::install(app);
        app.show()?;
    }
    host.invoke_start(true, "".into());
    let h = host.as_weak();
    let v = viewer.as_weak();
    let state = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    std::thread::spawn(move || {
        for t in 1..=100 {
            std::thread::sleep(Duration::from_millis(100));
            let (h, v, step) = (h.clone(), v.clone(), state.clone());
            if slint::invoke_from_event_loop(move || {
                let (Some(host), Some(viewer)) = (h.upgrade(), v.upgrade()) else {
                    return;
                };
                if t == 4 {
                    viewer.invoke_start(false, "127.0.0.1".into());
                }
                let stages = (host.get_stage(), viewer.get_stage());
                assert!(
                    t < 100,
                    "timeout {stages:?} {} {}",
                    host.get_message(),
                    viewer.get_message()
                );
                match (step.load(std::sync::atomic::Ordering::Relaxed), stages) {
                    (0, (2, 2)) => {
                        assert_eq!(host.get_peer(), viewer.get_peer());
                        host.set_grant(control);
                        host.invoke_confirm();
                        step.store(t + 5, std::sync::atomic::Ordering::Relaxed);
                    }
                    (deadline, (2, 2)) if deadline > 0 && t >= deadline => {
                        assert_eq!(viewer.get_frame().size().width, 0);
                        viewer.invoke_confirm();
                        step.store(-1, std::sync::atomic::Ordering::Relaxed);
                    }
                    (-1, (4, 4)) if viewer.get_frame().size().width == 320 => {
                        assert_eq!(viewer.get_interactive(), control);
                        viewer.invoke_point(0.5, 1.0);
                        viewer.invoke_button(1, true);
                        viewer.invoke_keyboard("a".into(), true);
                        viewer.invoke_wheel(-1);
                        viewer.invoke_release_input();
                        step.store(-3, std::sync::atomic::Ordering::Relaxed);
                    }
                    (-3, (4, 4)) if !control || !RECEIVED.lock().unwrap().is_empty() => {
                        let received = RECEIVED.lock().unwrap();
                        if control {
                            assert_eq!(
                                *received,
                                vec![
                                    Event::Move(32768, 65535),
                                    Event::Button(1, true),
                                    Event::Key("a".into(), true),
                                    Event::Scroll(-1),
                                    Event::Release
                                ]
                            );
                        } else {
                            assert!(received.is_empty());
                        }
                        println!("PASS: control={control} received={}", received.len());
                        host.invoke_stop();
                        step.store(-2, std::sync::atomic::Ordering::Relaxed);
                    }
                    (-2, (0, 0)) => {
                        assert_eq!(viewer.get_frame().size().width, 0);
                        println!(
                            "PASS: matching codes, approval gate, 320x180 frame, stop and clear"
                        );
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
