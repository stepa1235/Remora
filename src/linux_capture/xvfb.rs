//! An opt-in integration check for a dedicated virtual X server. Never run
//! capture or pointer operations against a normal X11 or Wayland session.
use super::Desktop;
use crate::{events::Event, input::Controller};
use std::env;
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConnectionExt, CreateGCAux, KeyButMask, Rectangle},
};

#[test]
#[ignore = "requires REMORA_TEST_XVFB=1 and a dedicated local Xvfb"]
fn capture_and_release() {
    assert_eq!(env::var("REMORA_TEST_XVFB").as_deref(), Ok("1"));
    assert!(env::var_os("WAYLAND_DISPLAY").is_none());
    assert!(env::var_os("WAYLAND_SOCKET").is_none());
    assert_ne!(env::var("XDG_SESSION_TYPE").as_deref(), Ok("wayland"));
    assert!(env::var("DISPLAY").unwrap().starts_with(':'));
    let (conn, screen) = x11rb::connect(None).unwrap();
    let peer = rustix::net::sockopt::socket_peercred(conn.stream()).unwrap();
    let server = std::fs::read_link(format!("/proc/{}/exe", peer.pid.as_raw_nonzero())).unwrap();
    assert_eq!(
        server.file_name().unwrap(),
        "Xvfb",
        "dedicated Xvfb required"
    );
    let display = &conn.setup().roots[screen];
    let (w, h) = (display.width_in_pixels, display.height_in_pixels);
    assert!(w >= 320 && h >= 240 && display.root_depth == 24);
    let root = display.root;
    let gc = conn.generate_id().unwrap();
    conn.create_gc(gc, root, &CreateGCAux::new().foreground(0x8b5cf6))
        .unwrap()
        .check()
        .unwrap();
    conn.poly_fill_rectangle(
        root,
        gc,
        &[Rectangle {
            x: 4,
            y: 4,
            width: 96,
            height: 96,
        }],
    )
    .unwrap()
    .check()
    .unwrap();
    let mut desktop = Desktop::new().unwrap();
    assert_eq!(desktop.backend(), "X11/XFixes");
    let frame = desktop.next().unwrap();
    assert_eq!(frame.dimensions(), (w.into(), h.into()));
    assert_eq!(frame.get_pixel(50, 50).0, [139, 92, 246]);
    let query = || conn.query_pointer(root).unwrap().reply().unwrap();
    let mut control = Controller::new().unwrap();
    control.apply(&Event::Move(32768, 32768)).unwrap();
    control.apply(&Event::Button(1, true)).unwrap();
    let held = query();
    assert!((i32::from(held.root_x) - i32::from(w / 2)).abs() <= 1);
    assert!((i32::from(held.root_y) - i32::from(h / 2)).abs() <= 1);
    assert!(held.mask.contains(KeyButMask::BUTTON1));
    drop(control);
    assert!(!query().mask.contains(KeyButMask::BUTTON1));
}
