//! Input for a single combined RemoteDesktop and ScreenCast permission.
//! Only the parent portal module can construct this after both grants.
use super::{DESKTOP, Options, ROOT, Session, Watch, invalid, wait};
use crate::events::Event;
use std::{
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use xkeysym::Keysym;
use zbus::{
    Proxy,
    names::BusName,
    zvariant::{DynamicType, OwnedObjectPath},
};

const INPUT_TIMEOUT: Duration = Duration::from_millis(250);

pub(crate) struct PortalInput {
    proxy: Proxy<'static>,
    session: OwnedObjectPath,
    watch: Arc<Mutex<Watch>>,
    node: u32,
    size: (u32, u32),
    held: Vec<Control>,
}

#[derive(Clone, Copy, PartialEq)]
enum Control {
    Key(Keysym),
    Button(i32),
}

impl Control {
    fn button(number: u8) -> io::Result<Self> {
        // Linux evdev BTN_LEFT, BTN_RIGHT and BTN_MIDDLE.
        match number {
            1..=3 => Ok(Self::Button(0x110 + i32::from(number - 1))),
            _ => Err(invalid("unsupported pointer button")),
        }
    }

    fn same_input(self, other: Self) -> bool {
        if self == other {
            return true;
        }
        // The viewer may release Shift before the letter. Keep the keysym
        // used for the press, including legacy XKB symbols such as Cyrillic.
        if let (Self::Key(a), Self::Key(b)) = (self, other)
            && let (Some(a), Some(b)) = (a.key_char(), b.key_char())
        {
            return a.to_lowercase().eq(b.to_lowercase());
        }
        false
    }
}

fn key(name: &str) -> io::Result<Keysym> {
    let symbol = match name {
        "Enter" => Keysym::Return,
        "Backspace" => Keysym::BackSpace,
        "Tab" => Keysym::Tab,
        "Escape" => Keysym::Escape,
        "Left" => Keysym::Left,
        "Right" => Keysym::Right,
        "Up" => Keysym::Up,
        "Down" => Keysym::Down,
        "Delete" => Keysym::Delete,
        "Shift" => Keysym::Shift_L,
        "Control" => Keysym::Control_L,
        "Alt" => Keysym::Alt_L,
        _ => {
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if !c.is_control() => Keysym::from_char(c),
                _ => Keysym::NoSymbol,
            }
        }
    };
    if symbol == Keysym::NoSymbol {
        return Err(invalid("unsupported key"));
    }
    Ok(symbol)
}

// Coordinates belong to the selected stream's logical rectangle, even
// when PipeWire or the adaptive encoder uses a different pixel resolution.
fn coordinate(value: u16, extent: u32) -> f64 {
    f64::from(value) * f64::from(extent - 1) / f64::from(u16::MAX)
}

impl PortalInput {
    pub(super) fn new(
        proxy: Proxy<'static>,
        session: OwnedObjectPath,
        watch: Arc<Mutex<Watch>>,
        node: u32,
        size: (u32, u32),
    ) -> Self {
        Self {
            proxy,
            session,
            watch,
            node,
            size,
            held: Vec::new(),
        }
    }

    fn check(&self) -> io::Result<()> {
        if !matches!(self.proxy.destination(), BusName::Unique(_))
            || self.proxy.interface().as_str() != DESKTOP
            || self.proxy.path().as_str() != ROOT
        {
            return Err(invalid("unbound desktop portal"));
        }
        Session::check_watch(&self.watch, &self.session)
    }

    fn notify<B: serde::Serialize + DynamicType>(
        &self,
        deadline: Instant,
        method: &'static str,
        body: &B,
    ) -> io::Result<()> {
        // Check Closed and owner changes before each call, while waiting
        // for its reply, and once more before accepting the result.
        let result = wait(deadline, &mut || self.check(), async {
            self.proxy
                .call(method, body)
                .await
                .map_err(|_| io::Error::other("portal input failed"))
        });
        if result.is_err()
            && let Ok(mut watch) = self.watch.lock()
        {
            // A missing reply leaves the grant and the held state uncertain.
            // End the session. Only the portal may release its devices now.
            watch.ended = true;
        }
        result
    }

    pub(crate) fn apply(&mut self, event: &Event) -> io::Result<()> {
        let deadline = Instant::now() + INPUT_TIMEOUT;
        self.check()?;
        match event {
            Event::Move(x, y) => self.notify(
                deadline,
                "NotifyPointerMotionAbsolute",
                &(
                    &self.session,
                    Options::new(),
                    self.node,
                    coordinate(*x, self.size.0),
                    coordinate(*y, self.size.1),
                ),
            ),
            Event::Scroll(delta) => self.notify(
                deadline,
                "NotifyPointerAxisDiscrete",
                &(&self.session, Options::new(), 0u32, i32::from(*delta)),
            ),
            Event::Button(number, down) => self.change(Control::button(*number)?, *down, deadline),
            Event::Key(name, down) => self.change(Control::Key(key(name)?), *down, deadline),
            Event::Release => self.release(deadline),
        }
    }

    fn emit(&self, control: Control, down: bool, deadline: Instant) -> io::Result<()> {
        let (method, code) = match control {
            Control::Button(code) => ("NotifyPointerButton", code),
            Control::Key(symbol) => ("NotifyKeyboardKeysym", symbol.raw() as i32),
        };
        self.notify(
            deadline,
            method,
            &(&self.session, Options::new(), code, u32::from(down)),
        )
    }

    fn change(&mut self, control: Control, down: bool, deadline: Instant) -> io::Result<()> {
        match (self.held.iter().position(|c| c.same_input(control)), down) {
            (None, true) => {
                if self.held.len() >= 64 {
                    return Err(invalid("too many simultaneous inputs"));
                }
                self.emit(control, true, deadline)?;
                self.held.push(control);
            }
            (Some(i), false) => {
                self.emit(self.held[i], false, deadline)?;
                self.held.remove(i);
            }
            _ => {} // Repeats and releases of keys we didn't press.
        }
        Ok(())
    }

    fn release(&mut self, deadline: Instant) -> io::Result<()> {
        // One deadline for the entire chord, including focus loss and Drop.
        while let Some(&control) = self.held.last() {
            self.emit(control, false, deadline)?;
            self.held.pop();
        }
        Ok(())
    }
}

impl Drop for PortalInput {
    fn drop(&mut self) {
        let deadline = Instant::now() + INPUT_TIMEOUT;
        if !self.held.is_empty() && self.check().is_ok() {
            // notify() invalidates the grant on the first failure.
            let _ = self.release(deadline);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_stays_within_the_logical_monitor() {
        for width in [1, 960, 1920, 2560, 65536] {
            assert_eq!(coordinate(0, width), 0.0);
            assert_eq!(coordinate(u16::MAX, width), f64::from(width - 1));
            let center = coordinate(32768, width);
            assert!((center - f64::from(width - 1) / 2.0).abs() <= 0.5);
        }
        assert!(Control::button(1).unwrap() == Control::Button(0x110));
        assert!(Control::button(2).unwrap() == Control::Button(0x111));
        assert!(Control::button(3).unwrap() == Control::Button(0x112));
        assert!(Control::button(0).is_err());
        assert!(Control::button(4).is_err());
    }

    #[test]
    fn remote_keyboard_uses_xkb_symbols_and_releases_the_original_case() {
        assert_eq!(key("Enter").unwrap(), Keysym::Return);
        assert_eq!(key("Shift").unwrap(), Keysym::Shift_L);
        assert_eq!(key("Я").unwrap(), Keysym::Cyrillic_YA);
        assert_eq!(key("я").unwrap(), Keysym::Cyrillic_ya);
        assert_eq!(key("🙂").unwrap().key_char(), Some('🙂'));
        let input = |s| Control::Key(key(s).unwrap());
        assert!(input("Я").same_input(input("я")));
        assert!(input("Ё").same_input(input("ё")));
        assert!(input("A").same_input(input("a")));
        assert!(!input("а").same_input(input("a")));
        assert!(!input("A").same_input(input("Shift")));
        assert!(!input("A").same_input(Control::Button(0x110)));
        for name in ["", "Esc", "F12", "ab", "\n", "\0", "\u{fffe}"] {
            assert!(key(name).is_err());
        }
    }
}
