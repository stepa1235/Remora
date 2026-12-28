use super::SAMPLES;
use std::{
    collections::VecDeque,
    io,
    marker::PhantomData,
    ptr,
    rc::Rc,
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Media::Audio::*,
    System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    },
};

const FRAMES: u32 = (SAMPLES / 2) as u32;
const TIMEOUT: Duration = Duration::from_millis(80);

// COM initialization and release must happen on this same thread.
struct Apartment(PhantomData<Rc<()>>);
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

struct Stream {
    client: IAudioClient,
    capacity: u32,
    // Fields drop in declaration order. Keep COM initialized until every
    // audio interface has been released, including on initialization errors.
    _apartment: Apartment,
}

impl Stream {
    fn open(loopback: bool) -> io::Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(io::Error::other)?;
            let apartment = Apartment(PhantomData);
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(io::Error::other)?;
            // Both paths start with eRender. There is deliberately no fallback
            // to a capture endpoint (the user's microphone).
            let output = devices
                .GetDefaultAudioEndpoint(eRender, eMultimedia)
                .map_err(io::Error::other)?;
            let client: IAudioClient = output
                .Activate(CLSCTX_ALL, None)
                .map_err(io::Error::other)?;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 192_000,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let mut flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if loopback {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            // Shared-mode engine handles conversion. Request 60 ms of space.
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 600_000, 0, &format, None)
                .map_err(io::Error::other)?;
            let capacity = client.GetBufferSize().map_err(io::Error::other)?;
            if capacity == 0 || capacity > 48_000 {
                return Err(io::Error::other("invalid WASAPI buffer size"));
            }
            Ok(Self {
                client,
                capacity,
                _apartment: apartment,
            })
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

pub struct Recorder {
    capture: IAudioCaptureClient,
    stream: Stream,
    pending: VecDeque<i16>,
}

// A loopback endpoint can stop delivering packets while idle. Never splice
// a partial 20 ms block from before a timeout or device glitch into new audio.
fn check_continuity(pending: &mut VecDeque<i16>, packet_flags: Option<u32>) {
    if packet_flags.is_none_or(|flags| flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0)
    {
        pending.clear();
    }
}

impl Recorder {
    pub fn new() -> io::Result<Self> {
        let stream = Stream::open(true)?;
        let capture = unsafe { stream.client.GetService() }.map_err(io::Error::other)?;
        let pending = VecDeque::with_capacity(stream.capacity as usize * 2 + SAMPLES);
        unsafe { stream.client.Start() }.map_err(io::Error::other)?;
        Ok(Self {
            capture,
            stream,
            pending,
        })
    }

    pub fn read(&mut self, pcm: &mut [i16; SAMPLES]) -> io::Result<bool> {
        let deadline = Instant::now() + TIMEOUT;
        while self.pending.len() < SAMPLES {
            if Instant::now() >= deadline {
                check_continuity(&mut self.pending, None);
                return Ok(false);
            }
            if unsafe { self.capture.GetNextPacketSize() }.map_err(io::Error::other)? == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            let mut data = ptr::null_mut();
            let mut count = 0;
            let mut flags = 0;
            unsafe {
                self.capture
                    .GetBuffer(&mut data, &mut count, &mut flags, None, None)
                    .map_err(io::Error::other)?;
                if count == 0 {
                    continue;
                }
                let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                if count > self.stream.capacity || (!silent && data.is_null()) {
                    let _ = self.capture.ReleaseBuffer(count);
                    return Err(io::Error::other("invalid WASAPI loopback packet"));
                }
                check_continuity(&mut self.pending, Some(flags));
                let samples = count as usize * 2;
                if silent {
                    self.pending.resize(self.pending.len() + samples, 0);
                } else {
                    // WASAPI owns the packet until ReleaseBuffer; copy all
                    // samples, retaining the tail for the next 20 ms block.
                    let bytes = std::slice::from_raw_parts(data, samples * 2);
                    self.pending.extend(
                        bytes
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .copied()
                            .map(i16::from_le_bytes),
                    );
                }
                self.capture
                    .ReleaseBuffer(count)
                    .map_err(io::Error::other)?;
            }
        }
        for (sample, value) in pcm.iter_mut().zip(self.pending.drain(..SAMPLES)) {
            *sample = value;
        }
        Ok(true)
    }
}

#[test]
fn incomplete_blocks_are_kept_only_across_contiguous_packets() {
    let gap = AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32;
    let silent = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
    for flags in [None, Some(gap), Some(gap | silent)] {
        let mut pending = VecDeque::from([1; SAMPLES / 2]);
        check_continuity(&mut pending, flags);
        assert!(pending.is_empty());
    }
    for flags in [0, silent] {
        let mut pending = VecDeque::from([1; SAMPLES / 2]);
        check_continuity(&mut pending, Some(flags));
        assert_eq!(pending.len(), SAMPLES / 2);
    }
}

pub struct Player {
    render: IAudioRenderClient,
    stream: Stream,
    started: bool,
}

impl Player {
    pub fn new() -> io::Result<Self> {
        let stream = Stream::open(false)?;
        let render = unsafe { stream.client.GetService() }.map_err(io::Error::other)?;
        Ok(Self {
            render,
            stream,
            started: false,
        })
    }

    pub fn write(&mut self, pcm: &[i16; SAMPLES]) -> io::Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        let mut offset = 0;
        while offset < FRAMES {
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let queued =
                unsafe { self.stream.client.GetCurrentPadding() }.map_err(io::Error::other)?;
            let count = self
                .stream
                .capacity
                .saturating_sub(queued)
                .min(FRAMES - offset);
            if count == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            unsafe {
                let target = self.render.GetBuffer(count).map_err(io::Error::other)?;
                // Exactly count stereo frames, four bytes per frame.
                ptr::copy_nonoverlapping(
                    pcm.as_ptr().add(offset as usize * 2).cast::<u8>(),
                    target,
                    count as usize * 4,
                );
                self.render
                    .ReleaseBuffer(count, 0)
                    .map_err(io::Error::other)?;
                if !self.started {
                    self.stream.client.Start().map_err(io::Error::other)?;
                    self.started = true;
                }
            }
            offset += count;
        }
        Ok(())
    }
}
