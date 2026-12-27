//! The sockets that the async clients run on.
use crate::{Error, Result, TimeoutPhase, engine::Inbound};
use std::{
    future::{Future, poll_fn},
    io,
    os::fd::OwnedFd,
    panic::{RefUnwindSafe, UnwindSafe},
    pin::{Pin, pin},
    task::{Context, Poll},
    time::{Duration, Instant},
};

pub(crate) mod sealed {
    pub trait Sealed {}
}

/// A connected Unix socket of an async runtime, with that runtime's clock
/// and timer, as [`Qmp::handshake`](crate::Qmp::handshake) and
/// [`Qga::handshake`](crate::qga::Qga::handshake) take it: with the `tokio`
/// feature, `tokio::net::UnixStream`, and with the `async-io` feature,
/// `async_io::Async<std::os::unix::net::UnixStream>`.
///
/// The trait is sealed: this crate implements it for the sockets of the
/// runtimes it supports, and its methods are not public API.
pub trait Socket:
    sealed::Sealed + Send + Sync + Unpin + UnwindSafe + RefUnwindSafe + 'static
{
    /// The runtime's timer, whose output is not used.
    #[doc(hidden)]
    type Sleep: Future + Send + Sync + 'static;

    /// Read into `buf`; zero at the end of the input.
    #[doc(hidden)]
    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>>;

    /// Read into `buf` what has arrived, without waiting, also if the
    /// runtime's reactor has not reported it yet.
    #[doc(hidden)]
    fn read_now(&mut self, buf: &mut [u8]) -> io::Result<usize>;

    /// Write a prefix of `buf`, with `fds` as SCM_RIGHTS in the same
    /// `sendmsg` when there are any.
    #[doc(hidden)]
    fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
        fds: &[OwnedFd],
    ) -> Poll<io::Result<usize>>;

    /// The runtime's clock, such as tokio's, so that its paused test clock
    /// applies to the deadlines.
    #[doc(hidden)]
    fn now() -> Instant;

    #[doc(hidden)]
    fn sleep_until(deadline: Instant) -> Self::Sleep;
}

#[cfg(feature = "tokio")]
impl sealed::Sealed for tokio::net::UnixStream {}

#[cfg(feature = "tokio")]
impl Socket for tokio::net::UnixStream {
    type Sleep = tokio::time::Sleep;

    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let mut buf = tokio::io::ReadBuf::new(buf);
        std::task::ready!(tokio::io::AsyncRead::poll_read(
            Pin::new(self),
            cx,
            &mut buf
        ))?;
        Poll::Ready(Ok(buf.filled().len()))
    }

    fn read_now(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Ok(rustix::io::read(&*self, buf)?)
    }

    fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
        fds: &[OwnedFd],
    ) -> Poll<io::Result<usize>> {
        loop {
            std::task::ready!(self.poll_write_ready(cx))?;
            match self.try_io(tokio::io::Interest::WRITABLE, || {
                crate::os::send(&*self, buf, fds)
            }) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return Poll::Ready(result),
            }
        }
    }

    fn now() -> Instant {
        tokio::time::Instant::now().into_std()
    }

    fn sleep_until(deadline: Instant) -> Self::Sleep {
        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))
    }
}

#[cfg(feature = "async-io")]
impl sealed::Sealed for async_io::Async<std::os::unix::net::UnixStream> {}

/// async-io's reactor reports readiness, so each operation tries its system
/// call first and waits only when the socket would block, as async-io's own
/// reads and writes do.
#[cfg(feature = "async-io")]
impl Socket for async_io::Async<std::os::unix::net::UnixStream> {
    type Sleep = async_io::Timer;

    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            match io::Read::read(&mut self.get_ref(), buf) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return Poll::Ready(result),
            }
            std::task::ready!(self.poll_readable(cx))?;
        }
    }

    fn read_now(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        io::Read::read(&mut self.get_ref(), buf)
    }

    fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
        fds: &[OwnedFd],
    ) -> Poll<io::Result<usize>> {
        loop {
            match crate::os::send(self.get_ref(), buf, fds) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return Poll::Ready(result),
            }
            std::task::ready!(self.poll_writable(cx))?;
        }
    }

    fn now() -> Instant {
        Instant::now()
    }

    fn sleep_until(deadline: Instant) -> Self::Sleep {
        async_io::Timer::at(deadline)
    }
}

/// How long a connect waits before it tries a busy listener again.
const BUSY_RETRY: Duration = Duration::from_millis(20);

/// Connect a socket of the runtime of `S` within `timeout`, with one
/// `attempt` after another while the listener is `busy`.
///
/// A listener is busy while its backlog is full, as QEMU's is while its
/// monitor serves one client and others already wait for it. A blocking
/// connect waits for room there. A nonblocking one fails at once, and no
/// readiness tells when there is room, so the attempts repeat on a timer.
pub(crate) async fn connect<S, F>(
    timeout: Duration,
    mut attempt: impl FnMut() -> F,
    busy: impl Fn(&io::Error) -> bool,
) -> Result<S>
where
    S: Socket,
    F: Future<Output = io::Result<S>>,
{
    let deadline = crate::deadline(S::now(), timeout, "connect_timeout")?;
    let attempts = async {
        loop {
            match attempt().await {
                Err(error) if busy(&error) => {
                    let retry =
                        S::now().checked_add(BUSY_RETRY).unwrap_or(deadline);
                    S::sleep_until(retry).await;
                }
                result => return result,
            }
        }
    };
    let connected = before(until::<S>(deadline), attempts).await;
    Ok(connected.ok_or(Error::Timeout { phase: TimeoutPhase::Connect })??)
}

/// Connect tokio's socket to `path` within the connect timeout. tokio
/// returns the `EAGAIN` of a connect to a busy listener as it is.
#[cfg(feature = "tokio")]
pub(crate) async fn connect_tokio(
    path: &std::path::Path,
    options: &crate::ClientOptions,
) -> Result<tokio::net::UnixStream> {
    connect(
        options.connect_timeout,
        || tokio::net::UnixStream::connect(path),
        |error| error.kind() == io::ErrorKind::WouldBlock,
    )
    .await
}

/// Wait until `deadline` on the clock of the runtime of `S`. The time has
/// come once that clock says so, also while the runtime's timer does not:
/// tokio's is due only after the runtime turned its timer wheel, and only
/// while the task has budget left, and a task that reads without pause gets
/// neither in time.
pub(crate) async fn until<S: Socket>(deadline: Instant) {
    let mut timer = pin!(S::sleep_until(deadline));
    poll_fn(|cx| {
        if S::now() >= deadline {
            return Poll::Ready(());
        }
        timer.as_mut().poll(cx).map(drop)
    })
    .await;
}

/// `future`, unless `sleep` finishes first.
pub(crate) async fn before<F: Future>(
    sleep: impl Future,
    future: F,
) -> Option<F::Output> {
    let mut future = pin!(future);
    let mut sleep = pin!(sleep);
    poll_fn(|cx| {
        if let Poll::Ready(output) = future.as_mut().poll(cx) {
            return Poll::Ready(Some(output));
        }
        if sleep.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Poll::Pending
    })
    .await
}

/// The reads and the plain writes of a [`Socket`] without its type. The
/// handshakes and the guest agent's calls, which send no descriptors, run
/// on it. It keeps the auto traits of the sockets, so that a client that
/// holds one has those it had when it held tokio's socket itself.
pub(crate) trait Io: Send + Sync + UnwindSafe + RefUnwindSafe {
    fn read(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>>;

    fn write(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>>;
}

impl<S: Socket> Io for S {
    fn read(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_read(cx, buf)
    }

    fn write(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write(cx, buf, &[])
    }
}

/// Write all of `bytes`. A cancelled write may have written a part of them.
pub(crate) async fn write_all(io: &mut dyn Io, mut bytes: &[u8]) -> Result<()> {
    while !bytes.is_empty() {
        let n = poll_fn(|cx| io.write(cx, bytes)).await?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero).into());
        }
        bytes = &bytes[n..];
    }
    Ok(())
}

/// How long the reader of a handshake or of a guest agent call goes on
/// while every read finds input at once, before it returns to its executor.
const TURN: Duration = Duration::from_millis(1);

/// Since when every read of a handshake or of a guest agent call found
/// input at once: since the reader last waited for some, or last returned
/// to its executor.
///
/// A peer that sends without pause keeps every read ready, and a future
/// that is never pending keeps its executor from every other task, the
/// timer of its own deadline among them. So the reader returns to the
/// executor once [`TURN`] has passed that way: the operation ends there
/// when its deadline passed ([`before`]), and the other tasks run. The time
/// is the machine's, not the runtime's, whose clock a test may stop.
#[derive(Default)]
pub(crate) struct Turn(Option<Instant>);

/// Return to the executor once, to be polled again at once.
async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if std::mem::replace(&mut yielded, true) {
            return Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// Read once into the space of `inbound`. `false` at the end of the input.
/// A cancelled read has read nothing.
pub(crate) async fn read(
    io: &mut dyn Io,
    inbound: &mut Inbound,
    turn: &mut Turn,
) -> io::Result<bool> {
    if turn.0.is_some_and(|since| since.elapsed() >= TURN) {
        turn.0 = None;
        yield_now().await;
    }
    let n = poll_fn(|cx| {
        let read = io.read(cx, inbound.space());
        if read.is_pending() {
            turn.0 = None;
        }
        read
    })
    .await?;
    turn.0.get_or_insert_with(Instant::now);
    inbound.filled(n);
    Ok(n > 0)
}

/// The next message of at most `limit` JSON bytes. Call it with the same
/// limit until it returns: a cancelled read keeps its partial input in
/// `inbound`.
pub(crate) async fn read_frame(
    io: &mut dyn Io,
    inbound: &mut Inbound,
    turn: &mut Turn,
    limit: usize,
) -> Result<Vec<u8>> {
    loop {
        if let Some(frame) = inbound.frame(limit)? {
            return Ok(frame);
        }
        if !read(io, inbound, turn).await? {
            return Err(inbound.eof());
        }
    }
}

/// The wait for a deadline on any runtime ([`until`]). It is `Sync`, as
/// the futures of the guest agent client that hold it across their awaits
/// were when they held tokio's own timer.
pub(crate) type Sleep = Pin<Box<dyn Future<Output = ()> + Send + Sync>>;

fn sleep_until<S: Socket>(deadline: Instant) -> Sleep {
    Box::pin(until::<S>(deadline))
}

/// A [`Socket`] without its type, with its runtime's clock and timer: what
/// the guest agent client holds, so that it is one type on every runtime.
pub(crate) struct AnySocket {
    io: Box<dyn Io>,
    now: fn() -> Instant,
    sleep_until: fn(Instant) -> Sleep,
}

impl AnySocket {
    pub fn new<S: Socket>(socket: S) -> Self {
        Self {
            io: Box::new(socket),
            now: S::now,
            sleep_until: sleep_until::<S>,
        }
    }

    pub fn io(&mut self) -> &mut dyn Io {
        &mut *self.io
    }

    pub fn now(&self) -> Instant {
        (self.now)()
    }

    pub fn sleep_until(&self, deadline: Instant) -> Sleep {
        (self.sleep_until)(deadline)
    }
}
