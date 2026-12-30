//! Read only the stream selected by the desktop portal. PipeWire owns the
//! mapped buffers. Return them before consulting the portal or encoding.
use super::{Layout, Pixels, TIMEOUT, invalid};
use image::RgbImage;
use std::{
    ffi::{c_int, c_void},
    io,
    os::fd::{IntoRawFd, OwnedFd},
    ptr::{self, NonNull},
    time::{Duration, Instant},
};

#[derive(Default)]
#[repr(C)]
struct Frame {
    data: *const u8,
    capacity: u32,
    offset: u32,
    length: u32,
    stride: i32,
    width: u32,
    height: u32,
    rgba: u32,
}

unsafe extern "C" {
    fn remora_pw_open(out: *mut *mut c_void, fd: c_int, node: u32, serial: u64) -> c_int;
    fn remora_pw_poll(video: *mut c_void, timeout_ms: c_int, frame: *mut Frame) -> c_int;
    fn remora_pw_release(video: *mut c_void) -> c_int;
    fn remora_pw_close(video: *mut c_void);
}

impl Frame {
    // SAFETY: data must point to a readable mapping of capacity bytes from a
    // dequeued buffer. The buffer must remain exclusively ours for this call.
    unsafe fn copy(&self) -> io::Result<RgbImage> {
        let layout = Layout {
            width: self.width,
            height: self.height,
            stride: usize::try_from(self.stride).map_err(|_| invalid("negative video stride"))?,
            pixels: if self.rgba == 0 {
                Pixels::Bgra
            } else {
                Pixels::Rgba
            },
        };
        let size = layout.len()?;
        if self.data.is_null()
            || self.capacity as usize > isize::MAX as usize
            || self.offset > self.capacity
            || self.length > self.capacity - self.offset
            || (self.length as usize) < size
        {
            return Err(invalid("invalid PipeWire video chunk"));
        }
        // SAFETY: checked the non-wrapping chunk against the mapped allocation
        // and the bounded desktop layout. No borrowed data escapes the call.
        let bytes =
            unsafe { std::slice::from_raw_parts(self.data.add(self.offset as usize), size) };
        layout.image(bytes, false)
    }
}

fn status(code: c_int) -> io::Result<()> {
    if code < 0 {
        Err(io::Error::from_raw_os_error(-code))
    } else {
        Ok(())
    }
}

pub(crate) struct Video {
    // NonNull keeps this object on the thread that entered the PipeWire loop.
    handle: NonNull<c_void>,
    last: Option<RgbImage>,
}

impl Video {
    pub(crate) fn new(fd: OwnedFd, node: u32, serial: Option<u64>) -> io::Result<Self> {
        if node == 0 || node == u32::MAX || serial == Some(0) {
            return Err(invalid("invalid PipeWire target"));
        }
        let mut handle = ptr::null_mut();
        // SAFETY: the C constructor takes ownership of fd on every path.
        status(unsafe {
            remora_pw_open(&mut handle, fd.into_raw_fd(), node, serial.unwrap_or(0))
        })?;
        Ok(Self {
            handle: NonNull::new(handle).ok_or_else(|| invalid("missing PipeWire stream"))?,
            last: None,
        })
    }

    pub(crate) fn capture(
        &mut self,
        mut check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<RgbImage> {
        let frame = self.next(&mut check).and_then(|image| {
            check()?;
            Ok(image)
        });
        if frame.is_err() {
            self.last = None;
        }
        frame
    }

    fn next(&mut self, check: &mut impl FnMut() -> io::Result<()>) -> io::Result<RgbImage> {
        let start = Instant::now();
        loop {
            check()?;
            if start.elapsed() >= TIMEOUT {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no PipeWire frames",
                ));
            }
            let mut frame = Frame::default();
            let handle = self.handle.as_ptr();
            // SAFETY: only this thread owns the live stream, and each successful
            // dequeue is paired with a release before the next iteration.
            match unsafe { remora_pw_poll(handle, 20, &mut frame) } {
                0 => self.last = None,
                1 => {
                    // Some compositors send only changed frames. Keep the peer
                    // alive at low frequency while the same stream stays active.
                    if start.elapsed() >= Duration::from_secs(1)
                        && let Some(last) = &self.last
                    {
                        return Ok(last.clone());
                    }
                }
                2 => {
                    // SAFETY: 2 lends the mapped frame until release. Release
                    // even if its layout or chunk bounds fail validation.
                    let image = unsafe { frame.copy() };
                    status(unsafe { remora_pw_release(handle) })?;
                    let image = image?;
                    // Reuse the cache's allocation on a moving desktop.
                    self.last.get_or_insert_default().clone_from(&image);
                    return Ok(image);
                }
                code => status(code)?,
            }
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        // SAFETY: unique owner of the handle, on the loop's original thread.
        unsafe { remora_pw_close(self.handle.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, io::Read, net::Shutdown, os::unix::net::UnixStream};

    #[test]
    fn chunk_bounds_and_pixel_order() {
        let data = [
            42, 42, 42, 42, 3, 2, 1, 0, 0, 0, 0, 0, 6, 5, 4, 0, 0, 0, 0, 0,
        ];
        let mut frame = Frame {
            data: data.as_ptr(),
            capacity: data.len() as u32,
            offset: 4,
            length: 16,
            stride: 8,
            width: 1,
            height: 2,
            rgba: 0,
        };
        // SAFETY: data stays live and immutable, with the declared capacity.
        unsafe {
            assert_eq!(frame.copy().unwrap().as_raw(), &[1, 2, 3, 4, 5, 6]);
            frame.rgba = 1;
            assert_eq!(frame.copy().unwrap().as_raw(), &[3, 2, 1, 6, 5, 4]);
            for bad in [
                Frame {
                    length: 15,
                    ..frame
                },
                Frame {
                    length: u32::MAX,
                    ..frame
                },
                Frame { offset: 5, ..frame },
                Frame {
                    offset: u32::MAX,
                    ..frame
                },
                Frame {
                    stride: -8,
                    ..frame
                },
                Frame {
                    stride: i32::MAX,
                    ..frame
                },
                Frame {
                    height: u32::MAX,
                    ..frame
                },
            ] {
                assert!(bad.copy().is_err());
            }
        }
    }

    #[test]
    fn invalid_targets_close_the_fd() {
        for (node, serial) in [(0, None), (u32::MAX, None), (1, Some(0))] {
            let (client, mut peer) = UnixStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            assert!(Video::new(client.into(), node, serial).is_err());
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    #[ignore = "requires tests/pipewire-screen/run.sh and its private PipeWire server"]
    fn isolated_video() {
        const SOCKET: &str = "/run/remora-test/pipewire-remora";
        assert_eq!(env::var("REMORA_TEST_PW_SOCKET").as_deref(), Ok(SOCKET));
        assert!(!std::path::Path::new("/run/user").exists());
        let get = |key| env::var(key).unwrap();
        let node: u32 = get("REMORA_TEST_PW_NODE").parse().unwrap();
        let serial = get("REMORA_TEST_PW_SERIAL").parse().unwrap();
        for id in [Some(serial), None] {
            let socket = UnixStream::connect(SOCKET).unwrap();
            let peer = rustix::net::sockopt::socket_peercred(&socket).unwrap();
            assert_eq!(
                peer.pid.as_raw_nonzero().to_string(),
                get("REMORA_TEST_PW_PID")
            );
            let disconnect = socket.try_clone().unwrap();
            let mut video = Video::new(socket.into(), node, id).unwrap();
            for _ in 0..3 {
                let frame = video.capture(|| Ok(())).unwrap();
                assert_eq!(frame.dimensions(), (320, 180));
                assert_eq!(frame.get_pixel(0, 0).0, [232, 35, 65]);
                assert_eq!(frame.get_pixel(319, 0).0, [25, 188, 76]);
                assert_eq!(frame.get_pixel(0, 179).0, [33, 69, 219]);
                assert_eq!(frame.get_pixel(319, 179).0, [139, 92, 246]);
            }
            assert!(video.last.is_some());
            if id.is_some() {
                let mut count = 0;
                let error = video
                    .capture(|| {
                        count += 1;
                        if count == 1 {
                            Ok(())
                        } else {
                            Err(io::ErrorKind::PermissionDenied.into())
                        }
                    })
                    .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            } else {
                disconnect.shutdown(Shutdown::Both).unwrap();
                // A previously queued frame can race the transport close.
                for _ in 0..8 {
                    if video.capture(|| Ok(())).is_err() {
                        break;
                    }
                }
            }
            assert!(video.last.is_none());
        }
        // A non-responsive remote must allow cancellation while waiting for
        // the first frame. No desktop service is involved in this case.
        let (socket, _silent_peer) = UnixStream::pair().unwrap();
        let mut video = Video::new(socket.into(), node, None).unwrap();
        let start = Instant::now();
        let error = video
            .capture(|| {
                if start.elapsed() >= Duration::from_millis(50) {
                    Err(io::ErrorKind::Interrupted.into())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
