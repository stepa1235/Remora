//! Create only after the owner has explicitly approved control of this session.
use crate::events::Event;
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use std::io;

pub struct Controller {
    device: Enigo,
    held: Vec<Control>,
}

#[derive(Clone, Copy, PartialEq)]
enum Control {
    Key(Key),
    Button(Button),
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn key(name: &str) -> io::Result<Key> {
    Ok(match name {
        "Enter" => Key::Return,
        "Backspace" => Key::Backspace,
        "Tab" => Key::Tab,
        "Escape" => Key::Escape,
        "Left" => Key::LeftArrow,
        "Right" => Key::RightArrow,
        "Up" => Key::UpArrow,
        "Down" => Key::DownArrow,
        "Delete" => Key::Delete,
        "Shift" => Key::Shift,
        "Control" => Key::Control,
        "Alt" => Key::Alt,
        _ => {
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if !c.is_control() => Key::Unicode(c),
                _ => return Err(invalid("unsupported key")),
            }
        }
    })
}

// Enigo passes main_display() as the virtual pointer's absolute coordinate
// extents, so scale to those extents rather than to the downsampled JPEG.
fn pixel(value: u16, extent: i32) -> io::Result<i32> {
    if extent <= 0 {
        return Err(io::Error::other("missing display size"));
    }
    let max = i64::from(u16::MAX);
    Ok(((i64::from(value) * i64::from(extent - 1) + max / 2) / max) as i32)
}

impl Controller {
    pub fn new() -> io::Result<Self> {
        let settings = Settings::default();
        #[cfg(target_os = "linux")]
        let settings = {
            // Enigo otherwise sends events through both backends in a
            // Wayland session with XWayland. Never inject into a second seat.
            let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
                || std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland");
            Settings {
                x11_display: wayland.then(|| "disabled".to_owned()),
                wayland_display: (!wayland).then(|| "/dev/null".to_owned()),
                linux_delay: 0,
                ..settings
            }
        };
        let device = Enigo::new(&settings).map_err(io::Error::other)?;
        let (w, h) = device.main_display().map_err(io::Error::other)?;
        pixel(0, w)?;
        pixel(0, h)?;
        Ok(Self {
            device,
            held: Vec::new(),
        })
    }

    pub fn apply(&mut self, event: &Event) -> io::Result<()> {
        match event {
            Event::Move(x, y) => {
                let (w, h) = self.device.main_display().map_err(io::Error::other)?;
                self.device
                    .move_mouse(pixel(*x, w)?, pixel(*y, h)?, Coordinate::Abs)
                    .map_err(io::Error::other)
            }
            Event::Scroll(delta) => self
                .device
                .scroll(i32::from(*delta), Axis::Vertical)
                .map_err(io::Error::other),
            Event::Button(number, down) => {
                let button = match number {
                    1 => Button::Left,
                    2 => Button::Right,
                    3 => Button::Middle,
                    _ => return Err(invalid("unsupported pointer button")),
                };
                self.change(Control::Button(button), *down)
            }
            Event::Key(name, down) => self.change(Control::Key(key(name)?), *down),
            Event::Release => self.release(),
        }
    }

    fn emit(&mut self, control: Control, dir: Direction) -> io::Result<()> {
        match control {
            Control::Button(b) => self.device.button(b, dir),
            Control::Key(k) => self.device.key(k, dir),
        }
        .map_err(io::Error::other)
    }

    fn change(&mut self, control: Control, down: bool) -> io::Result<()> {
        match (self.held.iter().position(|c| *c == control), down) {
            (None, true) => {
                if self.held.len() >= 64 {
                    return Err(invalid("too many simultaneous inputs"));
                }
                self.held.push(control);
                self.emit(control, Direction::Press)?;
            }
            (Some(i), false) => {
                self.emit(control, Direction::Release)?;
                self.held.remove(i);
            }
            _ => {} // Ignore repeats and releases we didn't press.
        }
        Ok(())
    }

    fn release(&mut self) -> io::Result<()> {
        let mut result = Ok(());
        for i in (0..self.held.len()).rev() {
            match self.emit(self.held[i], Direction::Release) {
                Ok(()) => {
                    self.held.remove(i);
                }
                Err(e) => result = Err(e),
            }
        }
        result
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coordinates_stay_inside_display() {
        assert_eq!(pixel(0, 1920).unwrap(), 0);
        assert_eq!(pixel(32768, 1920).unwrap(), 960);
        assert_eq!(pixel(65535, 1920).unwrap(), 1919);
        assert_eq!(pixel(65535, 1).unwrap(), 0);
        assert!(pixel(0, 0).is_err());
    }
    #[test]
    fn named_and_unicode_keys() {
        assert_eq!(key("Enter").unwrap(), Key::Return);
        assert_eq!(key("Я").unwrap(), Key::Unicode('Я'));
        assert!(key("abc").is_err());
        assert!(key("\0").is_err());
        assert!(key("").is_err());
    }
}
