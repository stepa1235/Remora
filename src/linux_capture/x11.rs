use super::{Layout, Pixels, Source, invalid, unsupported};
use image::RgbImage;
use std::{
    io,
    os::fd::{AsFd, OwnedFd},
};
use x11rb::{
    connection::Connection,
    protocol::{
        randr::ConnectionExt as _,
        xfixes::{ConnectionExt as _, GetCursorImageReply},
        xproto::{ConnectionExt as _, ImageFormat, ImageOrder, VisualClass, Window},
    },
    rust_connection::RustConnection,
};

struct X11 {
    conn: RustConnection,
    root: Window,
    pixels: Pixels,
    initialized: bool,
}

pub(super) fn open() -> io::Result<(Box<dyn Source>, OwnedFd)> {
    let (conn, index) = x11rb::connect(None).map_err(io::Error::other)?;
    let socket = conn.stream().as_fd().try_clone_to_owned()?;
    let setup = conn.setup();
    let screen = setup
        .roots
        .get(index)
        .ok_or_else(|| unsupported("no X11 screen"))?;
    if setup.roots.len() != 1
        || setup.image_byte_order != ImageOrder::LSB_FIRST
        || !setup
            .pixmap_formats
            .iter()
            .any(|f| f.depth == screen.root_depth && f.bits_per_pixel == 32 && f.scanline_pad == 32)
    {
        return Err(unsupported("unsupported X11 layout"));
    }
    let visual = screen
        .allowed_depths
        .iter()
        .flat_map(|d| &d.visuals)
        .find(|v| v.visual_id == screen.root_visual && v.class == VisualClass::TRUE_COLOR)
        .ok_or_else(|| unsupported("TrueColor root visual required"))?;
    let pixels = match (visual.red_mask, visual.green_mask, visual.blue_mask) {
        (0xff0000, 0xff00, 0xff) => Pixels::Bgra,
        (0xff, 0xff00, 0xff0000) => Pixels::Rgba,
        (0x3ff00000, 0xffc00, 0x3ff) => Pixels::Bgr10,
        (0x3ff, 0xffc00, 0x3ff00000) => Pixels::Rgb10,
        _ => return Err(unsupported("unsupported X11 channel masks")),
    };
    let root = screen.root;
    Ok((
        Box::new(X11 {
            conn,
            root,
            pixels,
            initialized: false,
        }),
        socket,
    ))
}

impl Source for X11 {
    fn capture(&mut self) -> io::Result<RgbImage> {
        let c = &self.conn;
        if !self.initialized {
            let randr = c
                .randr_query_version(1, 5)
                .map_err(io::Error::other)?
                .reply()
                .map_err(io::Error::other)?;
            let fixes = c
                .xfixes_query_version(2, 0)
                .map_err(io::Error::other)?
                .reply()
                .map_err(io::Error::other)?;
            if (randr.major_version, randr.minor_version) < (1, 5) || fixes.major_version < 1 {
                return Err(unsupported("RandR 1.5 and XFixes required"));
            }
            self.initialized = true;
        }
        let monitors = c
            .randr_get_monitors(self.root, true)
            .map_err(io::Error::other)?
            .reply()
            .map_err(io::Error::other)?;
        let [monitor] = monitors.monitors.as_slice() else {
            return Err(unsupported("one X11 monitor required"));
        };
        let (w, h) = (monitor.width, monitor.height);
        let layout = Layout {
            width: w.into(),
            height: h.into(),
            stride: w as usize * 4,
            pixels: self.pixels,
        };
        layout.len()?;
        let image = c
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.root,
                monitor.x,
                monitor.y,
                w,
                h,
                u32::MAX,
            )
            .map_err(io::Error::other)?;
        let cursor = c.xfixes_get_cursor_image().map_err(io::Error::other)?;
        let reply = image.reply().map_err(io::Error::other)?;
        let cursor = cursor.reply().map_err(io::Error::other)?;
        let mut frame = layout.image(&reply.data, false)?;
        overlay(&mut frame, &cursor, monitor.x, monitor.y)?;
        Ok(frame)
    }
}

fn overlay(frame: &mut RgbImage, cursor: &GetCursorImageReply, x: i16, y: i16) -> io::Result<()> {
    let w = usize::from(cursor.width);
    let h = usize::from(cursor.height);
    if w == 0 || h == 0 || w > 1024 || h > 1024 || cursor.cursor_image.len() != w * h {
        return Err(invalid("invalid XFixes cursor"));
    }
    let left = i32::from(cursor.x) - i32::from(cursor.xhot) - i32::from(x);
    let top = i32::from(cursor.y) - i32::from(cursor.yhot) - i32::from(y);
    for (i, pixel) in cursor.cursor_image.iter().enumerate() {
        let x = left + (i % w) as i32;
        let y = top + (i / w) as i32;
        if let Some(dest) = frame.get_pixel_mut_checked(x as u32, y as u32) {
            // XFixes supplies premultiplied ARGB pixels.
            let [a, r, g, b] = pixel.to_be_bytes();
            for (dst, src) in dest.0.iter_mut().zip([r, g, b]) {
                let bg = (u16::from(*dst) * u16::from(255 - a) + 127) / 255;
                *dst = src.saturating_add(bg as u8);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursor_hotspot_clips_and_blends() {
        let mut frame = RgbImage::from_pixel(2, 1, image::Rgb([200, 100, 0]));
        let mut cursor = GetCursorImageReply {
            width: 3,
            height: 1,
            xhot: 1,
            cursor_image: vec![0xffffffff, 0x80000080, 0xff00ff00],
            ..Default::default()
        };
        overlay(&mut frame, &cursor, 0, 0).unwrap();
        assert_eq!(frame.as_raw(), &[100, 50, 128, 0, 255, 0]);
        cursor.cursor_image.pop();
        assert!(overlay(&mut frame, &cursor, 0, 0).is_err());
    }
}
