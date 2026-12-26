//! Input batches for a session in which the owner has enabled control.
use serde::{Deserialize, Serialize};
use std::io;

const MAX_EVENTS: usize = 64;
const MAX_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    Move(u16, u16),
    Button(u8, bool),
    Scroll(i8),
    Key(String, bool),
    Release,
}

impl Event {
    fn valid(&self) -> bool {
        match self {
            Self::Move(..) | Self::Release => true,
            Self::Button(button, _) => (1..=3).contains(button),
            Self::Scroll(delta) => *delta != 0 && (-8..=8).contains(delta),
            Self::Key(key, _) => {
                matches!(
                    key.as_str(),
                    "Enter"
                        | "Backspace"
                        | "Tab"
                        | "Escape"
                        | "Left"
                        | "Right"
                        | "Up"
                        | "Down"
                        | "Delete"
                        | "Shift"
                        | "Control"
                        | "Alt"
                ) || single_printable(key)
            }
        }
    }
}

fn single_printable(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(c) = chars.next() else { return false };
    // escape_debug also escapes three printable characters used in literals.
    chars.next().is_none() && (matches!(c, '\\' | '\'' | '"') || c.escape_debug().count() == 1)
}

#[derive(Default)]
pub struct Queue(Vec<Event>);

impl Queue {
    pub fn push(&mut self, e: Event) {
        if !e.valid() {
            return;
        }
        // Never move the pointer across a button press or other intervening action.
        if matches!(e, Event::Move(..)) && matches!(self.0.last(), Some(Event::Move(..))) {
            self.0.pop();
        }
        if self.0.len() >= MAX_EVENTS {
            // Dropping a key-up or button-up alone could leave a control held.
            self.0.clear();
            self.0.push(Event::Release);
            return;
        }
        self.0.push(e);
    }

    pub fn take(&mut self) -> Vec<u8> {
        let bytes = serde_json::to_vec(&self.0).expect("input events serialize as JSON");
        self.0.clear();
        bytes
    }
}

pub fn parse(data: &[u8]) -> io::Result<Vec<Event>> {
    if data.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input batch too large",
        ));
    }
    let events: Vec<Event> = serde_json::from_slice(data)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if events.len() > MAX_EVENTS || !events.iter().all(Event::valid) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid input batch",
        ));
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::{Event::*, *};

    #[test]
    fn moves_coalesce_only_when_adjacent() {
        let mut queue = Queue::default();
        for event in [
            Move(1, 2),
            Move(3, 4),
            Button(1, true),
            Move(5, 6),
            Move(7, 8),
        ] {
            queue.push(event);
        }
        assert_eq!(
            parse(&queue.take()).unwrap(),
            [Move(3, 4), Button(1, true), Move(7, 8)]
        );
        assert!(parse(&queue.take()).unwrap().is_empty());
    }

    #[test]
    fn overflow_releases_held_inputs() {
        let mut queue = Queue::default();
        for _ in 0..=MAX_EVENTS {
            queue.push(Button(2, true));
        }
        assert_eq!(parse(&queue.take()).unwrap(), [Release]);
    }

    #[test]
    fn reject_invalid_batches() {
        for event in [
            Button(0, true),
            Button(4, false),
            Scroll(0),
            Scroll(9),
            Scroll(-9),
            Key("".into(), true),
            Key("F12".into(), false),
            Key("\n".into(), true),
            Key("\u{200b}".into(), true),
            Key("Ab".into(), true),
        ] {
            let bytes = serde_json::to_vec(&[Release, event]).unwrap();
            assert!(parse(&bytes).is_err());
        }
        assert!(parse(&serde_json::to_vec(&vec![Release; MAX_EVENTS + 1]).unwrap()).is_err());
        let mut bytes = b"[]".to_vec();
        bytes.resize(MAX_BYTES, b' ');
        assert!(parse(&bytes).is_ok());
        bytes.push(b' ');
        assert!(parse(&bytes).is_err());
        assert!(parse(b"not JSON").is_err());
    }

    #[test]
    fn valid_keys_and_limits_round_trip() {
        let mut events = vec![Button(3, false), Scroll(-8), Scroll(8), Move(0, u16::MAX)];
        for key in [
            "Enter",
            "Backspace",
            "Tab",
            "Escape",
            "Left",
            "Right",
            "Up",
            "Down",
            "Delete",
            "Shift",
            "Control",
            "Alt",
            "я",
            "中",
            "🙂",
            " ",
            "\\",
            "'",
            "\"",
        ] {
            events.push(Key(key.into(), true));
        }
        events.resize(MAX_EVENTS, Release);
        let mut queue = Queue::default();
        for event in &events {
            queue.push(event.clone());
        }
        assert_eq!(parse(&queue.take()).unwrap(), events);
    }
}
