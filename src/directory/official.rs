//! One service, two network paths. Both paths use the same fixed HTTPS
//! origin and the same certificate checks. A lost claim is never retried.
mod probe;
use super::{Id, Invitation, Issue, Peer};
use crate::{
    direct::{Destination, Listener},
    quic::Identity,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use std::{
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use ureq::{
    Agent,
    config::Config,
    http::Uri,
    unversioned::{
        resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
        transport::{DefaultConnector, NextTimeout},
    },
};
use zeroize::Zeroizing;

const HOST: &str = "luna.lumigrid.ru";
const PORT: u16 = 48954;
const ROUTE: &str = "https://lumigrid.ru/.well-known/remora-v1.json";
const MAX_RESPONSE: u64 = 512;
const ROUTE_TTL: Duration = Duration::from_secs(300);
static LAST_ALTERNATE: Mutex<Option<(Instant, Ipv4Addr)>> = Mutex::new(None);

// Keep exit bounded when a registration or its revocation is in flight.
// The UI and the local listening socket never wait on this condition.
static PENDING: Mutex<usize> = Mutex::new(0);
static FINISHED: Condvar = Condvar::new();
struct Pending;
impl Pending {
    fn new() -> Self {
        *PENDING.lock().unwrap() += 1;
        Self
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        let mut count = PENDING.lock().unwrap();
        *count -= 1;
        if *count == 0 {
            FINISHED.notify_all();
        }
    }
}
pub fn finish_revocations() {
    let _elapsed = FINISHED.wait_timeout_while(
        PENDING.lock().unwrap(),
        Duration::from_millis(1500),
        |count| *count > 0,
    );
}

fn url(operation: &str) -> String {
    format!("https://{HOST}:{PORT}/v1/{operation}")
}

// The network service never supplies a LAN address or hostname. TCP uses a
// fixed port, UDP only accepts a separately verified public endpoint.
// Direct IP and link sessions remain available separately for local networks.
fn public(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_documentation()
        || a == 0
        || a >= 224
        || a == 100 && (64..=127).contains(&b)
        || a == 198 && (b == 18 || b == 19)
        || a == 192
            && matches!(
                (b, c),
                (0, 0) | (31, 196) | (52, 193) | (88, 99) | (175, 48)
            ))
}

// Record a single public address from the exact DNS resolution used by
// the TLS check. A split or ambiguous answer leaves UDP disabled, while
// ordinary HTTPS/TCP still works. Never perform a second UDP-only lookup.
#[derive(Debug)]
struct Origin {
    fixed: Option<Ipv4Addr>,
    selected: Arc<Mutex<Option<Ipv4Addr>>>,
}

impl Resolver for Origin {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        if uri.scheme_str() != Some("https")
            || uri.host() != Some(HOST)
            || uri.port_u16() != Some(PORT)
        {
            return Err(ureq::Error::ConnectionFailed);
        }
        let addrs = if let Some(ip) = self.fixed {
            if !public(ip) {
                return Err(ureq::Error::ConnectionFailed);
            }
            let mut addrs = self.empty();
            addrs.push(SocketAddr::from((ip, PORT)));
            addrs
        } else {
            DefaultResolver::default().resolve(uri, config, timeout)?
        };
        let mut selected = self.selected.lock().unwrap();
        *selected = match addrs.as_ref() {
            [SocketAddr::V4(addr)] if public(*addr.ip()) => Some(*addr.ip()),
            _ => None,
        };
        Ok(addrs)
    }
}

fn config() -> Config {
    Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .proxy(None)
        .user_agent("Remora-Directory/1")
        // The resolver can need a second DNS attempt. The handshake keeps
        // its own short limit. The UI can cancel during either operation.
        .timeout_resolve(Some(Duration::from_secs(7)))
        .timeout_connect(Some(Duration::from_secs(2)))
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
}

fn get_json<T: serde::de::DeserializeOwned>(agent: &Agent, endpoint: &str) -> Result<T, Issue> {
    let mut reply = agent.get(endpoint).call().map_err(|_| Issue::Offline)?;
    if reply.status() != 200 {
        return Err(Issue::BadReply);
    }
    let bytes = reply
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE)
        .read_to_vec()
        .map_err(|_| Issue::Offline)?;
    serde_json::from_slice(&bytes).map_err(|_| Issue::BadReply)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    ipv4: Ipv4Addr,
}

fn healthy(agent: &Agent) -> bool {
    #[derive(Deserialize)]
    struct Status {
        ok: bool,
    }
    matches!(
        get_json::<Status>(agent, &url("healthz")),
        Ok(Status { ok: true })
    )
}

fn route(fixed: Option<Ipv4Addr>) -> Option<(Agent, Option<Ipv4Addr>)> {
    let selected = Arc::new(Mutex::new(None));
    let resolver = Origin {
        fixed,
        selected: selected.clone(),
    };
    let agent = Agent::with_parts(config(), DefaultConnector::default(), resolver);
    if !healthy(&agent) {
        return None;
    }
    let ip = *selected.lock().unwrap();
    Some((agent, ip))
}

fn check(stop: &AtomicBool) -> Result<(), Issue> {
    if stop.load(Ordering::Acquire) {
        Err(Issue::Offline)
    } else {
        Ok(())
    }
}

fn service(stop: &AtomicBool) -> Result<(Agent, Option<Ipv4Addr>), Issue> {
    check(stop)?;
    let cached = *LAST_ALTERNATE.lock().unwrap();
    if let Some((at, ip)) = cached
        && at.elapsed() < ROUTE_TTL
    {
        if let Some(service) = route(Some(ip)) {
            return Ok(service);
        }
        *LAST_ALTERNATE.lock().unwrap() = None;
        check(stop)?;
    }
    if let Some(service) = route(None) {
        return Ok(service);
    }
    check(stop)?;
    // The fallback file contains one public address only. It never receives
    // an ID, an invitation or a peer's address. TLS SNI remains unchanged.
    let other: Route = get_json(&Agent::new_with_config(config()), ROUTE)?;
    if !public(other.ipv4) {
        return Err(Issue::BadReply);
    }
    check(stop)?;
    let connected = route(Some(other.ipv4)).ok_or(Issue::Offline)?;
    *LAST_ALTERNATE.lock().unwrap() = Some((Instant::now(), other.ipv4));
    Ok(connected)
}

fn post(agent: &Agent, operation: &str, body: &[u8]) -> Result<Zeroizing<Vec<u8>>, Issue> {
    let mut reply = agent
        .post(url(operation))
        .config()
        .timeout_global(Some(Duration::from_secs(4)))
        .build()
        .content_type("application/json")
        .send(body)
        .map_err(|e| match e {
            ureq::Error::StatusCode(404)
                if matches!(operation, "claim" | "claim-direct" | "check" | "peer") =>
            {
                Issue::Expired
            }
            ureq::Error::StatusCode(409)
                if matches!(operation, "claim-direct" | "create-direct") =>
            {
                Issue::UdpUnavailable
            }
            ureq::Error::StatusCode(429 | 503) => Issue::Busy,
            ureq::Error::StatusCode(403) => Issue::Unreachable,
            _ => Issue::Offline,
        })?;
    if reply.status() == 204 && matches!(operation, "revoke" | "check" | "peer") {
        return Ok(Zeroizing::default());
    }
    if reply.status() != 200 || matches!(operation, "revoke" | "check") {
        return Err(Issue::BadReply);
    }
    let limit = if operation == "claim-direct" {
        1024
    } else {
        MAX_RESPONSE
    };
    let data = reply
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map(Zeroizing::new)
        .map_err(|_| Issue::Offline)?;
    if data.is_empty() {
        return Err(Issue::BadReply);
    }
    Ok(data)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Created<'a> {
    id: &'a str,
    owner: &'a str,
    ticket: &'a str,
    ttl: u16,
}

pub struct Registration {
    pub id: Id,
    pub ticket: Invitation,
    pub direct: Option<Listener>,
    credentials: Arc<Zeroizing<String>>,
    agent: Agent,
    pending: Option<Pending>,
    stop_watch: crossbeam_channel::Sender<()>,
    used: Arc<AtomicBool>,
}

struct Announce {
    socket: UdpSocket,
    service: SocketAddr,
    send: crossbeam_channel::Sender<SocketAddr>,
}

fn peer_address(body: &[u8]) -> Result<SocketAddr, Issue> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Observed {
        address: Ipv4Addr,
        port: u16,
    }
    let peer: Observed = serde_json::from_slice(body).map_err(|_| Issue::BadReply)?;
    if peer.port < 1024 || !public(peer.address) {
        return Err(Issue::BadReply);
    }
    Ok(SocketAddr::from((peer.address, peer.port)))
}

impl Registration {
    pub fn used(&self) -> bool {
        self.used.load(Ordering::Acquire)
    }

    fn watch(
        &self,
        stop: crossbeam_channel::Receiver<()>,
        announce: Option<Announce>,
    ) -> Result<(), Issue> {
        let agent = self.agent.clone();
        let credentials = self.credentials.clone();
        let used = self.used.clone();
        thread::Builder::new()
            .name("remora-check-id".into())
            .spawn(move || {
                let mut last_packet = Instant::now();
                let (method, interval) = if announce.is_some() {
                    ("peer", Duration::from_secs(2))
                } else {
                    ("check", Duration::from_secs(3))
                };
                // Only an authenticated notification can mark a room used.
                // A failed poll never takes away the existing TCP listener.
                while let Err(crossbeam_channel::RecvTimeoutError::Timeout) =
                    stop.recv_timeout(interval)
                {
                    if let Some(a) = &announce
                        && last_packet.elapsed() >= Duration::from_secs(10)
                    {
                        // A mapping can expire before an ID. The service
                        // deliberately ignores these four-byte keepalives.
                        let _ = a.socket.send_to(b"RMK1", a.service);
                        last_packet = Instant::now();
                    }
                    match post(&agent, method, credentials.as_bytes()) {
                        Err(Issue::Expired) => {}
                        Ok(data) if !data.is_empty() => {
                            if let Some(a) = &announce
                                && let Ok(peer) = peer_address(&data)
                            {
                                let _ = a.send.try_send(peer);
                            }
                        }
                        _ => continue,
                    }
                    used.store(true, Ordering::Release);
                    break;
                }
            })
            .map_err(|_| Issue::Offline)?;
        Ok(())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // Revocation is best effort. The local lifetime of this fresh key
        // does not depend on the directory remaining reachable.
        let _ = self.stop_watch.try_send(());
        let pending = self.pending.take();
        let agent = self.agent.clone();
        let body = self.credentials.clone();
        let _ = thread::Builder::new()
            .name("remora-revoke".into())
            .spawn(move || {
                let _pending = pending;
                let _ = post(&agent, "revoke", body.as_bytes());
            });
    }
}

// A 409 means the UDP proof was refused *before* any ID operation. Only
// this explicit response permits a second call using the TCP-only API.
fn offer(agent: &Agent, ip: Option<Ipv4Addr>, stop: &AtomicBool) -> Result<Option<Offer>, Issue> {
    let Some(probe) = probe::attempt(ip, stop) else {
        return Ok(None);
    };
    let Ok(identity) = Identity::new() else {
        return Ok(None);
    };
    let Ok(kept) = probe.socket.try_clone() else {
        return Ok(None);
    };
    let certificate = URL_SAFE_NO_PAD.encode(identity.certificate());
    let body = Zeroizing::new(format!(
        r#"{{"proof":"{}","cert":"{}"}}"#,
        probe.token.as_str(),
        certificate
    ));
    check(stop)?;
    let data = match post(agent, "create-direct", body.as_bytes()) {
        Err(Issue::UdpUnavailable) => return Ok(None),
        result => result?,
    };
    let (listener, send) = Listener::new(probe.socket, identity);
    let announce = Announce {
        socket: kept,
        service: probe.service,
        send,
    };
    Ok(Some(Offer {
        data,
        listener,
        announce,
    }))
}

struct Offer {
    data: Zeroizing<Vec<u8>>,
    listener: Listener,
    announce: Announce,
}

pub fn create(stop: &AtomicBool) -> Result<Registration, Issue> {
    let (agent, ip) = service(stop)?;
    register(agent, ip, stop)
}

fn register(agent: Agent, ip: Option<Ipv4Addr>, stop: &AtomicBool) -> Result<Registration, Issue> {
    let pending = Pending::new();
    check(stop)?;
    let (data, direct, announce) = match offer(&agent, ip, stop)? {
        Some(offer) => (offer.data, Some(offer.listener), Some(offer.announce)),
        None => {
            check(stop)?;
            (post(&agent, "create", b"{}")?, None, None)
        }
    };
    let reply: Created<'_> = serde_json::from_slice(&data).map_err(|_| Issue::BadReply)?;
    let id = Id::parse(reply.id).ok_or(Issue::BadReply)?;
    if reply.ttl != 120 || id.as_str() != reply.id || reply.ticket == reply.owner {
        return Err(Issue::BadReply);
    }
    Invitation::from_encoded(reply.owner).map_err(|_| Issue::BadReply)?;
    let ticket = Invitation::from_encoded(reply.ticket).map_err(|_| Issue::BadReply)?;
    let credentials = Arc::new(Zeroizing::new(format!(
        r#"{{"id":"{}","owner":"{}"}}"#,
        id.as_str(),
        reply.owner
    )));
    let (stop_watch, stop_rx) = crossbeam_channel::bounded(1);
    let slot = Registration {
        id,
        ticket,
        direct,
        credentials,
        agent,
        pending: Some(pending),
        stop_watch,
        used: Arc::new(AtomicBool::new(false)),
    };
    check(stop)?;
    slot.watch(stop_rx, announce)?;
    Ok(slot)
}

fn decode_peer(data: &[u8], socket: Option<UdpSocket>) -> Result<Peer, Issue> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Claimed<'a> {
        address: Ipv4Addr,
        ticket: &'a str,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Direct<'a> {
        address: Ipv4Addr,
        ticket: &'a str,
        port: u16,
        cert: &'a str,
    }
    // The old API never accepts a supplied port. The extended form is
    // valid only for a locally initiated UDP probe and a complete response.
    let (address, ticket, direct) = if let Ok(r) = serde_json::from_slice::<Claimed<'_>>(data) {
        (r.address, r.ticket, None)
    } else {
        let socket = socket.ok_or(Issue::BadReply)?;
        let r: Direct<'_> = serde_json::from_slice(data).map_err(|_| Issue::BadReply)?;
        if r.port < 1024 || r.cert.len() > 683 {
            return Err(Issue::BadReply);
        }
        let certificate = URL_SAFE_NO_PAD
            .decode(r.cert)
            .map_err(|_| Issue::BadReply)?;
        if !(128..=512).contains(&certificate.len()) {
            return Err(Issue::BadReply);
        }
        let peer = SocketAddr::from((r.address, r.port));
        (
            r.address,
            r.ticket,
            Some(Destination {
                socket,
                peer,
                certificate,
            }),
        )
    };
    if !public(address) {
        return Err(Issue::BadReply);
    }
    Ok(Peer {
        address,
        ticket: Invitation::from_encoded(ticket).map_err(|_| Issue::BadReply)?,
        direct,
    })
}

pub fn claim(id: Id, stop: &AtomicBool) -> Result<Peer, Issue> {
    let (agent, ip) = service(stop)?;
    lookup(&agent, ip, id, stop)
}

fn lookup(agent: &Agent, ip: Option<Ipv4Addr>, id: Id, stop: &AtomicBool) -> Result<Peer, Issue> {
    check(stop)?;
    if let Some(probe) = probe::attempt(ip, stop) {
        let body = Zeroizing::new(format!(
            r#"{{"id":"{}","proof":"{}"}}"#,
            id.as_str(),
            probe.token.as_str()
        ));
        check(stop)?;
        match post(agent, "claim-direct", body.as_bytes()) {
            Err(Issue::UdpUnavailable) => {}
            result => return decode_peer(&result?, Some(probe.socket)),
        }
    }
    let body = Zeroizing::new(format!(r#"{{"id":"{}"}}"#, id.as_str()));
    check(stop)?;
    decode_peer(&post(agent, "claim", body.as_bytes())?, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_replies_only_and_no_port_or_extra_fields() {
        let ticket = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        for bad in [
            "127.0.0.1",
            "::1",
            "localhost",
            "10.0.0.1",
            "192.168.11.4",
            "172.20.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "100.93.1.1",
            "198.18.0.1",
            "169.254.169.254",
            "0.1.0.1",
            "255.255.255.255",
            "240.3.2.1",
            "224.1.1.1",
            "1.1.1.1:42",
        ] {
            let s = format!(r#"{{"address":"{bad}","ticket":"{ticket}"}}"#);
            assert!(matches!(
                decode_peer(s.as_bytes(), None),
                Err(Issue::BadReply)
            ));
        }
        let sample = format!(r#"{{"address":"1.1.1.1","ticket":"{ticket}"}}"#);
        assert!(decode_peer(sample.as_bytes(), None).is_ok());
        assert!(decode_peer(sample.replace('}', r#","port":12}"#).as_bytes(), None).is_err());
    }
    #[test]
    fn only_a_probed_socket_can_use_a_complete_public_candidate() {
        let cert = URL_SAFE_NO_PAD.encode(Identity::new().unwrap().certificate());
        let ticket = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let good =
            format!(r#"{{"address":"1.1.1.1","ticket":"{ticket}","port":42424,"cert":"{cert}"}}"#);
        let socket = || Some(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        let parsed = decode_peer(good.as_bytes(), socket()).unwrap();
        let direct = parsed.direct.unwrap();
        assert_eq!(direct.peer, "1.1.1.1:42424".parse::<SocketAddr>().unwrap());
        assert_eq!(URL_SAFE_NO_PAD.encode(direct.certificate), cert);
        assert!(decode_peer(good.as_bytes(), None).is_err());
        for malformed in [
            good.replace("42424", "0"),
            good.replace("42424", "443"),
            good.replace("42424", "65536"),
            good.replace("1.1.1.1", "192.168.10.11"),
            good.replace("1.1.1.1", "127.0.0.1"),
            good.replace("1.1.1.1", "192.0.2.2"),
            good.replace("1.1.1.1", "localhost"),
            good.replace(&cert, "!"),
            good.replace(&cert, ""),
            good.replace(&cert, &URL_SAFE_NO_PAD.encode([0; 513])),
            good.replace(r#""port":42424,"#, ""),
            good.replace(&format!(r#","cert":"{cert}""#), ""),
            good.replace('}', r#","other":null}"#),
            good.replace('}', r#","port":42424}"#),
        ] {
            assert!(matches!(
                decode_peer(malformed.as_bytes(), socket()),
                Err(Issue::BadReply)
            ));
        }
        let observed = r#"{"address":"1.1.1.1","port":42424}"#;
        assert_eq!(peer_address(observed.as_bytes()).unwrap(), direct.peer);
        for bad in [
            observed.replace("42424", "22"),
            observed.replace("1.1.1.1", "::1"),
            observed.replace("1.1.1.1", "10.0.0.1"),
            observed.replace('}', r#","port":42424}"#),
            good,
        ] {
            assert!(matches!(peer_address(bad.as_bytes()), Err(Issue::BadReply)));
        }
    }

    fn wait_for_claim(slot: &Registration) {
        let start = Instant::now();
        while !slot.used() {
            assert!(start.elapsed() < Duration::from_secs(12));
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    #[ignore = "contacts the official service with two UDP sockets, no screen or input"]
    fn official_udp_candidates() {
        let stop = AtomicBool::new(false);
        let slot = create(&stop).unwrap();
        assert!(
            slot.direct.is_some(),
            "UDP service unreachable, TCP still available"
        );
        let guest = claim(slot.id.clone(), &stop).unwrap();
        assert!(guest.ticket.key() == slot.ticket.key());
        let destination = guest.direct.expect("both clients must verify UDP");
        assert_eq!(destination.peer.ip(), guest.address);
        wait_for_claim(&slot);
        let observed = slot.direct.as_ref().unwrap().peer().unwrap();
        assert!(observed.port() >= 1024);
        assert_ne!(observed, destination.peer);
        assert!(matches!(claim(slot.id.clone(), &stop), Err(Issue::Expired)));
        drop(slot);
        finish_revocations();
    }

    #[test]
    #[ignore = "contacts the official directory to check both TCP-only combinations"]
    fn official_legacy_compatibility() {
        let stop = AtomicBool::new(false);
        for old_host in [false, true] {
            let (agent, ip) = service(&stop).unwrap();
            let slot = register(agent.clone(), if old_host { None } else { ip }, &stop).unwrap();
            assert_eq!(slot.direct.is_some(), !old_host);
            let guest = lookup(
                &agent,
                if old_host { ip } else { None },
                slot.id.clone(),
                &stop,
            )
            .unwrap();
            assert!(guest.direct.is_none());
            assert!(guest.ticket.key() == slot.ticket.key());
            wait_for_claim(&slot);
            drop(slot);
            finish_revocations();
        }
    }

    #[test]
    fn cancelled_directory_operations_do_not_resolve_any_address() {
        let stop = AtomicBool::new(true);
        assert!(matches!(create(&stop), Err(Issue::Offline)));
        assert!(matches!(
            claim(Id::parse("RM-7K2X-9F4A").unwrap(), &stop),
            Err(Issue::Offline)
        ));
    }

    #[test]
    #[ignore = "contacts the official directory, never opens a desktop or listener"]
    fn official_temporary_id() {
        let stop = AtomicBool::new(false);
        let slot = create(&stop).unwrap();
        assert!(post(&slot.agent, "check", slot.credentials.as_bytes()).is_ok());
        let peer = claim(slot.id.clone(), &stop).unwrap();
        assert!(slot.ticket.key() == peer.ticket.key());
        assert!(public(peer.address));
        assert!(matches!(claim(slot.id.clone(), &stop), Err(Issue::Expired)));
        wait_for_claim(&slot);
        drop(slot);
        let unused = create(&stop).unwrap();
        let id = unused.id.clone();
        drop(unused);
        finish_revocations();
        assert!(matches!(claim(id, &stop), Err(Issue::Expired)));
    }
}
