//! The system picker is opened after both users approve the session.
//! A portal grant can only produce an input device for that same session.
use super::{Grants, Prepared, State, Stream, Wire, approved, invalid, picker_check};
use crate::events::Event;
use std::{io, time::Duration};

const PICK: &[u8] = b"PICK";
const PICK_CONTROL: &[u8] = b"PCTL";
const PICKER_TIMEOUT: Duration = Duration::from_secs(75);

pub(super) enum Device {
    #[cfg(not(feature = "smoke"))]
    Native(Box<crate::input::Controller>),
    #[cfg(all(target_os = "linux", not(feature = "smoke")))]
    Portal(Box<crate::linux_capture::portal::PortalInput>),
    #[cfg(feature = "smoke")]
    Synthetic,
}

impl Device {
    pub(super) fn apply(&mut self, event: Event) -> io::Result<()> {
        match self {
            #[cfg(not(feature = "smoke"))]
            Self::Native(native) => native.apply(&event),
            #[cfg(all(target_os = "linux", not(feature = "smoke")))]
            Self::Portal(portal) => portal.apply(&event),
            #[cfg(feature = "smoke")]
            Self::Synthetic => {
                crate::smoke::observe(event);
                Ok(())
            }
        }
    }

    fn direct() -> io::Result<Self> {
        #[cfg(not(feature = "smoke"))]
        return crate::input::Controller::new().map(|d| Self::Native(Box::new(d)));
        #[cfg(feature = "smoke")]
        Ok(Self::Synthetic)
    }
}

pub(super) struct Access {
    pub prepared: Prepared,
    pub device: Option<Device>,
}

pub(super) fn acquire(
    socket: &Stream,
    wire: &mut Wire,
    c: &State,
    control: bool,
    choosing: impl FnOnce() -> io::Result<()>,
) -> io::Result<Access> {
    c.check()?;
    if !c.options.portal {
        let device = if control {
            Device::direct()
                .map_err(|e| eprintln!("Input unavailable: {e}"))
                .ok()
        } else {
            None
        };
        return Ok(Access {
            prepared: Prepared::Direct,
            device,
        });
    }
    if control {
        // Older viewers only understand a view-only picker. Require the new
        // acknowledgement before asking the OS for any device permission.
        socket.set_read_timeout(Some(super::TIMEOUT))?;
        wire.send(PICK_CONTROL)?;
        if wire.recv_limited(4)? != PICK_CONTROL {
            return Err(invalid());
        }
    } else {
        wire.send(PICK)?;
    }
    c.check()?;
    choosing()?;
    socket.set_nonblocking(true)?;
    let access = portal(control, || picker_check(socket, c))?;
    picker_check(socket, c)?;
    socket.set_nonblocking(false)?;
    Ok(access)
}

#[cfg(all(target_os = "linux", not(feature = "smoke")))]
fn portal(control: bool, check: impl FnMut() -> io::Result<()>) -> io::Result<Access> {
    let mut session = crate::linux_capture::portal::Session::open(control, check)?;
    let device = if control {
        session.take_input().map(|d| Device::Portal(Box::new(d)))
    } else {
        None
    };
    session.check()?;
    Ok(Access {
        prepared: Prepared::Selected(Box::new(session)),
        device,
    })
}

#[cfg(all(not(target_os = "linux"), not(feature = "smoke")))]
fn portal(_: bool, _: impl FnMut() -> io::Result<()>) -> io::Result<Access> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(feature = "smoke")]
fn portal(control: bool, mut check: impl FnMut() -> io::Result<()>) -> io::Result<Access> {
    // Let the test UI inspect both waiting screens and cancel the picker.
    for _ in 0..20 {
        check()?;
        std::thread::sleep(super::SHORT);
    }
    let allowed = control && !std::env::args().any(|arg| arg == "--portal-view-only");
    Ok(Access {
        prepared: Prepared::Direct,
        device: allowed.then_some(Device::Synthetic),
    })
}

pub(super) fn receive(
    socket: &Stream,
    wire: &mut Wire,
    choosing: impl FnOnce() -> io::Result<()>,
) -> io::Result<Grants> {
    let response = wire.recv_limited(4)?;
    if !matches!(response.as_slice(), PICK | PICK_CONTROL) {
        return approved(&response);
    }
    socket.set_read_timeout(Some(PICKER_TIMEOUT))?;
    choosing()?;
    if response == PICK_CONTROL {
        wire.send(PICK_CONTROL)?;
    }
    let grant = approved(&wire.recv_limited(4)?)?;
    if response == PICK && grant.control {
        return Err(invalid());
    }
    Ok(grant)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{session::Options, wire::handshake};
    use std::{
        net::{TcpListener, TcpStream},
        thread,
    };

    // These tests exchange only permission records on a local socket. They
    // must never reach an OS picker or a native input controller.
    fn pair() -> ((Stream, Wire), (Stream, Wire)) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let guest = Stream::from(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
        let host = Stream::from(listener.accept().unwrap().0);
        for socket in [&guest, &host] {
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
        }
        let peer = guest.try_clone().unwrap();
        let join = thread::spawn(move || handshake(peer, false, None).unwrap());
        let (owner, code) = handshake(host.try_clone().unwrap(), true, None).unwrap();
        let (viewer, other_code) = join.join().unwrap();
        assert_eq!(code, other_code);
        ((host, owner), (guest, viewer))
    }

    #[test]
    fn legacy_picker_cannot_grant_control() {
        for control in [false, true] {
            let ((_, mut owner), (guest, mut viewer)) = pair();
            owner.send(PICK).unwrap();
            owner.send(&[b'O', b'K', u8::from(control), 1]).unwrap();
            let result = receive(&guest, &mut viewer, || Ok(()));
            if control {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            } else {
                assert_eq!(
                    result.unwrap(),
                    Grants {
                        control: false,
                        audio: true
                    }
                );
            }
        }
    }

    #[test]
    fn control_picker_requires_explicit_support_before_opening() {
        for message in [PICK, b"OK\x01\x01", b"none"] {
            let ((host, mut owner), (_guest, mut viewer)) = pair();
            let state = State::new(Options {
                portal: true,
                ..Default::default()
            });
            let client = thread::spawn(move || {
                assert_eq!(viewer.recv_limited(4).unwrap(), PICK_CONTROL);
                viewer.send(message).unwrap();
            });
            let result = acquire(&host, &mut owner, &state, true, || {
                panic!("unexpected picker")
            });
            client.join().unwrap();
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::InvalidData));
        }
    }

    #[test]
    fn control_picker_ack_is_not_an_input_grant() {
        for control in [false, true] {
            let ((_host, mut owner), (guest, mut viewer)) = pair();
            let host = thread::spawn(move || {
                owner.send(PICK_CONTROL).unwrap();
                assert_eq!(owner.recv_limited(4).unwrap(), PICK_CONTROL);
                owner.send(&[b'O', b'K', u8::from(control), 0]).unwrap();
            });
            let actual = receive(&guest, &mut viewer, || Ok(())).unwrap();
            assert_eq!(
                actual,
                Grants {
                    control,
                    audio: false
                }
            );
            host.join().unwrap();
        }
    }
}
