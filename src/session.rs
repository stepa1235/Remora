use crate::{
    App, ShareKind,
    connection::Stream,
    directory,
    events::{Event, Queue},
    invite::Invitation,
    media,
    picture::Profile,
    wire,
};
use crossbeam_channel::{Receiver, Sender, bounded};
use slint::{ComponentHandle, Model, Weak};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream},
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
    pub portal: bool,
}

/// New object per session. A late task from the previous peer cannot
/// consume this session's permissions, input queue, or socket.
pub struct State {
    socket: Mutex<Option<Stream>>,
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

    pub fn attach(&self, s: &Stream) -> io::Result<()> {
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
            socket.shutdown();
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

fn endpoint(address: &str) -> io::Result<(SocketAddr, Option<Invitation>)> {
    let (ip, invitation) = Invitation::parse(address)?;
    let ip = ip.to_canonical();
    if ip.is_multicast()
        || ip.is_unspecified()
        || ip == IpAddr::V4(Ipv4Addr::BROADCAST)
        || (cfg!(feature = "smoke") && !ip.is_loopback())
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok((SocketAddr::new(ip, PORT), invitation))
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

enum Request {
    Listen(ShareKind),
    Connect(SocketAddr, Option<Invitation>),
    Lookup(directory::Id),
}

impl Request {
    fn method(&self) -> ShareKind {
        match self {
            Self::Listen(kind) => *kind,
            Self::Connect(_, Some(_)) => ShareKind::Link,
            Self::Connect(_, None) => ShareKind::Ip,
            Self::Lookup(_) => ShareKind::Id,
        }
    }
}

// Stop must release the listening socket promptly even during a slow DNS or
// TLS handshake. An abandoned registration is revoked when its worker returns.
fn directory_call<T: Send + 'static>(
    c: &Arc<State>,
    task: impl FnOnce(&AtomicBool) -> Result<T, directory::Issue> + Send + 'static,
) -> io::Result<T> {
    c.check()?;
    let (tx, rx) = bounded(1);
    let worker = c.clone();
    thread::Builder::new()
        .name("remora-id".into())
        .spawn(move || {
            let _ = tx.send(task(&worker.stop));
        })?;
    loop {
        c.check()?;
        match rx.recv_timeout(REQUEST_POLL) {
            Ok(reply) => {
                c.check()?;
                return reply.map_err(io::Error::other);
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other(directory::Issue::Offline));
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn listen(
    ui: &Weak<App>,
    c: &Arc<State>,
    method: ShareKind,
) -> io::Result<(Stream, Option<Invitation>)> {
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
    let ipv6 = if method == ShareKind::Id {
        Err(io::ErrorKind::Unsupported.into())
    } else {
        listen_v6(SocketAddr::from((v6, PORT)))
    };
    let (primary, secondary, families) = match (ipv4, ipv6) {
        (Ok(v4), Ok(v6)) => (v4, Some(v6), "IPv4  ·  IPv6"),
        (Ok(v4), Err(_)) => (v4, None, "IPv4"),
        (Err(_), Ok(v6)) => (v6, None, "IPv6"),
        (Err(e), Err(_)) => return Err(e),
    };
    // Publish only the address families for which bind actually succeeded.
    // All listed links belong to the same single pending connection.
    let mut registration = if method == ShareKind::Id {
        Some(directory_call(c, directory::create)?)
    } else {
        None
    };
    let direct = registration.as_ref().is_some_and(|r| r.direct.is_some());
    let invitation = match &registration {
        Some(slot) => Some(slot.ticket.clone()),
        None if method == ShareKind::Link => Some(Invitation::new()?),
        None => None,
    };
    let display_key = if method == ShareKind::Link {
        invitation.clone()
    } else {
        None
    };
    let display_id = registration
        .as_ref()
        .map(|slot| slot.id.as_str().to_owned());
    c.check()?;
    ui.upgrade_in_event_loop(move |app| {
        app.set_families(families.into());
        app.set_udp_available(direct);
        if let Some(id) = display_id {
            app.set_listen_targets(std::rc::Rc::new(slint::VecModel::from(vec![id.into()])).into());
            return;
        }
        let reachable: Vec<slint::SharedString> = app
            .get_addresses()
            .iter()
            .filter_map(|s| s.parse::<IpAddr>().ok())
            .filter(|ip| families.contains(if ip.is_ipv4() { "IPv4" } else { "IPv6" }))
            .map(|ip| match &display_key {
                Some(key) => key.link(ip).into(),
                None => ip.to_string().into(),
            })
            .collect();
        app.set_listen_targets(std::rc::Rc::new(slint::VecModel::from(reachable)).into());
    })
    .map_err(io::Error::other)?;
    let mut deadline = Instant::now() + Duration::from_secs(120);
    let mut used = false;
    while Instant::now() < deadline {
        c.check()?;
        if !used && registration.as_ref().is_some_and(|slot| slot.used()) {
            used = true;
            // The ID has already been consumed. Allow one UDP rendezvous
            // and the direct TCP fallback, even near the end of the ID TTL.
            deadline =
                Instant::now() + CONNECT_TIMEOUT + Duration::from_secs(if direct { 12 } else { 6 });
            ui.upgrade_in_event_loop(|app| {
                app.set_request_arrived(true);
                app.set_listen_targets(Default::default());
            })
            .map_err(io::Error::other)?;
        }
        if let Some(slot) = registration.as_mut()
            && let Some(peer) = slot.direct.as_ref().and_then(|d| d.peer())
            && let Some(listener) = slot.direct.take()
        {
            if let Ok(channel) = listener.accept(peer, &c.stop) {
                return Ok((Stream::Quic(channel), invitation));
            }
            c.check()?;
        }
        for listener in std::iter::once(&primary).chain(secondary.as_ref()) {
            match listener.accept() {
                Ok((s, _)) => {
                    s.set_nonblocking(false)?;
                    return Ok((s.into(), invitation));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
        let _ = c.wake.recv_timeout(REQUEST_POLL);
    }
    if used {
        Err(io::Error::other(directory::Issue::Consumed))
    } else {
        Err(io::ErrorKind::TimedOut.into())
    }
}

// A failed UDP path may fall back to the same host's fixed TCP port.
// A new ticket is never requested. All transport attempts precede Noise,
// so a failed code check or declined session cannot trigger a second try.
fn connect_id(
    c: &State,
    endpoint: SocketAddr,
    direct: Option<crate::direct::Destination>,
) -> io::Result<Stream> {
    c.check()?;
    if let Some(route) = direct {
        if route.peer.ip() != endpoint.ip()
            || (cfg!(feature = "smoke") && !route.peer.ip().is_loopback())
        {
            return Err(io::Error::other(directory::Issue::BadReply));
        }
        if let Ok(channel) = route.connect(&c.stop) {
            return Ok(Stream::Quic(channel));
        }
        c.check()?;
    }
    connect_ip(c, endpoint)
        .map(Stream::from)
        .map_err(|_| io::Error::other(directory::Issue::Consumed))
}

fn run(ui: &Weak<App>, c: &Arc<State>, request: Request) -> io::Result<()> {
    let host = matches!(request, Request::Listen(_));
    let (socket, invitation) = match request {
        Request::Listen(method) => listen(ui, c, method)?,
        Request::Connect(peer, invitation) => (connect_ip(c, peer)?.into(), invitation),
        Request::Lookup(id) => {
            let found = directory_call(c, move |stop| directory::claim(id, stop))?;
            let endpoint = SocketAddr::from((found.address, PORT));
            let stream = connect_id(c, endpoint, found.direct)?;
            (stream, Some(found.ticket))
        }
    };
    let peer = socket.peer_addr()?.ip();
    let protocol = socket.protocol();
    c.attach(&socket)?;
    if host {
        ui.upgrade_in_event_loop(|app| {
            app.set_request_arrived(true);
            app.set_listen_targets(Default::default());
        })
        .map_err(io::Error::other)?;
    }
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    socket.set_write_timeout(Some(Duration::from_secs(6)))?;
    let (mut wire, code) = wire::handshake(socket.try_clone()?, host, invitation.as_ref())?;
    drop(invitation);
    c.check()?;
    ui.upgrade_in_event_loop(move |app| {
        app.set_peer(peer.to_string().into());
        app.set_protocol(protocol.into());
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
    socket: &Stream,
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
            "Проверьте ID, IP-адрес или одноразовую ссылку.",
            "Check the ID, IP address or one-time link.",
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
    let portal = crate::picture::prefer_portal();
    ui.set_portal_mode(portal);
    let current = Arc::new(Mutex::new(Arc::new(State::new(Options::default()))));
    let quitting = Arc::new(AtomicBool::new(false));
    let pending_quit = quitting.clone();
    let start = current.clone();
    let weak = ui.as_weak();
    ui.on_start(move |host, address, kind| {
        let Some(app) = weak.upgrade() else { return };
        if app.get_stage() != 0 {
            return;
        }
        let request = if host {
            Request::Listen(kind)
        } else if let Some(id) = directory::Id::parse(&address) {
            Request::Lookup(id)
        } else {
            let Ok((peer, key)) = endpoint(&address) else {
                app.set_message(error_text(app.get_ru(), io::ErrorKind::InvalidInput).into());
                return;
            };
            Request::Connect(peer, key)
        };
        let method = request.method();
        let c = Arc::new(State::new(Options {
            profile: Profile::from_index(app.get_profile()),
            prefer_nvenc: app.get_hardware(),
            portal: host && portal,
        }));
        *start.lock().unwrap() = c.clone();
        app.set_host(host);
        app.set_method(method);
        app.set_request_arrived(false);
        app.set_listen_targets(Default::default());
        app.set_families("".into());
        app.set_udp_available(false);
        app.set_protocol("".into());
        app.set_grant(false);
        app.set_sound_grant(false);
        app.set_interactive(false);
        app.set_audio_on(false);
        app.set_muted(false);
        app.set_message("".into());
        app.set_stats("".into());
        app.set_response_ms(0);
        app.set_window_frames(0);
        app.set_target_kbps(0);
        app.set_adapted(false);
        app.set_audio_failed(false);
        app.set_stage(1);
        let ui = weak.clone();
        let pending_quit = pending_quit.clone();
        thread::spawn(move || {
            let result = run(&ui, &c, request);
            c.shutdown();
            let error = c.error.lock().unwrap().take().or_else(|| result.err());
            let cancelled = c.user_cancelled.load(Ordering::Acquire);
            let _ = ui.upgrade_in_event_loop(move |app| {
                let compared = app.get_stage() >= 2;
                app.set_interactive(false);
                app.set_grant(false);
                app.set_sound_grant(false);
                app.set_audio_on(false);
                if app.get_expanded() {
                    app.window().set_fullscreen(false);
                    app.set_expanded(false);
                }
                app.set_stage(0);
                app.set_listen_targets(Default::default());
                app.set_method(ShareKind::Ip);
                app.set_request_arrived(false);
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
                    let message = if let Some(issue) = e
                        .get_ref()
                        .and_then(|e| e.downcast_ref::<directory::Issue>())
                    {
                        issue.text(app.get_ru())
                    } else if method == ShareKind::Link
                        && !compared
                        && e.kind() == io::ErrorKind::InvalidData
                    {
                        match (host, app.get_ru()) {
                            (true, true) => {
                                "Ссылка не подошла. Создайте новую и передайте её собеседнику."
                            }
                            (true, false) => "The link did not match. Create and share a new one.",
                            (false, true) => {
                                "Ссылка не подходит для этого сеанса. Попросите новую ссылку."
                            }
                            (false, false) => {
                                "This link does not match the session. Ask for a new one."
                            }
                        }
                    } else {
                        error_text(app.get_ru(), e.kind())
                    };
                    app.set_message(message.into());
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
                    control: app.get_host() && !slot.options.portal && app.get_grant(),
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
    fn cancelling_id_lookup_releases_listener_before_worker_finishes() {
        let c = Arc::new(State::new(Options::default()));
        let state = c.clone();
        let (ready, pending) = bounded(1);
        let (release, stalled) = bounded(1);
        let (done, completion) = bounded(1);
        let worker = thread::spawn(move || {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let result = directory_call(&state, move |stop| {
                ready.send(address).unwrap();
                let _ = stalled.recv_timeout(Duration::from_secs(8));
                assert!(stop.load(Ordering::Acquire));
                Ok(())
            });
            drop(listener);
            done.send(result).unwrap();
        });
        let address = pending.recv_timeout(Duration::from_secs(3)).unwrap();
        c.cancel();
        let result = completion.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        let _reopened = TcpListener::bind(address).unwrap();
        release.send(()).unwrap();
        worker.join().unwrap();
    }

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
        assert!(endpoint(" ::1 ").unwrap().0.is_ipv6());
        assert_eq!(endpoint("127.0.0.1").unwrap().0.port(), PORT);
        let key = Invitation::new().unwrap();
        for value in [
            "::",
            "::ffff:0.0.0.0",
            "224.1.1.1",
            "ff02::1",
            "255.255.255.255",
        ] {
            assert!(endpoint(&key.link(value.parse().unwrap())).is_err());
        }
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
        c.attach(&peer.into()).unwrap();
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
        assert!(c.attach(&stream.into()).is_err());
        c.push(Event::Button(1, true));
        assert_eq!(c.events.lock().unwrap().take(), b"[]");
    }
}
