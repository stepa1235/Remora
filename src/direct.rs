//! UDP is optional and used only when both sides ask for an ID session.
//! The directory vouches for each public endpoint. These small packets open
//! a path, they carry no secrets and grant no permission to share a screen.
use crate::quic::{self, Identity};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::{
    io,
    net::{SocketAddr, UdpSocket},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const CONNECT: Duration = Duration::from_secs(8);
const INTERVAL: Duration = Duration::from_millis(100);
const POLL: Duration = Duration::from_millis(10);

pub struct Listener {
    socket: UdpSocket,
    identity: Identity,
    guest: Receiver<SocketAddr>,
}

pub struct Destination {
    pub socket: UdpSocket,
    pub peer: SocketAddr,
    pub certificate: Vec<u8>,
}

impl Listener {
    pub fn new(socket: UdpSocket, identity: Identity) -> (Self, Sender<SocketAddr>) {
        let (tx, guest) = bounded(1);
        (
            Self {
                socket,
                identity,
                guest,
            },
            tx,
        )
    }

    pub fn peer(&self) -> Option<SocketAddr> {
        self.guest.try_recv().ok()
    }

    pub fn accept(self, peer: SocketAddr, stop: &AtomicBool) -> io::Result<quic::Channel> {
        // The guest may already be sending, or its first packet may have
        // been discarded by the NAT. Only the exact registered peer counts.
        let left = meet(&self.socket, peer, stop, true, CONNECT)?;
        quic::accept(self.socket, peer, self.identity, stop, left)
    }
}

impl Destination {
    pub fn connect(self, stop: &AtomicBool) -> io::Result<quic::Channel> {
        let left = meet(&self.socket, self.peer, stop, false, CONNECT)?;
        quic::connect(self.socket, self.peer, self.certificate, stop, left)
    }
}

fn meet(
    socket: &UdpSocket,
    peer: SocketAddr,
    stop: &AtomicBool,
    host: bool,
    budget: Duration,
) -> io::Result<Duration> {
    let (send, expected) = if host {
        (b"RMA1", b"RMC1")
    } else {
        (b"RMC1", b"RMA1")
    };
    socket.set_nonblocking(true)?;
    let start = Instant::now();
    let mut next = start;
    let mut packet = [0; 64];
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let left = budget.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if Instant::now() >= next {
            socket.send_to(send, peer)?;
            next = Instant::now() + INTERVAL;
        }
        match socket.recv_from(&mut packet) {
            Ok((n, from)) if from == peer && &packet[..n] == expected => {
                // A final copy covers the case where our first datagram
                // reached the router before the other mapping existed.
                socket.send_to(send, peer)?;
                return Ok(left);
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        thread::sleep(POLL.min(left));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod lab;

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run only via tests/nat-lab/run.sh inside isolated networks"]
    fn two_home_networks() {
        super::lab::exercise();
    }

    use super::*;
    use std::net::Ipv4Addr;

    fn local() -> UdpSocket {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
    }

    #[test]
    fn unrelated_packets_cannot_select_a_different_recipient() {
        let (a, b, other) = (local(), local(), local());
        let addr = a.local_addr().unwrap();
        other.send_to(b"RMC1", addr).unwrap();
        b.send_to(b"RMA1", addr).unwrap();
        b.send_to(b"RMC1extra", addr).unwrap();
        let err = meet(
            &a,
            b.local_addr().unwrap(),
            &AtomicBool::new(false),
            true,
            Duration::from_millis(80),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        other.set_nonblocking(true).unwrap();
        assert_eq!(
            other.recv(&mut [0; 1]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn stopped_before_connect_sends_nothing() {
        let (a, b) = (local(), local());
        let err = meet(
            &a,
            b.local_addr().unwrap(),
            &AtomicBool::new(true),
            false,
            CONNECT,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        b.set_nonblocking(true).unwrap();
        assert_eq!(
            b.recv(&mut [0; 4]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}
