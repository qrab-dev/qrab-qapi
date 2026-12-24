use super::Channel;
use crate::{
    ClientOptions, Error, PeerCommands, Required, Result, TimeoutPhase,
    engine::{
        self,
        qga::{QgaCall, QgaHandshake},
    },
    os,
    peer::Peer,
};
use qapi_core::QapiCommand;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{os::unix::net::UnixStream, path::Path, time::Instant};

/// A guest agent session without an async runtime, with the rules of the
/// async [`Qga`](crate::qga::Qga): calls run one at a time, a reply is
/// limited to [`ClientOptions::max_message_bytes`] unless the call raises
/// the limit, and a command that the agent disables or does not list fails
/// before anything is sent.
///
/// A call that fails or times out once a byte of its request has left
/// closes the socket, since a late reply could be mistaken for the next
/// command's: connect again, which synchronizes again.
pub struct Qga {
    peer: Peer,
    options: ClientOptions,
    channel: Option<Channel>,
}

impl std::fmt::Debug for Qga {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Qga")
            .field("version", &self.version())
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl Qga {
    /// Connect to the guest agent socket at `path` and handshake, with the
    /// default options.
    pub fn connect(path: impl AsRef<Path>) -> Result<Self> {
        Self::connect_with_options(path, ClientOptions::default())
    }

    pub fn connect_with_options(
        path: impl AsRef<Path>,
        options: ClientOptions,
    ) -> Result<Self> {
        options.validate(Instant::now())?;
        let stream = super::connect(path.as_ref(), &options)?;
        Self::from_stream_with_options(stream, options)
    }

    /// Handshake on an already connected Unix socket. The client puts the
    /// socket in nonblocking mode.
    pub fn from_stream(stream: UnixStream) -> Result<Self> {
        Self::from_stream_with_options(stream, ClientOptions::default())
    }

    pub fn from_stream_with_options(
        stream: UnixStream,
        options: ClientOptions,
    ) -> Result<Self> {
        options.validate(Instant::now())?;
        let mut channel = Channel::new(stream)?;
        let limit = options.max_message_bytes;
        let deadline = crate::deadline(
            Instant::now(),
            options.handshake_timeout,
            "handshake_timeout",
        )?;
        let timed_out = || Error::Timeout { phase: TimeoutPhase::Handshake };
        let mut handshake = QgaHandshake::new(os::sync_nonce()?, &options)?;
        loop {
            if let Some(frame) = handshake.poll_transmit()
                && !channel.write_all(&frame, deadline)?
            {
                return Err(timed_out());
            }
            if handshake.is_done() {
                break;
            }
            if handshake.is_syncing() {
                let line = channel
                    .sync_line(limit, deadline)?
                    .ok_or_else(timed_out)?;
                handshake.handle_sync_line(line)?;
            } else {
                let frame =
                    channel.frame(limit, deadline)?.ok_or_else(timed_out)?;
                handshake.handle_frame(&frame)?;
            }
        }
        Ok(Self { peer: handshake.finish(), options, channel: Some(channel) })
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
        self.channel.is_none()
    }
    /// Close the socket. Later calls fail with [`Error::Closed`].
    pub fn shutdown(&mut self) {
        self.channel.take();
    }

    /// Commands with success-response:false must use send_no_response, which
    /// explicitly acknowledges delivery rather than claiming remote success.
    pub fn execute<C: QapiCommand>(&mut self, cmd: &C) -> Result<C::Returns> {
        self.execute_with_reply_limit(cmd, self.options.max_message_bytes)
    }

    /// [`execute`](Self::execute), accepting a reply of up to
    /// `max_reply_bytes` for this call only, such as
    /// [`FILE_READ_REPLY_BYTES`](super::FILE_READ_REPLY_BYTES) for
    /// `guest-file-read`.
    pub fn execute_with_reply_limit<C: QapiCommand>(
        &mut self,
        cmd: &C,
        max_reply_bytes: usize,
    ) -> Result<C::Returns> {
        let request = self.peer.command(cmd, false)?;
        self.call(request, max_reply_bytes)
    }

    /// Run the command `name` with `args`, a JSON object (`{}` for none),
    /// and decode its reply into `T`, such as a `serde_json::Value`, in the
    /// agent's version scope. A name that the agent's
    /// [`commands`](Self::commands) do not list as enabled fails before
    /// anything is sent.
    pub fn execute_raw<T: DeserializeOwned + 'static>(
        &mut self,
        name: &str,
        args: Value,
    ) -> Result<T> {
        let request = self.peer.raw(name, args, false)?;
        self.call(request, self.options.max_message_bytes)
    }

    /// Take the socket for one call, with the call's deadline. The socket
    /// returns only while the session stays aligned, so a call that fails
    /// midway leaves the client closed.
    fn begin(&mut self) -> Result<(Channel, Instant)> {
        if self.channel.is_none() {
            return Err(Error::Closed);
        }
        let deadline = crate::deadline(
            Instant::now(),
            self.options.command_timeout,
            "command_timeout",
        )?;
        let channel = self.channel.take().expect("the session is open");
        Ok((channel, deadline))
    }

    fn call<T: DeserializeOwned + 'static>(
        &mut self,
        request: Value,
        max_reply_bytes: usize,
    ) -> Result<T> {
        let mut call = QgaCall::new(
            &request,
            self.options.max_message_bytes,
            max_reply_bytes,
        )?;
        let (mut channel, deadline) = self.begin()?;
        let reply = if channel.write_call(&mut call, deadline)? {
            channel.frame(max_reply_bytes, deadline)?
        } else {
            None
        };
        let Some(reply) = reply else {
            let (error, aligned) = call.timeout();
            self.channel = aligned.then_some(channel);
            return Err(error);
        };
        let (raw, aligned) = engine::qga::reply(&reply);
        self.channel = aligned.then_some(channel);
        self.peer.decode(raw?)
    }

    /// Send an explicitly response-less command and close the connection.
    /// Success only means the bytes were written. The agent can still fail the
    /// command or shut down later, and no remote success acknowledgement
    /// exists.
    pub fn send_no_response<C: QapiCommand<Returns = ()>>(
        &mut self,
        cmd: &C,
    ) -> Result<()> {
        let request = self.peer.command_without_reply(cmd)?;
        let mut call =
            QgaCall::without_reply(&request, self.options.max_message_bytes)?;
        let (channel, deadline) = self.begin()?;
        if channel.write_call(&mut call, deadline)? {
            return Ok(());
        }
        let (error, aligned) = call.timeout();
        self.channel = aligned.then_some(channel);
        Err(error)
    }
}
