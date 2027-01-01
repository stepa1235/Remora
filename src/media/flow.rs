//! Sender-only feedback from the existing ordered video acknowledgments.
//! No clock synchronization, extra packets or wire-format changes.
use super::{SHORT, State, TIMEOUT, invalid};
use std::{
    collections::VecDeque,
    io,
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

// Keep a hard limit even on paths with a very long round trip. A single
// large key frame may exceed the byte budget; then let it drain first.
const MAX_FRAMES: u32 = 12;
const MAX_BYTES: usize = 512 * 1024;
const LARGE_FIRST: usize = 48 * 1024;
const INTERVAL: Duration = Duration::from_millis(450);
const MIN_BITRATE: u32 = 600_000;

#[derive(Clone, Copy, Debug)]
pub(super) struct Report {
    pub target: u32,
    pub response: Duration,
    pub window: u32,
}

#[derive(Default)]
struct Samples {
    since: Option<Instant>,
    bytes: usize,
    frames: u32,
    delayed: u32,
    elapsed: Duration,
    minimum: Option<Duration>,
}

struct Rate {
    ceiling: u32,
    path: Duration,
    fps: u32,
    samples: Samples,
    quiet_path: Option<Duration>,
    recovery: u8,
    report: Report,
}

impl Rate {
    fn new(path: Duration, fps: u32, ceiling: u32) -> Self {
        let mut this = Self {
            ceiling,
            path,
            fps,
            samples: Samples::default(),
            quiet_path: None,
            recovery: 0,
            report: Report {
                target: ceiling,
                response: Duration::ZERO,
                window: 0,
            },
        };
        this.set_window();
        this
    }

    fn set_window(&mut self) {
        // Cover the path's flight time, with room for decoding and normal
        // scheduling jitter. Remove a frame of slack while draining a queue.
        let path_frames = (self.path.as_secs_f64() * f64::from(self.fps)).ceil() as u32;
        let slack = if self.recovery > 0 { 1 } else { 2 };
        self.report.window = path_frames.saturating_add(slack).clamp(2, MAX_FRAMES);
    }

    fn sample(&mut self, now: Instant, response: Duration, bytes: usize, blocked: bool) {
        // Unlike the setup exchange this also includes the viewer's decode
        // and UI delivery. A shorter sample can correct a slow handshake.
        self.path = self.path.min(response);
        let batch = &mut self.samples;
        let Some(start) = batch.since else {
            // A large first frame travels alone. When it clearly takes too
            // long, use the measured delivery rate immediately instead of
            // queuing several more seconds of video at the profile ceiling.
            let transfer = response.saturating_sub(self.path);
            if bytes >= LARGE_FIRST && transfer > Duration::from_millis(180) {
                let estimate = (bytes as f64 * 8.0 * 0.8 / transfer.as_secs_f64()) as u32;
                if estimate < self.ceiling / 2 {
                    self.report.target = estimate.max(MIN_BITRATE.min(self.ceiling));
                    self.recovery = 2;
                }
            }
            // Do not charge startup time or the first keyframe's bytes to
            // any later interval.
            batch.since = Some(now);
            self.report.response = response;
            self.set_window();
            return;
        };
        batch.frames += 1;
        batch.bytes += bytes;
        batch.elapsed += response;
        batch.minimum = Some(batch.minimum.map_or(response, |d| d.min(response)));
        batch.delayed += u32::from(blocked);
        let span = now.duration_since(start);
        if span < INTERVAL {
            return;
        }
        let mean = batch.elapsed / batch.frames;
        self.report.response = mean;
        // Include time to serialize one picture, process and display it.
        // Ordinary scheduling jitter alone must not reduce the bitrate.
        let budget = Duration::from_secs_f64(2.0 / f64::from(self.fps)) + Duration::from_millis(14);
        // A path can get longer after setup. Two stable intervals of tiny
        // frames can refresh the baseline without treating a queue of
        // large video frames as normal network latency.
        let minimum = batch.minimum.unwrap_or(mean);
        let quiet = batch.frames >= 4
            && batch.bytes <= batch.frames as usize * 1024
            && mean <= minimum + Duration::from_millis(10);
        if quiet
            && let Some(previous) = self.quiet_path
            && minimum.abs_diff(previous) <= Duration::from_millis(10)
            && minimum > self.path + budget
        {
            self.path = minimum.min(previous);
        }
        self.quiet_path = quiet.then_some(minimum);
        let congested = !quiet && batch.delayed * 4 >= batch.frames && mean > self.path + budget;
        let target = self.report.target;
        if congested {
            // Leave bandwidth for sound, control and transport overhead.
            // Step down by 20–75% at a time; delayed ACK bursts and one
            // unusually large keyframe must not dictate the next minute.
            let delivered = batch.bytes as f64 * 8.0 / span.as_secs_f64();
            self.report.target = ((delivered * 0.85) as u32)
                .clamp(target / 4, target - target / 5)
                .max(MIN_BITRATE.min(self.ceiling));
            self.recovery = 2;
        } else if self.recovery > 0 {
            self.recovery -= 1;
        } else if target < self.ceiling {
            let step = (target / 6).max(120_000);
            self.report.target = target.saturating_add(step).min(self.ceiling);
        }
        *batch = Samples {
            since: Some(now),
            ..Samples::default()
        };
        self.set_window();
    }
}

struct Pending {
    acked: u32,
    sent: VecDeque<(Instant, usize)>,
    bytes: usize,
    waiting: bool,
    rate: Rate,
}

impl Pending {
    fn full(&self, id: u32) -> bool {
        // The sequence also counts frames waiting for the writer. Only
        // frames actually passed to it are eligible for acknowledgments.
        let starting =
            id == 2 && self.acked == 0 && (self.sent.is_empty() || self.bytes >= LARGE_FIRST);
        starting
            || id.saturating_sub(self.acked) > self.rate.report.window
            || self.bytes >= MAX_BYTES
    }
}

pub(super) struct Flight {
    pending: Mutex<Pending>,
    available: Condvar,
}

impl Flight {
    pub fn new(path: Duration, fps: u32, bitrate: u32) -> Self {
        Self {
            pending: Mutex::new(Pending {
                acked: 0,
                sent: VecDeque::with_capacity(MAX_FRAMES as usize),
                bytes: 0,
                waiting: false,
                rate: Rate::new(path, fps, bitrate),
            }),
            available: Condvar::new(),
        }
    }

    pub fn sent(&self, id: u32, bytes: usize) -> io::Result<()> {
        let mut p = self.pending.lock().unwrap();
        let count = p.sent.len() as u32;
        if count >= MAX_FRAMES || p.acked.checked_add(count + 1) != Some(id) {
            return Err(invalid());
        }
        p.sent.push_back((Instant::now(), bytes));
        p.bytes += bytes;
        if id == 1 && bytes < LARGE_FIRST {
            self.available.notify_one();
        }
        Ok(())
    }

    pub fn ack(&self, id: u32) -> io::Result<()> {
        let mut p = self.pending.lock().unwrap();
        if p.acked.checked_add(1) != Some(id) {
            return Err(invalid());
        }
        let (sent, bytes) = p.sent.pop_front().ok_or_else(invalid)?;
        p.acked = id;
        p.bytes -= bytes;
        let now = Instant::now();
        let blocked = p.waiting;
        p.rate.sample(now, now.duration_since(sent), bytes, blocked);
        self.available.notify_one();
        Ok(())
    }

    pub fn wait(&self, c: &State, id: u32, fps: u32) -> io::Result<Report> {
        let start = Instant::now();
        let mut p = self.pending.lock().unwrap();
        if p.rate.fps != fps {
            p.rate.fps = fps;
            p.rate.set_window();
        }
        while p.full(id) {
            c.check()?;
            if start.elapsed() > TIMEOUT {
                return Err(io::ErrorKind::TimedOut.into());
            }
            p.waiting = true;
            (p, _) = self.available.wait_timeout(p, SHORT).unwrap();
            p.waiting = false;
        }
        c.check()?;
        Ok(p.rate.report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn covers_the_path_at_the_current_frame_rate_but_bounds_memory() {
        for (fps, rtt, expected) in [(60, 1, 3), (144, 50, 10), (60, 130, 10), (144, 800, 12)] {
            let f = Flight::new(ms(rtt), fps, 24_000_000);
            let c = State::new(Default::default());
            assert_eq!(f.wait(&c, 1, fps).unwrap().window, expected);
            f.sent(1, MAX_BYTES).unwrap();
            assert!(f.pending.lock().unwrap().full(2));
            f.ack(1).unwrap();
            assert!(!f.pending.lock().unwrap().full(2));
        }
        let f = Flight::new(ms(50), 144, 24_000_000);
        let c = State::new(Default::default());
        assert_eq!(f.wait(&c, 1, 60).unwrap().window, 5);
        for id in 1..=MAX_FRAMES {
            f.sent(id, 1).unwrap();
        }
        assert!(f.sent(MAX_FRAMES + 1, 1).is_err());
    }

    #[test]
    fn a_slow_handshake_or_one_slow_keyframe_cannot_throttle_a_healthy_link() {
        let mut rate = Rate::new(ms(800), 60, 10_000_000);
        let start = Instant::now();
        rate.sample(start, ms(13), 250_000, false);
        assert_eq!(rate.report.window, 3);
        for n in 1..=50 {
            let delayed = n == 10;
            rate.sample(
                start + ms(n * 20),
                ms(if delayed { 600 } else { 15 }),
                8000,
                delayed,
            );
        }
        assert_eq!(rate.report.target, 10_000_000);
        assert_eq!(rate.report.response, ms(15));
    }

    #[test]
    fn a_large_initial_frame_probes_the_link_before_a_second_is_queued() {
        let f = Flight::new(ms(50), 60, 10_000_000);
        assert!(f.pending.lock().unwrap().full(2));
        f.sent(1, 200_000).unwrap();
        assert!(f.pending.lock().unwrap().full(2));
        f.ack(1).unwrap();
        assert!(!f.pending.lock().unwrap().full(2));
        for (size, delay, expected) in [
            (200_000, 1650, 800_000),
            (200_000, 150, 10_000_000),
            (10_000, 350, 10_000_000),
        ] {
            let mut r = Rate::new(ms(50), 60, 10_000_000);
            r.sample(Instant::now(), ms(delay), size, false);
            assert_eq!(r.report.target, expected);
        }
    }

    #[test]
    fn pure_propagation_delay_and_slow_capture_keep_the_quality_target() {
        for (delay, waiting) in [(ms(138), true), (ms(240), false)] {
            let mut rate = Rate::new(ms(130), 60, 10_000_000);
            let start = Instant::now();
            for n in 0..=50 {
                rate.sample(start + ms(n * 40), delay, 5000, waiting);
            }
            assert_eq!(rate.report.target, 10_000_000);
        }
    }

    #[test]
    fn a_long_or_changed_route_does_not_permanently_degrade_video() {
        let start = Instant::now();
        let mut long = Rate::new(ms(350), 60, 10_000_000);
        let mut changed = Rate::new(ms(20), 60, 10_000_000);
        for n in 0..=120 {
            let now = start + ms(n * 35);
            long.sample(now, ms(365), 20_000, true);
            changed.sample(now, ms(130), if n < 36 { 450 } else { 20_000 }, true);
        }
        assert_eq!(long.report.target, 10_000_000);
        assert_eq!(long.report.window, MAX_FRAMES);
        assert_eq!(changed.report.target, 10_000_000);
        assert_eq!(changed.report.window, 10);
    }

    #[test]
    fn reduces_an_overloaded_stream_and_recovers_gradually() {
        let mut rate = Rate::new(ms(50), 144, 24_000_000);
        let mut now = Instant::now();
        rate.sample(now, ms(200), 500_000, true);
        let mut interval = |rate: &mut Rate, busy| {
            for _ in 0..10 {
                now += ms(45);
                rate.sample(now, ms(if busy { 160 } else { 55 }), 20_000, busy);
            }
            rate.report
        };
        let first = interval(&mut rate, true);
        assert_eq!(first.target, 6_000_000);
        assert_eq!(first.window, 9);
        let reduced = interval(&mut rate, true);
        assert!((2_900_000..3_100_000).contains(&reduced.target));
        assert_eq!(interval(&mut rate, false).target, reduced.target);
        assert_eq!(interval(&mut rate, false).target, reduced.target);
        let recovery = interval(&mut rate, false);
        assert!((reduced.target + 1..4_000_000).contains(&recovery.target));
        assert_eq!(recovery.window, 10);
        for _ in 0..20 {
            interval(&mut rate, false);
        }
        assert_eq!(rate.report.target, 24_000_000);
    }

    #[test]
    fn very_low_delivery_rates_respect_the_floor_and_profile_ceiling() {
        for ceiling in [300_000, 3_000_000, 24_000_000] {
            let mut rate = Rate::new(ms(20), 30, ceiling);
            let start = Instant::now();
            for n in 0..12 {
                rate.sample(start + ms(n * 500), ms(400), 10, true);
            }
            assert_eq!(rate.report.target, MIN_BITRATE.min(ceiling));
        }
    }
}
