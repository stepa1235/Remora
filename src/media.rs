//! One authenticated, full-duplex session. No device is opened until both
//! parties have approved. Media and input have independent producers; the
//! network writer is the sole owner of its direction's ordered Noise stream.
mod flow;
use crate::{
    App, audio,
    connection::Stream,
    events,
    input::Controller,
    picture::{Prepared, Quality, Resolution, Source},
    session::{Grants, State},
    video::{Codec, Decoder, Encoder},
    wire::{Reader, Wire, Writer},
};
use crossbeam_channel::{Receiver, SendTimeoutError, Sender, TrySendError, bounded, select_biased};
use flow::{Flight, Report};
use slint::Weak;
use std::{
    io,
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

const VIDEO_NV: u8 = 1;
const VIDEO_CPU: u8 = 2;
const VIDEO_JPEG: u8 = 3;
const AUDIO: u8 = 4;
const AUDIO_OFF: u8 = 5;
const ACK: u8 = 6;
const INPUT: u8 = 7;
const CONTROL_OFF: u8 = 8;
const DECODE_QUEUE: usize = 4;
const SHORT: Duration = Duration::from_millis(20);
const TIMEOUT: Duration = Duration::from_secs(10);
const PICKER_TIMEOUT: Duration = Duration::from_secs(75);
const PICK: &[u8] = b"PICK";

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unexpected session packet")
}
fn disconnected() -> io::Error {
    io::ErrorKind::BrokenPipe.into()
}
fn approved(data: &[u8]) -> io::Result<Grants> {
    match data {
        [b'O', b'K', control @ 0..=1, audio @ 0..=1] => Ok(Grants {
            control: *control != 0,
            audio: *audio != 0,
        }),
        _ => Err(invalid()),
    }
}
fn number(data: &[u8]) -> io::Result<u32> {
    Ok(u32::from_be_bytes(data.try_into().map_err(|_| invalid())?))
}

fn choosing_screen(ui: &Weak<App>) -> io::Result<()> {
    ui.upgrade_in_event_loop(|app| app.set_stage(5))
        .map_err(io::Error::other)
}

// Neither peer may send media, input or further grants while the owner is
// choosing a display. A disconnect should close the local dialog promptly.
fn picker_check(socket: &Stream, c: &State) -> io::Result<()> {
    c.check()?;
    match socket.peek(&mut [0u8; 1]) {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Ok(0) => Err(disconnected()),
        Ok(_) => Err(invalid()),
        Err(e) => Err(e),
    }
}

pub fn run(
    ui: &Weak<App>,
    c: &State,
    socket: Stream,
    mut wire: Wire,
    host: bool,
    mut grant: Grants,
) -> io::Result<()> {
    let mut device = None;
    let mut prepared = Prepared::Direct;
    c.check()?;
    if host {
        if c.options.portal {
            grant.control = false;
            wire.send(PICK)?;
            choosing_screen(ui)?;
            socket.set_nonblocking(true)?;
            prepared = Prepared::select(|| picker_check(&socket, c))?;
            socket.set_nonblocking(false)?;
        }
        if grant.control && !cfg!(feature = "smoke") {
            device = Controller::new()
                .map_err(|e| eprintln!("Input unavailable: {e}"))
                .ok();
            grant.control = device.is_some();
        }
        c.check()?;
        wire.send(&[b'O', b'K', u8::from(grant.control), u8::from(grant.audio)])?;
    } else {
        let response = wire.recv_limited(4)?;
        if response == PICK {
            choosing_screen(ui)?;
            socket.set_read_timeout(Some(PICKER_TIMEOUT))?;
            grant = approved(&wire.recv_limited(4)?)?;
            if grant.control {
                return Err(invalid());
            }
        } else {
            grant = approved(&response)?;
        }
    }
    c.check()?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    let (writer, reader) = wire.split()?;
    ui.upgrade_in_event_loop(move |app| {
        app.set_interactive(grant.control);
        app.set_audio_on(grant.audio);
        app.set_stage(4);
    })
    .map_err(io::Error::other)?;
    if host {
        share(ui, c, writer, reader, grant, device, prepared)
    } else {
        watch(ui, c, writer, reader, grant)
    }
}

// If a media worker exits, also interrupt all blocking network reads/writes.
// Record the originating failure before the other threads report shutdown.
fn worker(c: &State, work: impl FnOnce() -> io::Result<()>) {
    struct Close<'a>(&'a State);
    impl Drop for Close<'_> {
        fn drop(&mut self) {
            self.0.shutdown();
        }
    }
    let _close = Close(c);
    if let Err(e) = work()
        && c.check().is_ok()
    {
        c.fail(e);
    }
}

fn send<T>(c: &State, tx: &Sender<T>, mut data: T) -> io::Result<()> {
    loop {
        c.check()?;
        match tx.send_timeout(data, SHORT) {
            Ok(()) => return Ok(()),
            Err(SendTimeoutError::Disconnected(_)) => return Err(disconnected()),
            Err(SendTimeoutError::Timeout(value)) => data = value,
        }
    }
}

fn audio_status(ui: &Weak<App>, failed: bool) {
    let _ = ui.upgrade_in_event_loop(move |app| {
        app.set_audio_on(false);
        app.set_audio_failed(failed);
    });
}

fn audio_capture(ui: &Weak<App>, c: &State, tx: Sender<Vec<u8>>) {
    let result = audio::record(&c.audio_stop, |mut encoded| {
        encoded.insert(0, AUDIO);
        match tx.try_send(encoded) {
            Err(TrySendError::Disconnected(_)) => Err(disconnected()),
            _ => Ok(()), // discard if the bounded media queue is full
        }
    });
    if c.check().is_ok() {
        let failed = result.is_err();
        if let Err(e) = result {
            eprintln!("System audio unavailable: {e}");
        }
        c.audio_stop.store(true, Ordering::Release);
        audio_status(ui, failed);
        let _ = send(c, &tx, vec![AUDIO_OFF, u8::from(failed)]);
    }
}

#[cfg(all(target_os = "linux", not(feature = "smoke")))]
pub(crate) fn monitor_permission(c: &State, check: impl Fn() -> io::Result<()>) {
    worker(c, || {
        loop {
            c.check()?;
            check()?;
            let _ = c.wake.recv_timeout(SHORT);
        }
    });
}

fn share(
    ui: &Weak<App>,
    c: &State,
    mut writer: Writer,
    mut reader: Reader,
    grant: Grants,
    mut device: Option<Controller>,
    prepared: Prepared,
) -> io::Result<()> {
    let (_, _, fps, bitrate) = c.options.profile.target();
    let flight = Flight::new(writer.setup_round_trip(), fps, bitrate);
    let (tx, rx) = bounded::<Vec<u8>>(2);
    let (keys, batches) = bounded(8);
    #[cfg(all(target_os = "linux", not(feature = "smoke")))]
    let monitor = match &prepared {
        Prepared::Selected(session) => Some(session.monitor()),
        Prepared::Direct => None,
    };
    thread::scope(|s| {
        if grant.audio {
            s.spawn(|| audio_capture(ui, c, tx.clone()));
        }
        s.spawn(|| worker(c, || capture(ui, c, &tx, &flight, prepared)));
        s.spawn(|| {
            worker(c, || {
                loop {
                    c.check()?;
                    let Ok(data) = rx.recv_timeout(SHORT) else {
                        continue;
                    };
                    if data[0] == AUDIO && c.audio_stop.load(Ordering::Acquire) {
                        continue;
                    }
                    if matches!(data[0], VIDEO_NV | VIDEO_CPU | VIDEO_JPEG) {
                        flight.sent(number(&data[1..5])?, data.len() - 5)?;
                    }
                    writer.send(&data)?;
                }
            })
        });
        s.spawn(|| {
            worker(c, || {
                loop {
                    c.check()?;
                    let packet = reader.recv_limited(8193)?;
                    match packet.split_first() {
                        Some((&ACK, bytes)) => flight.ack(number(bytes)?)?,
                        Some((&INPUT, bytes)) if grant.control => {
                            // Ignore messages still in flight after revocation.
                            // Under overload release held buttons instead of
                            // silently discarding an arbitrary key-up.
                            if !c.control_stop.load(Ordering::Acquire)
                                && keys.try_send(events::parse(bytes)?).is_err()
                            {
                                c.revoke_control();
                            }
                        }
                        Some((&AUDIO_OFF, [])) if grant.audio => {
                            c.audio_stop.store(true, Ordering::Release);
                        }
                        _ => return Err(invalid()),
                    }
                }
            })
        });
        // Portal sessions are view only. Keep the session thread watching
        // the grant even when none of the media workers can make progress.
        #[cfg(all(target_os = "linux", not(feature = "smoke")))]
        if let Some(check) = monitor {
            monitor_permission(c, check);
            return;
        }
        if grant.control {
            // The input device stays on its creator thread. Dropping it
            // releases keys even if the remote end stops responding.
            'active: while !c.control_stop.load(Ordering::Acquire) {
                select_biased! {
                    recv(c.wake) -> _ => break,
                    recv(batches) -> batch => {
                        let Ok(batch) = batch else { break };
                        for event in batch {
                            if c.control_stop.load(Ordering::Acquire) { break 'active; }
                            if let Some(input) = device.as_mut()
                                && let Err(e) = input.apply(&event)
                            {
                                eprintln!("Control stopped: {e}");
                                c.revoke_control();
                                break 'active;
                            }
                            #[cfg(feature = "smoke")]
                            crate::smoke::observe(event);
                        }
                    }
                }
            }
            drop(device.take());
            if c.check().is_ok() {
                let _ = ui.upgrade_in_event_loop(|app| {
                    app.set_interactive(false);
                    app.set_grant(false);
                });
                let _ = send(c, &tx, vec![CONTROL_OFF]);
            }
        }
    });
    Ok(())
}

struct Stats {
    since: Instant,
    frames: u32,
    bytes: usize,
    format: Option<((u32, u32), &'static str)>,
}
impl Stats {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            bytes: 0,
            format: None,
        }
    }
    // Drop a partial interval on a format change. Mixing frames from two
    // resolutions would attribute their combined FPS to only the newer one.
    fn record(
        &mut self,
        now: Instant,
        size: (u32, u32),
        codec: &'static str,
        bytes: usize,
    ) -> Option<String> {
        let changed = self.format != Some((size, codec));
        self.frames += 1;
        self.bytes += bytes;
        let time = now.duration_since(self.since).as_secs_f32();
        if !changed && time < 1.0 {
            return None;
        }
        let mut line = format!("{codec}  ·  {}×{}", size.0, size.1);
        if !changed {
            let fps = self.frames as f32 / time;
            let rate = self.bytes as f32 * 8.0 / time / 1e6;
            let speed = if rate < 1.0 {
                format!("{:.0} kb/s", rate * 1000.0)
            } else {
                format!("{rate:.1} Mb/s")
            };
            line.push_str(&format!("  ·  {fps:.0} FPS  ·  {speed}"));
        }
        self.since = now;
        self.frames = 0;
        self.bytes = 0;
        self.format = Some((size, codec));
        Some(line)
    }

    fn update(
        &mut self,
        ui: &Weak<App>,
        size: (u32, u32),
        codec: &'static str,
        bytes: usize,
        sender: Option<(&str, Report, u32, bool)>,
    ) {
        let Some(mut line) = self.record(Instant::now(), size, codec, bytes) else {
            return;
        };
        if let Some((source, ..)) = sender {
            line = format!("{source} · {line}");
        }
        let link = sender.map(|(_, report, applied, limited)| {
            let response = (report.response.as_secs_f64() * 1000.0).round() as i32;
            (
                response.max(1),
                report.window as i32,
                (applied / 1000) as i32,
                limited,
            )
        });
        let _ = ui.upgrade_in_event_loop(move |app| {
            app.set_stats(line.into());
            if let Some((response, window, kbps, limited)) = link {
                app.set_response_ms(response);
                app.set_window_frames(window);
                app.set_target_kbps(kbps);
                app.set_adapted(limited);
            }
        });
    }
}

// Keep the clock on its original timeline across normal scheduler jitter.
// After a stall, resume at the current time without a burst of old frames.
fn next_capture(previous: Instant, interval: Duration, now: Instant) -> Instant {
    (previous + interval).max(now)
}

fn capture(
    ui: &Weak<App>,
    c: &State,
    tx: &Sender<Vec<u8>>,
    flight: &Flight,
    prepared: Prepared,
) -> io::Result<()> {
    c.check()?;
    let mut source = Source::new(prepared)?;
    let profile = c.options.profile;
    let (_, _, fps, bitrate) = profile.target();
    let mut size = (0, 0);
    let mut encoder = None;
    let mut stats = Stats::new();
    let mut id = 1u32;
    let mut due = Instant::now();
    let mut cadence = fps;
    let mut applied = bitrate;
    let mut unsupported = None;
    let mut resolution = Resolution::default();
    #[cfg(all(target_os = "windows", not(feature = "smoke")))]
    let first_frame = due + Duration::from_secs(3);
    loop {
        let feedback = flight.wait(c, id, cadence)?;
        let frame = match source.next(|| c.check()) {
            // DXGI can be slow to produce the initial frame. Each short
            // wait returns here so that Stop still cancels promptly.
            #[cfg(all(target_os = "windows", not(feature = "smoke")))]
            Err(e)
                if size == (0, 0)
                    && e.kind() == io::ErrorKind::TimedOut
                    && Instant::now() < first_frame =>
            {
                continue;
            }
            other => other?,
        };
        let quality = resolution.update(
            Instant::now(),
            feedback.target,
            profile,
            feedback.response >= Duration::from_millis(650),
        );
        let image = profile.adjust(frame, quality)?;
        c.check()?;
        if size != image.dimensions() {
            size = image.dimensions();
            applied = feedback.target;
            unsupported = None;
            // Release the previous hardware session before reserving another.
            drop(encoder.take());
            encoder = Some(Encoder::with_rate(
                size.0,
                size.1,
                fps,
                applied,
                bitrate,
                c.options.prefer_nvenc,
            )?);
        }
        let active = encoder.as_mut().ok_or_else(invalid)?;
        if applied != feedback.target && unsupported != Some(active.name()) {
            match active.set_bitrate(feedback.target) {
                Ok(()) => applied = feedback.target,
                Err(error) => {
                    // A driver may encode fine but lack dynamic rate support.
                    // Keep the live stream, and try again only on another backend.
                    eprintln!("{} bitrate adjustment unavailable: {error}", active.name());
                    unsupported = Some(active.name());
                }
            }
        }
        if let Some(bytes) = active.encode(&image)? {
            let kind = match active.codec() {
                Codec::H264 if active.name() == "NVENC" => VIDEO_NV,
                Codec::H264 => VIDEO_CPU,
                Codec::Jpeg => VIDEO_JPEG,
            };
            let mut packet = Vec::with_capacity(bytes.len() + 5);
            packet.push(kind);
            packet.extend_from_slice(&id.to_be_bytes());
            packet.extend_from_slice(&bytes);
            send(c, tx, packet)?;
            stats.update(
                ui,
                size,
                active.name(),
                bytes.len(),
                (!feedback.response.is_zero()).then_some((
                    source.name(),
                    feedback,
                    if kind == VIDEO_JPEG { 0 } else { applied },
                    applied < bitrate || quality != Quality::Full,
                )),
            );
            id = id.checked_add(1).ok_or_else(invalid)?;
        }
        let cap = match active.name() {
            "JPEG" => 15,
            "OpenH264" => 60,
            _ => fps,
        };
        cadence = fps.min(cap);
        let interval = Duration::from_secs_f64(1.0 / f64::from(cadence));
        due = next_capture(due, interval, Instant::now());
        thread::sleep(due.saturating_duration_since(Instant::now()));
    }
}

fn watch(
    ui: &Weak<App>,
    c: &State,
    mut writer: Writer,
    mut reader: Reader,
    grant: Grants,
) -> io::Result<()> {
    let (tx, video) = bounded::<Vec<u8>>(DECODE_QUEUE);
    let (sounds, audio_rx) = bounded::<Vec<u8>>(5);
    let (responses, ack) = bounded::<Vec<u8>>(8);
    thread::scope(|s| {
        if grant.audio {
            s.spawn(|| {
                if let Err(e) = audio::play(&c.audio_stop, &c.muted, audio_rx)
                    && c.check().is_ok()
                {
                    eprintln!("Audio playback unavailable: {e}");
                    audio_status(ui, true);
                    c.audio_stop.store(true, Ordering::Release);
                    let _ = send(c, &responses, vec![AUDIO_OFF]);
                }
            });
        }
        s.spawn(|| worker(c, || display(ui, c, &video, &responses)));
        s.spawn(|| {
            worker(c, || {
                loop {
                    c.check()?;
                    select_biased! {
                        recv(ack)->reply=>writer.send(&reply.map_err(|_|disconnected())?)?,
                        recv(c.wake)->_=>{
                            c.check()?;
                            if grant.control && !c.control_stop.load(Ordering::Acquire) {
                                let mut bytes=c.events.lock().unwrap().take();
                                if bytes!=b"[]" {
                                    bytes.insert(0,INPUT);
                                    writer.send(&bytes)?;
                                }
                            }
                        }
                        default(SHORT)=>{}
                    }
                }
            })
        });
        worker(c, || {
            let mut sequence = 0u32;
            let mut audio_on = grant.audio;
            let mut control_on = grant.control;
            loop {
                c.check()?;
                let bytes = reader.recv()?;
                match bytes.first().copied() {
                    Some(VIDEO_NV | VIDEO_CPU | VIDEO_JPEG) if bytes.len() > 5 => {
                        sequence = sequence.checked_add(1).ok_or_else(invalid)?;
                        if number(&bytes[1..5])? != sequence {
                            return Err(invalid());
                        }
                        send(c, &tx, bytes)?;
                    }
                    Some(AUDIO) if audio_on && (2..=1276).contains(&bytes.len()) => {
                        if !c.audio_stop.load(Ordering::Acquire) {
                            let _ = sounds.try_send(bytes[1..].to_vec());
                        }
                    }
                    Some(CONTROL_OFF) if control_on && bytes.len() == 1 => {
                        control_on = false;
                        c.revoke_control();
                        let _ = ui.upgrade_in_event_loop(|app| app.set_interactive(false));
                    }
                    Some(AUDIO_OFF) if audio_on && bytes.len() == 2 && bytes[1] <= 1 => {
                        audio_on = false;
                        if !c.audio_stop.swap(true, Ordering::AcqRel) {
                            audio_status(ui, bytes[1] != 0);
                        }
                    }
                    _ => return Err(invalid()),
                }
            }
        });
    });
    Ok(())
}

fn display(
    ui: &Weak<App>,
    c: &State,
    video: &Receiver<Vec<u8>>,
    responses: &Sender<Vec<u8>>,
) -> io::Result<()> {
    let mut decoder = Decoder::new();
    let mut stats = Stats::new();
    loop {
        c.check()?;
        let Ok(bytes) = video.recv_timeout(SHORT) else {
            continue;
        };
        let (codec, name) = match bytes[0] {
            VIDEO_NV => (Codec::H264, "NVENC"),
            VIDEO_CPU => (Codec::H264, "OpenH264"),
            VIDEO_JPEG => (Codec::Jpeg, "JPEG"),
            _ => return Err(invalid()),
        };
        if let Some(rgb) = decoder.decode(codec, &bytes[5..])? {
            stats.update(ui, (rgb.width(), rgb.height()), name, bytes.len() - 5, None);
            let (done, painted) = bounded(1);
            ui.upgrade_in_event_loop(move |app| {
                let previous = if app.get_stage() == 4 {
                    let old = app.get_frame().to_rgb8();
                    app.set_frame(slint::Image::from_rgb8(rgb));
                    old
                } else {
                    None
                };
                let _ = done.send(previous);
            })
            .map_err(io::Error::other)?;
            let start = Instant::now();
            loop {
                match painted.recv_timeout(SHORT) {
                    Ok(frame) => {
                        decoder.recycle(frame);
                        break;
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                        return Err(disconnected());
                    }
                    Err(_) => {
                        c.check()?;
                        if start.elapsed() > TIMEOUT {
                            return Err(io::ErrorKind::TimedOut.into());
                        }
                    }
                }
            }
        }
        let mut reply = vec![ACK];
        reply.extend_from_slice(&bytes[1..5]);
        send(c, responses, reply)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn statistics_only_count_frames_of_the_current_format() {
        let mut s = Stats::new();
        let start = s.since;
        let mut frame = |ms, w, codec, n| {
            s.record(start + Duration::from_millis(ms), (w, w * 9 / 16), codec, n)
        };
        assert!(!frame(0, 1920, "NVENC", 90000).unwrap().contains("FPS"));
        assert!(frame(500, 1920, "NVENC", 50000).is_none());
        assert_eq!(
            frame(1100, 640, "NVENC", 90000).unwrap(),
            "NVENC  ·  640×360"
        );
        assert!(frame(1500, 640, "NVENC", 1000).is_none());
        let low = frame(2100, 640, "NVENC", 1000).unwrap();
        assert!(low.contains("2 FPS") && low.contains("16 kb/s"));
        assert!(!frame(3200, 640, "OpenH264", 1000).unwrap().contains("FPS"));
    }
    #[test]
    fn picker_is_cancelled_on_stop_disconnect_or_unexpected_input() {
        use std::{
            io::Write,
            net::{TcpListener, TcpStream},
        };
        for step in 0..3 {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let host = Stream::from(listener.accept().unwrap().0);
            host.set_nonblocking(true).unwrap();
            let state = State::new(Default::default());
            picker_check(&host, &state).unwrap();
            match step {
                0 => state.shutdown(),
                1 => drop(peer),
                _ => peer.write_all(&[INPUT]).unwrap(),
            }
            let start = Instant::now();
            while picker_check(&host, &state).is_ok() {
                assert!(start.elapsed() < Duration::from_secs(2));
                thread::sleep(SHORT);
            }
        }
    }

    #[test]
    fn pacing_compensates_for_sleep_jitter_and_skips_stalls() {
        let start = Instant::now();
        let frame = Duration::from_secs_f64(1.0 / 144.0);
        let mut due = start;
        for i in 1..=144 {
            due = next_capture(due, frame, due + Duration::from_micros(4500));
            assert_eq!(due, start + i * frame);
        }
        let resumed = due + Duration::from_millis(300);
        assert_eq!(next_capture(due, frame, resumed), resumed);
        assert_eq!(next_capture(resumed, frame, resumed), resumed + frame);
    }
    #[test]
    fn permissions_are_strict() {
        assert_eq!(
            approved(b"OK\x01\x00").unwrap(),
            Grants {
                control: true,
                audio: false
            }
        );
        for data in [
            b"OK".as_slice(),
            b"OK\x01\x02",
            b"OK\x00\x00\x01",
            b"ok\x00\x00",
        ] {
            assert!(approved(data).is_err());
        }
    }
    #[test]
    fn reject_stale_and_future_acknowledgements() {
        let f = Flight::new(Duration::from_millis(12), 60, 10_000_000);
        assert!(f.ack(1).is_err());
        assert!(f.sent(2, 1).is_err());
        for id in 1..=3 {
            f.sent(id, 1).unwrap();
        }
        f.ack(1).unwrap();
        assert!(f.ack(1).is_err());
        assert!(f.ack(3).is_err());
        f.ack(2).unwrap();
    }

    #[test]
    fn a_full_frame_window_resumes_on_ack_and_honors_stop() {
        let flight = Flight::new(Duration::ZERO, 60, 10_000_000);
        let state = State::new(Default::default());
        let limit = flight.wait(&state, 1, 60).unwrap().window;
        for id in 1..=limit {
            flight.wait(&state, id, 60).unwrap();
            flight.sent(id, 10).unwrap();
        }
        thread::scope(|s| {
            let waiter = s.spawn(|| flight.wait(&state, limit + 1, 60));
            flight.ack(1).unwrap();
            waiter.join().unwrap().unwrap();
        });
        state.shutdown();
        let error = flight.wait(&state, limit + 2, 60).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }
}
