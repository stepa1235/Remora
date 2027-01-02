//! Exercise the real protocol against a private D-Bus daemon. There is no
//! desktop service activation, no session bus lookup and no screen or input.
use super::*;
use crate::events::Event;
use rustix::fs::{MemfdFlags, memfd_create};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use zbus::{Message, connection::Builder, message::Type};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Bus(Child);

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Portal {
    server: Connection,
    methods: MessageStream,
    client: String,
    session: String,
    _bus: Bus,
}

impl Portal {
    fn start(
        check: impl FnMut() -> io::Result<()> + Send + 'static,
    ) -> (Self, thread::JoinHandle<io::Result<Session>>) {
        Self::start_with(false, check)
    }

    fn start_with(
        control: bool,
        check: impl FnMut() -> io::Result<()> + Send + 'static,
    ) -> (Self, thread::JoinHandle<io::Result<Session>>) {
        let addr = format!("unix:abstract={}", token().unwrap());
        // The PipeWire test sandbox mounts just this executable and /usr.
        // Make its private bus policy available without a checkout on disk.
        let mut config = File::from(memfd_create("remora-bus", MemfdFlags::CLOEXEC).unwrap());
        config
            .write_all(include_bytes!("private-bus.conf"))
            .unwrap();
        let mut bus = Bus(Command::new("dbus-daemon")
            .args(["--nofork", "--print-address=1"])
            .arg(format!(
                "--config-file=/proc/{}/fd/{}",
                std::process::id(),
                config.as_raw_fd()
            ))
            .arg(format!("--address={addr}"))
            .stdout(Stdio::piped())
            .spawn()
            .expect("portal tests need dbus-daemon"));
        let actual = BufReader::new(bus.0.stdout.take().unwrap())
            .lines()
            .next()
            .unwrap()
            .unwrap();
        assert!(actual.starts_with(&format!("{addr},guid=")));
        let connect = || block_on(Builder::address(actual.as_str()).unwrap().build()).unwrap();
        let server = connect();
        let rule = MatchRule::builder().msg_type(Type::MethodCall).build();
        let methods = block_on(MessageStream::for_match_rule(rule, &server, None)).unwrap();
        block_on(server.request_name(SERVICE)).unwrap();
        let connection = connect();
        let client = connection.unique_name().unwrap().to_string();
        let worker = thread::spawn(move || {
            Session::open_with(async { Ok(connection) }, control, check, TIMEOUT)
        });
        (
            Self {
                server,
                methods,
                client,
                session: String::new(),
                _bus: bus,
            },
            worker,
        )
    }

    fn call(&mut self, interface: &str, member: &str, path: &str) -> Message {
        let call = block_on(future::or(self.methods.next(), async {
            Timer::after(TIMEOUT).await;
            panic!("missing {interface}.{member}")
        }))
        .unwrap()
        .unwrap();
        let h = call.header();
        assert_eq!(h.sender().unwrap().as_str(), self.client);
        assert_eq!(h.interface().unwrap().as_str(), interface);
        assert_eq!(h.member().unwrap().as_str(), member);
        assert_eq!(h.path().unwrap().as_str(), path);
        if interface != "org.freedesktop.DBus.Properties" {
            assert_eq!(
                h.destination().unwrap().as_str(),
                self.server.unique_name().unwrap().as_str()
            );
        }
        call
    }

    fn handle(&self, kind: &str, options: &Results, key: &str) -> String {
        let sender = self.client.trim_start_matches(':').replace('.', "_");
        let token = <&str>::try_from(&options[key]).unwrap();
        assert!(token.starts_with("remora_"));
        format!("{ROOT}/{kind}/{sender}/{token}")
    }

    fn respond(&self, call: &Message, path: &str, code: u32, results: Options) {
        // Fast portals can respond before the corresponding method reply.
        let path = OwnedObjectPath::try_from(path).unwrap();
        block_on(self.server.emit_signal(
            Some(self.client.as_str()),
            &path,
            REQUEST,
            "Response",
            &(code, results),
        ))
        .unwrap();
        block_on(self.server.reply(&call.header(), &path)).unwrap();
    }

    fn advertise(&mut self, version: u32, sources: u32) {
        let props = self.call("org.freedesktop.DBus.Properties", "GetAll", ROOT);
        assert_eq!(props.body().deserialize::<String>().unwrap(), SCREENCAST);
        let mut options = Options::from([
            ("version", version.into()),
            ("AvailableSourceTypes", sources.into()),
        ]);
        if version >= 2 {
            options.insert("AvailableCursorModes", 7u32.into());
        }
        block_on(self.server.reply(&props.header(), &options)).unwrap();
    }

    fn create_request(&mut self, version: u32) -> (Message, String) {
        self.advertise(version, 3);
        self.create_on(SCREENCAST)
    }

    fn create_on(&mut self, interface: &str) -> (Message, String) {
        let create = self.call(interface, "CreateSession", ROOT);
        let opts: Results = create.body().deserialize().unwrap();
        assert_eq!(opts.len(), 2);
        self.session = self.handle("session", &opts, "session_handle_token");
        (create, self.handle("request", &opts, "handle_token"))
    }

    fn finish_create(&self, create: &Message, path: &str) {
        self.respond(
            create,
            path,
            0,
            Options::from([("session_handle", self.session.clone().into())]),
        );
    }

    fn picker(&mut self, version: u32) -> (Message, String) {
        let (create, path) = self.create_request(version);
        self.finish_create(&create, &path);
        self.select_sources(version, SCREENCAST)
    }

    fn select_sources(&mut self, version: u32, interface: &str) -> (Message, String) {
        let select = self.call(SCREENCAST, "SelectSources", ROOT);
        let (session, opts): (OwnedObjectPath, Results) = select.body().deserialize().unwrap();
        assert_eq!(session.as_str(), self.session);
        assert_eq!(u32::try_from(&opts["types"]).unwrap(), MONITOR);
        assert!(!bool::try_from(&opts["multiple"]).unwrap());
        assert_eq!(
            opts.get("cursor_mode").map(|v| u32::try_from(v).unwrap()),
            (version >= 2).then_some(EMBEDDED)
        );
        assert_eq!(
            opts.get("persist_mode").map(|v| u32::try_from(v).unwrap()),
            (version >= 4 && interface == SCREENCAST).then_some(0)
        );
        assert!(!opts.contains_key("restore_token"));
        let path = self.handle("request", &opts, "handle_token");
        self.respond(&select, &path, 0, Options::new());
        let start = self.call(interface, "Start", ROOT);
        let (session, parent, opts): (OwnedObjectPath, String, Results) =
            start.body().deserialize().unwrap();
        assert_eq!(session.as_str(), self.session);
        assert!(parent.is_empty());
        assert_eq!(opts.len(), 1);
        (start, self.handle("request", &opts, "handle_token"))
    }

    fn share(&mut self, version: u32) -> UnixStream {
        let (peer, remote) = UnixStream::pair().unwrap();
        self.allow(version, remote, 42, 1 << 32);
        peer.set_read_timeout(Some(TIMEOUT)).unwrap();
        peer
    }

    fn allow(&mut self, version: u32, remote: UnixStream, node: u32, serial: u64) {
        let (start, predicted) = self.picker(version);
        let mut info = Options::new();
        if version >= 3 {
            info.insert("source_type", MONITOR.into());
        }
        if version >= 6 {
            info.insert("pipewire-serial", serial.into());
        }
        let streams = vec![(node, info)];
        self.send_streams(
            start,
            predicted,
            Options::from([("streams", streams.into())]),
            remote,
        );
    }

    fn send_streams(
        &mut self,
        start: Message,
        predicted: String,
        results: Options,
        remote: UnixStream,
    ) {
        // A signal for a different request must not grant or deny this one.
        block_on(self.server.emit_signal(
            Some(self.client.as_str()),
            predicted.as_str(),
            REQUEST,
            "Response",
            &(1u32, Options::new()),
        ))
        .unwrap();
        self.respond(&start, &format!("{predicted}_actual"), 0, results);
        let open = self.call(SCREENCAST, "OpenPipeWireRemote", ROOT);
        let (path, opts): (OwnedObjectPath, Results) = open.body().deserialize().unwrap();
        assert_eq!(path.as_str(), self.session);
        assert!(opts.is_empty());
        let fd = zbus::zvariant::OwnedFd::from(OwnedFd::from(remote));
        block_on(self.server.reply(&open.header(), &fd)).unwrap();
    }

    fn advertise_desktop(&mut self, devices: u32) {
        self.advertise(6, MONITOR);
        let props = self.call("org.freedesktop.DBus.Properties", "GetAll", ROOT);
        assert_eq!(props.body().deserialize::<String>().unwrap(), DESKTOP);
        assert_eq!(
            props.header().destination().unwrap().as_str(),
            self.server.unique_name().unwrap().as_str()
        );
        let options = Options::from([
            ("version", 2u32.into()),
            ("AvailableDeviceTypes", devices.into()),
        ]);
        block_on(self.server.reply(&props.header(), &options)).unwrap();
    }

    fn select_devices(&mut self) -> (Message, String) {
        self.advertise_desktop(7);
        let (create, path) = self.create_on(DESKTOP);
        self.finish_create(&create, &path);
        let select = self.call(DESKTOP, "SelectDevices", ROOT);
        let (session, opts): (OwnedObjectPath, Results) = select.body().deserialize().unwrap();
        assert_eq!(session.as_str(), self.session);
        assert_eq!(u32::try_from(&opts["types"]).unwrap(), KEYBOARD | POINTER);
        assert_eq!(opts.len(), 2); // No restore or persistence options.
        let path = self.handle("request", &opts, "handle_token");
        (select, path)
    }

    fn desktop_picker(&mut self) -> (Message, String) {
        let (select, path) = self.select_devices();
        self.respond(&select, &path, 0, Options::new());
        self.select_sources(6, DESKTOP)
    }

    fn allow_desktop(&mut self, devices: Option<Value<'static>>, size: Option<Value<'static>>) {
        let (start, path) = self.desktop_picker();
        let mut info = Options::from([
            ("source_type", MONITOR.into()),
            ("pipewire-serial", (1u64 << 32).into()),
        ]);
        if let Some(size) = size {
            info.insert("size", size);
        }
        let mut results = Options::from([("streams", vec![(42u32, info)].into())]);
        if let Some(devices) = devices {
            results.insert("devices", devices);
        }
        let (_other, remote) = UnixStream::pair().unwrap();
        self.send_streams(start, path, results, remote);
    }

    fn combined() -> (Self, Session, PortalInput) {
        let (mut portal, ready) = Self::start_with(true, || Ok(()));
        portal.allow_desktop(Some(DEVICES.into()), Some((1280i32, 720i32).into()));
        let mut session = ready.join().unwrap().unwrap();
        let input = session.take_input().unwrap();
        assert!(session.take_input().is_none());
        (portal, session, input)
    }

    fn notification(&mut self, method: &str) -> Message {
        let call = self.call(DESKTOP, method, ROOT);
        block_on(self.server.reply(&call.header(), &())).unwrap();
        call
    }

    fn changed(&mut self, method: &str, code: i32, pressed: bool) {
        let call = self.notification(method);
        let (session, opts, key, state): (OwnedObjectPath, Results, i32, u32) =
            call.body().deserialize().unwrap();
        assert_eq!(session.as_str(), self.session);
        assert!(opts.is_empty());
        assert_eq!((key, state), (code, u32::from(pressed)));
    }

    fn revoke(&self) {
        block_on(self.server.emit_signal(
            Some(self.client.as_str()),
            self.session.as_str(),
            SESSION,
            "Closed",
            &Options::new(),
        ))
        .unwrap();
    }

    fn expect_closed(&mut self) {
        self.call(SESSION, "Close", &self.session.clone());
        self.expect_disconnected();
    }

    fn expect_disconnected(&self) {
        let proxy = block_on(zbus::fdo::DBusProxy::new(&self.server)).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while block_on(proxy.name_has_owner(self.client.as_str().try_into().unwrap())).unwrap() {
            assert!(Instant::now() < deadline, "leaked portal bus connection");
            thread::yield_now();
        }
    }
}

#[test]
#[ignore = "requires tests/pipewire-screen/run.sh and its private PipeWire server"]
fn isolated_portal_video() {
    private_video(false);
    private_video(true);
}

fn private_video(control: bool) {
    use crate::picture::{Prepared, Source};
    use std::{env, path::Path};

    const SOCKET: &str = "/run/remora-test/pipewire-remora";
    assert_eq!(env::var("REMORA_TEST_PW_SOCKET").as_deref(), Ok(SOCKET));
    for path in ["/run/user", "/dev/dri", "/dev/input", "/dev/snd"] {
        assert!(!Path::new(path).exists());
    }
    let remote = UnixStream::connect(SOCKET).unwrap();
    let peer = rustix::net::sockopt::socket_peercred(&remote).unwrap();
    assert_eq!(
        peer.pid.as_raw_nonzero().to_string(),
        env::var("REMORA_TEST_PW_PID").unwrap()
    );
    let node: u32 = env::var("REMORA_TEST_PW_NODE").unwrap().parse().unwrap();
    let serial: u64 = env::var("REMORA_TEST_PW_SERIAL").unwrap().parse().unwrap();
    let (mut portal, worker) = Portal::start_with(control, || Ok(()));
    if control {
        let (start, path) = portal.desktop_picker();
        let info = Options::from([
            ("source_type", MONITOR.into()),
            ("pipewire-serial", serial.into()),
            // Deliberately different from the 320x180 video buffer.
            ("size", (1920i32, 1080i32).into()),
        ]);
        let results = Options::from([
            ("streams", vec![(node, info)].into()),
            ("devices", DEVICES.into()),
        ]);
        portal.send_streams(start, path, results, remote);
    } else {
        portal.allow(6, remote, node, serial);
    }
    let mut session = worker.join().unwrap().unwrap();
    let input = session.take_input();
    assert_eq!(input.is_some(), control);
    assert!(session.take_input().is_none());
    let mut source = Source::new(Prepared::Selected(Box::new(session))).unwrap();
    assert_eq!(source.name(), "Portal · PipeWire");
    let frame = source.next(|| Ok(())).unwrap();
    assert_eq!(frame.dimensions(), (320, 180));
    assert_eq!(frame.get_pixel(0, 0).0, [232, 35, 65]);
    assert_eq!(frame.get_pixel(319, 179).0, [139, 92, 246]);
    if let Some(mut input) = input {
        thread::scope(|s| {
            let peer = s.spawn(move || {
                input.apply(&Event::Move(u16::MAX, u16::MAX)).unwrap();
                input.apply(&Event::Button(1, true)).unwrap();
                drop(input);
            });
            let motion = portal.notification("NotifyPointerMotionAbsolute");
            let (path, opts, stream, x, y): (OwnedObjectPath, Results, u32, f64, f64) =
                motion.body().deserialize().unwrap();
            assert_eq!(path.as_str(), portal.session);
            assert!(opts.is_empty());
            assert_eq!((stream, x, y), (node, 1919.0, 1079.0));
            portal.changed("NotifyPointerButton", 0x110, true);
            portal.changed("NotifyPointerButton", 0x110, false);
            peer.join().unwrap();
        });
        // Revoking control alone must leave the selected screen usable.
        assert_eq!(source.next(|| Ok(())).unwrap().dimensions(), (320, 180));
    }
    portal.revoke();
    let Source::Selected(_, session) = &source else {
        panic!("expected permission-bound source");
    };
    expect_revoked(session);
    assert_eq!(
        source.next(|| Ok(())).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    drop(source);
    portal.expect_closed();
}

fn expect_revoked(session: &Session) {
    let deadline = Instant::now() + TIMEOUT;
    while session.check().is_ok() {
        assert!(Instant::now() < deadline, "session not revoked");
        thread::yield_now();
    }
    assert_eq!(
        session.check().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn revocation_stops_audio_and_socket_without_requesting_another_frame() {
    use std::net::{TcpListener, TcpStream};
    let (mut portal, ready) = Portal::start(|| Ok(()));
    let (remote, _other) = UnixStream::pair().unwrap();
    portal.allow(6, remote, 92, 93);
    let session = ready.join().unwrap().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (host, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(TIMEOUT)).unwrap();
    let state = crate::session::State::new(Default::default());
    state.attach(&host.into()).unwrap();
    thread::scope(|s| {
        let check = session.monitor();
        let guard = s.spawn(|| crate::media::monitor_permission(&state, check));
        assert!(state.check().is_ok());
        state.revoke_control();
        // The permission monitor must not steal the input worker's wakeup.
        state.wake.recv_timeout(TIMEOUT).unwrap();
        assert!(state.check().is_ok());
        portal.revoke();
        let closed = peer.read(&mut [0u8]);
        let audio_stopped = state.audio_stop.load(Ordering::Acquire);
        state.shutdown();
        guard.join().unwrap();
        assert_eq!(closed.unwrap(), 0);
        assert!(audio_stopped);
        expect_revoked(&session);
    });
    drop(session);
    portal.expect_closed();
}

#[test]
fn single_monitor_fd_and_revocation() {
    let (mut portal, worker) = Portal::start(|| Ok(()));
    let mut socket = portal.share(6);
    let mut session = worker.join().unwrap().unwrap();
    session.check().unwrap();
    assert_eq!((session.node, session.serial), (42, Some(1 << 32)));
    let mut remote = UnixStream::from(session.fd.take().unwrap());
    remote.write_all(b"ok").unwrap();
    let mut buf = [0; 2];
    socket.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ok");
    portal.revoke();
    expect_revoked(&session);
    drop((remote, session));
    portal.expect_closed();
    assert_eq!(socket.read(&mut buf).unwrap(), 0);
}

#[test]
fn legacy_portal_and_owner_lost() {
    let (mut portal, worker) = Portal::start(|| Ok(()));
    let mut socket = portal.share(1);
    let session = worker.join().unwrap().unwrap();
    assert_eq!((session.node, session.serial), (42, None));
    session.check().unwrap();
    assert!(block_on(portal.server.release_name(SERVICE)).unwrap());
    expect_revoked(&session);
    drop(session);
    portal.expect_closed();
    assert_eq!(socket.read(&mut [0]).unwrap(), 0);
}

#[test]
fn no_monitor_never_creates_session() {
    let (mut portal, worker) = Portal::start(|| Ok(()));
    portal.advertise(6, 2);
    assert_eq!(
        worker.join().unwrap().err().unwrap().kind(),
        io::ErrorKind::Unsupported
    );
    portal.expect_disconnected();
    assert!(block_on(future::poll_once(portal.methods.next())).is_none());
}

#[test]
fn combined_session_targets_the_picked_monitor_and_releases_inputs() {
    let (mut portal, session, mut input) = Portal::combined();
    assert_eq!((session.node, session.serial), (42, Some(1 << 32)));
    thread::scope(|s| {
        let worker = s.spawn(move || {
            for event in [
                Event::Move(u16::MAX, 0),
                Event::Scroll(1),
                Event::Button(1, true),
                Event::Key("a".into(), true),
                Event::Key("a".into(), true),
                Event::Release,
                Event::Key("a".into(), false),
                Event::Key("Enter".into(), true),
            ] {
                input.apply(&event).unwrap();
            }
            drop(input);
        });
        let motion = portal.notification("NotifyPointerMotionAbsolute");
        let (path, opts, node, x, y): (OwnedObjectPath, Results, u32, f64, f64) =
            motion.body().deserialize().unwrap();
        assert_eq!(path.as_str(), portal.session);
        assert!(opts.is_empty());
        assert_eq!((node, x, y), (42, 1279.0, 0.0));
        let scroll = portal.notification("NotifyPointerAxisDiscrete");
        let (path, opts, axis, steps): (OwnedObjectPath, Results, u32, i32) =
            scroll.body().deserialize().unwrap();
        assert_eq!(path.as_str(), portal.session);
        assert!(opts.is_empty());
        assert_eq!((axis, steps), (0, 1));
        portal.changed("NotifyPointerButton", 0x110, true);
        portal.changed("NotifyKeyboardKeysym", 97, true);
        portal.changed("NotifyKeyboardKeysym", 97, false);
        portal.changed("NotifyPointerButton", 0x110, false);
        portal.changed("NotifyKeyboardKeysym", 0xff0d, true);
        portal.changed("NotifyKeyboardKeysym", 0xff0d, false);
        worker.join().unwrap();
    });
    session.check().unwrap(); // Releasing control leaves screen sharing active.
    drop(session);
    portal.expect_closed();
}

#[test]
fn unrequested_and_unsupported_devices_cannot_enable_input() {
    for control in [false, true] {
        let (mut portal, ready) = Portal::start_with(control, || Ok(()));
        if control {
            portal.advertise_desktop(POINTER);
        } else {
            portal.advertise(6, MONITOR);
        }
        let (create, path) = portal.create_on(SCREENCAST);
        portal.finish_create(&create, &path);
        let (start, path) = portal.select_sources(6, SCREENCAST);
        let info = Options::from([("size", (800i32, 600i32).into())]);
        let results = Options::from([
            ("streams", vec![(42u32, info)].into()),
            ("devices", DEVICES.into()),
        ]);
        let (_other, remote) = UnixStream::pair().unwrap();
        portal.send_streams(start, path, results, remote);
        let mut session = ready.join().unwrap().unwrap();
        assert!(session.take_input().is_none());
        drop(session);
        portal.expect_closed();
    }
}

#[test]
fn missing_desktop_interface_still_offers_an_ordinary_screen_picker() {
    let (mut portal, ready) = Portal::start_with(true, || Ok(()));
    portal.advertise(6, MONITOR);
    let props = portal.call("org.freedesktop.DBus.Properties", "GetAll", ROOT);
    assert_eq!(props.body().deserialize::<String>().unwrap(), DESKTOP);
    block_on(portal.server.reply_error(
        &props.header(),
        "org.freedesktop.DBus.Error.UnknownInterface",
        &"No remote desktop support",
    ))
    .unwrap();
    let (create, path) = portal.create_on(SCREENCAST);
    portal.finish_create(&create, &path);
    let (start, path) = portal.select_sources(6, SCREENCAST);
    portal.respond(&start, &path, 1, Options::new());
    assert_eq!(
        ready.join().unwrap().err().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
    portal.expect_closed();
}

#[test]
fn incomplete_grants_or_unusable_coordinates_stay_view_only() {
    let both = || Some(DEVICES.into());
    let size = || Some((1280i32, 720i32).into());
    for (devices, size) in [
        (None, size()),
        (Some(KEYBOARD.into()), size()),
        (Some(POINTER.into()), size()),
        (Some(7u32.into()), size()),
        (Some(3i32.into()), size()),
        (both(), None),
        (both(), Some((0i32, 720i32).into())),
        (both(), Some((800i32, -1i32).into())),
        (both(), Some((800u32, 600u32).into())),
        (both(), Some((800i32,).into())),
    ] {
        let (mut portal, ready) = Portal::start_with(true, || Ok(()));
        portal.allow_desktop(devices, size);
        let mut session = ready.join().unwrap().unwrap();
        assert!(session.take_input().is_none());
        assert!(session.fd.is_some());
        session.check().unwrap();
        drop(session);
        portal.expect_closed();
    }
}

#[test]
fn logical_coordinates_require_consistent_compositor_dimensions() {
    let dims = |w: i32, h: i32| OwnedValue::try_from(Value::from((w, h))).unwrap();
    let mut info = Results::from([("logical_size".to_owned(), dims(960, 540))]);
    assert_eq!(logical_size(&info), Some((960, 540)));
    info.insert("size".into(), dims(960, 540));
    assert_eq!(logical_size(&info), Some((960, 540)));
    info.insert("size".into(), dims(1920, 1080));
    assert_eq!(logical_size(&info), None);
    info.insert("logical_size".into(), dims(-1, 540));
    assert_eq!(logical_size(&info), None);
    info.remove("logical_size");
    assert_eq!(logical_size(&info), Some((1920, 1080)));
}

#[test]
fn refused_control_request_closes_without_a_second_picker() {
    for before_sources in [true, false] {
        let (mut portal, ready) = Portal::start_with(true, || Ok(()));
        let (call, path) = if before_sources {
            portal.select_devices()
        } else {
            portal.desktop_picker()
        };
        portal.respond(&call, &path, 1, Options::new());
        assert_eq!(
            ready.join().unwrap().err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        portal.expect_closed();
    }
}

#[test]
fn a_different_session_cannot_receive_input() {
    let (mut portal, ready) = Portal::start_with(true, || Ok(()));
    portal.advertise_desktop(DEVICES);
    let (create, path) = portal.create_on(DESKTOP);
    portal.respond(
        &create,
        &path,
        0,
        Options::from([("session_handle", format!("{}_other", portal.session).into())]),
    );
    assert_eq!(
        ready.join().unwrap().err().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
    portal.expect_closed();
}

#[test]
fn revoked_or_replaced_portal_invalidates_input_even_with_a_held_button() {
    for replace in [false, true] {
        let (mut portal, session, mut input) = Portal::combined();
        thread::scope(|s| {
            let worker = s.spawn(|| input.apply(&Event::Button(1, true)));
            portal.changed("NotifyPointerButton", 0x110, true);
            worker.join().unwrap().unwrap();
        });
        if replace {
            assert!(block_on(portal.server.release_name(SERVICE)).unwrap());
        } else {
            portal.revoke();
        }
        expect_revoked(&session);
        assert_eq!(
            input.apply(&Event::Move(1, 1)).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        drop(input);
        drop(session);
        portal.expect_closed(); // No further presses or releases after revocation.
    }
}

#[test]
fn dropping_screen_permission_invalidates_an_outstanding_controller() {
    let (mut portal, session, mut input) = Portal::combined();
    drop(session);
    assert_eq!(
        input.apply(&Event::Button(1, true)).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    drop(input);
    portal.expect_closed();
}

#[test]
fn input_wait_stops_on_revocation_without_a_method_reply() {
    let (mut portal, session, mut input) = Portal::combined();
    thread::scope(|s| {
        let worker = s.spawn(|| input.apply(&Event::Move(420, 42)));
        portal.call(DESKTOP, "NotifyPointerMotionAbsolute", ROOT);
        portal.revoke();
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    });
    expect_revoked(&session);
    drop(input);
    drop(session);
    portal.expect_closed();
}

#[test]
fn stalled_input_call_ends_the_grant_without_retrying() {
    let (mut portal, session, mut input) = Portal::combined();
    thread::scope(|s| {
        let worker = s.spawn(|| input.apply(&Event::Button(1, true)));
        portal.call(DESKTOP, "NotifyPointerButton", ROOT);
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    });
    expect_revoked(&session);
    assert!(input.apply(&Event::Move(1, 1)).is_err());
    drop(input);
    drop(session);
    portal.expect_closed();
}

#[test]
fn failed_release_on_drop_stops_further_notifications() {
    let (mut portal, session, mut input) = Portal::combined();
    thread::scope(|s| {
        let worker = s.spawn(move || {
            input.apply(&Event::Button(1, true)).unwrap();
            input.apply(&Event::Key("a".into(), true)).unwrap();
            drop(input);
        });
        portal.changed("NotifyPointerButton", 0x110, true);
        portal.changed("NotifyKeyboardKeysym", 97, true);
        // Simulate a portal that never completes the first release.
        portal.call(DESKTOP, "NotifyKeyboardKeysym", ROOT);
        worker.join().unwrap();
    });
    expect_revoked(&session);
    drop(session);
    portal.expect_closed();
}

#[test]
fn closed_before_create_reply_never_shows_picker() {
    let (mut portal, worker) = Portal::start(|| Ok(()));
    let (create, path) = portal.create_request(6);
    portal.revoke();
    portal.finish_create(&create, &path);
    assert_eq!(
        worker.join().unwrap().err().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
    portal.expect_closed();
}

#[test]
fn picker_denial_never_opens_pipewire() {
    let (mut portal, worker) = Portal::start(|| Ok(()));
    let (start, request) = portal.picker(4);
    portal.respond(&start, &request, 1, Options::new());
    assert_eq!(
        worker.join().unwrap().err().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
    portal.expect_closed();
}

#[test]
fn peer_cancel_before_reply_closes_picker_and_session() {
    for control in [false, true] {
        let cancel = Arc::new(AtomicBool::new(false));
        let state = cancel.clone();
        let (mut portal, worker) = Portal::start_with(control, move || {
            if state.load(Ordering::Acquire) {
                Err(io::ErrorKind::Interrupted.into())
            } else {
                Ok(())
            }
        });
        let (_, request) = if control {
            portal.select_devices()
        } else {
            portal.picker(6)
        };
        cancel.store(true, Ordering::Release);
        assert_eq!(
            worker.join().unwrap().err().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        portal.call(REQUEST, "Close", &request);
        portal.expect_closed();
    }
}

#[test]
fn closed_during_request_uses_returned_handle() {
    let (mut portal, worker) = Portal::start(|| Ok(()));
    let (start, request) = portal.picker(3);
    let actual = OwnedObjectPath::try_from(format!("{request}_server")).unwrap();
    block_on(portal.server.reply(&start.header(), &actual)).unwrap();
    portal.revoke();
    assert_eq!(
        worker.join().unwrap().err().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
    portal.call(REQUEST, "Close", actual.as_str());
    portal.expect_closed();
}

#[test]
fn no_real_desktop_and_bounded_connect() {
    for control in [false, true] {
        assert_eq!(
            Session::open(control, || Ok(())).err().unwrap().kind(),
            io::ErrorKind::Unsupported
        );
        let result = Session::open_with(
            future::pending(),
            control,
            || Ok(()),
            Duration::from_millis(10),
        );
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
    }
}

#[test]
fn reject_invalid_streams() {
    let short = OwnedValue::try_from(Value::from(vec![(42u32,)])).unwrap();
    assert!(monitor(Results::from([("streams".into(), short)])).is_err());
    for entries in [
        vec![],
        vec![(0u32, Options::new())],
        vec![(u32::MAX, Options::new())],
        vec![(1, Options::new()), (2, Options::new())],
        vec![(1, Options::from([("source_type", 2u32.into())]))],
        vec![(1, Options::from([("pipewire-serial", 0u64.into())]))],
        vec![(1, Options::from([("pipewire-serial", 44u32.into())]))],
    ] {
        let streams = OwnedValue::try_from(Value::from(entries)).unwrap();
        assert!(monitor(Results::from([("streams".into(), streams)])).is_err());
    }
}
