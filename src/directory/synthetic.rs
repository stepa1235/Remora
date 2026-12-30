//! Same-process stand-in. The smoke feature cannot reach a public service.
use super::{Id, Invitation, Issue, Peer};
use std::{net::Ipv4Addr, sync::Mutex};

static ROOM: Mutex<Option<Invitation>> = Mutex::new(None);
pub struct Registration {
    pub id: Id,
    pub ticket: Invitation,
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

const EXAMPLE: &str = "RM-7K2X-9F4A";
pub fn create(_stop: &std::sync::atomic::AtomicBool) -> Result<Registration, Issue> {
    let mut slot = ROOM.lock().unwrap();
    if slot.is_some() {
        return Err(Issue::Busy);
    }
    let id = Id::parse(EXAMPLE).ok_or(Issue::BadReply)?;
    let ticket = Invitation::new().map_err(|_| Issue::Offline)?;
    *slot = Some(ticket.clone());
    Ok(Registration { id, ticket })
}
pub fn claim(id: Id, _stop: &std::sync::atomic::AtomicBool) -> Result<Peer, Issue> {
    if id.as_str() != EXAMPLE {
        return Err(Issue::Expired);
    }
    let ticket = ROOM.lock().unwrap().take().ok_or(Issue::Expired)?;
    Ok(Peer {
        address: Ipv4Addr::LOCALHOST,
        ticket,
    })
}

#[test]
fn one_claim_or_one_revocation() {
    let stop = std::sync::atomic::AtomicBool::new(false);
    let room = create(&stop).unwrap();
    assert!(claim(room.id.clone(), &stop).is_ok());
    assert!(matches!(claim(room.id.clone(), &stop), Err(Issue::Expired)));
    drop(room);
    let room = create(&stop).unwrap();
    let id = room.id.clone();
    drop(room);
    assert!(matches!(claim(id, &stop), Err(Issue::Expired)));
}
