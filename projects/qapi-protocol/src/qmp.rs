use crate::{
    ClientOptions, Error, Greeting, PeerCommands, QmpEvent, Required, Result,
    Socket, TimeoutPhase,
    engine::{
        Inbound,
        connection::{self, Output, QmpConnection, Request},
        qmp::{Established, QmpHandshake},
    },
    peer::Peer,
    socket::{Turn, before, read_frame, until, write_all},
};
use qapi_core::QapiCommand;
use serde::de::DeserializeOwned;
use serde_json::{Value, json, value::RawValue};
#[cfg(feature = "tokio")]
use std::path::Path;
use std::{
    future::{Future, poll_fn},
    io,
    os::fd::OwnedFd,
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
#[cfg(feature = "tokio")]
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, watch};

/// The events of one QMP connection, in the order the peer sent them.
///
/// The queue holds at most [`ClientOptions::event_capacity`] events; an
/// event that does not fit is dropped and counted by
/// [`Qmp::dropped_events`]. Dropping this receiver discards later events
/// without closing the connection.
#[derive(Debug)]
pub struct QmpEvents {
    rx: mpsc::Receiver<QmpEvent>,
}

impl QmpEvents {
    /// Wait for the next event. `None` once the connection is closed and
    /// every queued event was received. Cancellation safe: an event is
    /// never lost by dropping the future, as in `tokio::select!`.
    pub async fn recv(&mut self) -> Option<QmpEvent> {
        self.rx.recv().await
    }

    /// The next queued event, without waiting. `None` when no event is
    /// queued, whether or not the connection is closed.
    pub fn try_recv(&mut self) -> Option<QmpEvent> {
        self.rx.try_recv().ok()
    }
}

/// The events as a stream, which ends once the connection is closed and
/// every queued event was received, as [`recv`](QmpEvents::recv) does.
#[cfg(feature = "stream")]
impl futures_core::Stream for QmpEvents {
    type Item = QmpEvent;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<QmpEvent>> {
        self.rx.poll_recv(cx)
    }
}

/// The handle's side of a request: the sender of its outcome.
type Waiter = oneshot::Sender<Result<Box<RawValue>>>;

/// What a handle asks of the driver.
enum Command {
    Request(Request, Waiter),
    Shutdown,
}

/// The counters that the driver keeps for the handle.
#[derive(Default)]
struct Shared {
    depth: AtomicUsize,
    dropped: AtomicU64,
}

/// Records the connection as closed when the driver ends, however it ends:
/// with the connection's reason, or [`Error::Closed`] for a driver dropped
/// before the connection closed.
struct Closing {
    closed: watch::Sender<Option<Arc<Error>>>,
    shared: Arc<Shared>,
    reason: Option<Arc<Error>>,
}

impl Drop for Closing {
    fn drop(&mut self) {
        self.shared.depth.store(0, Ordering::Relaxed);
        let reason =
            self.reason.take().unwrap_or_else(|| Arc::new(Error::Closed));
        self.closed.send_replace(Some(reason));
    }
}

/// A QMP connection, shared through `&self`, as through `Arc<Qmp>`.
///
/// Its [`QmpDriver`] owns the socket and every request: it writes one frame
/// at a time, routes the replies and the events and enforces the deadlines,
/// so no shared mutable routing state is needed. With the `tokio` feature,
/// `from_stream` and the connecting constructors spawn it on tokio;
/// [`handshake`](Self::handshake) returns it, as the `async-io` feature's
/// `async_io::connect` does, for the caller to run on any executor.
///
/// At most [`QMP_QUEUE_CAPACITY`](crate::QMP_QUEUE_CAPACITY) in-band and as
/// many out-of-band requests are dispatched at a time; the others wait in the
/// driver's queue, the out-of-band ones first. Cancellation before dispatch
/// skips the request. After dispatch it cannot undo remote execution:
/// admission stays reserved until the reply. A dispatched command reaching
/// its deadline closes the session, since its outcome and the remote queue
/// depth are then unknown. Commands are never retried automatically.
pub struct Qmp {
    greeting: Greeting,
    peer: Peer,
    oob: bool,
    options: ClientOptions,
    requests: mpsc::UnboundedSender<Command>,
    closed: watch::Receiver<Option<Arc<Error>>>,
    shared: Arc<Shared>,
    // The clock of the socket's runtime, which the driver's deadlines use.
    clock: fn() -> Instant,
}

impl std::fmt::Debug for Qmp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Qmp")
            .field("version", &self.version())
            .field("closed", &self.is_closed())
            .finish()
    }
}

/// The constructors of the `tokio` feature: they run the connection on
/// tokio's socket and spawn its driver on the current tokio runtime.
#[cfg(feature = "tokio")]
impl Qmp {
    pub async fn new(path: &Path) -> Result<(Self, QmpEvents)> {
        Self::connect_with_options(path, ClientOptions::default()).await
    }

    pub async fn connect_with_options(
        path: &Path,
        options: ClientOptions,
    ) -> Result<(Self, QmpEvents)> {
        options.validate(UnixStream::now())?;
        let stream = crate::socket::connect_tokio(path, &options).await?;
        Self::from_stream_with_options(stream, options).await
    }

    /// Handshake on an already connected Unix socket (including inherited FDs).
    pub async fn from_stream(stream: UnixStream) -> Result<(Self, QmpEvents)> {
        Self::from_stream_with_options(stream, ClientOptions::default()).await
    }

    /// Handshake on an already connected Unix socket, and spawn the
    /// connection's driver on the current tokio runtime.
    pub async fn from_stream_with_options(
        stream: UnixStream,
        options: ClientOptions,
    ) -> Result<(Self, QmpEvents)> {
        let (qmp, events, driver) = Self::handshake(stream, options).await?;
        tokio::spawn(driver);
        Ok((qmp, events))
    }
}

impl Qmp {
    /// Handshake on a connected socket of any supported runtime
    /// ([`Socket`]), and return the client, its events and the connection's
    /// [`QmpDriver`], for code that runs the driver itself: on another
    /// executor than tokio, on a `LocalSet`, or next to its own work. The
    /// `tokio` feature's `from_stream_with_options` spawns it instead.
    /// Until the driver runs, no request is sent and no deadline expires.
    ///
    /// ```no_run
    /// # #[cfg(feature = "tokio")]
    /// # async fn run(
    /// #     stream: tokio::net::UnixStream,
    /// # ) -> qapi_protocol::Result<()> {
    /// use qapi_protocol::{ClientOptions, Qmp};
    /// let (qmp, _events, driver) =
    ///     Qmp::handshake(stream, ClientOptions::default()).await?;
    /// tokio::spawn(driver);
    /// println!("QEMU {:?}", qmp.version());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn handshake<S: Socket>(
        mut socket: S,
        options: ClientOptions,
    ) -> Result<(Self, QmpEvents, QmpDriver)> {
        options.validate(S::now())?;
        let limit = options.max_message_bytes;
        let deadline = crate::deadline(
            S::now(),
            options.handshake_timeout,
            "handshake_timeout",
        )?;
        let mut inbound = Inbound::new();
        let steps = async {
            let mut handshake = QmpHandshake::new(&options, true);
            let mut turn = Turn::default();
            loop {
                if let Some(frame) = handshake.poll_transmit() {
                    write_all(&mut socket, &frame).await?;
                }
                if handshake.is_done() {
                    break;
                }
                handshake.handle_frame(
                    &read_frame(&mut socket, &mut inbound, &mut turn, limit)
                        .await?,
                )?;
            }
            Ok::<_, Error>(handshake.finish())
        };
        let Established { greeting, peer, oob, events: early, dropped } =
            before(until::<S>(deadline), steps)
                .await
                .ok_or(Error::Timeout { phase: TimeoutPhase::Handshake })??;
        let shared = Arc::new(Shared {
            depth: AtomicUsize::new(0),
            dropped: AtomicU64::new(dropped),
        });
        let (event_tx, event_rx) = mpsc::channel(options.event_capacity);
        let (requests, request_rx) = mpsc::unbounded_channel();
        let (closed_tx, closed) = watch::channel(None);
        let closing =
            Closing { closed: closed_tx, shared: shared.clone(), reason: None };
        let driver = Driver {
            socket,
            closing,
            inbound,
            connection: QmpConnection::new(&options, oob, Vec::new()),
            failed: Vec::new(),
            requests: request_rx,
            events: event_tx,
            shared: shared.clone(),
            timer: None,
        };
        // The events of the handshake are queued before the client is returned.
        for event in early {
            driver.queue_event(Some(event));
        }
        let qmp = Self {
            greeting,
            peer,
            oob,
            options,
            requests,
            closed,
            shared,
            clock: S::now,
        };
        let driver = QmpDriver(Box::pin(drive(driver)));
        Ok((qmp, QmpEvents { rx: event_rx }, driver))
    }

    pub fn greeting(&self) -> &Greeting {
        &self.greeting
    }
    pub fn version(&self) -> (u32, u32, u32) {
        self.peer.version
    }

    /// The commands this QEMU listed in reply to the `query-commands` the
    /// client sent while connecting. `None` when
    /// [`ClientOptions::probe_commands`] was off or the peer answered with
    /// an error; the calls are then checked against the release alone.
    pub fn commands(&self) -> Option<&PeerCommands> {
        self.peer.commands.as_ref()
    }

    /// Whether the peer can run `C`: its release has the command and, when
    /// the peer listed its commands, the list names it. The arguments of a
    /// call can still use an item the release lacks.
    pub fn supports<C: QapiCommand>(&self) -> bool {
        self.peer.refusal(&Required::of::<C>()).is_none()
    }

    /// Check that the peer can run every command in `required`, as
    /// [`supports`](Self::supports) does, without sending anything. The
    /// error lists all those it cannot run:
    ///
    /// ```no_run
    /// # async fn run(qmp: &qapi_protocol::Qmp) -> qapi_protocol::Result<()> {
    /// use qapi::commands::{BlockdevAdd, QueryStatus};
    /// use qapi_protocol::Required;
    /// qmp.require(&[
    ///     Required::of::<QueryStatus>(),
    ///     Required::of::<BlockdevAdd>(),
    /// ])?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn require(&self, required: &[Required]) -> Result<()> {
        self.peer.require(required)
    }
    /// Number of dispatched requests awaiting a reply, including cancelled
    /// callers.
    pub fn queue_depth(&self) -> usize {
        self.shared.depth.load(Ordering::Relaxed)
    }
    pub fn dropped_events(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }
    /// Whether the connection is closed. It is by the time a call fails with
    /// [`Error::Disconnected`] or a timeout after dispatch, and by the time
    /// the events end, so this tells whether to reconnect.
    pub fn is_closed(&self) -> bool {
        self.closed.borrow().is_some()
    }
    /// Why the connection closed, once [`is_closed`](Self::is_closed).
    pub fn close_reason(&self) -> Option<Arc<Error>> {
        self.closed.borrow().clone()
    }

    /// Wait for a peer disconnect, protocol failure, timeout or local
    /// shutdown. By then the socket is closed, and no more replies or events
    /// will arrive.
    pub async fn closed(&self) -> Arc<Error> {
        let mut closed = self.closed.clone();
        loop {
            if let Some(reason) = closed.borrow().clone() {
                return reason;
            }
            if closed.changed().await.is_err() {
                return Arc::new(Error::Closed);
            }
        }
    }

    /// Close the connection and wait until its socket is closed. Pending
    /// callers fail with [`Error::Disconnected`].
    ///
    /// It takes `&self`, unlike the guest agent's synchronous
    /// [`Qga::shutdown`](crate::qga::Qga::shutdown): a QMP client is shared,
    /// as through `Arc<Qmp>`, while other tasks await replies, and the
    /// driver that owns the socket must close it, which is awaited here.
    pub async fn shutdown(&self) {
        let _ = self.requests.send(Command::Shutdown);
        let _ = self.closed().await;
    }

    pub async fn execute<C: QapiCommand>(&self, cmd: &C) -> Result<C::Returns> {
        self.execute_with_timeout(cmd, self.options.command_timeout).await
    }

    pub async fn execute_with_timeout<C: QapiCommand>(
        &self,
        cmd: &C,
        duration: Duration,
    ) -> Result<C::Returns> {
        let request = self.peer.command(cmd, false)?;
        let reply = self.dispatch(request, Vec::new(), false, duration).await?;
        self.peer.decode(&reply)
    }

    pub async fn execute_oob<C: QapiCommand>(
        &self,
        cmd: &C,
    ) -> Result<C::Returns> {
        self.execute_oob_with_timeout(cmd, self.options.command_timeout).await
    }

    pub async fn execute_oob_with_timeout<C: QapiCommand>(
        &self,
        cmd: &C,
        duration: Duration,
    ) -> Result<C::Returns> {
        let request = self.peer.command(cmd, true)?;
        let reply = self.dispatch(request, Vec::new(), true, duration).await?;
        self.peer.decode(&reply)
    }

    /// Run the command `name` with `args`, a JSON object (`{}` for none), and
    /// decode its reply into `T`, such as a `serde_json::Value`, in the peer's
    /// version scope, as [`Qga::execute_raw`](crate::qga::Qga::execute_raw)
    /// does. The connection owns the request ID. A name that the peer's
    /// [`commands`](Self::commands) do not list fails before anything is sent.
    pub async fn execute_raw<T: DeserializeOwned + 'static>(
        &self,
        name: &str,
        args: Value,
    ) -> Result<T> {
        self.execute_raw_with_timeout(name, args, self.options.command_timeout)
            .await
    }
    pub async fn execute_raw_with_timeout<T: DeserializeOwned + 'static>(
        &self,
        name: &str,
        args: Value,
        duration: Duration,
    ) -> Result<T> {
        self.raw(name, args, Vec::new(), false, duration).await
    }
    /// [`execute_raw`](Self::execute_raw) out of band, as `exec-oob`.
    pub async fn execute_raw_oob<T: DeserializeOwned + 'static>(
        &self,
        name: &str,
        args: Value,
    ) -> Result<T> {
        self.execute_raw_oob_with_timeout(
            name,
            args,
            self.options.command_timeout,
        )
        .await
    }
    pub async fn execute_raw_oob_with_timeout<T: DeserializeOwned + 'static>(
        &self,
        name: &str,
        args: Value,
        duration: Duration,
    ) -> Result<T> {
        self.raw(name, args, Vec::new(), true, duration).await
    }

    /// Run an in-band raw command with `fds` attached to it as SCM_RIGHTS,
    /// as QMP's `getfd` and `add-fd` expect. At most 253 descriptors fit in
    /// one message (Linux's `SCM_MAX_FD`). The descriptors are moved in and
    /// closed here once sent, or when the request is refused or expires.
    pub async fn execute_raw_with_fds<T: DeserializeOwned + 'static>(
        &self,
        name: &str,
        args: Value,
        fds: Vec<OwnedFd>,
    ) -> Result<T> {
        self.execute_raw_with_fds_and_timeout(
            name,
            args,
            fds,
            self.options.command_timeout,
        )
        .await
    }
    pub async fn execute_raw_with_fds_and_timeout<
        T: DeserializeOwned + 'static,
    >(
        &self,
        name: &str,
        args: Value,
        fds: Vec<OwnedFd>,
        duration: Duration,
    ) -> Result<T> {
        self.raw(name, args, fds, false, duration).await
    }

    /// `getfd`: hand QEMU `fd` under `name` for a later `netdev_add`
    /// (`fds=name:...`) or `device_add`.
    pub async fn getfd(&self, name: &str, fd: OwnedFd) -> Result<()> {
        self.execute_raw_with_fds::<serde::de::IgnoredAny>(
            "getfd",
            json!({"fdname": name}),
            vec![fd],
        )
        .await
        .map(drop)
    }

    async fn raw<T: DeserializeOwned + 'static>(
        &self,
        name: &str,
        args: Value,
        fds: Vec<OwnedFd>,
        oob: bool,
        duration: Duration,
    ) -> Result<T> {
        let request = self.peer.raw(name, args, oob)?;
        let reply = self.dispatch(request, fds, oob, duration).await?;
        self.peer.decode(&reply)
    }

    /// The driver has stopped; wait for the reason it records as it ends.
    async fn lost(&self) -> Error {
        Error::Disconnected(self.closed().await)
    }

    /// Queue a request with the driver and wait for its outcome. The driver
    /// decides every deadline, queued or dispatched, so this future needs no
    /// timer of its own.
    async fn dispatch(
        &self,
        request: Value,
        fds: Vec<OwnedFd>,
        oob: bool,
        duration: Duration,
    ) -> Result<Box<RawValue>> {
        connection::check(
            &request,
            fds.len(),
            oob,
            self.oob,
            self.options.max_message_bytes,
        )?;
        if let Some(reason) = self.close_reason() {
            return Err(Error::Disconnected(reason));
        }
        let deadline = connection::deadline((self.clock)(), duration)?;
        let (waiter, reply) = oneshot::channel();
        let request = Request { json: request, fds, oob, deadline };
        if self.requests.send(Command::Request(request, waiter)).is_err() {
            return Err(self.lost().await);
        }
        match self.outcome(reply).await {
            Some(result) => result,
            None => Err(self.lost().await),
        }
    }

    /// Wait for the outcome of a request, `None` if the driver is gone
    /// without one. The outcome alone could be awaited forever: a request
    /// that is sent while the driver drops its end of the channel can stay
    /// in the channel, and the sender of its outcome with it.
    async fn outcome(
        &self,
        mut reply: oneshot::Receiver<Result<Box<RawValue>>>,
    ) -> Option<Result<Box<RawValue>>> {
        let mut gone = pin!(self.requests.closed());
        poll_fn(|cx| {
            if let Poll::Ready(outcome) = Pin::new(&mut reply).poll(cx) {
                return Poll::Ready(outcome.ok());
            }
            // The driver drops its end after it sent the last outcome.
            gone.as_mut().poll(cx).map(|()| reply.try_recv().ok())
        })
        .await
    }
}

/// The I/O and the deadlines of one QMP connection, as a future to spawn
/// on any executor or to poll next to other work. Until it runs, no request
/// is sent and no deadline expires. It ends once the connection closes,
/// also when the [`Qmp`] is dropped. [`Qmp::handshake`] returns it; the
/// `tokio` feature's `Qmp::from_stream` and connecting constructors spawn
/// it on tokio instead.
#[must_use = "the driver does the connection's I/O and deadlines: spawn it or poll it"]
pub struct QmpDriver(Pin<Box<dyn Future<Output = ()> + Send + 'static>>);

impl Future for QmpDriver {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.0.as_mut().poll(cx)
    }
}

impl std::fmt::Debug for QmpDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QmpDriver").finish_non_exhaustive()
    }
}

/// The iterations of one poll of the driver, so that a busy connection
/// cannot starve the other tasks of its executor.
const BUDGET: usize = 64;

/// The driver: one poll loop over the connection's engine, the handle's
/// requests, the socket and one timer.
struct Driver<S: Socket> {
    // A driver that is dropped drops its fields in order, which is the order
    // of `end`: the socket closes, the closure is reported, and only then do
    // the calls fail and the events end.
    socket: S,
    closing: Closing,
    inbound: Inbound,
    connection: QmpConnection<Waiter>,
    // The calls that fail with the connection, for `end`.
    failed: Vec<(Waiter, Error)>,
    requests: mpsc::UnboundedReceiver<Command>,
    events: mpsc::Sender<QmpEvent>,
    shared: Arc<Shared>,
    // The deadline that the timer is armed for, and the timer.
    timer: Option<(Instant, Pin<Box<S::Sleep>>)>,
}

impl<S: Socket> Driver<S> {
    /// Run the connection until it closes, and return the reason. Each step
    /// says whether it made progress. Once none did, the requests, the
    /// socket and the timer wake the task.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Arc<Error>> {
        for _ in 0..BUDGET {
            // A deadline that passed expires first, so that its call reports
            // its own timeout, not the closure that the expiry causes.
            let mut progress = self.connection.handle_timeout(S::now());
            progress |= self.take_requests(cx);
            progress |= self.connection.handle_input(&mut self.inbound);
            progress |= self.write(cx);
            progress |= self.read(cx);
            progress |= self.deliver();
            if let Some(reason) = self.connection.close_reason() {
                return Poll::Ready(reason.clone());
            }
            progress |= self.poll_timer(cx);
            if !progress {
                return Poll::Pending;
            }
        }
        // The budget is spent: let the executor run its other tasks first.
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    /// Take the handle's requests until the connection closes.
    fn take_requests(&mut self, cx: &mut Context<'_>) -> bool {
        let mut progress = false;
        while self.connection.close_reason().is_none()
            && let Poll::Ready(command) = self.requests.poll_recv(cx)
        {
            progress = true;
            match command {
                Some(Command::Request(request, waiter)) => {
                    if let Err((waiter, error)) =
                        self.connection.submit(request, waiter)
                    {
                        let _ = waiter.send(Err(error));
                    }
                }
                // A shutdown, or every handle dropped.
                Some(Command::Shutdown) | None => {
                    self.connection.close(Error::Closed);
                }
            }
        }
        progress
    }

    /// Write what the connection has for the socket, once.
    fn write(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(transmit) = self
            .connection
            .poll_transmit(S::now(), |waiter| !waiter.is_closed())
        else {
            return false;
        };
        let Poll::Ready(written) =
            self.socket.poll_write(cx, transmit.bytes, transmit.fds)
        else {
            return false;
        };
        let error = match written {
            Ok(0) => io::ErrorKind::WriteZero.into(),
            Ok(n) => {
                self.connection.advance(n);
                return true;
            }
            Err(error) => error,
        };
        self.connection.write_failed(error, &mut self.inbound, |buf| {
            self.socket.read_now(buf)
        });
        true
    }

    /// Read what the socket has, once, unless the connection closed.
    fn read(&mut self, cx: &mut Context<'_>) -> bool {
        if self.connection.close_reason().is_some() {
            return false;
        }
        let Poll::Ready(read) = self.socket.poll_read(cx, self.inbound.space())
        else {
            return false;
        };
        match read {
            Ok(0) => self.connection.close(self.inbound.eof()),
            Ok(n) => self.inbound.filled(n),
            Err(error) => self.connection.close(error.into()),
        }
        true
    }

    /// Send the outcomes to their callers and queue the events. Once the
    /// connection is closed, only the replies are sent: the calls that fail
    /// must not do so before `end` has reported the closure.
    fn deliver(&mut self) -> bool {
        // The depth is current before a caller learns its outcome.
        self.shared
            .depth
            .store(self.connection.queue_depth(), Ordering::Relaxed);
        let closed = self.connection.close_reason().is_some();
        let mut progress = false;
        while let Some(output) = self.connection.poll_output() {
            progress = true;
            match output {
                Output::Reply(waiter, Err(error))
                    if closed && !matches!(error, Error::Remote(_)) =>
                {
                    self.failed.push((waiter, error));
                }
                Output::Reply(waiter, result) => {
                    let _ = waiter.send(result);
                }
                Output::Event(event) => self.queue_event(Some(event)),
                Output::EventDropped => self.queue_event(None),
            }
        }
        progress
    }

    /// Queue an event, or count it as dropped: one too large to parse
    /// (`None`), or one that finds the queue full. Dropping the event
    /// receiver does not close a healthy QMP connection.
    fn queue_event(&self, event: Option<QmpEvent>) {
        let dropped = match event {
            Some(event) => matches!(
                self.events.try_send(event),
                Err(mpsc::error::TrySendError::Full(_))
            ),
            None => true,
        };
        if dropped {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Arm the timer for the connection's next deadline, and expire that
    /// deadline once the timer is due.
    fn poll_timer(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(deadline) = self.connection.poll_timeout() else {
            self.timer = None;
            return false;
        };
        let (_, sleep) = match &mut self.timer {
            Some(armed) if armed.0 == deadline => armed,
            timer => {
                timer.insert((deadline, Box::pin(S::sleep_until(deadline))))
            }
        };
        if sleep.as_mut().poll(cx).is_pending() {
            return false;
        }
        self.timer = None;
        self.connection.handle_timeout(S::now().max(deadline))
    }

    /// End the connection, which closed for `reason`: close the socket,
    /// report the closure, and only then fail the calls and end the events.
    fn end(mut self, reason: Arc<Error>) {
        drop(self.socket);
        self.closing.reason = Some(reason);
        drop(self.closing);
        for (waiter, error) in self.failed {
            let _ = waiter.send(Err(error));
        }
    }
}

/// Run the driver to its end.
async fn drive<S: Socket>(mut driver: Driver<S>) {
    let reason = poll_fn(|cx| driver.poll(cx)).await;
    driver.end(reason);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::sealed::Sealed;
    use std::{
        cell::Cell,
        sync::atomic::AtomicBool,
        task::{Wake, Waker},
    };
    use tokio::sync::oneshot::error::TryRecvError;

    thread_local! {
        /// The time on the clock of the test's socket.
        static NOW: Cell<Instant> = Cell::new(Instant::now());
    }

    fn pass(time: Duration) {
        NOW.set(NOW.get() + time);
    }

    /// A socket on which every read takes `lasts`. From `arrives` on, it
    /// finds `input`, or the end of the input if that is empty, and nothing
    /// before. The socket has room for every write, or for none.
    struct Scripted {
        arrives: Instant,
        input: &'static [u8],
        lasts: Duration,
        writable: bool,
    }

    impl Scripted {
        /// One whose peer sends nothing for an hour.
        fn silent(lasts: Duration, writable: bool) -> Self {
            let arrives = NOW.get() + Duration::from_secs(3600);
            Self { arrives, input: b"", lasts, writable }
        }
    }

    /// Due once the clock says so. It wakes no one: the tests poll.
    struct Due(Instant);

    impl Future for Due {
        type Output = ();

        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            if NOW.get() >= self.0 { Poll::Ready(()) } else { Poll::Pending }
        }
    }

    impl Sealed for Scripted {}

    impl Socket for Scripted {
        type Sleep = Due;

        fn poll_read(
            &mut self,
            _: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            pass(self.lasts);
            if NOW.get() < self.arrives {
                return Poll::Pending;
            }
            buf[..self.input.len()].copy_from_slice(self.input);
            Poll::Ready(Ok(self.input.len()))
        }

        fn read_now(&mut self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!("no write to a scripted socket fails")
        }

        fn poll_write(
            &mut self,
            _: &mut Context<'_>,
            buf: &[u8],
            _: &[OwnedFd],
        ) -> Poll<io::Result<usize>> {
            if self.writable {
                Poll::Ready(Ok(buf.len()))
            } else {
                Poll::Pending
            }
        }

        fn now() -> Instant {
            NOW.get()
        }

        fn sleep_until(deadline: Instant) -> Due {
            Due(deadline)
        }
    }

    /// The running driver of `socket`, with the sender of its requests and
    /// the receiver of its events.
    fn driver(
        socket: Scripted,
    ) -> (
        impl Future<Output = ()>,
        mpsc::UnboundedSender<Command>,
        mpsc::Receiver<QmpEvent>,
    ) {
        let options = ClientOptions::default();
        let shared = Arc::new(Shared::default());
        let (events, event_rx) = mpsc::channel(options.event_capacity);
        let (request_tx, requests) = mpsc::unbounded_channel();
        let (closed, _) = watch::channel(None);
        let closing = Closing { closed, shared: shared.clone(), reason: None };
        let driver = Driver {
            socket,
            closing,
            inbound: Inbound::new(),
            connection: QmpConnection::new(&options, false, Vec::new()),
            failed: Vec::new(),
            requests,
            events,
            shared,
            timer: None,
        };
        (drive(driver), request_tx, event_rx)
    }

    /// Send a request whose deadline is `after` now, and return where its
    /// outcome arrives.
    fn request(
        requests: &mpsc::UnboundedSender<Command>,
        after: Duration,
    ) -> oneshot::Receiver<Result<Box<RawValue>>> {
        let (waiter, outcome) = oneshot::channel();
        let request = Request {
            json: json!({"execute": "slow"}),
            fds: Vec::new(),
            oob: false,
            deadline: NOW.get() + after,
        };
        assert!(requests.send(Command::Request(request, waiter)).is_ok());
        outcome
    }

    // The deadline passes after the step that expires it, in a round of the
    // poll that does nothing else. Its timer is due at once and wakes no
    // one, so this poll has to act on it, or the call waits for whatever
    // wakes the driver next.
    #[test]
    fn a_deadline_that_passes_during_a_poll_expires_in_that_poll() {
        let mut cx = Context::from_waker(Waker::noop());
        let lasts = Duration::from_secs(2);
        // Within the second round: the first one takes the request.
        let soon = Duration::from_secs(3);

        let (run, requests, _events) = driver(Scripted::silent(lasts, true));
        let mut dispatched = request(&requests, soon);
        assert!(pin!(run).poll(&mut cx).is_ready());
        assert!(matches!(
            dispatched.try_recv(),
            Ok(Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch }))
        ));

        // The first request's frame waits for the socket, and the second
        // for that frame.
        let (run, requests, _events) = driver(Scripted::silent(lasts, false));
        let mut writing = request(&requests, Duration::from_secs(3600));
        let mut queued = request(&requests, soon);
        let mut run = pin!(run);
        assert!(run.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            queued.try_recv(),
            Ok(Err(Error::Timeout { phase: TimeoutPhase::BeforeDispatch }))
        ));
        assert!(matches!(writing.try_recv(), Err(TryRecvError::Empty)));
    }

    // A busy machine can run the driver late, when a call's deadline has
    // passed and the peer has hung up.
    #[test]
    fn a_late_driver_expires_a_deadline_before_it_finds_the_end_of_the_input() {
        let mut cx = Context::from_waker(Waker::noop());
        let second = Duration::from_secs(1);
        let (run, requests, _events) = driver(Scripted {
            arrives: NOW.get() + second,
            input: b"",
            lasts: Duration::ZERO,
            writable: true,
        });
        let mut expired = request(&requests, second);
        let mut other = request(&requests, 3 * second);
        let mut run = pin!(run);
        assert!(run.as_mut().poll(&mut cx).is_pending());
        pass(2 * second);
        assert!(run.poll(&mut cx).is_ready());
        assert!(matches!(
            expired.try_recv(),
            Ok(Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch }))
        ));
        assert!(matches!(
            other.try_recv(),
            Ok(Err(Error::Disconnected(reason)))
                if matches!(*reason, Error::Timeout { .. })
        ));
    }

    // `send` finds the channel open and only then puts the request in it. In
    // between, another thread can drop the driver, which closes the channel
    // and empties it, and the request stays.
    #[test]
    fn a_request_that_the_driver_leaves_behind_fails_with_the_closure() {
        let mut cx = Context::from_waker(Waker::noop());
        let shared = Arc::new(Shared::default());
        let (requests, mut channel) = mpsc::unbounded_channel();
        let (closed_tx, closed) = watch::channel(None);
        let greeting = json!({
            "version": {
                "qemu": {"major": 11, "minor": 1, "micro": 3},
                "package": "",
            },
            "capabilities": [],
        });
        let qmp = Qmp {
            greeting: serde_json::from_value(greeting).unwrap(),
            peer: Peer { version: (11, 1, 3), commands: None },
            oob: false,
            options: ClientOptions::default(),
            requests,
            closed,
            shared: shared.clone(),
            clock: Instant::now,
        };
        let mut call = pin!(qmp.execute_raw::<Value>("slow", json!({})));
        assert!(call.as_mut().poll(&mut cx).is_pending());
        drop(Closing { closed: closed_tx, shared, reason: None });
        channel.close();
        assert!(matches!(
            call.poll(&mut cx),
            Poll::Ready(Err(Error::Disconnected(reason)))
                if matches!(*reason, Error::Closed)
        ));
        assert!(channel.try_recv().is_ok(), "the request stayed");
    }

    /// Whether the waker was woken.
    #[derive(Default)]
    struct Woken(AtomicBool);

    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    // The socket always has input, so nothing else would wake the driver.
    #[test]
    fn a_poll_that_spends_its_budget_wakes_the_task_again() {
        let (run, _requests, mut events) = driver(Scripted {
            arrives: NOW.get(),
            input: b"{\"event\": \"TICK\", \"timestamp\": {\"seconds\": 0, \"microseconds\": 0}}\n",
            lasts: Duration::ZERO,
            writable: true,
        });
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(woken.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(pin!(run).poll(&mut cx).is_pending());
        assert_eq!(events.try_recv().unwrap().event, "TICK");
        assert!(woken.0.load(Ordering::Relaxed));
    }
}
