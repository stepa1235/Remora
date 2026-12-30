//! An ID identifies one pending request. It is not a permanent device
//! identity, authentication of the caller, or permission to view a screen.
use crate::invite::Invitation;
use std::net::Ipv4Addr;

#[cfg(not(feature = "smoke"))]
mod official;
#[cfg(not(feature = "smoke"))]
pub use official::{claim, create, finish_revocations};
#[cfg(feature = "smoke")]
mod synthetic;
#[cfg(feature = "smoke")]
pub use synthetic::{claim, create};

#[derive(Clone, PartialEq, Eq)]
pub struct Id(String);

impl Id {
    pub fn parse(input: &str) -> Option<Self> {
        let input = input.trim();
        if !input.is_ascii() || !matches!(input.len(), 10 | 12) {
            return None;
        }
        let text = input.to_ascii_uppercase();
        let value = match text.len() {
            10 => format!("{}-{}-{}", &text[..2], &text[2..6], &text[6..]),
            _ => text,
        };
        let rest = value.strip_prefix("RM-")?;
        if rest.as_bytes()[4] != b'-'
            || !rest
                .bytes()
                .take(4)
                .chain(rest.bytes().skip(5))
                .all(|b| b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(&b))
        {
            return None;
        }
        Some(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub struct Peer {
    pub address: Ipv4Addr,
    pub ticket: Invitation,
}

#[derive(Debug, Copy, Clone, PartialEq)]
pub enum Issue {
    Offline,
    Expired,
    Busy,
    #[cfg(not(feature = "smoke"))]
    Unreachable,
    Consumed,
    BadReply,
}
impl std::fmt::Display for Issue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ID service: {self:?}")
    }
}
impl std::error::Error for Issue {}
impl Issue {
    pub fn text(self, ru: bool) -> &'static str {
        let pair = match self {
            Self::Offline => (
                "Сервер ID недоступен. Попробуйте позже или подключитесь по IP.",
                "ID service unavailable. Try later or connect by IP.",
            ),
            Self::Expired => (
                "ID не найден, уже использован или истёк. Попросите новый.",
                "ID not found, used or expired. Ask for a new ID.",
            ),
            Self::Busy => (
                "Слишком много запросов. Повторите попытку через минуту.",
                "Too many requests. Try again in a minute.",
            ),
            #[cfg(not(feature = "smoke"))]
            Self::Unreachable => (
                "Для подключения по ID нужен доступный IPv4 и открытый TCP 48952.",
                "ID connections need a reachable IPv4 address and TCP port 48952.",
            ),
            Self::Consumed => (
                "ID использован. Нет прямого соединения. Проверьте доступность TCP 48952 и создайте новый ID.",
                "ID used. No direct connection. Check TCP port 48952 and create a new ID.",
            ),
            Self::BadReply => (
                "Сервер ID вернул неожиданный ответ.",
                "Unexpected response from the ID service.",
            ),
        };
        if ru { pair.0 } else { pair.1 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_id_or_compact_spelling() {
        for value in ["RM-7K2X-9F4A", " rm-7k2x-9f4a  ", "rm7K2x9F4A"] {
            assert_eq!(Id::parse(value).unwrap().as_str(), "RM-7K2X-9F4A");
        }
        for value in [
            "",
            "RМ-7K2X-9F4A",
            "RM-7K2X/9F4A",
            "RM-7K2X-9F4",
            "RM-7K2X-9F4A!",
            "RM-7K2X-9F4O",
            "RM-1K2X-9F4A",
            "RM-7K2X-9F4I",
            "1234567890",
            "RM-αβγμ-δγγγ",
        ] {
            assert!(Id::parse(value).is_none());
        }
    }
}
