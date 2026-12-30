//! One approved session, one private display connection. Capture is pull-only:
//! no pixel is requested when Desktop is created or between calls to next().
pub(crate) mod pipewire;
pub(crate) mod portal;
mod wayland;
mod x11;
#[cfg(test)]
mod xvfb;

use image::RgbImage;
use rustix::net::{Shutdown, shutdown};
use std::{
    env, io,
    os::fd::OwnedFd,
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(3);

fn wayland_session() -> bool {
    env::var_os("WAYLAND_DISPLAY").is_some()
        || env::var_os("WAYLAND_SOCKET").is_some()
        || env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
}

fn uses_picker(wayland: bool, desktop: &str, wlroots: bool) -> bool {
    // Unknown Wayland compositors may have a portal, but cannot generally
    // grant the direct capture and virtual input protocols.
    wayland
        && !wlroots
        && !desktop.split(':').any(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "hyprland" | "sway" | "river" | "wayfire" | "labwc" | "wlroots"
            )
        })
}

pub(crate) fn prefer_portal() -> bool {
    uses_picker(
        wayland_session(),
        &env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        env::var_os("SWAYSOCK").is_some() || env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some(),
    )
}

#[test]
fn desktop_selection_does_not_confuse_x11_with_wayland() {
    for name in ["GNOME", "KDE", "ubuntu:GNOME", "COSMIC", ""] {
        assert!(uses_picker(true, name, false));
        assert!(!uses_picker(false, name, false));
    }
    for name in ["Sway", "Hyprland", "wlroots:river", "labwc"] {
        assert!(!uses_picker(true, name, false));
    }
    assert!(!uses_picker(true, "", true));
}

fn unsupported(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg)
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn receive<T>(rx: &Receiver<io::Result<T>>) -> io::Result<T> {
    rx.recv_timeout(TIMEOUT).map_err(|e| match e {
        mpsc::RecvTimeoutError::Timeout => {
            io::Error::new(io::ErrorKind::TimedOut, "display did not respond")
        }
        mpsc::RecvTimeoutError::Disconnected => io::Error::other("display disconnected"),
    })?
}

trait Source {
    fn capture(&mut self) -> io::Result<RgbImage>;
}

pub struct Desktop {
    backend: &'static str,
    socket: OwnedFd,
    request: SyncSender<()>,
    result: Receiver<io::Result<RgbImage>>,
}

impl Desktop {
    pub fn new() -> io::Result<Self> {
        // Never fall back to XWayland: its root window isn't the desktop.
        let wayland = wayland_session();
        let (ready, init) = mpsc::sync_channel(1);
        let (request, work) = mpsc::sync_channel(1);
        let (output, result) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("remora-display".into())
            .spawn(move || {
                let opened = if wayland {
                    wayland::open()
                } else {
                    x11::open()
                };
                let (mut source, socket) = match opened {
                    Ok(pair) => pair,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                if ready.send(Ok(socket)).is_err() {
                    return;
                }
                while work.recv().is_ok() {
                    let frame = source.capture();
                    let failed = frame.is_err();
                    if output.send(frame).is_err() || failed {
                        break;
                    }
                }
            })?;
        let socket = receive(&init)?;
        let backend = if wayland {
            "wlr-screencopy"
        } else {
            "X11/XFixes"
        };
        Ok(Self {
            backend,
            socket,
            request,
            result,
        })
    }

    pub fn backend(&self) -> &'static str {
        self.backend
    }

    pub fn next(&mut self) -> io::Result<RgbImage> {
        self.request
            .try_send(())
            .map_err(|_| io::Error::other("display worker unavailable"))?;
        let result = receive(&self.result);
        if result.is_err() {
            // Interrupt an outstanding display read, e.g. when DPMS turns off.
            // This descriptor is a duplicate of our own socket only.
            let _ = shutdown(&self.socket, Shutdown::Both);
        }
        result
    }
}

#[derive(Clone, Copy)]
enum Pixels {
    Bgra,
    Rgba,
    Bgr10,
    Rgb10,
}

#[derive(Clone, Copy)]
struct Layout {
    width: u32,
    height: u32,
    stride: usize,
    pixels: Pixels,
}

impl Layout {
    fn len(self) -> io::Result<usize> {
        if self.width == 0
            || self.height == 0
            || self.width > 8192
            || self.height > 8192
            || self.width * self.height > 3840 * 2160
            || self.stride < self.width as usize * 4
            || self.stride > 65536
            || self.stride % 4 != 0
        {
            return Err(invalid("unsupported desktop dimensions or stride"));
        }
        self.stride
            .checked_mul(self.height as usize)
            .filter(|n| *n <= 64 * 1024 * 1024)
            .ok_or_else(|| invalid("desktop too large"))
    }

    fn image(self, src: &[u8], invert: bool) -> io::Result<RgbImage> {
        if src.len() != self.len()? {
            return Err(invalid("invalid desktop buffer size"));
        }
        let mut out = RgbImage::new(self.width, self.height);
        for (y, dest) in out
            .as_mut()
            .chunks_exact_mut(self.width as usize * 3)
            .enumerate()
        {
            let row = if invert {
                self.height as usize - 1 - y
            } else {
                y
            };
            let start = row * self.stride;
            let source = &src[start..start + self.width as usize * 4];
            for (p, d) in source
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dest.as_chunks_mut::<3>().0)
            {
                let rgb = match self.pixels {
                    Pixels::Bgra => [p[2], p[1], p[0]],
                    Pixels::Rgba => [p[0], p[1], p[2]],
                    Pixels::Bgr10 | Pixels::Rgb10 => {
                        let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                        let mut rgb = [(v >> 2) as u8, (v >> 12) as u8, (v >> 22) as u8];
                        if matches!(self.pixels, Pixels::Bgr10) {
                            rgb.swap(0, 2);
                        }
                        rgb
                    }
                };
                d.copy_from_slice(&rgb);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const L: Layout = Layout {
        width: 1,
        height: 2,
        stride: 8,
        pixels: Pixels::Bgra,
    };

    #[test]
    fn padding_and_inverted_rows() {
        let bytes = [3, 2, 1, 0, 9, 9, 9, 9, 6, 5, 4, 0, 9, 9, 9, 9];
        assert_eq!(L.image(&bytes, true).unwrap().as_raw(), &[4, 5, 6, 1, 2, 3]);
        let rgba = Layout {
            pixels: Pixels::Rgba,
            ..L
        };
        assert_eq!(
            rgba.image(&bytes, false).unwrap().as_raw(),
            &[3, 2, 1, 6, 5, 4]
        );
    }

    #[test]
    fn ten_bit_formats_ignore_alpha() {
        let raw = (0xc0000000u32 | (1023 << 20) | (512 << 10) | 4).to_le_bytes();
        let layout = Layout {
            height: 1,
            stride: 4,
            pixels: Pixels::Bgr10,
            ..L
        };
        assert_eq!(layout.image(&raw, false).unwrap().as_raw(), &[255, 128, 1]);
        let rgb = Layout {
            pixels: Pixels::Rgb10,
            ..layout
        };
        assert_eq!(rgb.image(&raw, false).unwrap().as_raw(), &[1, 128, 255]);
    }

    #[test]
    fn reject_invalid_layouts_and_short_reads() {
        assert!(L.image(&[0; 15], false).is_err());
        for layout in [
            Layout { width: 0, ..L },
            Layout {
                height: u32::MAX,
                ..L
            },
            Layout {
                stride: usize::MAX,
                ..L
            },
            Layout { stride: 3, ..L },
            Layout { width: 3, ..L },
            Layout {
                height: 8192,
                stride: 65536,
                ..L
            },
        ] {
            assert!(layout.len().is_err());
        }
    }
}
