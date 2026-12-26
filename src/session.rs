use crate::{
    App, capture,
    events::{self, Event, Queue},
    input::Controller,
    wire,
};
use slint::{ComponentHandle, Weak};
use std::{
    io,
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

const PORT: u16 = 48952;
#[derive(Default)]
struct Control {
    socket: Option<TcpStream>,
    approved: bool,
    grant: bool,
    events: Queue,
    stopped: bool,
}
impl Control {
    fn stop(&mut self) {
        self.stopped = true;
        if let Some(socket) = &self.socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}
type Shared = Arc<Mutex<Control>>;
fn check(c: &Shared) -> io::Result<()> {
    if c.lock().unwrap().stopped {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}
fn connect(c: &Shared, address: &str, host: bool) -> io::Result<TcpStream> {
    if !host {
        let ip = address
            .trim()
            .parse::<Ipv4Addr>()
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        return TcpStream::connect_timeout(&SocketAddr::from((ip, PORT)), Duration::from_secs(5));
    }
    let listener = TcpListener::bind((
        if cfg!(feature = "smoke") {
            Ipv4Addr::LOCALHOST
        } else {
            Ipv4Addr::UNSPECIFIED
        },
        PORT,
    ))?;
    listener.set_nonblocking(true)?;
    for _ in 0..1200 {
        check(c)?;
        match listener.accept() {
            Ok((s, _)) => return Ok(s),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(100))
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

fn run(ui: &Weak<App>, c: &Shared, address: &str, host: bool) -> io::Result<()> {
    let s = connect(c, address, host)?;
    let peer = s.peer_addr()?.ip();
    c.lock().unwrap().socket = Some(s.try_clone()?);
    check(c)?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    let (mut wire, code) = wire::handshake(s, host)?;
    let _ = ui.upgrade_in_event_loop(move |app| {
        app.set_peer(format!("{peer}   •   {code}").into());
        app.set_stage(2);
    });
    for _ in 0..600 {
        check(c)?;
        if c.lock().unwrap().approved {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if !c.lock().unwrap().approved {
        return Err(io::ErrorKind::TimedOut.into());
    }
    check(c)?;
    let socket = c.lock().unwrap().socket.as_ref().unwrap().try_clone()?;
    socket.set_read_timeout(Some(Duration::from_secs(65)))?;
    let mut controller = None;
    let interactive = if host {
        if wire.recv()? != b"confirmed" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        check(c)?;
        let grant = c.lock().unwrap().grant;
        if grant && !cfg!(feature = "smoke") {
            controller = Controller::new()
                .map_err(|e| eprintln!("Input unavailable: {e}"))
                .ok();
        }
        let allowed = grant && (controller.is_some() || cfg!(feature = "smoke"));
        wire.send(if allowed { b"control" } else { b"confirmed" })?;
        allowed
    } else {
        wire.send(b"confirmed")?;
        match wire.recv()?.as_slice() {
            b"confirmed" => false,
            b"control" => true,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    };
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    let _ = ui.upgrade_in_event_loop(move |app| {
        app.set_interactive(interactive);
        app.set_stage(4);
    });
    loop {
        check(c)?;
        if host {
            let frame = if cfg!(feature = "smoke") {
                let mut buf = Vec::new();
                image::codecs::jpeg::JpegEncoder::new(&mut buf)
                    .encode_image(&image::RgbImage::from_pixel(
                        320,
                        180,
                        image::Rgb([136, 85, 246]),
                    ))
                    .unwrap();
                buf
            } else {
                capture::frame()?
            };
            check(c)?;
            wire.send(&frame)?;
            let reply = wire.recv()?;
            if interactive {
                for event in events::parse(&reply)? {
                    check(c)?;
                    if let Some(device) = controller.as_mut() {
                        device.apply(&event)?;
                    }
                    #[cfg(feature = "smoke")]
                    crate::smoke::observe(event);
                }
            } else if reply != b"next" {
                return Err(io::ErrorKind::InvalidData.into());
            }
            thread::sleep(Duration::from_millis(80));
        } else {
            let rgb = capture::decode(&wire.recv()?)?;
            let (tx, rx) = mpsc::channel();
            let _ = ui.upgrade_in_event_loop(move |app| {
                let buf = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(
                    rgb.as_raw(),
                    rgb.width(),
                    rgb.height(),
                );
                app.set_frame(slint::Image::from_rgb8(buf));
                let _ = tx.send(());
            });
            rx.recv_timeout(Duration::from_secs(5))
                .map_err(|_| io::ErrorKind::TimedOut)?;
            if interactive {
                let batch = c.lock().unwrap().events.take();
                wire.send(&batch)?;
            } else {
                wire.send(b"next")?;
            }
        }
    }
}

pub fn install(ui: &App) {
    let current = Arc::new(Mutex::new(Shared::default()));
    let start = current.clone();
    let weak = ui.as_weak();
    ui.on_start(move |host, address| {
        let Some(app) = weak.upgrade() else { return };
        if app.get_stage() != 0 {
            return;
        }
        let c = Shared::default();
        *start.lock().unwrap() = c.clone();
        app.set_host(host);
        app.set_grant(false);
        app.set_interactive(false);
        app.set_message("".into());
        app.set_stage(1);
        let ui = weak.clone();
        thread::spawn(move || {
            let result = run(&ui, &c, &address, host);
            let stopped = c.lock().unwrap().stopped;
            c.lock().unwrap().stop();
            let _ = ui.upgrade_in_event_loop(move |app| {
                app.set_interactive(false);
                app.set_grant(false);
                app.set_stage(0);
                app.set_frame(Default::default());
                app.set_peer("".into());
                if !stopped && let Err(e) = result {
                    let msg = match e.kind() {
                        io::ErrorKind::InvalidInput => {
                            ("Введите IPv4-адрес", "Enter an IPv4 address")
                        }
                        io::ErrorKind::AddrInUse => ("Порт 48952 занят", "Port 48952 is busy"),
                        io::ErrorKind::TimedOut => ("Время ожидания истекло", "Timed out"),
                        _ => ("Сеанс прерван", "Session interrupted"),
                    };
                    app.set_message(
                        format!("{} • {e}", if app.get_ru() { msg.0 } else { msg.1 }).into(),
                    );
                }
            });
        });
    });
    let approval = current.clone();
    let weak = ui.as_weak();
    ui.on_confirm(move || {
        if let Some(app) = weak.upgrade() {
            let slot = approval.lock().unwrap();
            let mut session = slot.lock().unwrap();
            session.grant = app.get_host() && app.get_grant();
            session.approved = true;
        }
    });
    let target = current.clone();
    let weak = ui.as_weak();
    let queue = std::rc::Rc::new(move |event: Event| {
        if let Some(app) = weak.upgrade()
            && app.get_stage() == 4
            && !app.get_host()
            && app.get_interactive()
        {
            target.lock().unwrap().lock().unwrap().events.push(event);
        }
    });
    let q = queue.clone();
    ui.on_point(move |x, y| {
        let normalize = |v: f32| (v.clamp(0., 1.) * 65535.).round() as u16;
        q(Event::Move(normalize(x), normalize(y)));
    });
    let q = queue.clone();
    ui.on_button(move |b, down| q(Event::Button(b as u8, down)));
    let q = queue.clone();
    ui.on_keyboard(move |k, down| q(Event::Key(k.to_string(), down)));
    let q = queue.clone();
    ui.on_wheel(move |dy| q(Event::Scroll(dy as i8)));
    ui.on_release_input(move || queue(Event::Release));
    let cancel = current.clone();
    ui.on_stop(move || cancel.lock().unwrap().lock().unwrap().stop());
    let tray = ui.get_has_tray();
    ui.window().on_close_requested(move || {
        current.lock().unwrap().lock().unwrap().stop();
        if !tray {
            let _ = slint::quit_event_loop();
        }
        slint::CloseRequestResponse::HideWindow
    });
}
