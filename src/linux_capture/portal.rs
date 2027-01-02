//! One screen chosen locally for this connection. A combined RemoteDesktop
//! session is only requested when the owner explicitly opts in to control.
//! The picker, stream and optional input share one nonpersistent permission.
mod input;
pub(crate) use input::PortalInput;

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
const DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";
const MONITOR: u32 = 1;
const EMBEDDED: u32 = 2;
const KEYBOARD: u32 = 1;
const POINTER: u32 = 2;
const DEVICES: u32 = KEYBOARD | POINTER;
type Options = HashMap<&'static str, Value<'static>>;
type Results = HashMap<String, OwnedValue>;

#[cfg(test)]
#[path = "../../tests/portal/fixture.rs"]
mod tests;

pub(crate) struct Session {
    pub(crate) fd: Option<OwnedFd>,
    pub(crate) node: u32,
    pub(crate) serial: Option<u64>,
    input: Option<PortalInput>,
    watch: Arc<Mutex<Watch>>,
    lease: Lease,
}

impl Session {
    pub(crate) fn open(control: bool, check: impl FnMut() -> io::Result<()>) -> io::Result<Self> {
        #[cfg(test)]
        {
            let _ = (control, check);
            Err(unsupported("real desktop portal disabled in tests"))
        }
        #[cfg(not(test))]
        Self::open_with(
            Connection::session(),
            control,
            check,
            Duration::from_secs(60),
        )
    }

    fn open_with(
        connect: impl Future<Output = zbus::Result<Connection>>,
        control: bool,
        mut check: impl FnMut() -> io::Result<()>,
        timeout: Duration,
    ) -> io::Result<Self> {
        let deadline = Instant::now() + timeout;
        let (cast, mut watch, mut options) = wait(deadline, &mut check, async {
            let bus = connect.await.map_err(io::Error::other)?;
            prepare(&bus).await
        })?;
        let desktop = if control {
            wait(
                deadline,
                &mut || {
                    check()?;
                    watch.check(None)
                },
                remote_desktop(&cast),
            )?
        } else {
            None
        };
        let token = token()?;
        let mut lease = Lease {
            session: handle(cast.connection(), "session", &token)?,
            request: None,
            cast,
            desktop,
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
        if lease.desktop.is_some() {
            // ScreenCast forbids persistence options in combined sessions.
            // SelectDevices defaults to no persistence, including on v1.
            options.remove("persist_mode");
            let devices = Options::from([("types", DEVICES.into())]);
            wait(
                deadline,
                &mut active,
                lease.request("SelectDevices", devices),
            )?;
        }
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
        let granted = streams.get("devices").and_then(|v| u32::try_from(v).ok()) == Some(DEVICES);
        let Monitor { node, serial, size } = monitor(streams)?;
        let fd = wait(deadline, &mut active, lease.remote())?;
        let watch = Arc::new(Mutex::new(watch));
        // A successful Start may grant a screen but no devices or only a
        // subset. Never turn partial permissions into a different input path.
        let input = match (lease.desktop.take(), granted, size) {
            (Some(proxy), true, Some(size)) => {
                Some(PortalInput::new(proxy, session, watch.clone(), node, size))
            }
            _ => None,
        };
        Ok(Self {
            fd: Some(fd),
            node,
            serial,
            input,
            watch,
            lease,
        })
    }

    pub(crate) fn take_input(&mut self) -> Option<PortalInput> {
        self.check().ok()?;
        self.input.take()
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

impl Drop for Session {
    fn drop(&mut self) {
        // A capture worker can end before the input worker. Invalidate its
        // capability before closing the session or releasing the descriptor.
        if let Ok(mut watch) = self.watch.lock() {
            watch.ended = true;
        }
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
                "desktop portal timed out",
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

async fn remote_desktop(cast: &Proxy<'static>) -> io::Result<Option<Proxy<'static>>> {
    let proxy = Proxy::new(cast.connection(), cast.destination().clone(), ROOT, DESKTOP)
        .await
        .map_err(io::Error::other)?;
    // Missing RemoteDesktop support before any dialog can still leave the
    // ordinary ScreenCast picker available. Never retry a declined request.
    let available = proxy.get_property::<u32>("AvailableDeviceTypes").await;
    Ok(matches!(available, Ok(mask) if mask & DEVICES == DEVICES).then_some(proxy))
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
    desktop: Option<Proxy<'static>>,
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
        let returned = match &*path {
            Value::Str(s) => OwnedObjectPath::try_from(s.as_str()).map_err(io::Error::other)?,
            _ => OwnedObjectPath::try_from(path).map_err(io::Error::other)?,
        };
        if returned != self.session {
            return Err(invalid("unexpected portal session handle"));
        }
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
        let cast = match method {
            "SelectSources" => &self.cast,
            "SelectDevices" => self
                .desktop
                .as_ref()
                .ok_or_else(|| invalid("missing desktop session"))?,
            _ => self.desktop.as_ref().unwrap_or(&self.cast),
        };
        let mut signals = signals(cast, REQUEST, "Response").await?;
        let token = token()?;
        self.request = Some(handle(cast.connection(), "request", &token)?);
        options.insert("handle_token", token.into());
        let reply = match method {
            "CreateSession" => cast.call_method(method, &(options,)).await,
            "SelectSources" | "SelectDevices" => {
                cast.call_method(method, &(&self.session, options)).await
            }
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

struct Monitor {
    node: u32,
    serial: Option<u64>,
    size: Option<(u32, u32)>,
}

// ScreenCast documents "size" in the compositor's coordinate space.
// RemoteDesktop calls it "logical_size". If both appear they must agree.
// Never infer either dimension from the video frame or the PipeWire buffer.
fn logical_size(info: &Results) -> Option<(u32, u32)> {
    let size = info.get("logical_size").or_else(|| info.get("size"))?;
    if info.get("size").is_some_and(|other| other != size) {
        return None;
    }
    let Value::Structure(pair) = &**size else {
        return None;
    };
    match pair.fields() {
        [Value::I32(w), Value::I32(h)] if *w > 0 && *h > 0 => Some((*w as u32, *h as u32)),
        _ => None,
    }
}

fn monitor(mut results: Results) -> io::Result<Monitor> {
    let streams = results
        .remove("streams")
        .ok_or_else(|| invalid("missing portal streams"))?;
    type Streams = Vec<(u32, Results)>;
    if streams.value_signature() != <Streams as zbus::zvariant::Type>::SIGNATURE {
        return Err(invalid("invalid portal stream signature"));
    }
    let streams = Streams::try_from(streams).map_err(io::Error::other)?;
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
    Ok(Monitor {
        node: *node,
        serial,
        size: logical_size(info),
    })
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
