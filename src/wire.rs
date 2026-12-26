//! Single-session transport. Any I/O or protocol error terminates the session.
//! Both users must compare the code out of band before allowing screen data.
use std::{
    io::{self, Read, Write},
    net::TcpStream,
};

const MAX_MESSAGE: usize = 4 * 1024 * 1024;
const CHUNK: usize = 60 * 1024;
const TAG: usize = 16;

pub struct Wire {
    socket: TcpStream,
    transport: snow::TransportState,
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
        .prologue(b"Remora direct view v1")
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
            transport,
            scratch: vec![0; CHUNK + TAG],
        },
        code,
    ))
}

impl Wire {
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
        let n = self
            .transport
            .write_message(bytes, &mut self.scratch)
            .map_err(invalid)?;
        self.socket.write_all(&self.scratch[..n])
    }

    pub fn recv(&mut self) -> io::Result<Vec<u8>> {
        let mut size = [0; 4];
        self.recv_record(&mut size)?;
        let len = u32::from_be_bytes(size) as usize;
        if len > MAX_MESSAGE {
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
}
