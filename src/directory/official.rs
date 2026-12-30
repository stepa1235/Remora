//! One service, two network paths. Both paths use the same fixed HTTPS
//! origin and the same certificate checks. Only the health check is retried.
use super::{Id, Invitation, Issue, Peer};
use serde::Deserialize;
use std::{
    net::{Ipv4Addr, SocketAddr},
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
        resolver::{ResolvedSocketAddrs, Resolver},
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

// The network service never supplies a LAN address, hostname or port.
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

#[derive(Debug)]
struct Alternate(Ipv4Addr);

impl Resolver for Alternate {
    fn resolve(
        &self,
        uri: &Uri,
        _: &Config,
        _: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        if uri.scheme_str() != Some("https")
            || uri.host() != Some(HOST)
            || uri.port_u16() != Some(PORT)
            || !public(self.0)
        {
            return Err(ureq::Error::ConnectionFailed);
        }
        let mut addrs = self.empty();
        addrs.push(SocketAddr::from((self.0, PORT)));
        Ok(addrs)
    }
}

fn config() -> Config {
    Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .proxy(None)
        .user_agent("Remora-Directory/1")
        .timeout_connect(Some(Duration::from_secs(2)))
        .timeout_global(Some(Duration::from_secs(4)))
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

fn alternate(ip: Ipv4Addr) -> Agent {
    Agent::with_parts(config(), DefaultConnector::default(), Alternate(ip))
}

fn check(stop: &AtomicBool) -> Result<(), Issue> {
    if stop.load(Ordering::Acquire) {
        Err(Issue::Offline)
    } else {
        Ok(())
    }
}

fn service(stop: &AtomicBool) -> Result<Agent, Issue> {
    check(stop)?;
    // Remember only the working server address, in memory. A new TLS
    // connection and health check still precede every ID operation.
    let cached = *LAST_ALTERNATE.lock().unwrap();
    if let Some((at, ip)) = cached
        && at.elapsed() < ROUTE_TTL
    {
        let agent = alternate(ip);
        if healthy(&agent) {
            return Ok(agent);
        }
        *LAST_ALTERNATE.lock().unwrap() = None;
        check(stop)?;
    }
    let agent = Agent::new_with_config(config());
    if healthy(&agent) {
        return Ok(agent);
    }
    check(stop)?;
    // The fallback file contains one public address only. It never receives
    // an ID, an invitation or a peer's address. TLS SNI remains unchanged.
    let route: Route = get_json(&agent, ROUTE)?;
    if !public(route.ipv4) {
        return Err(Issue::BadReply);
    }
    check(stop)?;
    let other = alternate(route.ipv4);
    if !healthy(&other) {
        return Err(Issue::Offline);
    }
    *LAST_ALTERNATE.lock().unwrap() = Some((Instant::now(), route.ipv4));
    Ok(other)
}

fn post(agent: &Agent, operation: &str, body: &[u8]) -> Result<Zeroizing<Vec<u8>>, Issue> {
    let mut reply = agent
        .post(url(operation))
        .content_type("application/json")
        .send(body)
        .map_err(|e| match e {
            ureq::Error::StatusCode(404) if matches!(operation, "claim" | "check") => {
                Issue::Expired
            }
            ureq::Error::StatusCode(429 | 503) => Issue::Busy,
            ureq::Error::StatusCode(403) => Issue::Unreachable,
            _ => Issue::Offline,
        })?;
    if reply.status()
        != (if matches!(operation, "revoke" | "check") {
            204
        } else {
            200
        })
    {
        return Err(Issue::BadReply);
    }
    reply
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE)
        .read_to_vec()
        .map(Zeroizing::new)
        .map_err(|_| Issue::BadReply)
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
    credentials: Arc<Zeroizing<String>>,
    agent: Agent,
    pending: Option<Pending>,
    stop_watch: crossbeam_channel::Sender<()>,
    used: Arc<AtomicBool>,
}

impl Registration {
    pub fn used(&self) -> bool {
        self.used.load(Ordering::Acquire)
    }

    fn watch(&self, stop: crossbeam_channel::Receiver<()>) -> Result<(), Issue> {
        let agent = self.agent.clone();
        let credentials = self.credentials.clone();
        let used = self.used.clone();
        thread::Builder::new()
            .name("remora-check-id".into())
            .spawn(move || {
                // A guest may claim the ID but fail to reach the TCP listener.
                // Do not block accept while checking, or turn a temporary
                // directory outage into the loss of a direct connection.
                while let Err(crossbeam_channel::RecvTimeoutError::Timeout) =
                    stop.recv_timeout(Duration::from_secs(3))
                {
                    if matches!(
                        post(&agent, "check", credentials.as_bytes()),
                        Err(Issue::Expired)
                    ) {
                        used.store(true, Ordering::Release);
                        break;
                    }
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

pub fn create(stop: &AtomicBool) -> Result<Registration, Issue> {
    let agent = service(stop)?;
    let pending = Pending::new();
    check(stop)?;
    let data = post(&agent, "create", b"{}")?;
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
        credentials,
        agent,
        pending: Some(pending),
        stop_watch,
        used: Arc::new(AtomicBool::new(false)),
    };
    check(stop)?;
    slot.watch(stop_rx)?;
    Ok(slot)
}

fn decode_peer(data: &[u8]) -> Result<Peer, Issue> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Claimed<'a> {
        address: Ipv4Addr,
        ticket: &'a str,
    }
    let reply: Claimed<'_> = serde_json::from_slice(data).map_err(|_| Issue::BadReply)?;
    if !public(reply.address) {
        return Err(Issue::BadReply);
    }
    Ok(Peer {
        address: reply.address,
        ticket: Invitation::from_encoded(reply.ticket).map_err(|_| Issue::BadReply)?,
    })
}

pub fn claim(id: Id, stop: &AtomicBool) -> Result<Peer, Issue> {
    let body = format!(r#"{{"id":"{}"}}"#, id.as_str());
    let agent = service(stop)?;
    check(stop)?;
    decode_peer(&post(&agent, "claim", body.as_bytes())?)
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
            assert!(matches!(decode_peer(s.as_bytes()), Err(Issue::BadReply)));
        }
        let sample = format!(r#"{{"address":"1.1.1.1","ticket":"{ticket}"}}"#);
        assert!(decode_peer(sample.as_bytes()).is_ok());
        assert!(decode_peer(sample.replace('}', r#","port":12}"#).as_bytes()).is_err());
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
        let start = Instant::now();
        while !slot.used() {
            assert!(start.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(50));
        }
        drop(slot);
        let unused = create(&stop).unwrap();
        let id = unused.id.clone();
        drop(unused);
        finish_revocations();
        assert!(matches!(claim(id, &stop), Err(Issue::Expired)));
    }
}
