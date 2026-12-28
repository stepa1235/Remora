//! Create only after the owner has explicitly approved control of this session.
use crate::events::Event;
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use std::io;

pub struct Controller {
    device: Enigo,
    held: Vec<Control>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Control {
    Key(Key),
    Button(Button),
    #[cfg(target_os = "windows")]
    Character(char, Option<u8>),
}

impl Control {
    fn for_key(key: Key) -> Self {
        #[cfg(target_os = "windows")]
        if let Key::Unicode(ch) = key {
            use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;
            // VkKeyScanEx stores modifier state in the high byte. Our peer
            // already sends modifiers. Keep the low byte until key-up, even
            // if the focused application changes its keyboard layout.
            let vk = VIRTUAL_KEY::try_from(key).ok().map(|vk| vk.0 as u8);
            return Self::Character(ch, vk);
        }
        Self::Key(key)
    }

    fn same_input(self, other: Self) -> bool {
        match (self, other) {
            // Slint may send "A" on press and "a" on release if Shift was
            // released first. Always release the original held key.
            (Self::Key(Key::Unicode(a)), Self::Key(Key::Unicode(b))) => {
                a.to_lowercase().eq(b.to_lowercase())
            }
            #[cfg(target_os = "windows")]
            (Self::Character(a, vk), Self::Character(b, other_vk)) => {
                (vk.is_some() && vk == other_vk) || a.to_lowercase().eq(b.to_lowercase())
            }
            _ => self == other,
        }
    }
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
            if std::env::var_os("WAYLAND_SOCKET").is_some() {
                // Only open a private connection, just like screen capture.
                return Err(io::Error::other("inherited Wayland socket is unsupported"));
            }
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
            Event::Key(name, down) => self.change(Control::for_key(key(name)?), *down),
            Event::Release => self.release(),
        }
    }

    fn emit(&mut self, control: Control, dir: Direction) -> io::Result<()> {
        match control {
            Control::Button(b) => self.device.button(b, dir),
            Control::Key(k) => self.device.key(k, dir),
            #[cfg(target_os = "windows")]
            Control::Character(_, Some(vk)) => self.device.key(Key::Other(vk.into()), dir),
            #[cfg(target_os = "windows")]
            Control::Character(ch, None) => {
                // Enigo's text fallback emits both halves of a Unicode
                // keystroke. A second call on release would type it twice.
                if dir == Direction::Press {
                    self.device.text(ch.encode_utf8(&mut [0; 4]))
                } else {
                    Ok(())
                }
            }
        }
        .map_err(io::Error::other)
    }

    fn change(&mut self, control: Control, down: bool) -> io::Result<()> {
        match (self.held.iter().position(|c| c.same_input(control)), down) {
            (None, true) => {
                if self.held.len() >= 64 {
                    return Err(invalid("too many simultaneous inputs"));
                }
                self.held.push(control);
                self.emit(control, Direction::Press)?;
            }
            (Some(i), false) => {
                self.emit(self.held[i], Direction::Release)?;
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
    fn release_after_shift_matches_the_original_letter() {
        let input = |ch| Control::for_key(Key::Unicode(ch));
        assert!(input('Я').same_input(input('я')));
        assert!(input('A').same_input(input('a')));
        assert!(!input('A').same_input(input('B')));
        assert!(!input('a').same_input(Control::Key(Key::Shift)));
        assert!(!input('я').same_input(input('ё')));
    }
    #[cfg(target_os = "windows")]
    #[test]
    fn unmapped_text_and_shifted_keys() {
        assert_eq!(
            Control::for_key(Key::Unicode('🙂')),
            Control::Character('🙂', None)
        );
        assert!(Control::Character('!', Some(49)).same_input(Control::Character('1', Some(49))));
        assert!(!Control::Character('🙂', None).same_input(Control::Character('🙃', None)));
    }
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
