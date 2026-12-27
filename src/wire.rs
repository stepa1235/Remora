//! Single-session transport. Any I/O or protocol error terminates the session.
//! Both users must compare the code out of band before allowing screen data.
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    sync::{Arc, Mutex},
};

const MAX_MESSAGE: usize = 4 * 1024 * 1024;
const CHUNK: usize = 60 * 1024;
const TAG: usize = 16;

pub struct Wire {
    socket: TcpStream,
    transport: Arc<Mutex<snow::TransportState>>,
    scratch: Vec<u8>,
}

fn invalid(error: snow::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

pub fn handshake(mut socket: TcpStream, host: bool) -> io::Result<(Wire, String)> {
    socket.set_nodelay(true)?;
    let params = "Noise_XX_25519_ChaChaPoly_BLAKE2s"
        .parse()
        .map_err(invalid)?;
    let builder = snow::Builder::new(params);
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

    // XX without application payloads has fixed record sizes for this suite.
    let mut record = [0; 128];
    for size in [32, 96, 64] {
        if state.is_my_turn() {
            let n = state.write_message(&[], &mut record).map_err(invalid)?;
            socket.write_all(&record[..n])?;
        } else {
            socket.read_exact(&mut record[..size])?;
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
            scratch: vec![0; CHUNK + TAG],
        },
        code,
    ))
}

/// Directional wrappers have no Clone implementation. Each direction has
/// exactly one TCP user, preserving the order of its Noise records.
pub struct Writer(Wire);
pub struct Reader(Wire);

impl Writer {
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
        self.send_record(&(data.len() as u32).to_be_bytes())?;
        for chunk in data.chunks(CHUNK) {
            self.send_record(chunk)?;
        }
        Ok(())
    }

    fn send_record(&mut self, bytes: &[u8]) -> io::Result<()> {
        // Never hold the Noise state while waiting for the peer or network.
        let n = {
            let mut state = self
                .transport
                .lock()
                .map_err(|_| io::Error::other("transport unavailable"))?;
            state
                .write_message(bytes, &mut self.scratch)
                .map_err(invalid)?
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
    use std::{net::TcpListener, thread, time::Duration};

    fn session(stream: TcpStream, host: bool) -> (Wire, String) {
        let timeout = Some(Duration::from_secs(5));
        stream.set_read_timeout(timeout).unwrap();
        stream.set_write_timeout(timeout).unwrap();
        handshake(stream, host).unwrap()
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
