use super::*;
use std::time::Duration;
pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let host = App::new()?;
    let viewer = App::new()?;
    for app in [&host, &viewer] {
        session::install(app);
        app.show()?;
    }
    host.invoke_start(true, "".into());
    let timer = slint::Timer::default();
    let tick = std::cell::Cell::new(0);
    let step = std::cell::Cell::new(0);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(100),
        move || {
            tick.set(tick.get() + 1);
            let t = tick.get();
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
            match (step.get(), stages) {
                (0, (2, 2)) => {
                    assert_eq!(host.get_peer(), viewer.get_peer());
                    host.invoke_confirm();
                    step.set(t + 5);
                }
                (deadline, (2, 2)) if deadline > 0 && t >= deadline => {
                    assert_eq!(viewer.get_frame().size().width, 0);
                    viewer.invoke_confirm();
                    step.set(-1);
                }
                (-1, (4, 4)) if viewer.get_frame().size().width == 320 => {
                    host.invoke_stop();
                    step.set(-2);
                }
                (-2, (0, 0)) => {
                    assert_eq!(viewer.get_frame().size().width, 0);
                    println!("PASS: matching codes, approval gate, 320x180 frame, stop and clear");
                    slint::quit_event_loop().unwrap();
                }
                _ => {}
            }
        },
    );
    slint::run_event_loop_until_quit()?;
    Ok(())
}
