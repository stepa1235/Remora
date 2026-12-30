//! A single waiting room has one fresh key, shared across its IPv4 and IPv6
//! links. Never persist or log the link. It does not grant screen access.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{io, net::IpAddr};
use zeroize::Zeroizing;

const PREFIX: &str = "remora://join/";
const ENCODED_LEN: usize = 43;

#[derive(Clone)]
pub struct Invitation(Zeroizing<[u8; 32]>);

impl Invitation {
    pub fn new() -> io::Result<Self> {
        let mut bytes = Zeroizing::new([0; 32]);
        getrandom::fill(bytes.as_mut()).map_err(|_| io::Error::other("invitation unavailable"))?;
        Ok(Self(bytes))
    }

    pub fn key(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn link(&self, address: IpAddr) -> String {
        format!("{PREFIX}{address}#{}", URL_SAFE_NO_PAD.encode(self.key()))
    }

    pub fn parse(text: &str) -> io::Result<(IpAddr, Option<Self>)> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
        let input = text.trim();
        let Some(link) = input.strip_prefix(PREFIX) else {
            return Ok((input.parse().map_err(|_| invalid())?, None));
        };
        let (host, encoded) = link.split_once('#').ok_or_else(invalid)?;
        let address: IpAddr = host.parse().map_err(|_| invalid())?;
        Ok((address, Some(Self::from_encoded(encoded)?)))
    }

    pub fn from_encoded(encoded: &str) -> io::Result<Self> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
        if encoded.len() != ENCODED_LEN {
            return Err(invalid());
        }
        let mut bytes = Zeroizing::new([0; 32]);
        let len = URL_SAFE_NO_PAD
            .decode_slice(encoded, bytes.as_mut())
            .map_err(|_| invalid())?;
        if len != bytes.len() {
            return Err(invalid());
        }
        Ok(Self(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_address_families_use_one_ephemeral_invitation() {
        let invitation = Invitation::new().unwrap();
        for text in ["192.0.2.1", "2001:db8::1"] {
            let ip = text.parse().unwrap();
            let link = invitation.link(ip);
            let (peer, parsed) = Invitation::parse(&format!("  {link}\n")).unwrap();
            assert_eq!(peer, ip);
            assert!(parsed.unwrap().key() == invitation.key());
            assert!(Invitation::parse(text).unwrap().1.is_none());
            assert!(Invitation::new().unwrap().link(ip) != link);
        }
    }

    #[test]
    fn malformed_invitations_never_fall_back_to_a_plain_address() {
        let good = Invitation::new()
            .unwrap()
            .link("192.0.2.1".parse().unwrap());
        for invalid in [
            good.replace("192.0.2.1", "example.invalid"),
            good.replace("192.0.2.1", "192.0.2.1:8080"),
            good.replace("192.0.2.1", "user@192.0.2.1"),
            good.replace("remora://", "https://"),
            good.replace('#', "?key="),
            good[..good.len() - 1].to_owned(),
            format!("{good}="),
            format!("{good}#another"),
            "remora://join/192.0.2.1".into(),
        ] {
            assert!(Invitation::parse(&invalid).is_err());
        }
    }
}
