use crate::{
    App,
    events::{Event, Queue},
    media,
    picture::Profile,
    wire,
};
use crossbeam_channel::{Receiver, Sender, bounded};
use slint::{ComponentHandle, Model, Weak};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const PORT: u16 = 48952;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const REQUEST_POLL: Duration = Duration::from_millis(40);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
const READY: &[u8] = b"ready";
#[derive(Default, Copy, Clone, Debug, PartialEq)]
pub struct Grants {
    pub control: bool,
    pub audio: bool,
}

#[derive(Default, Copy, Clone)]
pub struct Options {
    pub profile: Profile,
    pub prefer_nvenc: bool,
}

/// New object per session. A late task from the previous peer cannot
/// consume this session's permissions, input queue, or socket.
pub struct State {
    socket: Mutex<Option<TcpStream>>,
    pub stop: AtomicBool,
    pub audio_stop: AtomicBool,
    pub control_stop: AtomicBool,
    pub muted: AtomicBool,
    user_cancelled: AtomicBool,
    grant: Mutex<Option<Grants>>,
    pub events: Mutex<Queue>,
    pub wake: Receiver<()>,
    notify: Sender<()>,
    error: Mutex<Option<io::Error>>,
    pub options: Options,
}

impl State {
    pub fn new(options: Options) -> Self {
        let (notify, wake) = bounded(1);
        Self {
            socket: Mutex::new(None),
            stop: AtomicBool::new(false),
            audio_stop: AtomicBool::new(false),
            control_stop: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            user_cancelled: AtomicBool::new(false),
            grant: Mutex::new(None),
            events: Mutex::new(Queue::default()),
            wake,
            notify,
            error: Mutex::new(None),
            options,
        }
    }

    pub fn check(&self) -> io::Result<()> {
        if self.stop.load(Ordering::Acquire) {
            Err(io::ErrorKind::Interrupted.into())
        } else {
            Ok(())
        }
    }

    pub fn attach(&self, s: &TcpStream) -> io::Result<()> {
        let mut slot = self.socket.lock().unwrap();
        self.check()?;
        *slot = Some(s.try_clone()?);
        Ok(())
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        self.control_stop.store(true, Ordering::Release);
        self.audio_stop.store(true, Ordering::Release);
        if let Some(socket) = self.socket.lock().unwrap().take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let _ = self.notify.try_send(());
    }

    pub fn revoke_control(&self) {
        self.control_stop.store(true, Ordering::Release);
        let _ = self.notify.try_send(());
    }

    fn cancel(&self) {
        self.user_cancelled.store(true, Ordering::Release);
        self.shutdown();
    }

    pub fn fail(&self, e: io::Error) {
        self.error.lock().unwrap().get_or_insert(e);
        self.shutdown();
    }

    fn push(&self, event: Event) {
        if self.stop.load(Ordering::Acquire) || self.control_stop.load(Ordering::Acquire) {
            return;
        }
        self.events.lock().unwrap().push(event);
        let _ = self.notify.try_send(());
    }
}

fn endpoint(address: &str) -> io::Result<SocketAddr> {
    let address = address.trim();
    let ip: IpAddr = address.parse().map_err(|_| io::ErrorKind::InvalidInput)?;
    if ip.is_multicast()
        || ip.is_unspecified()
        || ip == IpAddr::V4(Ipv4Addr::BROADCAST)
        || (cfg!(feature = "smoke") && !ip.is_loopback())
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(SocketAddr::new(ip, PORT))
}

fn listen_v6(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None)?;
    socket.set_only_v6(true)?;
    // Match TcpListener's Unix behavior. An old accepted socket may
    // remain in TIME_WAIT when the owner opens the next request window.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.bind(&address.into())?;
    socket.listen(1)?;
    socket.set_nonblocking(true)?;
    Ok(TcpListener::from(socket))
}

#[cfg(target_os = "linux")]
fn poll_connect(socket: &socket2::Socket, timeout: Duration) -> io::Result<bool> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let timeout = Timespec::try_from(timeout).map_err(|_| io::ErrorKind::InvalidInput)?;
    Ok(poll(&mut [PollFd::new(socket, PollFlags::OUT)], Some(&timeout))? != 0)
}

#[cfg(target_os = "windows")]
fn poll_connect(socket: &socket2::Socket, timeout: Duration) -> io::Result<bool> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{
        POLLWRNORM, SOCKET, SOCKET_ERROR, WSAGetLastError, WSAPOLLFD, WSAPoll,
    };
    let mut fd = WSAPOLLFD {
        fd: SOCKET(socket.as_raw_socket() as usize),
        events: POLLWRNORM,
        ..Default::default()
    };
    let ms = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;
    // SAFETY: fd is a single writable descriptor. Its borrowed socket stays
    // alive on this thread throughout WSAPoll.
    unsafe {
        match WSAPoll(&mut fd, 1, ms) {
            SOCKET_ERROR => Err(io::Error::from_raw_os_error(WSAGetLastError().0)),
            n => Ok(n > 0),
        }
    }
}

fn wait_for_connect(
    c: &State,
    deadline: Instant,
    mut poll: impl FnMut(Duration) -> io::Result<bool>,
) -> io::Result<()> {
    loop {
        c.check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match poll(remaining.min(REQUEST_POLL)) {
            Ok(true) => return c.check(),
            Ok(false) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

// Keep one connection attempt on the session thread. Stop can drop the
// pending socket within a poll interval, before there is a stream to shut down.
fn connect_ip(c: &State, address: SocketAddr) -> io::Result<TcpStream> {
    use socket2::{Domain, Socket, Type};
    c.check()?;
    let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    let pending = match socket.connect(&address.into()) {
        Ok(()) => false,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
        #[cfg(target_os = "linux")]
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::INPROGRESS.raw_os_error()) => true,
        Err(e) => return Err(e),
    };
    if pending {
        wait_for_connect(c, Instant::now() + CONNECT_TIMEOUT, |timeout| {
            let ready = poll_connect(&socket, timeout)?;
            // Readiness can also signal a refused connection. Check SO_ERROR
            // on timeouts too, for Winsock versions that miss failure events.
            if let Some(e) = socket.take_error()? {
                return Err(e);
            }
            Ok(ready)
        })?;
    }
    c.check()?;
    socket.set_nonblocking(false)?;
    Ok(socket.into())
}

fn connect(ui: &Weak<App>, c: &State, address: &str, host: bool) -> io::Result<TcpStream> {
    if !host {
        return connect_ip(c, endpoint(address)?);
    }
    c.check()?;
    let v4 = if cfg!(feature = "smoke") {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    let v6 = if cfg!(feature = "smoke") {
        Ipv6Addr::LOCALHOST
    } else {
        Ipv6Addr::UNSPECIFIED
    };
    let ipv4 = TcpListener::bind((v4, PORT)).and_then(|listener| {
        listener.set_nonblocking(true)?;
        Ok(listener)
    });
    let ipv6 = listen_v6(SocketAddr::from((v6, PORT)));
    let (primary, secondary, families) = match (ipv4, ipv6) {
        (Ok(v4), Ok(v6)) => (v4, Some(v6), "IPv4  ·  IPv6"),
        (Ok(v4), Err(_)) => (v4, None, "IPv4"),
        (Err(_), Ok(v6)) => (v6, None, "IPv6"),
        (Err(e), Err(_)) => return Err(e),
    };
    ui.upgrade_in_event_loop(move |app| {
        app.set_families(families.into());
        let reachable: Vec<_> = app
            .get_addresses()
            .iter()
            .filter(|s| {
                s.parse::<IpAddr>()
                    .is_ok_and(|ip| families.contains(if ip.is_ipv4() { "IPv4" } else { "IPv6" }))
            })
            .collect();
        app.set_addresses(std::rc::Rc::new(slint::VecModel::from(reachable)).into());
    })
    .map_err(io::Error::other)?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(120) {
        c.check()?;
        for listener in std::iter::once(&primary).chain(secondary.as_ref()) {
            match listener.accept() {
                Ok((s, _)) => {
                    s.set_nonblocking(false)?;
                    return Ok(s);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
        let _ = c.wake.recv_timeout(REQUEST_POLL);
    }
    Err(io::ErrorKind::TimedOut.into())
}

fn run(ui: &Weak<App>, c: &State, address: &str, host: bool) -> io::Result<()> {
    let socket = connect(ui, c, address, host)?;
    let peer = socket.peer_addr()?.ip();
    c.attach(&socket)?;
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    socket.set_write_timeout(Some(Duration::from_secs(6)))?;
    let (mut wire, code) = wire::handshake(socket.try_clone()?, host)?;
    c.check()?;
    ui.upgrade_in_event_loop(move |app| {
        app.set_peer(peer.to_string().into());
        app.set_code(code.into());
        app.set_stage(2);
    })
    .map_err(io::Error::other)?;
    let grants = wait_for_approval(&socket, &mut wire, c, host, APPROVAL_TIMEOUT)?;
    media::run(ui, c, socket, wire, host, grants)
}

// Keep checking for disconnects during the comparison, including when a
// viewer has already confirmed but the owner has not. No capture, input
// device or audio device is opened until both confirmations are present.
fn wait_for_approval(
    socket: &TcpStream,
    wire: &mut wire::Wire,
    c: &State,
    host: bool,
    timeout: Duration,
) -> io::Result<Grants> {
    let deadline = Instant::now() + timeout;
    socket.set_read_timeout(Some(REQUEST_POLL))?;
    let mut viewer_ready = false;
    loop {
        c.check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let grants = *c.grant.lock().unwrap();
        if let Some(grants) = grants
            && (!host || viewer_ready)
        {
            socket.set_read_timeout(Some(remaining))?;
            if !host {
                wire.send(READY)?;
            }
            return Ok(grants);
        }
        match socket.peek(&mut [0u8; 1]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(_) if host && !viewer_ready => {
                socket.set_read_timeout(Some(remaining.min(Duration::from_secs(5))))?;
                if wire.recv_limited(READY.len())? != READY {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                viewer_ready = true;
                socket.set_read_timeout(Some(REQUEST_POLL))?;
            }
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e),
        }
    }
}

fn error_text(ru: bool, kind: io::ErrorKind) -> &'static str {
    let text = match kind {
        io::ErrorKind::InvalidInput => (
            "Проверьте IP-адрес и параметры сеанса.",
            "Check the IP address and session options.",
        ),
        io::ErrorKind::AddrInUse => (
            "Порт 48952 занят другим приложением.",
            "Another application is using port 48952.",
        ),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            ("Время ожидания истекло.", "The request timed out.")
        }
        io::ErrorKind::ConnectionRefused => (
            "Проверьте, что собеседник принимает запросы.",
            "Make sure the other device is listening.",
        ),
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe => (
            "Собеседник завершил сеанс или отклонил запрос.",
            "The other device ended or declined the session.",
        ),
        io::ErrorKind::PermissionDenied => (
            "Система отклонила запрос доступа.",
            "The system denied access.",
        ),
        io::ErrorKind::Unsupported => (
            "Захват недоступен. Проверьте конфигурацию мониторов.",
            "Capture unavailable. Check your display setup.",
        ),
        io::ErrorKind::InvalidData => (
            "Несовместимые данные. Обновите Remora на обоих устройствах.",
            "Incompatible data. Update both devices.",
        ),
        _ => (
            "Не удалось продолжить сеанс.",
            "The session could not continue.",
        ),
    };
    if ru { text.0 } else { text.1 }
}

pub fn install(ui: &App) {
    let current = Arc::new(Mutex::new(Arc::new(State::new(Options::default()))));
    let quitting = Arc::new(AtomicBool::new(false));
    let pending_quit = quitting.clone();
    let start = current.clone();
    let weak = ui.as_weak();
    ui.on_start(move |host, address| {
        let Some(app) = weak.upgrade() else { return };
        if app.get_stage() != 0 {
            return;
        }
        if !host && endpoint(&address).is_err() {
            app.set_message(error_text(app.get_ru(), io::ErrorKind::InvalidInput).into());
            return;
        }
        let c = Arc::new(State::new(Options {
            profile: Profile::from_index(app.get_profile()),
            prefer_nvenc: app.get_hardware(),
        }));
        *start.lock().unwrap() = c.clone();
        app.set_host(host);
        app.set_families("".into());
        app.set_grant(false);
        app.set_sound_grant(false);
        app.set_interactive(false);
        app.set_audio_on(false);
        app.set_muted(false);
        app.set_message("".into());
        app.set_stats("".into());
        app.set_audio_failed(false);
        app.set_stage(1);
        let ui = weak.clone();
        let pending_quit = pending_quit.clone();
        thread::spawn(move || {
            let result = run(&ui, &c, &address, host);
            c.shutdown();
            let error = c.error.lock().unwrap().take().or_else(|| result.err());
            let cancelled = c.user_cancelled.load(Ordering::Acquire);
            let _ = ui.upgrade_in_event_loop(move |app| {
                app.set_interactive(false);
                app.set_grant(false);
                app.set_sound_grant(false);
                app.set_audio_on(false);
                if app.get_expanded() {
                    app.window().set_fullscreen(false);
                    app.set_expanded(false);
                }
                app.set_stage(0);
                app.set_frame(Default::default());
                app.set_peer("".into());
                app.set_code("".into());
                if pending_quit.load(Ordering::Acquire) {
                    let _ = slint::quit_event_loop();
                    return;
                }
                if !cancelled && let Some(e) = error {
                    if !matches!(
                        e.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::BrokenPipe
                    ) {
                        eprintln!("Session ended: {e}");
                    }
                    app.set_message(error_text(app.get_ru(), e.kind()).into());
                }
            });
        });
    });
    let approval = current.clone();
    let weak = ui.as_weak();
    ui.on_confirm(move || {
        if let Some(app) = weak.upgrade()
            && app.get_stage() == 2
        {
            let slot = approval.lock().unwrap();
            let mut decision = slot.grant.lock().unwrap();
            if decision.is_none() && slot.check().is_ok() {
                *decision = Some(Grants {
                    control: app.get_host() && app.get_grant(),
                    audio: app.get_host() && app.get_sound_grant(),
                });
                app.set_stage(3);
            }
        }
    });
    let weak = ui.as_weak();
    ui.on_fullscreen(move || {
        if let Some(app) = weak.upgrade()
            && app.get_stage() == 4
            && !app.get_host()
        {
            let expanded = !app.get_expanded();
            app.window().set_fullscreen(expanded);
            app.set_expanded(expanded);
        }
    });
    let weak = ui.as_weak();
    let control = current.clone();
    ui.on_stop_control(move || {
        if let Some(app) = weak.upgrade()
            && app.get_stage() == 4
            && app.get_host()
            && app.get_interactive()
        {
            control.lock().unwrap().revoke_control();
            app.set_interactive(false);
            app.set_grant(false);
        }
    });
    let weak = ui.as_weak();
    let sound = current.clone();
    ui.on_sound_action(move || {
        let slot = sound.lock().unwrap();
        if let Some(app) = weak.upgrade()
            && app.get_stage() == 4
            && app.get_audio_on()
        {
            if app.get_host() {
                slot.audio_stop.store(true, Ordering::Release);
                app.set_audio_on(false);
            } else {
                let muted = !app.get_muted();
                slot.muted.store(muted, Ordering::Release);
                app.set_muted(muted);
            }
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
            target.lock().unwrap().push(event);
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
    ui.on_stop(move || cancel.lock().unwrap().cancel());
    let weak = ui.as_weak();
    ui.on_exit_app(move || {
        if let Some(app) = weak.upgrade()
            && app.get_stage() != 0
        {
            quitting.store(true, Ordering::Release);
            app.invoke_stop();
        } else {
            let _ = slint::quit_event_loop();
        }
    });
    let tray = ui.get_has_tray();
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        if !tray && let Some(app) = weak.upgrade() {
            app.invoke_exit_app();
            return slint::CloseRequestResponse::KeepWindowShown;
        }
        current.lock().unwrap().cancel();
        slint::CloseRequestResponse::HideWindow
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn addresses_are_numeric_unicast_only() {
        for value in [
            "",
            "http://example.org",
            "10.0.0.1:123",
            "0.0.0.0",
            "ff02::1",
            "255.255.255.255",
            "224.1.1.1",
        ] {
            assert!(endpoint(value).is_err());
        }
        assert!(endpoint(" ::1 ").unwrap().is_ipv6());
        assert_eq!(endpoint("127.0.0.1").unwrap().port(), PORT);
    }

    #[test]
    fn stopping_interrupts_an_outgoing_request_even_if_it_just_connected() {
        for ready in [false, true] {
            let c = State::new(Options::default());
            let mut polls = 0;
            let result = wait_for_connect(&c, Instant::now() + CONNECT_TIMEOUT, |timeout| {
                polls += 1;
                assert!(timeout > Duration::ZERO && timeout <= REQUEST_POLL);
                c.cancel();
                Ok(ready)
            });
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert_eq!(polls, 1);
        }
    }

    #[test]
    fn expired_connection_deadline_never_polls() {
        let c = State::new(Options::default());
        let result = wait_for_connect(&c, Instant::now(), |_| panic!("unexpected poll"));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn outgoing_loopback_connects_and_can_be_cancelled() {
        let c = State::new(Options::default());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let peer = connect_ip(&c, address).unwrap();
        assert_eq!(peer.peer_addr().unwrap(), address);
        #[cfg(target_os = "linux")]
        assert!(
            !rustix::fs::fcntl_getfl(&peer)
                .unwrap()
                .contains(rustix::fs::OFlags::NONBLOCK)
        );
        let stream = listener.accept().unwrap().0;
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        c.attach(&peer).unwrap();
        c.cancel();
        assert_eq!(stream.peek(&mut [0]).unwrap(), 0);
        assert_eq!(
            connect_ip(&c, address).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[test]
    fn outgoing_loopback_reports_refusal() {
        // Reserve a local port without listening, avoiding races with a
        // second test binding a port that was just released.
        use socket2::{Domain, Socket, Type};
        let reserved = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        reserved
            .bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())
            .unwrap();
        let address = reserved.local_addr().unwrap().as_socket().unwrap();
        let c = State::new(Options::default());
        assert_eq!(
            connect_ip(&c, address).unwrap_err().kind(),
            io::ErrorKind::ConnectionRefused
        );
    }

    #[cfg(unix)]
    #[test]
    fn ipv6_listener_reopens_after_a_session() {
        let listener = listen_v6(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = connect_ip(&State::new(Options::default()), addr).unwrap();
        let stream = listener.accept().unwrap().0;
        drop(listener);
        drop(stream);
        drop(peer);
        assert!(listen_v6(addr).is_ok());
    }
    #[test]
    fn cancelled_state_cannot_attach_or_enqueue() {
        let c = State::new(Options::default());
        c.cancel();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        assert!(c.attach(&stream).is_err());
        c.push(Event::Button(1, true));
        assert_eq!(c.events.lock().unwrap().take(), b"[]");
    }
}
