use super::SAMPLES;
use std::{
    io::{self, Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const BYTES: usize = SAMPLES * 2;
const TIMEOUT: Duration = Duration::from_millis(80);

struct Stream {
    socket: UnixStream,
    child: Child,
}

impl Stream {
    fn open(record: bool) -> io::Result<Self> {
        // Use a socket pair rather than blocking pipes: even a stalled audio
        // daemon must not block a worker indefinitely during session shutdown.
        let (socket, peer) = UnixStream::pair()?;
        let peer = Stdio::from(OwnedFd::from(peer));
        let mut cmd = Command::new(if record { "parec" } else { "pacat" });
        cmd.args([
            "--raw",
            "--rate=48000",
            "--channels=2",
            "--format=s16le",
            "--latency-msec=40",
            "--process-time-msec=10",
            "--client-name=Remora",
        ]);
        if record {
            // Never omit --device: the default recording source may be a mic.
            cmd.args(["--record", "--device=@DEFAULT_MONITOR@"])
                .stdin(Stdio::null())
                .stdout(peer);
        } else {
            cmd.args(["--playback", "--device=@DEFAULT_SINK@"])
                .stdin(peer)
                .stdout(Stdio::null());
        }
        let child = cmd.spawn()?;
        Ok(Self { socket, child })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Recorder {
    stream: Stream,
    bytes: [u8; BYTES],
    filled: usize,
}

impl Recorder {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            stream: Stream::open(true)?,
            bytes: [0; BYTES],
            filled: 0,
        })
    }

    pub fn read(&mut self, pcm: &mut [i16; SAMPLES]) -> io::Result<bool> {
        let deadline = Instant::now() + TIMEOUT;
        while self.filled < BYTES {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            self.stream.socket.set_read_timeout(Some(remaining))?;
            match self.stream.socket.read(&mut self.bytes[self.filled..]) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "parec exited")),
                Ok(n) => self.filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(false);
                }
                Err(e) => return Err(e),
            }
        }
        for (sample, &bytes) in pcm.iter_mut().zip(self.bytes.as_chunks::<2>().0) {
            *sample = i16::from_le_bytes(bytes);
        }
        self.filled = 0;
        Ok(true)
    }
}

pub struct Player(Stream);

impl Player {
    pub fn new() -> io::Result<Self> {
        Ok(Self(Stream::open(false)?))
    }

    pub fn write(&mut self, pcm: &[i16; SAMPLES]) -> io::Result<()> {
        let mut bytes = [0; BYTES];
        for (sample, pair) in pcm.iter().zip(bytes.as_chunks_mut::<2>().0) {
            *pair = sample.to_le_bytes();
        }
        let deadline = Instant::now() + TIMEOUT;
        let mut pending = &bytes[..];
        while !pending.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.0.socket.set_write_timeout(Some(remaining))?;
            match self.0.socket.write(pending) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => pending = &pending[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

#[test]
#[ignore = "Use python3 tests/pipewire-loopback.py with a private PipeWire server"]
fn isolated_loopback() -> Result<(), &'static str> {
    // A regular cargo test --ignored must never open the user's sound server.
    // The launcher embeds the unique socket path at compile time, then checks
    // that the server has only the virtual sink and its monitor before launch.
    let server = option_env!("REMORA_PRIVATE_PULSE_SERVER")
        .ok_or("run python3 tests/pipewire-loopback.py")?;
    assert!(server.starts_with("unix:/tmp/remora-pulse-") && server.ends_with("/pulse/native"));
    assert_eq!(std::env::var("PULSE_SERVER").as_deref(), Ok(server));
    let mut recorder = Recorder::new().unwrap();
    let mut player = Player::new().unwrap();
    let expected: [i16; SAMPLES] = std::array::from_fn(|i| {
        let value = (i / 2) as i16;
        if i % 2 == 0 {
            value + 400
        } else {
            -value - 1300
        }
    });
    let mut received = [0; 2 * SAMPLES];
    let deadline = Instant::now() + Duration::from_secs(3);
    // The beginning of a monitor packet need not match a playback boundary.
    // Require one entire stereo packet, including the correct channel order.
    while Instant::now() < deadline {
        player.write(&expected).unwrap();
        let mut block = [0; SAMPLES];
        if recorder.read(&mut block).unwrap() {
            received.copy_within(SAMPLES.., 0);
            received[SAMPLES..].copy_from_slice(&block);
            if received.windows(SAMPLES).step_by(2).any(|p| p == expected) {
                return Ok(());
            }
        }
    }
    Err("no complete, unmodified stereo packet received")
}
