//! Test-only rendezvous inside tests/nat-lab. No real directory, display,
//! audio, input or external routes. The two clients use the production
//! rendezvous, QUIC connection and Noise code verification.
use super::{Destination, Identity, Listener};
use crate::{connection::Stream, invite::Invitation, wire};
use std::{
    env, fs,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::atomic::AtomicBool,
    time::Duration,
};

const SERVER: &str = "192.0.2.1:3478";
const HOST: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);
const VIEWER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 20);
const TIMEOUT: Duration = Duration::from_secs(5);

fn address(role: u8, remote: SocketAddr) -> Vec<u8> {
    let SocketAddr::V4(addr) = remote else {
        panic!("Expected IPv4")
    };
    let mut response = vec![role];
    response.extend_from_slice(&addr.ip().octets());
    response.extend_from_slice(&addr.port().to_be_bytes());
    response
}

// The lab router enforces four registration packets and can then forward
// only peer-to-peer datagrams. The certificate is public and short-lived.
fn rendezvous(socket: UdpSocket) {
    let (mut host, mut viewer) = (None, None);
    let mut cert = vec![];
    for _ in 0..2 {
        let mut data = [0; 514];
        let (size, from) = socket.recv_from(&mut data).unwrap();
        match &data[..size] {
            [b'H', der @ ..] if from.ip() == HOST && (128..=512).contains(&der.len()) => {
                host = Some(from);
                cert.extend_from_slice(der);
            }
            b"V" if from.ip() == VIEWER => viewer = Some(from),
            _ => panic!("Unexpected test registration"),
        }
    }
    let (host, viewer) = (host.unwrap(), viewer.unwrap());
    let mut offer = address(b'H', host);
    offer.extend_from_slice(&cert);
    socket.send_to(&offer, viewer).unwrap();
    socket.send_to(&address(b'V', viewer), host).unwrap();
}

pub(super) fn exercise() {
    // Refuse to run on an ordinary desktop, even with --ignored.
    assert_eq!(
        fs::read_link("/proc/self/ns/net").unwrap().as_os_str(),
        env::var_os("LAB_NET").unwrap()
    );
    assert!(!std::path::Path::new("/dev/net/tun").exists());
    let routes = fs::read_to_string("/proc/net/route").unwrap();
    let mut records = routes.lines().skip(1);
    let record = records
        .next()
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>();
    assert_eq!(&record[..2], ["lab0", "000200C0"]);
    assert!(records.next().is_none());
    assert_eq!(env::var("REMORA_NAT_SERVER").unwrap(), SERVER);
    let role = env::var("REMORA_NAT_ROLE").unwrap();
    let local = match role.as_str() {
        "host" => "10.71.1.2:49123",
        "viewer" => "10.71.2.2:49123",
        "server" => SERVER,
        _ => panic!("Expected a lab role"),
    };
    let socket = UdpSocket::bind(local).unwrap();
    socket.set_read_timeout(Some(TIMEOUT)).unwrap();
    if role == "server" {
        return rendezvous(socket);
    }
    let host = role == "host";
    let identity = if host {
        let id = Identity::new().unwrap();
        let mut request = vec![b'H'];
        request.extend_from_slice(id.certificate());
        socket.send_to(&request, SERVER).unwrap();
        Some(id)
    } else {
        socket.send_to(b"V", SERVER).unwrap();
        None
    };
    let mut data = [0; 520];
    let (size, from) = socket.recv_from(&mut data).unwrap();
    assert_eq!(from, SERVER.parse::<SocketAddr>().unwrap());
    assert!((7..=519).contains(&size));
    let remote = Ipv4Addr::new(data[1], data[2], data[3], data[4]);
    let port = u16::from_be_bytes([data[5], data[6]]);
    assert_eq!(remote, if host { VIEWER } else { HOST });
    assert!((40000..=60000).contains(&port) && port != 49123);
    let peer = SocketAddr::from((remote, port));
    let stop = AtomicBool::new(false);
    socket.set_read_timeout(None).unwrap();
    let path = if let Some(id) = identity {
        assert_eq!((data[0], size), (b'V', 7));
        let (server, tx) = Listener::new(socket, id);
        tx.send(peer).unwrap();
        let target = server.peer().unwrap();
        assert_eq!(server.peer(), None);
        // A viewer may start before the owner's next HTTPS status poll.
        std::thread::sleep(Duration::from_millis(240));
        server.accept(target, &stop).unwrap()
    } else {
        assert_eq!(data[0], b'H');
        Destination {
            socket,
            peer,
            certificate: data[7..size].to_vec(),
        }
        .connect(&stop)
        .unwrap()
    };
    let stream = Stream::Quic(path);
    assert_eq!(stream.peer_addr().unwrap(), peer);
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    // Public, test-only fixture key. Real sessions obtain independent
    // random tickets via HTTPS. Neither test endpoint calls media::run.
    let key = Invitation::from_encoded("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA").unwrap();
    let (mut wire, code) = wire::handshake(stream, host, Some(&key)).unwrap();
    let payload: Vec<u8> = (0..128 * 1024).map(|i| (i % 251) as u8).collect();
    if host {
        assert!(wire.recv_limited(14).unwrap() == code.as_bytes());
        wire.send(code.as_bytes()).unwrap();
        wire.send(&payload).unwrap();
        assert_eq!(wire.recv_limited(4).unwrap(), b"done");
    } else {
        wire.send(code.as_bytes()).unwrap();
        assert!(wire.recv_limited(14).unwrap() == code.as_bytes());
        assert!(wire.recv_limited(payload.len()).unwrap() == payload);
        wire.send(b"done").unwrap();
        // Keep the socket alive until the host receives the acknowledgement.
        assert!(wire.recv_limited(1).is_err());
    }
}
