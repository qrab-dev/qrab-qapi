//! Sequential guest-agent transport. A timed-out or cancelled operation closes
//! its socket: the next connection must perform guest-sync-delimited again.
//! That command needs qemu-ga 1.1 or later; an agent that lacks or disables
//! it fails the handshake with [`Error::SyncUnsupported`].
//!
//! A guest agent runs inside the guest and is not trusted. Replies are decoded
//! straight from their bytes into the command's return type, and are limited
//! to [`ClientOptions::max_message_bytes`]; raise the limit for a single call
//! with [`Qga::execute_with_reply_limit`], such as a large `guest-file-read`.
//! Requests are limited to it too, so write a large file in `guest-file-write`
//! chunks: under the default limit, a chunk of up to 6 MiB less 1 KiB fits.
//!
//! The `guest-info` that the handshake reads also lists the agent's commands,
//! with those it has disabled; a command it disables or does not list fails
//! before anything is sent ([`Qga::commands`]).
//!
//! The client runs on the socket of any supported runtime
//! ([`Qga::handshake`]). With the `tokio` feature, `Qga::new` and the other
//! constructors connect on tokio; with the `async-io` feature,
//! `async_io::connect_qga` connects for smol, async-std and other
//! executors. The `blocking` feature has a client without async.
pub use crate::engine::qga::FILE_READ_REPLY_BYTES;
use crate::{
    ClientOptions, Error, PeerCommands, Required, Result, Socket, TimeoutPhase,
    engine::{
        self, Inbound, SyncLine,
        qga::{QgaCall, QgaHandshake},
    },
    os,
    peer::Peer,
    socket::{self, AnySocket, Sleep, Turn, before},
};
use qapi_core::QapiCommand;
use serde::de::DeserializeOwned;
use serde_json::Value;
#[cfg(feature = "tokio")]
use std::path::Path;
use std::{future::poll_fn, io};
#[cfg(feature = "tokio")]
use tokio::net::UnixStream;

/// The socket of a session and the input read from it. Partial input lives
/// here, not in a disposable read future.
struct Session {
    socket: AnySocket,
    inbound: Inbound,
    turn: Turn,
}

impl Session {
    /// Write a call's request, recording each write in the call, so that a
    /// cancelled write leaves the call's count of written bytes right.
    async fn write_call(&mut self, call: &mut QgaCall) -> Result<()> {
        while !call.transmit().is_empty() {
            let io = self.socket.io();
            let n = poll_fn(|cx| io.write(cx, call.transmit())).await?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero).into());
            }
            call.advance(n);
        }
        Ok(())
    }

    /// Read one message of at most `limit` JSON bytes.
    async fn frame(&mut self, limit: usize) -> Result<Vec<u8>> {
        socket::read_frame(
            self.socket.io(),
            &mut self.inbound,
            &mut self.turn,
            limit,
        )
        .await
    }

    /// Return the next line of the handshake, as [`Inbound::sync_line`]
    /// scans it. The handshake validates the candidate's envelope and nonce
    /// under its overall deadline and ignores stale or malformed data.
    async fn sync_line(&mut self, limit: usize) -> Result<SyncLine> {
        self.inbound.reset();
        loop {
            if let Some(line) = self.inbound.sync_line(limit) {
                return Ok(line);
            }
            // The end of the input is unexpected inside the scan.
            let read = socket::read(
                self.socket.io(),
                &mut self.inbound,
                &mut self.turn,
            );
            if !read.await? {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "early eof",
                )
                .into());
            }
        }
    }
}

pub struct Qga {
    peer: Peer,
    options: ClientOptions,
    session: Option<Session>,
}

impl std::fmt::Debug for Qga {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Qga")
            .field("version", &self.version())
            .field("closed", &self.is_closed())
            .finish()
    }
}

/// The constructors of the `tokio` feature, which run the session on tokio's
/// socket.
#[cfg(feature = "tokio")]
impl Qga {
    pub async fn new(path: &Path) -> Result<Self> {
        Self::connect_with_options(path, ClientOptions::default()).await
    }

    pub async fn connect_with_options(
        path: &Path,
        options: ClientOptions,
    ) -> Result<Self> {
        options.validate(UnixStream::now())?;
        let stream = socket::connect_tokio(path, &options).await?;
        Self::from_stream_with_options(stream, options).await
    }

    pub async fn from_stream(stream: UnixStream) -> Result<Self> {
        Self::from_stream_with_options(stream, ClientOptions::default()).await
    }

    pub async fn from_stream_with_options(
        stream: UnixStream,
        options: ClientOptions,
    ) -> Result<Self> {
        Self::handshake(stream, options).await
    }
}

impl Qga {
    /// Handshake on a connected socket of any supported runtime
    /// ([`Socket`]), such as an
    /// `async_io::Async<std::os::unix::net::UnixStream>` with the `async-io`
    /// feature. The client needs no task of its own: each call does its I/O
    /// on the caller's task, with the timer of the socket's runtime.
    pub async fn handshake<S: Socket>(
        socket: S,
        options: ClientOptions,
    ) -> Result<Self> {
        options.validate(S::now())?;
        let limit = options.max_message_bytes;
        let mut session = Session {
            socket: AnySocket::new(socket),
            inbound: Inbound::new(),
            turn: Turn::default(),
        };
        let deadline = crate::deadline(
            session.socket.now(),
            options.handshake_timeout,
            "handshake_timeout",
        )?;
        let sleep = session.socket.sleep_until(deadline);
        let steps = async {
            let mut handshake = QgaHandshake::new(os::sync_nonce()?, &options)?;
            loop {
                if let Some(frame) = handshake.poll_transmit() {
                    socket::write_all(session.socket.io(), &frame).await?;
                }
                if handshake.is_done() {
                    break;
                }
                if handshake.is_syncing() {
                    handshake
                        .handle_sync_line(session.sync_line(limit).await?)?;
                } else {
                    handshake.handle_frame(&session.frame(limit).await?)?;
                }
            }
            Ok::<_, Error>(handshake.finish())
        };
        let peer = before(sleep, steps)
            .await
            .ok_or(Error::Timeout { phase: TimeoutPhase::Handshake })??;
        Ok(Self { peer, options, session: Some(session) })
    }

    pub fn version(&self) -> (u32, u32, u32) {
        self.peer.version
    }

    /// The commands the agent listed in the `guest-info` that the client
    /// read while connecting, with those it has disabled. `None` when
    /// [`ClientOptions::probe_commands`] was off or the reply listed no
    /// commands; the calls are then checked against the agent's release
    /// alone.
    pub fn commands(&self) -> Option<&PeerCommands> {
        self.peer.commands.as_ref()
    }

    /// Whether the agent can run `C`: its release has the command and, when
    /// the agent listed its commands, it lists it as enabled.
    pub fn supports<C: QapiCommand>(&self) -> bool {
        self.peer.refusal(&Required::of::<C>()).is_none()
    }

    /// Check that the agent can run every command in `required`, as
    /// [`supports`](Self::supports) does, without sending anything. The
    /// error lists all those it cannot run.
    pub fn require(&self, required: &[Required]) -> Result<()> {
        self.peer.require(required)
    }
    pub fn is_closed(&self) -> bool {
        self.session.is_none()
    }
    /// Close the socket. Later calls fail with [`Error::Closed`].
    ///
    /// It is synchronous and takes `&mut self`, unlike the shared QMP
    /// client's async [`Qmp::shutdown`](crate::Qmp::shutdown): a guest agent
    /// client is owned and sequential, with no task or pending caller to
    /// wait for, so dropping its socket is the whole shutdown.
    pub fn shutdown(&mut self) {
        self.session.take();
    }

    /// Commands with success-response:false must use send_no_response, which
    /// explicitly acknowledges delivery rather than claiming remote success.
    pub async fn execute<C: QapiCommand>(
        &mut self,
        cmd: &C,
    ) -> Result<C::Returns> {
        self.execute_with_reply_limit(cmd, self.options.max_message_bytes).await
    }

    /// [`execute`](Self::execute), accepting a reply of up to
    /// `max_reply_bytes` for this call only, such as
    /// [`FILE_READ_REPLY_BYTES`] for `guest-file-read`.
    pub async fn execute_with_reply_limit<C: QapiCommand>(
        &mut self,
        cmd: &C,
        max_reply_bytes: usize,
    ) -> Result<C::Returns> {
        let request = self.peer.command(cmd, false)?;
        self.call(request, max_reply_bytes).await
    }

    /// Run the command `name` with `args`, a JSON object (`{}` for none),
    /// and decode its reply into `T`, such as a `serde_json::Value`, in the
    /// agent's version scope, as [`Qmp::execute_raw`](crate::Qmp::execute_raw)
    /// does. A name that the agent's [`commands`](Self::commands) do not
    /// list as enabled fails before anything is sent.
    pub async fn execute_raw<T: DeserializeOwned + 'static>(
        &mut self,
        name: &str,
        args: Value,
    ) -> Result<T> {
        let request = self.peer.raw(name, args, false)?;
        self.call(request, self.options.max_message_bytes).await
    }

    /// Take the session for one call, with the timer of the call's
    /// deadline. Ownership leaves self before any I/O await. Cancellation
    /// drops the session, so a late reply cannot be mistaken for the next
    /// command.
    fn begin(&mut self) -> Result<(Session, Sleep)> {
        let session = self.session.as_ref().ok_or(Error::Closed)?;
        let deadline = crate::deadline(
            session.socket.now(),
            self.options.command_timeout,
            "command_timeout",
        )?;
        let sleep = session.socket.sleep_until(deadline);
        let session = self.session.take().expect("the session is open");
        Ok((session, sleep))
    }

    async fn call<T: DeserializeOwned + 'static>(
        &mut self,
        request: Value,
        max_reply_bytes: usize,
    ) -> Result<T> {
        let mut call = QgaCall::new(
            &request,
            self.options.max_message_bytes,
            max_reply_bytes,
        )?;
        let (mut session, sleep) = self.begin()?;
        let operation = async {
            session.write_call(&mut call).await?;
            session.frame(max_reply_bytes).await
        };
        let reply = before(sleep, operation).await;
        let reply = match reply {
            Some(reply) => reply?,
            None => {
                let (error, aligned) = call.timeout();
                self.session = aligned.then_some(session);
                return Err(error);
            }
        };
        let (raw, aligned) = engine::qga::reply(&reply);
        self.session = aligned.then_some(session);
        self.peer.decode(raw?)
    }

    /// Send an explicitly response-less command and close the connection.
    /// Success only means the bytes were written. The agent can still fail the
    /// command or shut down later, and no remote success acknowledgement
    /// exists.
    pub async fn send_no_response<C: QapiCommand<Returns = ()>>(
        &mut self,
        cmd: &C,
    ) -> Result<()> {
        let request = self.peer.command_without_reply(cmd)?;
        let mut call =
            QgaCall::without_reply(&request, self.options.max_message_bytes)?;
        let (mut session, sleep) = self.begin()?;
        let written = before(sleep, session.write_call(&mut call)).await;
        match written {
            Some(result) => result,
            None => {
                let (error, aligned) = call.timeout();
                self.session = aligned.then_some(session);
                Err(error)
            }
        }
    }
}
