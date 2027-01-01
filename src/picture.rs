//! Capture is constructed only inside the approved host session.
//! The limits are targets. Never upscale a desktop or distort its aspect ratio.
use image::{
    RgbImage,
    imageops::{FilterType, resize},
};
use std::{
    io,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub enum Profile {
    #[default]
    Balanced,
    Game,
    Detail,
    Economy,
}
impl Profile {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Game,
            2 => Self::Detail,
            3 => Self::Economy,
            _ => Self::Balanced,
        }
    }
    pub fn target(self) -> (u32, u32, u32, u32) {
        match self {
            Self::Balanced => (1920, 1080, 60, 10_000_000),
            Self::Game => (1920, 1080, 144, 24_000_000),
            Self::Detail => (2560, 1440, 60, 18_000_000),
            Self::Economy => (1280, 720, 30, 3_000_000),
        }
    }

    fn fit(self, w: u32, h: u32, quality: Quality) -> io::Result<(u32, u32)> {
        let (mut max_w, mut max_h, ..) = self.target();
        if quality == Quality::Hd {
            max_w = max_w.min(1280);
            max_h = max_h.min(720);
        } else if quality == Quality::Low {
            max_w = 640;
            max_h = 360;
        }
        if h > w {
            std::mem::swap(&mut max_w, &mut max_h)
        }
        if w == 0 || h == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let scale = (max_w as f64 / w as f64)
            .min(max_h as f64 / h as f64)
            .min(1.0);
        let width = (w as f64 * scale).round() as u32 & !1;
        let height = (h as f64 * scale).round() as u32 & !1;
        if width.min(height) < 16 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((width, height))
    }

    pub fn adjust(self, rgb: RgbImage, quality: Quality) -> io::Result<RgbImage> {
        let (w, h) = self.fit(rgb.width(), rgb.height(), quality)?;
        if rgb.dimensions() == (w, h) {
            return Ok(rgb);
        }
        if self == Self::Detail && quality == Quality::Full {
            return Ok(resize(&rgb, w, h, FilterType::Triangle));
        }
        Ok(downscale(&rgb, w, h))
    }
}

// RGB8 nearest-neighbor sampling with pixel-center coordinates. Avoid
// allocating a full-size, floating-point, four-channel intermediate image.
fn downscale(rgb: &RgbImage, width: u32, height: u32) -> RgbImage {
    let index = |i: u32, source: u32, output: u32| {
        ((2 * u64::from(i) + 1) * u64::from(source) / (2 * u64::from(output))) as usize
    };
    let offsets: Vec<_> = (0..width)
        .map(|x| 3 * index(x, rgb.width(), width))
        .collect();
    let mut result = RgbImage::new(width, height);
    let stride = 3 * rgb.width() as usize;
    for (y, row) in result
        .as_mut()
        .chunks_exact_mut(width as usize * 3)
        .enumerate()
    {
        let start = stride * index(y as u32, rgb.height(), height);
        let source = &rgb.as_raw()[start..start + stride];
        for (out, &x) in row.as_chunks_mut::<3>().0.iter_mut().zip(&offsets) {
            out.copy_from_slice(&source[x..x + 3]);
        }
    }
    result
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Quality {
    Low,
    Hd,
    #[default]
    Full,
}

/// Reopening an encoder emits an expensive IDR. Require sustained low
/// bandwidth to shrink the picture, and more headroom and time to grow it.
#[derive(Default)]
pub struct Resolution {
    current: Quality,
    pending: Option<(Quality, Instant)>,
}

impl Resolution {
    pub fn update(
        &mut self,
        now: Instant,
        target: u32,
        profile: Profile,
        stalled: bool,
    ) -> Quality {
        use Quality::*;
        let requested = match (self.current, target) {
            (_, ..=1_100_000) | (Low, ..=1_800_000) => Low,
            _ if profile == Profile::Economy => Full,
            (_, ..=2_100_000) | (Low | Hd, ..=3_800_000) => Hd,
            _ => Full,
        };
        if requested == self.current || (stalled && requested < self.current) {
            self.current = requested;
            self.pending = None;
        } else if let Some((next, since)) = self.pending
            && next == requested
        {
            let hold = if requested > self.current {
                Duration::from_secs(2)
            } else {
                Duration::from_millis(650)
            };
            if now.duration_since(since) >= hold {
                self.current = requested;
                self.pending = None;
            }
        } else {
            self.pending = Some((requested, now));
        }
        self.current
    }
}

#[cfg(all(not(feature = "smoke"), target_os = "linux"))]
use crate::linux_capture::Desktop;
#[cfg(all(not(feature = "smoke"), target_os = "windows"))]
use crate::windows_capture::Desktop;

#[cfg(all(not(feature = "smoke"), target_os = "linux"))]
use crate::linux_capture::{pipewire::Video, portal::Session};

pub fn prefer_portal() -> bool {
    #[cfg(all(not(feature = "smoke"), target_os = "linux"))]
    return crate::linux_capture::prefer_portal();
    #[cfg(any(feature = "smoke", not(target_os = "linux")))]
    false
}

// Only the permission and connected descriptor can cross threads. Create
// the actual PipeWire stream on the worker that will read and drop it.
#[derive(Default)]
pub enum Prepared {
    #[default]
    Direct,
    #[cfg(all(not(feature = "smoke"), target_os = "linux"))]
    Selected(Box<Session>),
}

impl Prepared {
    pub fn select(check: impl FnMut() -> io::Result<()>) -> io::Result<Self> {
        #[cfg(all(not(feature = "smoke"), target_os = "linux"))]
        return Ok(Self::Selected(Box::new(Session::open(check)?)));
        #[cfg(any(feature = "smoke", not(target_os = "linux")))]
        {
            let _ = check;
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}

#[cfg(not(feature = "smoke"))]
pub enum Source {
    Direct(Desktop),
    #[cfg(target_os = "linux")]
    Selected(Video, Box<Session>),
}

#[cfg(not(feature = "smoke"))]
impl Source {
    pub fn new(prepared: Prepared) -> io::Result<Self> {
        match prepared {
            Prepared::Direct => Ok(Self::Direct(Desktop::new()?)),
            #[cfg(target_os = "linux")]
            Prepared::Selected(mut session) => {
                session.check()?;
                let fd = session.fd.take().ok_or(io::ErrorKind::NotConnected)?;
                let video = Video::new(fd, session.node, session.serial)?;
                Ok(Self::Selected(video, session))
            }
        }
    }
    pub fn name(&self) -> &'static str {
        match self {
            Self::Direct(desktop) => desktop.backend(),
            #[cfg(target_os = "linux")]
            Self::Selected(..) => "Portal · PipeWire",
        }
    }
    pub fn next(&mut self, check: impl Fn() -> io::Result<()>) -> io::Result<RgbImage> {
        check()?;
        match self {
            Self::Direct(desktop) => desktop.next(),
            #[cfg(target_os = "linux")]
            Self::Selected(video, session) => video.capture(|| {
                check()?;
                session.check()
            }),
        }
    }
}

#[cfg(feature = "smoke")]
pub struct Source(u32, Option<crate::fixture::Scene>);
#[cfg(feature = "smoke")]
impl Source {
    pub fn new(_: Prepared) -> io::Result<Self> {
        let args = || std::env::args();
        let profile = if args().any(|arg| arg == "--game") {
            Some(Profile::Game)
        } else if args().any(|arg| arg == "--detail") {
            Some(Profile::Detail)
        } else {
            None
        };
        Ok(Self(
            0,
            profile.map(|p| {
                let (w, h, ..) = p.target();
                crate::fixture::Scene::new(w, h)
            }),
        ))
    }
    pub fn name(&self) -> &'static str {
        "Test"
    }
    pub fn next(&mut self, check: impl Fn() -> io::Result<()>) -> io::Result<RgbImage> {
        check()?;
        if let Some(scene) = &self.1 {
            let frame = scene.at(self.0);
            self.0 = self.0.wrapping_add(1);
            return Ok(frame);
        }
        let mut frame = RgbImage::from_pixel(320, 180, image::Rgb([139, 92, 246]));
        let x = self.0 % 276;
        for row in 20..160 {
            for col in x..x + 44 {
                frame.put_pixel(col, row, image::Rgb([30, 31, 45]));
            }
        }
        self.0 = self.0.wrapping_add(7);
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fit_preserves_shape_and_even_dimensions() {
        assert_eq!(
            Profile::Game.fit(3840, 2160, Quality::Full).unwrap(),
            (1920, 1080)
        );
        assert_eq!(
            Profile::Detail.fit(2160, 3840, Quality::Full).unwrap(),
            (1440, 2560)
        );
        assert_eq!(
            Profile::Balanced.fit(800, 601, Quality::Full).unwrap(),
            (800, 600)
        );
        assert_eq!(
            Profile::Economy.fit(2560, 1080, Quality::Full).unwrap(),
            (1280, 540)
        );
        assert_eq!(
            Profile::Detail.fit(2160, 3840, Quality::Hd).unwrap(),
            (720, 1280)
        );
        assert_eq!(
            Profile::Game.fit(3840, 2160, Quality::Low).unwrap(),
            (640, 360)
        );
        assert_eq!(
            Profile::Economy.fit(480, 270, Quality::Low).unwrap(),
            (480, 270)
        );
        assert!(Profile::Balanced.fit(0, 1080, Quality::Full).is_err());
    }

    #[test]
    fn downsampling_preserves_orientation_and_pixel_centers() {
        let source = RgbImage::from_fn(81, 41, |x, y| image::Rgb([x as u8, y as u8, 151]));
        let frame = downscale(&source, 32, 16);
        for (x, y, p) in frame.enumerate_pixels() {
            let sx = ((x as f64 + 0.5) * 81.0 / 32.0) as u32;
            let sy = ((y as f64 + 0.5) * 41.0 / 16.0) as u32;
            assert_eq!(p, source.get_pixel(sx, sy));
        }
    }

    #[test]
    fn sustained_rate_changes_resize_without_flapping() {
        use Quality::*;
        let start = Instant::now();
        let mut r = Resolution::default();
        let mut update = |millis, kbps: u32| {
            r.update(
                start + Duration::from_millis(millis),
                kbps * 1000,
                Profile::Game,
                false,
            )
        };
        assert_eq!(update(0, 1000), Full);
        assert_eq!(update(500, 3000), Full);
        assert_eq!(update(1000, 1500), Full);
        assert_eq!(update(1700, 1500), Hd);
        assert_eq!(update(1800, 3300), Hd);
        assert_eq!(update(4000, 3300), Hd);
        assert_eq!(update(4100, 750), Hd);
        assert_eq!(update(4900, 800), Low);
        assert_eq!(update(5000, 4000), Low);
        assert_eq!(update(6700, 8000), Low);
        assert_eq!(update(7100, 16000), Full);
    }
}
