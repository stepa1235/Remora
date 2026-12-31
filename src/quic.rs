//! A single ordered stream on the UDP socket verified by the directory.
//! The transport handshake never grants access. The regular Noise handshake,
//! comparison code and both approvals still precede all device access.
use quinn::{
    ClientConfig, Connection, Endpoint, RecvStream, SendStream, ServerConfig, TransportConfig,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
    rustls::{
        self,
        pki_types::{CertificateDer, PrivatePkcs8KeyDer},
    },
};
use std::{
    future::Future,
    io::{self, Read, Write},
    net::{SocketAddr, UdpSocket},
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::Mutex as AsyncMutex, time::timeout};

const NAME: &str = "remora.invalid";
const ALPN: &[u8] = b"remora-direct/1";
const WINDOW: u32 = 1024 * 1024;
const POLL: Duration = Duration::from_millis(20);

pub struct Identity(rcgen::CertifiedKey<rcgen::KeyPair>);

impl Identity {
    pub fn new() -> io::Result<Self> {
        let pair =
            rcgen::generate_simple_self_signed(vec![NAME.to_owned()]).map_err(io::Error::other)?;
        if !(128..=512).contains(&pair.cert.der().len()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self(pair))
    }

    pub fn certificate(&self) -> &[u8] {
        self.0.cert.der()
    }

    fn server(self) -> io::Result<ServerConfig> {
        let key = PrivatePkcs8KeyDer::from(self.0.signing_key.serialize_der());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(vec![self.0.cert.into()], key.into())
            .map_err(io::Error::other)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        tls.send_tls13_tickets = 0;
        tls.max_early_data_size = 0;
        let crypto = QuicServerConfig::try_from(tls).map_err(io::Error::other)?;
        let mut config = ServerConfig::with_crypto(Arc::new(crypto));
        config
            .migration(false)
            .max_incoming(2)
            .incoming_buffer_size(32 * 1024)
            .incoming_buffer_size_total(64 * 1024)
            .transport_config(transport(true));
        Ok(config)
    }
}

// Use the provider selected for Quinn without changing the process-wide
// provider used by the HTTPS client.
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn client(certificate: &[u8]) -> io::Result<ClientConfig> {
    if !(128..=512).contains(&certificate.len()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(certificate))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.resumption = rustls::client::Resumption::disabled();
    tls.enable_early_data = false;
    let crypto = QuicClientConfig::try_from(tls).map_err(io::Error::other)?;
    let mut config = ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport(false));
    Ok(config)
}

fn transport(host: bool) -> Arc<TransportConfig> {
    // The guest opens the only stream. The owner replies on the same one.
    let mut config = TransportConfig::default();
    config
        .max_concurrent_uni_streams(0u8.into())
        .max_concurrent_bidi_streams(u8::from(host).into())
        .stream_receive_window(WINDOW.into())
        .receive_window(WINDOW.into())
        .send_window(WINDOW.into())
        .datagram_receive_buffer_size(None)
        .datagram_send_buffer_size(0)
        .keep_alive_interval(Some(Duration::from_secs(4)));
    Arc::new(config)
}

fn endpoint(socket: UdpSocket, server: Option<ServerConfig>) -> io::Result<Endpoint> {
    socket.set_nonblocking(true)?;
    let runtime = Arc::new(quinn::TokioRuntime);
    #[cfg(not(windows))]
    let socket = quinn::Runtime::wrap_udp_socket(&*runtime, socket)?;
    #[cfg(windows)]
    let socket = windows_udp::wrap(socket)?;
    Endpoint::new_with_abstract_socket(Default::default(), server, socket, runtime)
}

// Some Winsock implementations (including Wine) lack the optional packet
// metadata used by quinn-udp. Keep the same UDP port, QUIC connection limits,
// TLS checks and exact peer matching; just omit ECN and segment offload.
#[cfg(windows)]
mod windows_udp {
    use super::*;
    use quinn::{
        AsyncUdpSocket, UdpPoller,
        udp::{RecvMeta, Transmit},
    };
    use std::{io::IoSliceMut, pin::Pin, task::ready};
    use tokio::{io::ReadBuf, net::UdpSocket as AsyncSocket};

    const WSAENOPROTOOPT: i32 = 10042;
    const WSAEOPNOTSUPP: i32 = 10045;
    const WSAEMSGSIZE: i32 = 10040;

    pub fn wrap(socket: UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        match quinn::Runtime::wrap_udp_socket(&quinn::TokioRuntime, socket.try_clone()?) {
            Err(error) if matches!(error.raw_os_error(), Some(WSAENOPROTOOPT | WSAEOPNOTSUPP)) => {
                Ok(Arc::new(Basic(AsyncSocket::from_std(socket)?)))
            }
            other => other,
        }
    }

    #[derive(Debug)]
    struct Basic(AsyncSocket);

    impl AsyncUdpSocket for Basic {
        fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
            Box::pin(Writable {
                socket: self,
                pending: None,
            })
        }

        fn try_send(&self, tx: &Transmit<'_>) -> io::Result<()> {
            if tx.segment_size.is_some_and(|size| size < tx.contents.len()) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            if self.0.try_send_to(tx.contents, tx.destination)? != tx.contents.len() {
                return Err(io::ErrorKind::WriteZero.into());
            }
            Ok(())
        }

        fn poll_recv(
            &self,
            cx: &mut Context<'_>,
            bufs: &mut [IoSliceMut<'_>],
            meta: &mut [RecvMeta],
        ) -> Poll<io::Result<usize>> {
            loop {
                let mut packet = ReadBuf::new(&mut bufs[0]);
                let addr = match ready!(self.0.poll_recv_from(cx, &mut packet)) {
                    // Windows reports truncated datagrams as errors. Never
                    // forward a prefix to Quinn or lose the whole session.
                    Err(e) if e.raw_os_error() == Some(WSAEMSGSIZE) => continue,
                    other => other?,
                };
                let len = packet.filled().len();
                if len != 0 {
                    meta[0] = RecvMeta {
                        addr,
                        len,
                        stride: len,
                        ..Default::default()
                    };
                    return Poll::Ready(Ok(1));
                }
            }
        }

        fn local_addr(&self) -> io::Result<SocketAddr> {
            self.0.local_addr()
        }
    }

    // Separate futures let both the endpoint and connection register a
    // waker, even if they encounter a full send buffer simultaneously.
    type Readiness = Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>;
    struct Writable {
        socket: Arc<Basic>,
        pending: Option<Readiness>,
    }

    impl std::fmt::Debug for Writable {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Writable")
        }
    }

    impl UdpPoller for Writable {
        fn poll_writable(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            let this = &mut *self;
            let pending = this.pending.get_or_insert_with(|| {
                let socket = this.socket.clone();
                Box::pin(async move { socket.0.writable().await })
            });
            let result = ready!(pending.as_mut().poll(cx));
            this.pending = None;
            Poll::Ready(result)
        }
    }
}

pub fn accept(
    socket: UdpSocket,
    peer: SocketAddr,
    identity: Identity,
    stop: &AtomicBool,
    limit: Duration,
) -> io::Result<Channel> {
    establish(stop, limit, async move {
        let endpoint = endpoint(socket, Some(identity.server()?))?;
        let connection = loop {
            let incoming = endpoint.accept().await.ok_or(io::ErrorKind::BrokenPipe)?;
            if incoming.remote_address() == peer {
                let connecting = incoming.accept()?;
                endpoint.set_server_config(None);
                break connecting.await?;
            }
            incoming.ignore();
            tokio::task::yield_now().await;
        };
        Link::open(endpoint, connection, peer, true).await
    })
}

pub fn connect(
    socket: UdpSocket,
    peer: SocketAddr,
    certificate: Vec<u8>,
    stop: &AtomicBool,
    limit: Duration,
) -> io::Result<Channel> {
    establish(stop, limit, async move {
        let endpoint = endpoint(socket, None)?;
        let connection = endpoint
            .connect_with(client(&certificate)?, peer, NAME)
            .map_err(io::Error::other)?
            .await?;
        // Check the precise leaf in addition to rustls' normal certificate,
        // DNS name and signature checks with the one-session trust root.
        let chain = connection
            .peer_identity()
            .and_then(|id| id.downcast::<Vec<CertificateDer<'static>>>().ok())
            .ok_or(io::ErrorKind::InvalidData)?;
        if !matches!(chain.as_slice(), [leaf] if leaf.as_ref() == certificate) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Link::open(endpoint, connection, peer, false).await
    })
}

struct Link {
    endpoint: Endpoint,
    connection: Connection,
    reader: AsyncMutex<Input>,
    writer: AsyncMutex<SendStream>,
}

impl Link {
    async fn open(
        endpoint: Endpoint,
        connection: Connection,
        peer: SocketAddr,
        host: bool,
    ) -> io::Result<Self> {
        if connection.remote_address() != peer {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // open_bi alone is invisible to the peer. Exchange exactly one
        // transport byte each, without consuming the following Noise record.
        let (mut writer, mut reader) = if host {
            connection.accept_bi().await?
        } else {
            connection.open_bi().await?
        };
        if !host {
            writer.write_all(b"Q").await?;
        }
        let mut byte = [0];
        if reader.read(&mut byte).await? != Some(1) || byte != *b"Q" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if host {
            writer.write_all(b"Q").await?;
        }
        Ok(Self {
            endpoint,
            connection,
            reader: AsyncMutex::new(Input {
                stream: reader,
                peeked: None,
            }),
            writer: AsyncMutex::new(writer),
        })
    }
}

fn establish(
    stop: &AtomicBool,
    limit: Duration,
    operation: impl Future<Output = io::Result<Link>>,
) -> io::Result<Channel> {
    let check = || {
        if stop.load(Ordering::Acquire) {
            Err(io::Error::from(io::ErrorKind::Interrupted))
        } else {
            Ok(())
        }
    };
    check()?;
    let start = Instant::now();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("remora-quic")
        .enable_io()
        .enable_time()
        .build()?;
    let link = runtime.block_on(async {
        let mut task = pin!(operation);
        loop {
            check()?;
            let remaining = limit.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            // Timing out this borrow keeps the same handshake in progress.
            if let Ok(result) = timeout(remaining.min(POLL), task.as_mut()).await {
                return result;
            }
        }
    })?;
    check()?;
    Ok(Channel(Arc::new(Shared {
        link,
        settings: Mutex::default(),
        runtime,
    })))
}

struct Input {
    stream: RecvStream,
    peeked: Option<u8>,
}

#[derive(Clone, Copy, Default)]
struct Settings {
    read: Option<Duration>,
    write: Option<Duration>,
    nonblocking: bool,
}

struct Shared {
    link: Link,
    settings: Mutex<Settings>,
    runtime: Runtime,
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Give the driver a short chance to transmit CONNECTION_CLOSE before
        // dropping the last handle and its dedicated runtime.
        self.link.endpoint.close(0u8.into(), &[]);
        self.runtime.block_on(async {
            let _ = timeout(Duration::from_millis(50), self.link.endpoint.wait_idle()).await;
        });
    }
}

/// Clones share socket-like flags and the peeked byte. A blocked reader
/// never holds the writer lock, and neither lock is needed to interrupt I/O.
#[derive(Clone)]
pub struct Channel(Arc<Shared>);

impl Channel {
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.0.link.connection.remote_address())
    }

    pub fn set_read_timeout(&self, value: Option<Duration>) -> io::Result<()> {
        if value == Some(Duration::ZERO) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.0.settings.lock().unwrap().read = value;
        Ok(())
    }

    pub fn set_write_timeout(&self, value: Option<Duration>) -> io::Result<()> {
        if value == Some(Duration::ZERO) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.0.settings.lock().unwrap().write = value;
        Ok(())
    }

    pub fn set_nonblocking(&self, value: bool) -> io::Result<()> {
        self.0.settings.lock().unwrap().nonblocking = value;
        Ok(())
    }

    pub fn shutdown(&self) {
        self.0.link.connection.close(0u8.into(), &[]);
    }

    fn wait<T>(&self, writing: bool, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        let settings = *self.0.settings.lock().unwrap();
        if settings.nonblocking {
            let mut cx = Context::from_waker(Waker::noop());
            return match pin!(work).poll(&mut cx) {
                Poll::Ready(result) => result,
                Poll::Pending => Err(io::ErrorKind::WouldBlock.into()),
            };
        }
        let limit = if writing {
            settings.write
        } else {
            settings.read
        };
        self.0.runtime.block_on(async {
            match limit {
                Some(duration) => timeout(duration, work)
                    .await
                    .map_err(|_| io::ErrorKind::TimedOut)?,
                None => work.await,
            }
        })
    }

    pub fn peek(&self, dst: &mut [u8]) -> io::Result<usize> {
        self.receive(dst, true)
    }

    fn receive(&self, dst: &mut [u8], peek: bool) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        self.wait(false, async {
            let mut input = self.0.link.reader.lock().await;
            if let Some(first) = input.peeked {
                dst[0] = first;
                if !peek {
                    input.peeked = None;
                }
                return Ok(1);
            }
            let buffer = if peek { &mut dst[..1] } else { &mut *dst };
            let n = input
                .stream
                .read(buffer)
                .await
                .map_err(|e| match e {
                    quinn::ReadError::ConnectionLost(err) => connection_error(err),
                    other => other.into(),
                })?
                .unwrap_or(0);
            if peek && n != 0 {
                input.peeked = Some(dst[0]);
            }
            Ok(n)
        })
    }
}

fn connection_error(error: quinn::ConnectionError) -> io::Error {
    match error {
        // A peer selecting Stop or Decline closes the whole connection.
        // Report it just like a closed TCP socket, including during peek.
        quinn::ConnectionError::ApplicationClosed(_) | quinn::ConnectionError::LocallyClosed => {
            io::ErrorKind::BrokenPipe.into()
        }
        quinn::ConnectionError::ConnectionClosed(_) => io::ErrorKind::ConnectionReset.into(),
        other => other.into(),
    }
}

impl Read for Channel {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.receive(dst, false)
    }
}

impl Write for Channel {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        // Both Quinn's single read and single write are cancellation-safe.
        // A timeout cannot discard a partially completed write_all.
        self.wait(true, async {
            let mut writer = self.0.link.writer.lock().await;
            writer.write(bytes).await.map_err(|e| match e {
                quinn::WriteError::ConnectionLost(err) => connection_error(err),
                other => other.into(),
            })
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::ErrorKind, thread};

    const LIMIT: Duration = Duration::from_secs(5);

    fn socket() -> (UdpSocket, SocketAddr) {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap();
        (socket, address)
    }

    fn pair(guest_first: bool) -> (Channel, Channel) {
        let identity = Identity::new().unwrap();
        let certificate = identity.certificate().to_vec();
        let (host, h) = socket();
        let (guest, g) = socket();
        let stop = AtomicBool::new(false);
        thread::scope(|s| {
            let owner = s.spawn(|| {
                if guest_first {
                    thread::sleep(POLL);
                }
                accept(host, g, identity, &stop, LIMIT).unwrap()
            });
            if !guest_first {
                thread::sleep(POLL);
            }
            let viewer = connect(guest, h, certificate, &stop, LIMIT).unwrap();
            let owner = owner.join().unwrap();
            assert_eq!(owner.peer_addr().unwrap(), g);
            assert_eq!(viewer.peer_addr().unwrap(), h);
            for socket in [&owner, &viewer] {
                socket.set_read_timeout(Some(LIMIT)).unwrap();
                socket.set_write_timeout(Some(LIMIT)).unwrap();
            }
            (owner, viewer)
        })
    }

    #[test]
    fn only_the_published_certificate_and_selected_peer_are_accepted() {
        for bad in [vec![], vec![0; 128], vec![0; 513]] {
            assert!(client(&bad).is_err());
        }
        let (host, h) = socket();
        let (guest, g) = socket();
        let identity = Identity::new().unwrap();
        let certificate = identity.certificate().to_vec();
        let stop = AtomicBool::new(false);
        thread::scope(|s| {
            let owner = s.spawn(|| accept(host, g, identity, &stop, LIMIT));
            let (other, _) = socket();
            let wrong_peer = connect(other, h, certificate, &stop, Duration::from_millis(200));
            assert!(matches!(wrong_peer, Err(e) if e.kind() == ErrorKind::TimedOut));
            let wrong = Identity::new().unwrap().certificate().to_vec();
            assert!(connect(guest, h, wrong, &stop, LIMIT).is_err());
            stop.store(true, Ordering::Release);
            assert!(owner.join().unwrap().is_err());
        });
    }

    #[test]
    fn establishment_timeout_and_cancellation() {
        let (silent, peer) = socket();
        let stop = AtomicBool::new(false);
        let owner = accept(socket().0, peer, Identity::new().unwrap(), &stop, POLL);
        assert!(matches!(owner, Err(e) if e.kind() == ErrorKind::TimedOut));
        thread::scope(|s| {
            let identity = Identity::new().unwrap();
            let cert = identity.certificate().to_vec();
            let owner = s.spawn(|| accept(socket().0, peer, identity, &stop, LIMIT));
            let guest = s.spawn(|| connect(socket().0, peer, cert, &stop, LIMIT));
            thread::sleep(Duration::from_millis(60));
            stop.store(true, Ordering::Release);
            for result in [owner.join().unwrap(), guest.join().unwrap()] {
                assert!(matches!(result, Err(e) if e.kind() == ErrorKind::Interrupted));
            }
        });
        drop(silent);
    }

    #[test]
    fn peek_and_deadlines_are_shared_across_clones() {
        let (owner, mut guest) = pair(true);
        let mut reader = owner.clone();
        let mut first = [0];
        assert!(owner.set_write_timeout(Some(Duration::ZERO)).is_err());
        assert!(owner.set_read_timeout(Some(Duration::ZERO)).is_err());
        owner.set_nonblocking(true).unwrap();
        assert_eq!(
            reader.peek(&mut first).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        reader.set_nonblocking(false).unwrap();
        owner.set_read_timeout(Some(POLL)).unwrap();
        assert_eq!(
            reader.peek(&mut first).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        owner.set_read_timeout(Some(LIMIT)).unwrap();
        guest.write_all(b"first Noise record").unwrap();
        assert_eq!(reader.peek(&mut first).unwrap(), 1);
        assert_eq!(first, *b"f");
        owner.set_nonblocking(true).unwrap();
        assert_eq!(owner.peek(&mut first).unwrap(), 1);
        assert_eq!(first, *b"f");
        owner.set_nonblocking(false).unwrap();
        let mut data = [0; 18];
        reader.read_exact(&mut data).unwrap();
        assert_eq!(&data, b"first Noise record");
        guest.shutdown();
        assert!(
            matches!(owner.peek(&mut first), Err(error) if error.kind()==ErrorKind::BrokenPipe)
        );
    }

    #[test]
    fn simultaneous_full_duplex_exchange_larger_than_window() {
        let (mut owner, mut guest) = pair(false);
        let mut from_guest = owner.clone();
        let mut from_owner = guest.clone();
        let a = (0..WINDOW * 2 + 57)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>();
        let b = vec![255; 128 * 1024];
        thread::scope(|s| {
            s.spawn(|| owner.write_all(&a).unwrap());
            s.spawn(|| guest.write_all(&b).unwrap());
            s.spawn(|| {
                let mut buf = vec![0; a.len()];
                from_owner.read_exact(&mut buf).unwrap();
                assert!(buf == a);
            });
            let mut buf = vec![0; b.len()];
            from_guest.read_exact(&mut buf).unwrap();
            assert!(buf == b);
        });
    }

    #[test]
    fn shutdown_wakes_reader_and_flow_control_blocked_writer() {
        let (owner, _guest) = pair(false);
        let mut writer = owner.clone();
        let mut reader = owner.clone();
        let data = vec![0; (WINDOW * 4) as usize];
        owner
            .set_write_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        assert_eq!(
            writer.write_all(&data).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        owner.set_write_timeout(Some(LIMIT)).unwrap();
        thread::scope(|s| {
            let read = s.spawn(|| reader.read(&mut [0]));
            let write = s.spawn(|| writer.write_all(&data));
            thread::sleep(POLL);
            owner.shutdown();
            for error in [
                read.join().unwrap().unwrap_err(),
                write.join().unwrap().unwrap_err(),
            ] {
                assert_ne!(error.kind(), ErrorKind::TimedOut);
            }
        });
    }
}
