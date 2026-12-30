//! One screen chosen locally for this connection. The portal owns the picker
//! and the permission. Retain its session for exactly the lifetime of the feed.
use super::{invalid, unsupported};
use async_io::{Timer, block_on};
use futures_lite::{Stream, StreamExt, future};
use std::{
    collections::HashMap,
    future::Future,
    io,
    os::fd::OwnedFd,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};
use zbus::{
    Connection, MatchRule, MessageStream, Proxy,
    proxy::OwnerChangedStream,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const ROOT: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";
const MONITOR: u32 = 1;
const EMBEDDED: u32 = 2;
type Options = HashMap<&'static str, Value<'static>>;
type Results = HashMap<String, OwnedValue>;

#[cfg(test)]
#[path = "../../tests/portal/fixture.rs"]
mod tests;

pub(crate) struct Session {
    pub(crate) fd: Option<OwnedFd>,
    pub(crate) node: u32,
    pub(crate) serial: Option<u64>,
    watch: Arc<Mutex<Watch>>,
    lease: Lease,
}

impl Session {
    pub(crate) fn open(check: impl FnMut() -> io::Result<()>) -> io::Result<Self> {
        #[cfg(test)]
        {
            let _ = check;
            Err(unsupported("real desktop portal disabled in tests"))
        }
        #[cfg(not(test))]
        Self::open_with(Connection::session(), check, Duration::from_secs(60))
    }

    fn open_with(
        connect: impl Future<Output = zbus::Result<Connection>>,
        mut check: impl FnMut() -> io::Result<()>,
        timeout: Duration,
    ) -> io::Result<Self> {
        let deadline = Instant::now() + timeout;
        let (cast, mut watch, options) = wait(deadline, &mut check, async {
            let bus = connect.await.map_err(io::Error::other)?;
            prepare(&bus).await
        })?;
        let token = token()?;
        let mut lease = Lease {
            session: handle(cast.connection(), "session", &token)?,
            request: None,
            cast,
        };
        wait(
            deadline,
            &mut || {
                check()?;
                watch.check(None)
            },
            lease.create(token),
        )?;
        let session = lease.session.clone();
        // Check revocation and the peer between steps too, even if a portal
        // replies so quickly that the cancellation timer has not fired.
        let mut active = || {
            check()?;
            watch.check(Some(&session))
        };
        wait(
            deadline,
            &mut active,
            lease.request("SelectSources", options),
        )?;
        let streams = wait(
            deadline,
            &mut active,
            lease.request("Start", Options::new()),
        )?;
        let (node, serial) = monitor(streams)?;
        let fd = wait(deadline, &mut active, lease.remote())?;
        Ok(Self {
            fd: Some(fd),
            node,
            serial,
            watch: Arc::new(Mutex::new(watch)),
            lease,
        })
    }

    pub(crate) fn check(&self) -> io::Result<()> {
        Self::check_watch(&self.watch, &self.lease.session)
    }

    fn check_watch(watch: &Mutex<Watch>, path: &OwnedObjectPath) -> io::Result<()> {
        watch
            .lock()
            .map_err(|_| io::Error::other("portal watch failed"))?
            .check(Some(path))
    }

    // The session thread must notice cancellation even when the capture
    // worker is waiting for an acknowledgement or a blocked encoder.
    pub(crate) fn monitor(&self) -> impl Fn() -> io::Result<()> + Send + use<> {
        let watch = self.watch.clone();
        let path = self.lease.session.clone();
        move || Self::check_watch(&watch, &path)
    }
}

fn wait<T>(
    deadline: Instant,
    check: &mut impl FnMut() -> io::Result<()>,
    operation: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    let mut verify = || {
        check()?;
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "screen selection timed out",
            ));
        }
        Ok(())
    };
    let cancel = async {
        loop {
            verify()?;
            Timer::at(deadline.min(Instant::now() + Duration::from_millis(30))).await;
        }
    };
    let value = block_on(future::or(cancel, operation))?;
    verify()?;
    Ok(value)
}

struct Watch {
    closed: MessageStream,
    owner: OwnerChangedStream<'static>,
    ended: bool,
}

impl Watch {
    // Both an explicit revocation and an ended D-Bus stream stop the feed.
    fn check(&mut self, session: Option<&OwnedObjectPath>) -> io::Result<()> {
        let mut cx = Context::from_waker(Waker::noop());
        if !self.ended {
            self.ended = Pin::new(&mut self.owner).poll_next(&mut cx).is_ready();
            if let Some(session) = session {
                while let Poll::Ready(signal) = Pin::new(&mut self.closed).poll_next(&mut cx) {
                    if let Some(Ok(message)) = signal
                        && message.header().path().map(|p| p.as_str()) != Some(session.as_str())
                    {
                        continue;
                    }
                    self.ended = true;
                    break;
                }
            }
        }
        if self.ended {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "screen sharing ended",
            ))
        } else {
            Ok(())
        }
    }
}

async fn signals(cast: &Proxy<'_>, interface: &str, member: &str) -> io::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(cast.destination())
        .map_err(io::Error::other)?
        .interface(interface)
        .map_err(io::Error::other)?
        .member(member)
        .map_err(io::Error::other)?
        .build();
    MessageStream::for_match_rule(rule, cast.connection(), Some(8))
        .await
        .map_err(io::Error::other)
}

async fn prepare(bus: &Connection) -> io::Result<(Proxy<'static>, Watch, Options)> {
    let portal = Proxy::new(bus, SERVICE, ROOT, SCREENCAST)
        .await
        .map_err(io::Error::other)?;
    let sources: u32 = portal
        .get_property("AvailableSourceTypes")
        .await
        .map_err(io::Error::other)?;
    if sources & MONITOR == 0 {
        return Err(unsupported("portal cannot share a monitor"));
    }
    let version: u32 = portal
        .get_property("version")
        .await
        .map_err(io::Error::other)?;
    let mut options = Options::from([("types", MONITOR.into()), ("multiple", false.into())]);
    if version >= 2
        && portal
            .get_property::<u32>("AvailableCursorModes")
            .await
            .map_err(io::Error::other)?
            & EMBEDDED
            != 0
    {
        options.insert("cursor_mode", EMBEDDED.into());
    }
    if version >= 4 {
        options.insert("persist_mode", 0u32.into());
    }
    // Let the first property lookup activate the portal. Pin all subsequent
    // requests and Close messages to this instance, even if it is replaced.
    let owner = portal
        .receive_owner_changed()
        .await
        .map_err(io::Error::other)?;
    let dbus = zbus::fdo::DBusProxy::new(bus)
        .await
        .map_err(io::Error::other)?;
    let peer = dbus
        .get_name_owner(portal.destination().clone())
        .await
        .map_err(io::Error::other)?;
    let cast = Proxy::new(bus, peer, ROOT, SCREENCAST)
        .await
        .map_err(io::Error::other)?;
    // A session can close immediately, before the CreateSession response.
    // Queue signals now and match the actual session path when it is known.
    let closed = signals(&cast, SESSION, "Closed").await?;
    Ok((
        cast,
        Watch {
            closed,
            owner,
            ended: false,
        },
        options,
    ))
}

fn token() -> io::Result<String> {
    Ok(format!(
        "remora_{:016x}",
        getrandom::u64().map_err(io::Error::other)?
    ))
}

fn handle(bus: &Connection, kind: &str, token: &str) -> io::Result<OwnedObjectPath> {
    let sender = bus
        .unique_name()
        .ok_or_else(|| invalid("missing D-Bus name"))?;
    let sender = sender.as_str().trim_start_matches(':').replace('.', "_");
    OwnedObjectPath::try_from(format!("{ROOT}/{kind}/{sender}/{token}")).map_err(io::Error::other)
}

// Keep both paths outside the cancellable future so Drop can close an active
// picker even if the corresponding method reply hasn't arrived yet.
struct Lease {
    cast: Proxy<'static>,
    session: OwnedObjectPath,
    request: Option<OwnedObjectPath>,
}

impl Lease {
    async fn create(&mut self, token: String) -> io::Result<()> {
        let options = Options::from([("session_handle_token", token.into())]);
        let mut results = self.request("CreateSession", options).await?;
        // The portal spec documents a path, but ships session_handle as a string.
        let path = results
            .remove("session_handle")
            .ok_or_else(|| invalid("missing portal session"))?;
        self.session = match &*path {
            Value::Str(s) => OwnedObjectPath::try_from(s.as_str()).map_err(io::Error::other)?,
            _ => OwnedObjectPath::try_from(path).map_err(io::Error::other)?,
        };
        Ok(())
    }

    async fn remote(&self) -> io::Result<OwnedFd> {
        let fd: zbus::zvariant::OwnedFd = self
            .cast
            .call("OpenPipeWireRemote", &(&self.session, Options::new()))
            .await
            .map_err(io::Error::other)?;
        Ok(fd.into())
    }

    async fn request(&mut self, method: &str, mut options: Options) -> io::Result<Results> {
        // Subscribe first: the portal can emit Response before the method reply.
        // Some portal versions return a different path from the predicted one.
        let cast = &self.cast;
        let mut signals = signals(cast, REQUEST, "Response").await?;
        let token = token()?;
        self.request = Some(handle(cast.connection(), "request", &token)?);
        options.insert("handle_token", token.into());
        let reply = match method {
            "CreateSession" => cast.call_method(method, &(options,)).await,
            "SelectSources" => cast.call_method(method, &(&self.session, options)).await,
            "Start" => {
                cast.call_method(method, &(&self.session, "", options))
                    .await
            }
            _ => return Err(invalid("unexpected portal method")),
        }
        .map_err(io::Error::other)?;
        self.request = Some(reply.body().deserialize().map_err(io::Error::other)?);
        while let Some(signal) = signals.next().await {
            let signal = signal.map_err(io::Error::other)?;
            let header = signal.header();
            if header.sender() != reply.header().sender()
                || header.path().map(|p| p.as_str()) != self.request.as_ref().map(|p| p.as_str())
            {
                continue;
            }
            let (code, results): (u32, Results) =
                signal.body().deserialize().map_err(io::Error::other)?;
            self.request = None;
            return match code {
                0 => Ok(results),
                1 => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "screen selection cancelled",
                )),
                _ => Err(io::Error::other("portal request failed")),
            };
        }
        Err(io::ErrorKind::BrokenPipe.into())
    }
}

fn monitor(mut results: Results) -> io::Result<(u32, Option<u64>)> {
    let streams = results
        .remove("streams")
        .ok_or_else(|| invalid("missing portal streams"))?;
    let streams = Vec::<(u32, Results)>::try_from(streams).map_err(io::Error::other)?;
    let [(node, info)] = streams.as_slice() else {
        return Err(invalid("expected one monitor"));
    };
    if *node == 0
        || *node == u32::MAX
        || info
            .get("source_type")
            .is_some_and(|ty| u32::try_from(ty).ok() != Some(MONITOR))
    {
        return Err(invalid("invalid monitor stream"));
    }
    let serial = info
        .get("pipewire-serial")
        .map(u64::try_from)
        .transpose()
        .map_err(io::Error::other)?;
    if matches!(serial, Some(0 | u64::MAX)) {
        return Err(invalid("invalid PipeWire serial"));
    }
    Ok((*node, serial))
}

impl Drop for Lease {
    fn drop(&mut self) {
        let close = async {
            for (path, interface) in [
                (self.request.as_ref(), REQUEST),
                (Some(&self.session), SESSION),
            ] {
                if let Some(path) = path
                    && let Ok(proxy) = Proxy::new(
                        self.cast.connection(),
                        self.cast.destination(),
                        path.clone(),
                        interface,
                    )
                    .await
                {
                    let _ = proxy.call_noreply("Close", &()).await;
                }
            }
        };
        block_on(future::or(close, async {
            Timer::after(Duration::from_millis(250)).await;
        }));
    }
}
