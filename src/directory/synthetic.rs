//! Same-process stand-in. The smoke feature cannot reach a public service.
use super::{Id, Invitation, Issue, Peer};
use crate::{
    direct::{Destination, Listener},
    quic::Identity,
};
use std::{
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::{Mutex, atomic::AtomicBool},
};

struct Room {
    ticket: Invitation,
    offer: Option<(SocketAddr, Vec<u8>, crossbeam_channel::Sender<SocketAddr>)>,
}
static ROOM: Mutex<Option<Room>> = Mutex::new(None);
pub struct Registration {
    pub id: Id,
    pub ticket: Invitation,
    pub direct: Option<Listener>,
}
impl Registration {
    pub fn used(&self) -> bool {
        ROOM.lock().unwrap().is_none()
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        ROOM.lock().unwrap().take();
    }
}

fn local() -> Result<UdpSocket, Issue> {
    UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| Issue::Offline)
}

const EXAMPLE: &str = "RM-7K2X-9F4A";
pub fn create(_stop: &AtomicBool) -> Result<Registration, Issue> {
    let mut slot = ROOM.lock().unwrap();
    if slot.is_some() {
        return Err(Issue::Busy);
    }
    let id = Id::parse(EXAMPLE).ok_or(Issue::BadReply)?;
    let ticket = Invitation::new().map_err(|_| Issue::Offline)?;
    let (direct, offer) = if std::env::args().any(|a| a == "--quic") {
        let socket = local()?;
        let addr = socket.local_addr().map_err(|_| Issue::Offline)?;
        let identity = Identity::new().map_err(|_| Issue::Offline)?;
        let certificate = identity.certificate().to_vec();
        let (listener, tx) = Listener::new(socket, identity);
        (Some(listener), Some((addr, certificate, tx)))
    } else {
        (None, None)
    };
    *slot = Some(Room {
        ticket: ticket.clone(),
        offer,
    });
    Ok(Registration { id, ticket, direct })
}
pub fn claim(id: Id, _stop: &AtomicBool) -> Result<Peer, Issue> {
    if id.as_str() != EXAMPLE {
        return Err(Issue::Expired);
    }
    let room = ROOM.lock().unwrap().take().ok_or(Issue::Expired)?;
    let direct = if let Some((peer, certificate, tx)) = room.offer {
        let socket = local()?;
        let addr = socket.local_addr().map_err(|_| Issue::Offline)?;
        // Simulate a verified mapping that is unreachable between the
        // peers. The waiting host keeps its bound socket but never replies.
        if !std::env::args().any(|a| a == "--udp-blocked") {
            tx.send(addr).map_err(|_| Issue::Expired)?;
        }
        Some(Destination {
            socket,
            peer,
            certificate,
        })
    } else {
        None
    };
    Ok(Peer {
        address: Ipv4Addr::LOCALHOST,
        ticket: room.ticket,
        direct,
    })
}

#[test]
fn one_claim_or_one_revocation() {
    let stop = AtomicBool::new(false);
    let room = create(&stop).unwrap();
    assert!(claim(room.id.clone(), &stop).is_ok());
    assert!(matches!(claim(room.id.clone(), &stop), Err(Issue::Expired)));
    drop(room);
    let room = create(&stop).unwrap();
    let id = room.id.clone();
    drop(room);
    assert!(matches!(claim(id, &stop), Err(Issue::Expired)));
}
