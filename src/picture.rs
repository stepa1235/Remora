//! Capture is constructed only inside the approved host session.
//! The limits are targets. Never upscale a desktop or distort its aspect ratio.
use image::{
    RgbImage,
    imageops::{FilterType, resize},
};
use std::io;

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

    fn fit(self, w: u32, h: u32) -> io::Result<(u32, u32)> {
        let (mut max_w, mut max_h, ..) = self.target();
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

    pub fn adjust(self, rgb: RgbImage) -> io::Result<RgbImage> {
        let (w, h) = self.fit(rgb.width(), rgb.height())?;
        if rgb.dimensions() == (w, h) {
            return Ok(rgb);
        }
        let filter = if self == Self::Detail {
            FilterType::Triangle
        } else {
            FilterType::Nearest
        };
        Ok(resize(&rgb, w, h, filter))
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
        assert_eq!(Profile::Game.fit(3840, 2160).unwrap(), (1920, 1080));
        assert_eq!(Profile::Detail.fit(2160, 3840).unwrap(), (1440, 2560));
        assert_eq!(Profile::Balanced.fit(800, 601).unwrap(), (800, 600));
        assert_eq!(Profile::Economy.fit(2560, 1080).unwrap(), (1280, 540));
        assert!(Profile::Balanced.fit(0, 1080).is_err());
    }
}
