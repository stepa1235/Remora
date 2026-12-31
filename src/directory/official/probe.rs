//! Check that UDP from this socket reaches the same IPv4 that served HTTPS.
//! No ID, ticket, owner credential or certificate is sent by datagram.
use super::{PORT, public};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub(super) struct Probe {
    pub socket: UdpSocket,
    pub token: Zeroizing<String>,
    pub service: SocketAddr,
}

fn matches(data: &[u8], request: &[u8; 64]) -> bool {
    if data.len() != 64 || &data[..4] != b"RMP1" || data[4..20] != request[4..20] {
        return false;
    }
    let ip = Ipv4Addr::new(data[20], data[21], data[22], data[23]);
    // The directory authenticates this short-lived observation when it
    // receives it over HTTPS. Nobody uses the raw UDP reply to pick a peer.
    public(ip) && u16::from_be_bytes([data[24], data[25]]) >= 1024
}

pub(super) fn attempt(server: Option<Ipv4Addr>, stop: &AtomicBool) -> Option<Probe> {
    let service = SocketAddr::from((server.filter(|ip| public(*ip))?, PORT));
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.set_nonblocking(true).ok()?;
    exchange(socket, service, stop, Duration::from_millis(850))
}

fn exchange(
    socket: UdpSocket,
    service: SocketAddr,
    stop: &AtomicBool,
    budget: Duration,
) -> Option<Probe> {
    let mut request = [0; 64];
    request[..4].copy_from_slice(b"RMU1");
    getrandom::fill(&mut request[4..20]).ok()?;
    let mut answer = [0; 65];
    let start = Instant::now();
    for wait in [230, 620] {
        if stop.load(Ordering::Acquire) || start.elapsed() >= budget {
            break;
        }
        socket.send_to(&request, service).ok()?;
        let deadline = (Instant::now() + Duration::from_millis(wait)).min(start + budget);
        while Instant::now() < deadline {
            if stop.load(Ordering::Acquire) {
                return None;
            }
            match socket.recv_from(&mut answer) {
                Ok((n, from)) if from == service && matches(&answer[..n], &request) => {
                    let token = Zeroizing::new(URL_SAFE_NO_PAD.encode(&answer[..n]));
                    return Some(Probe {
                        socket,
                        token,
                        service,
                    });
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return None,
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn local() -> UdpSocket {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
    }
    #[test]
    fn only_a_matching_response_on_the_same_socket_is_used() {
        let (client, server, other) = (local(), local(), local());
        let client_addr = client.local_addr().unwrap();
        let server_addr = server.local_addr().unwrap();
        client.set_nonblocking(true).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        thread::scope(|s| {
            let tx = s.spawn(|| {
                let mut packet = [0; 65];
                let (n, from) = server.recv_from(&mut packet).unwrap();
                assert_eq!(n, 64);
                assert_eq!(from, client_addr);
                assert_eq!(&packet[..4], b"RMU1");
                assert!(packet[20..].iter().all(|n| *n == 0));
                packet[..4].copy_from_slice(b"RMP1");
                packet[20..24].copy_from_slice(&[1, 1, 1, 1]);
                packet[24..26].copy_from_slice(&1024u16.to_be_bytes());
                other.send_to(&packet[..64], from).unwrap();
                server.send_to(&packet, from).unwrap();
                packet[4] ^= 1;
                server.send_to(&packet[..64], from).unwrap();
                packet[4] ^= 1;
                packet[63] = 7;
                server.send_to(&packet[..64], from).unwrap();
            });
            let probed = exchange(
                client,
                server_addr,
                &AtomicBool::new(false),
                Duration::from_secs(1),
            )
            .unwrap();
            tx.join().unwrap();
            assert_eq!(probed.socket.local_addr().unwrap(), client_addr);
            assert_eq!(probed.service, server_addr);
            let returned = URL_SAFE_NO_PAD.decode(probed.token.as_bytes()).unwrap();
            assert_eq!(returned.len(), 64);
            assert_eq!(returned[63], 7);
        });
    }

    #[test]
    fn udp_is_optional_and_cancellable() {
        let server = local();
        server.set_nonblocking(true).unwrap();
        let client = local();
        client.set_nonblocking(true).unwrap();
        let addr = server.local_addr().unwrap();
        assert!(exchange(client, addr, &AtomicBool::new(true), Duration::from_secs(1)).is_none());
        assert_eq!(
            server.recv(&mut [0u8; 64]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let client = local();
        client.set_nonblocking(true).unwrap();
        assert!(
            exchange(
                client,
                addr,
                &AtomicBool::new(false),
                Duration::from_millis(60)
            )
            .is_none()
        );
        for ip in [Some(Ipv4Addr::LOCALHOST), None] {
            assert!(attempt(ip, &AtomicBool::new(false)).is_none());
        }
    }
}
