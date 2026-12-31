//! Exercise the real protocol against a private D-Bus daemon. There is no
//! desktop service activation, no session bus lookup and no screen or input.
use super::*;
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
        let worker =
            thread::spawn(move || Session::open_with(async { Ok(connection) }, check, TIMEOUT));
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
        let create = self.call(SCREENCAST, "CreateSession", ROOT);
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
            (version >= 4).then_some(0)
        );
        assert!(!opts.contains_key("restore_token"));
        let path = self.handle("request", &opts, "handle_token");
        self.respond(&select, &path, 0, Options::new());
        let start = self.call(SCREENCAST, "Start", ROOT);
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
        // A signal for a different request must not grant or deny this one.
        block_on(self.server.emit_signal(
            Some(self.client.as_str()),
            predicted.as_str(),
            REQUEST,
            "Response",
            &(1u32, Options::new()),
        ))
        .unwrap();
        self.respond(
            &start,
            &format!("{predicted}_actual"),
            0,
            Options::from([("streams", streams.into())]),
        );
        let open = self.call(SCREENCAST, "OpenPipeWireRemote", ROOT);
        let (path, opts): (OwnedObjectPath, Results) = open.body().deserialize().unwrap();
        assert_eq!(path.as_str(), self.session);
        assert!(opts.is_empty());
        let fd = zbus::zvariant::OwnedFd::from(OwnedFd::from(remote));
        block_on(self.server.reply(&open.header(), &fd)).unwrap();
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
    let node = env::var("REMORA_TEST_PW_NODE").unwrap().parse().unwrap();
    let serial = env::var("REMORA_TEST_PW_SERIAL").unwrap().parse().unwrap();
    let (mut portal, worker) = Portal::start(|| Ok(()));
    portal.allow(6, remote, node, serial);
    let session = worker.join().unwrap().unwrap();
    let mut source = Source::new(Prepared::Selected(Box::new(session))).unwrap();
    assert_eq!(source.name(), "Portal · PipeWire");
    let frame = source.next(|| Ok(())).unwrap();
    assert_eq!(frame.dimensions(), (320, 180));
    assert_eq!(frame.get_pixel(0, 0).0, [232, 35, 65]);
    assert_eq!(frame.get_pixel(319, 179).0, [139, 92, 246]);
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
    let cancel = Arc::new(AtomicBool::new(false));
    let state = cancel.clone();
    let (mut portal, worker) = Portal::start(move || {
        if state.load(Ordering::Acquire) {
            Err(io::ErrorKind::Interrupted.into())
        } else {
            Ok(())
        }
    });
    let (_, request) = portal.picker(6);
    cancel.store(true, Ordering::Release);
    assert_eq!(
        worker.join().unwrap().err().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
    portal.call(REQUEST, "Close", &request);
    portal.expect_closed();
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
    assert_eq!(
        Session::open(|| Ok(())).err().unwrap().kind(),
        io::ErrorKind::Unsupported
    );
    let result = Session::open_with(future::pending(), || Ok(()), Duration::from_millis(10));
    assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
}

#[test]
fn reject_invalid_streams() {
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
