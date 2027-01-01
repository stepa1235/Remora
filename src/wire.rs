//! Single-session transport. Any I/O or protocol error terminates the session.
//! Both users must compare the code out of band before allowing screen data.
use crate::connection::Stream;
use std::{
    io::{self, Read, Write},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_MESSAGE: usize = 4 * 1024 * 1024;
const CHUNK: usize = 60 * 1024;
const TAG: usize = 16;
const HEADER: usize = 4 + TAG;

pub struct Wire {
    socket: Stream,
    transport: Arc<Mutex<snow::TransportState>>,
    scratch: Vec<u8>,
    setup_round_trip: Duration,
}

fn invalid(error: snow::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

pub fn handshake(
    socket: impl Into<Stream>,
    host: bool,
    invitation: Option<&crate::invite::Invitation>,
) -> io::Result<(Wire, String)> {
    let mut socket = socket.into();
    socket.low_latency()?;
    // Keep direct sessions compatible. Invitation sessions use the library's
    // standard XXpsk2 pattern, never a plaintext token or a fallback to XX.
    let suite = if invitation.is_some() {
        "Noise_XXpsk2_25519_ChaChaPoly_BLAKE2s"
    } else {
        "Noise_XX_25519_ChaChaPoly_BLAKE2s"
    };
    let mut builder = snow::Builder::new(suite.parse().map_err(invalid)?);
    if let Some(link) = invitation {
        builder = builder.psk(2, link.key()).map_err(invalid)?;
    }
    let key = builder.generate_keypair().map_err(invalid)?;
    let builder = builder
        .local_private_key(&key.private)
        .map_err(invalid)?
        .prologue(b"Remora direct media v2")
        .map_err(invalid)?;
    let mut state = if host {
        builder.build_responder()
    } else {
        builder.build_initiator()
    }
    .map_err(invalid)?;

    // In PSK mode the first empty payload also carries an authentication tag.
    let mut record = [0; 128];
    let first = if invitation.is_some() { 32 + TAG } else { 32 };
    // Both roles already have one request/response pair here. Use it as a
    // rough initial estimate, excluding accept(), the first read on the
    // owner, and all time spent waiting for humans to compare the code.
    let mut started = None;
    let mut setup_round_trip = Duration::ZERO;
    for size in [first, 96, 64] {
        if state.is_my_turn() {
            let n = state.write_message(&[], &mut record).map_err(invalid)?;
            if n != size {
                return Err(io::ErrorKind::InvalidData.into());
            }
            started = Some(Instant::now());
            socket.write_all(&record[..n])?;
        } else {
            socket.read_exact(&mut record[..size])?;
            if let Some(sent) = started {
                setup_round_trip = sent.elapsed();
            }
            state
                .read_message(&record[..size], &mut [0; 128])
                .map_err(invalid)?;
        }
    }

    let h = state.get_handshake_hash();
    let code = format!(
        "{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}",
        h[0], h[1], h[2], h[3], h[4], h[5]
    );
    let transport = state.into_transport_mode().map_err(invalid)?;
    Ok((
        Wire {
            socket,
            transport: Arc::new(Mutex::new(transport)),
            scratch: vec![0; HEADER + CHUNK + TAG],
            setup_round_trip,
        },
        code,
    ))
}

/// Directional wrappers have no Clone implementation. Each direction has
/// exactly one writer or reader, preserving the order of its Noise records.
pub struct Writer(Wire);
pub struct Reader(Wire);

impl Writer {
    pub fn setup_round_trip(&self) -> Duration {
        self.0.setup_round_trip
    }

    pub fn send(&mut self, data: &[u8]) -> io::Result<()> {
        self.0.send(data)
    }
}

impl Reader {
    pub fn recv(&mut self) -> io::Result<Vec<u8>> {
        self.0.recv()
    }

    pub fn recv_limited(&mut self, max: usize) -> io::Result<Vec<u8>> {
        self.0.recv_limited(max)
    }
}

impl Wire {
    pub fn split(self) -> io::Result<(Writer, Reader)> {
        let reader = Self {
            socket: self.socket.try_clone()?,
            transport: Arc::clone(&self.transport),
            scratch: vec![0; CHUNK + TAG],
            setup_round_trip: self.setup_round_trip,
        };
        Ok((Writer(self), Reader(reader)))
    }

    // The total length is encrypted and authenticated before allocating the body.
    pub fn send(&mut self, data: &[u8]) -> io::Result<()> {
        if data.len() > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "message too large",
            ));
        }
        // Keep the authenticated records identical to earlier clients, but
        // hand the header and first chunk to TCP/QUIC in a single write.
        // This also avoids a separate tiny write for every ACK/input/Opus.
        let mut chunks = data.chunks(CHUNK);
        self.send_records(&(data.len() as u32).to_be_bytes(), chunks.next())?;
        for chunk in chunks {
            self.send_record(chunk)?;
        }
        Ok(())
    }

    fn send_record(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.send_records(bytes, None)
    }

    fn send_records(&mut self, first: &[u8], second: Option<&[u8]>) -> io::Result<()> {
        // Never hold the Noise state while waiting for the peer or network.
        let n = {
            let mut state = self
                .transport
                .lock()
                .map_err(|_| io::Error::other("transport unavailable"))?;
            let mut used = state
                .write_message(first, &mut self.scratch)
                .map_err(invalid)?;
            if let Some(payload) = second {
                used += state
                    .write_message(payload, &mut self.scratch[used..])
                    .map_err(invalid)?;
            }
            used
        };
        self.socket.write_all(&self.scratch[..n])
    }

    pub fn recv(&mut self) -> io::Result<Vec<u8>> {
        self.recv_limited(MAX_MESSAGE)
    }

    pub fn recv_limited(&mut self, max: usize) -> io::Result<Vec<u8>> {
        let mut size = [0; 4];
        self.recv_record(&mut size)?;
        let len = u32::from_be_bytes(size) as usize;
        if len > max.min(MAX_MESSAGE) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message too large",
            ));
        }
        let mut data = vec![0; len];
        for chunk in data.chunks_mut(CHUNK) {
            self.recv_record(chunk)?;
        }
        Ok(data)
    }

    fn recv_record(&mut self, bytes: &mut [u8]) -> io::Result<()> {
        let record = &mut self.scratch[..bytes.len() + TAG];
        self.socket.read_exact(record)?;
        self.transport
            .lock()
            .map_err(|_| io::Error::other("transport unavailable"))?
            .read_message(record, bytes)
            .map_err(invalid)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::{TcpListener, TcpStream},
        thread,
        time::Duration,
    };

    fn session(stream: TcpStream, host: bool) -> (Wire, String) {
        let timeout = Some(Duration::from_secs(5));
        stream.set_read_timeout(timeout).unwrap();
        stream.set_write_timeout(timeout).unwrap();
        handshake(stream, host, None).unwrap()
    }

    #[test]
    fn invitation_codes_match_only_with_the_current_key() {
        use crate::invite::Invitation;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let old = Invitation::new().unwrap();
        for valid in [true, false] {
            let current = Invitation::new().unwrap();
            let presented = if valid { current.clone() } else { old.clone() };
            let connect = |stream: TcpStream, host, key: &Invitation| {
                let timeout = Some(Duration::from_secs(3));
                stream.set_read_timeout(timeout).unwrap();
                stream.set_write_timeout(timeout).unwrap();
                handshake(stream, host, Some(key)).map(|(_, code)| code)
            };
            thread::scope(|s| {
                let host = s.spawn(|| connect(listener.accept().unwrap().0, true, &current));
                let viewer = connect(TcpStream::connect(addr).unwrap(), false, &presented);
                let owner = host.join().unwrap();
                if valid {
                    assert_eq!(owner.unwrap(), viewer.unwrap());
                } else {
                    assert_eq!(viewer.unwrap_err().kind(), io::ErrorKind::InvalidData);
                    assert!(owner.is_err());
                }
            });
        }
    }

    #[test]
    fn an_invitation_cannot_silently_downgrade_to_direct() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let host = thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            handshake(stream, true, None).is_err()
        });
        let client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        assert!(
            handshake(
                client,
                false,
                Some(&crate::invite::Invitation::new().unwrap())
            )
            .is_err()
        );
        assert!(host.join().unwrap());
    }

    #[test]
    fn loopback_compare_codes_and_transfer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let host = thread::spawn(move || {
            let (mut wire, code) = session(listener.accept().unwrap().0, true);
            assert_eq!(wire.recv().unwrap(), b"approved");
            for len in [0, 1, CHUNK, CHUNK + 1, 200_000] {
                wire.send(&vec![0xab; len]).unwrap();
            }
            assert_eq!(
                wire.send(&vec![0; MAX_MESSAGE + 1]).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            wire.send_record(&u32::MAX.to_be_bytes()).unwrap();
            code
        });
        let (mut wire, code) = session(TcpStream::connect(addr).unwrap(), false);
        wire.send(b"approved").unwrap();
        for len in [0, 1, CHUNK, CHUNK + 1, 200_000] {
            assert_eq!(wire.recv().unwrap(), vec![0xab; len]);
        }
        assert_eq!(wire.recv().unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(host.join().unwrap(), code);
    }

    #[test]
    fn concurrent_media_and_control_after_approval() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        const SIZE: usize = 12 * CHUNK + 1;
        let host = thread::spawn(move || {
            let (mut wire, _) = session(listener.accept().unwrap().0, true);
            assert_eq!(wire.recv_limited(8).unwrap(), b"approved");
            wire.send(b"ok").unwrap();
            let (mut tx, mut rx) = wire.split().unwrap();
            let (input_received, first_input) = std::sync::mpsc::channel();
            let controls = thread::spawn(move || {
                for n in 0..16u8 {
                    assert_eq!(rx.recv_limited(1).unwrap(), [n]);
                    if n == 0 {
                        input_received.send(()).unwrap();
                    }
                }
                assert_eq!(
                    rx.recv_limited(1).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            });
            // Hold the frame body until a control has arrived. A receiver
            // holding the transport lock across a blocking read deadlocks here.
            tx.0.send_record(&(SIZE as u32).to_be_bytes()).unwrap();
            first_input.recv_timeout(Duration::from_secs(5)).unwrap();
            for chunk in vec![0x4e; SIZE].chunks(CHUNK) {
                tx.0.send_record(chunk).unwrap();
            }
            controls.join().unwrap();
        });
        let (mut wire, _) = session(TcpStream::connect(addr).unwrap(), false);
        wire.send(b"approved").unwrap();
        assert_eq!(wire.recv_limited(2).unwrap(), b"ok");
        let (mut tx, mut rx) = wire.split().unwrap();
        // Wait for the first bytes of media, but do not finish receiving until
        // controls start. A reader holding the shared lock would block writes.
        let (started, wait) = std::sync::mpsc::channel();
        let media = thread::spawn(move || {
            let mut header = [0; 4];
            rx.0.recv_record(&mut header).unwrap();
            assert_eq!(u32::from_be_bytes(header) as usize, SIZE);
            started.send(()).unwrap();
            let mut data = vec![0; SIZE];
            for chunk in data.chunks_mut(CHUNK) {
                rx.0.recv_record(chunk).unwrap();
            }
            assert!(data.iter().all(|&b| b == 0x4e));
        });
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        for n in 0..16u8 {
            tx.send(&[n]).unwrap();
        }
        media.join().unwrap();
        // Test the size limit only after the full frame has arrived. Sending
        // a body the receiver must ignore would leave unread bytes and cause
        // a TCP reset on close, potentially discarding the in-flight frame.
        tx.0.send_record(&8u32.to_be_bytes()).unwrap();
        host.join().unwrap();
    }
}
