use super::{Layout, Pixels, Source, invalid, unsupported};
use image::RgbImage;
use rustix::fs::{MemfdFlags, memfd_create};
use std::{
    env,
    fs::File,
    io,
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::FileExt,
    },
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1 as frame,
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 as Manager,
};

#[derive(Default)]
struct State {
    shm: Option<wl_shm::WlShm>,
    manager: Option<Manager>,
    output: Option<(u32, wl_output::WlOutput)>,
    unsupported: bool,
    offer: Option<(wl_shm::Format, Layout)>,
    inverted: bool,
    ready: bool,
    failed: bool,
}

struct Wayland {
    queue: EventQueue<State>,
    state: State,
    memory: File,
    bytes: Vec<u8>,
}

pub(super) fn open() -> io::Result<(Box<dyn Source>, OwnedFd)> {
    // WAYLAND_SOCKET may be shared or inherited. Never consume that fd.
    if env::var_os("WAYLAND_SOCKET").is_some() || !cfg!(target_endian = "little") {
        return Err(unsupported(
            "private little-endian Wayland connection required",
        ));
    }
    let connection = Connection::connect_to_env().map_err(io::Error::other)?;
    let socket = connection.as_fd().try_clone_to_owned()?;
    let queue = connection.new_event_queue();
    let _registry = connection.display().get_registry(&queue.handle(), ());
    let memory = File::from(memfd_create("remora-frame", MemfdFlags::CLOEXEC)?);
    Ok((
        Box::new(Wayland {
            queue,
            state: State::default(),
            memory,
            bytes: Vec::new(),
        }),
        socket,
    ))
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        s: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } => match interface.as_str() {
                "wl_output" => {
                    if s.output.is_some() {
                        s.unsupported = true;
                    } else {
                        s.output = Some((name, registry.bind(name, 1, q, ())));
                    }
                }
                "wl_shm" => s.shm = Some(registry.bind(name, 1, q, ())),
                // v1 guarantees the SHM offer and does not require waiting for buffer_done.
                "zwlr_screencopy_manager_v1" => s.manager = Some(registry.bind(name, 1, q, ())),
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name }
                if s.output.as_ref().is_some_and(|(id, _)| *id == name) =>
            {
                s.unsupported = true
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        s: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Geometry { transform, .. } = event {
            s.unsupported |= !matches!(transform, WEnum::Value(wl_output::Transform::Normal));
        }
    }
}

delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore Manager);

impl Dispatch<frame::ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        s: &mut Self,
        _: &frame::ZwlrScreencopyFrameV1,
        event: frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame::Event::Buffer {
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } => {
                use wl_shm::Format::*;
                let pixels = match format {
                    Xrgb8888 | Argb8888 => Pixels::Bgra,
                    Xbgr8888 | Abgr8888 => Pixels::Rgba,
                    Xrgb2101010 | Argb2101010 => Pixels::Bgr10,
                    Xbgr2101010 | Abgr2101010 => Pixels::Rgb10,
                    _ => {
                        s.unsupported = true;
                        return;
                    }
                };
                s.offer = Some((
                    format,
                    Layout {
                        width,
                        height,
                        stride: stride as usize,
                        pixels,
                    },
                ));
            }
            frame::Event::Buffer { .. } => s.unsupported = true,
            frame::Event::Flags { flags } => s.inverted = u32::from(flags) & 1 != 0,
            frame::Event::Ready { .. } => s.ready = true,
            frame::Event::Failed => s.failed = true,
            _ => {}
        }
    }
}

impl Wayland {
    fn wait(&mut self, done: impl Fn(&State) -> bool) -> io::Result<()> {
        loop {
            if self.state.unsupported {
                return Err(unsupported("unsupported output configuration or format"));
            }
            if self.state.failed {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "compositor refused screen capture",
                ));
            }
            if done(&self.state) {
                return Ok(());
            }
            self.queue
                .blocking_dispatch(&mut self.state)
                .map_err(io::Error::other)?;
        }
    }
}

impl Source for Wayland {
    fn capture(&mut self) -> io::Result<RgbImage> {
        if self.state.output.is_none() {
            self.queue
                .roundtrip(&mut self.state)
                .map_err(io::Error::other)?;
        }
        let state = &mut self.state;
        let output = &state
            .output
            .as_ref()
            .ok_or_else(|| unsupported("no Wayland output"))?
            .1;
        let manager = state
            .manager
            .as_ref()
            .ok_or_else(|| unsupported("wlr-screencopy unavailable"))?;
        let shm = state
            .shm
            .clone()
            .ok_or_else(|| unsupported("wl_shm unavailable"))?;
        if state.unsupported {
            return Err(unsupported("one unrotated output required"));
        }
        state.offer = None;
        state.ready = false;
        state.inverted = false;
        let q = self.queue.handle();
        let request = manager.capture_output(1, output, &q, ());
        self.wait(|s| s.offer.is_some())?;
        let (format, layout) = self
            .state
            .offer
            .take()
            .ok_or_else(|| invalid("missing SHM format"))?;
        let size = layout.len()?;
        if self.bytes.len() != size {
            self.memory.set_len(size as u64)?;
            self.bytes.resize(size, 0);
        }
        let pool = shm.create_pool(self.memory.as_fd(), size as i32, &q, ());
        let buffer = pool.create_buffer(
            0,
            layout.width as i32,
            layout.height as i32,
            layout.stride as i32,
            format,
            &q,
            (),
        );
        pool.destroy();
        request.copy(&buffer);
        let result = self.wait(|s| s.ready);
        request.destroy();
        buffer.destroy();
        result?;
        self.memory.read_exact_at(&mut self.bytes, 0)?;
        layout.image(&self.bytes, self.state.inverted)
    }
}

#[test]
#[ignore = "requires tests/wayland-headless.sh and a private Sway compositor"]
fn headless_screencopy() {
    use crate::{events::Event, input::Controller};
    use std::{fs, path::Path};
    assert_eq!(env::var("WLR_BACKENDS").as_deref(), Ok("headless"));
    assert_eq!(env::var("WLR_RENDERER").as_deref(), Ok("pixman"));
    assert_eq!(
        env::var("XDG_RUNTIME_DIR").as_deref(),
        Ok("/run/remora-test")
    );
    assert!(env::var_os("DISPLAY").is_none());
    for name in ["/dev/dri", "/dev/input", "/dev/snd", "/run/user"] {
        assert!(!Path::new(name).exists());
    }
    let mut desktop = super::Desktop::new().unwrap();
    let peer = rustix::net::sockopt::socket_peercred(&desktop.socket).unwrap();
    let pid = peer.pid.as_raw_nonzero();
    assert_eq!(pid.to_string(), env::var("REMORA_TEST_SWAY_PID").unwrap());
    assert_eq!(
        fs::read_link(format!("/proc/{pid}/exe")).unwrap(),
        Path::new("/tools/bin/sway")
    );
    assert_eq!(desktop.backend(), "wlr-screencopy");
    for _ in 0..3 {
        let image = desktop.next().unwrap();
        assert_eq!(image.dimensions(), (1280, 720));
        assert_eq!(image.get_pixel(50, 50).0, [0, 0, 0]);
    }
    let mut control = Controller::new().unwrap();
    control.apply(&Event::Move(32768, 32768)).unwrap();
    control.apply(&Event::Button(1, true)).unwrap();
    control.apply(&Event::Release).unwrap();
}
