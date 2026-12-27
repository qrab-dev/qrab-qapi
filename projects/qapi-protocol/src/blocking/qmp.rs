use super::Channel;
use crate::{
    ClientOptions, Error, Greeting, PeerCommands, QmpEvent, Required, Result,
    TimeoutPhase,
    engine::{
        connection::{self, Output, QmpConnection, Request},
        qmp::{Established, QmpHandshake},
    },
    peer::Peer,
};
use qapi_core::QapiCommand;
use rustix::event::PollFlags;
use serde::de::DeserializeOwned;
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::VecDeque,
    io::Read,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

/// The most reads of one pass over the connection, so that a peer that
/// sends without pause cannot keep [`Qmp::try_event`] from returning, nor a
/// call from writing its request.
const READS: usize = 64;

/// A QMP connection for one caller at a time, without an async runtime.
///
/// A call writes its request and reads until its reply arrives. The events
/// that arrive meanwhile are queued, at most
/// [`ClientOptions::event_capacity`] of them, for
/// [`try_event`](Self::try_event) and [`wait_event`](Self::wait_event); an
/// event that does not fit is dropped and counted by
/// [`dropped_events`](Self::dropped_events). Between calls nothing reads
/// the socket, so a client that only waits for events calls `wait_event`.
///
/// The deadlines are those of the async [`Qmp`](crate::Qmp). A call whose
/// deadline passes before the client began writing its request fails with
/// [`TimeoutPhase::BeforeDispatch`] and leaves the connection usable. One
/// whose deadline passes afterwards fails with
/// [`TimeoutPhase::AfterDispatch`] and closes the connection, since the
/// command may have run and its reply could still arrive. Commands are
/// never retried automatically.
///
/// The client leaves QMP's out-of-band execution off: an out-of-band
/// command overtakes the commands in flight, and here one call ends before
/// the next begins.
pub struct Qmp {
    greeting: Greeting,
    peer: Peer,
    options: ClientOptions,
    // Its waiter is `()`: at most one request is in flight.
    connection: QmpConnection<()>,
    // The socket, which closes with the connection.
    channel: Option<Channel>,
    events: VecDeque<QmpEvent>,
    dropped: u64,
}

impl std::fmt::Debug for Qmp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Qmp")
            .field("version", &self.version())
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl Qmp {
    /// Connect to the QMP socket at `path` and handshake, with the default
    /// options.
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

    /// Handshake on an already connected Unix socket (including inherited
    /// FDs). The client puts the socket in nonblocking mode.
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
        let mut handshake = QmpHandshake::new(&options, false);
        loop {
            if let Some(frame) = handshake.poll_transmit()
                && !channel.write_all(&frame, deadline)?
            {
                return Err(timed_out());
            }
            if handshake.is_done() {
                break;
            }
            let frame =
                channel.frame(limit, deadline)?.ok_or_else(timed_out)?;
            handshake.handle_frame(&frame)?;
        }
        let Established { greeting, peer, oob, events, dropped } =
            handshake.finish();
        let mut connection = QmpConnection::new(&options, oob, events);
        // What the peer sent right after the handshake's last reply.
        connection.handle_input(&mut channel.inbound);
        let channel = connection.close_reason().is_none().then_some(channel);
        Ok(Self {
            greeting,
            peer,
            options,
            connection,
            channel,
            events: VecDeque::new(),
            dropped,
        })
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
    /// error lists all those it cannot run.
    pub fn require(&self, required: &[Required]) -> Result<()> {
        self.peer.require(required)
    }

    /// The events dropped so far: those larger than
    /// [`ClientOptions::max_event_bytes`], and those that found the queue
    /// full.
    pub fn dropped_events(&self) -> u64 {
        self.dropped
    }
    pub fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
    }
    /// Why the connection closed: a peer disconnect, a protocol failure, a
    /// timeout after dispatch, or [`shutdown`](Self::shutdown).
    pub fn close_reason(&self) -> Option<Arc<Error>> {
        self.connection.close_reason().cloned()
    }

    /// Close the connection. Later calls fail with [`Error::Disconnected`];
    /// the events already queued stay for [`try_event`](Self::try_event).
    pub fn shutdown(&mut self) {
        self.connection.close(Error::Closed);
        self.channel = None;
    }

    pub fn execute<C: QapiCommand>(&mut self, cmd: &C) -> Result<C::Returns> {
        self.execute_with_timeout(cmd, self.options.command_timeout)
    }

    pub fn execute_with_timeout<C: QapiCommand>(
        &mut self,
        cmd: &C,
        duration: Duration,
    ) -> Result<C::Returns> {
        let request = self.peer.command(cmd, false)?;
        let reply = self.dispatch(request, Vec::new(), duration)?;
        self.peer.decode(&reply)
    }

    /// Run the command `name` with `args`, a JSON object (`{}` for none), and
    /// decode its reply into `T`, such as a `serde_json::Value`, in the peer's
    /// version scope. The connection owns the request ID. A name that the
    /// peer's [`commands`](Self::commands) do not list fails before anything
    /// is sent.
    pub fn execute_raw<T: DeserializeOwned + 'static>(
        &mut self,
        name: &str,
        args: Value,
    ) -> Result<T> {
        self.execute_raw_with_timeout(name, args, self.options.command_timeout)
    }
    pub fn execute_raw_with_timeout<T: DeserializeOwned + 'static>(
        &mut self,
        name: &str,
        args: Value,
        duration: Duration,
    ) -> Result<T> {
        self.raw(name, args, Vec::new(), duration)
    }

    /// Run a raw command with `fds` attached to it as SCM_RIGHTS, as QMP's
    /// `getfd` and `add-fd` expect. At most 253 descriptors fit in one
    /// message (Linux's `SCM_MAX_FD`). The descriptors are moved in and
    /// closed here once sent, or when the request is refused or expires.
    pub fn execute_raw_with_fds<T: DeserializeOwned + 'static>(
        &mut self,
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
    }
    pub fn execute_raw_with_fds_and_timeout<T: DeserializeOwned + 'static>(
        &mut self,
        name: &str,
        args: Value,
        fds: Vec<OwnedFd>,
        duration: Duration,
    ) -> Result<T> {
        self.raw(name, args, fds, duration)
    }

    /// `getfd`: hand QEMU `fd` under `name` for a later `netdev_add`
    /// (`fds=name:...`) or `device_add`.
    pub fn getfd(&mut self, name: &str, fd: OwnedFd) -> Result<()> {
        self.execute_raw_with_fds::<serde::de::IgnoredAny>(
            "getfd",
            json!({"fdname": name}),
            vec![fd],
        )
        .map(drop)
    }

    /// The next queued event, in the order the peer sent them, after
    /// reading what the socket has now, without waiting. `None` when there
    /// is none, whether or not the connection is closed.
    pub fn try_event(&mut self) -> Option<QmpEvent> {
        self.next_event(None)
    }

    /// The next queued event, after one pass that reads no further once
    /// `until` has come when no event is queued.
    fn next_event(&mut self, until: Option<Instant>) -> Option<QmpEvent> {
        if self.events.is_empty() {
            self.pass(until);
            self.route();
        }
        self.events.pop_front()
    }

    /// Wait for the next event, for `timeout` at most: `None` when no event
    /// arrived in that time. Once the connection is closed and every queued
    /// event was returned, it fails with [`Error::Disconnected`].
    pub fn wait_event(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<QmpEvent>> {
        let until = connection::deadline(Instant::now(), timeout)?;
        loop {
            if let Some(event) = self.next_event(Some(until)) {
                return Ok(Some(event));
            }
            if let Some(reason) = self.close_reason() {
                return Err(Error::Disconnected(reason));
            }
            if Instant::now() >= until {
                return Ok(None);
            }
            self.park(false, Some(until));
        }
    }

    fn raw<T: DeserializeOwned + 'static>(
        &mut self,
        name: &str,
        args: Value,
        fds: Vec<OwnedFd>,
        duration: Duration,
    ) -> Result<T> {
        let request = self.peer.raw(name, args, false)?;
        let reply = self.dispatch(request, fds, duration)?;
        self.peer.decode(&reply)
    }

    /// Give the connection a request and run it until the request's
    /// outcome, which the connection decides: its reply, its deadline or
    /// the connection's closure.
    fn dispatch(
        &mut self,
        request: Value,
        fds: Vec<OwnedFd>,
        duration: Duration,
    ) -> Result<Box<RawValue>> {
        connection::check(
            &request,
            fds.len(),
            false,
            false,
            self.options.max_message_bytes,
        )?;
        if let Some(reason) = self.close_reason() {
            return Err(Error::Disconnected(reason));
        }
        let deadline = connection::deadline(Instant::now(), duration)?;
        let request = Request { json: request, fds, oob: false, deadline };
        self.connection.submit(request, ()).map_err(|((), error)| error)?;
        loop {
            let writing = self.pass(None);
            if let Some(reply) = self.route() {
                return reply;
            }
            // A closed connection has answered every request.
            if let Some(reason) = self.close_reason() {
                return Err(Error::Disconnected(reason));
            }
            self.park(writing, None);
        }
    }

    /// One pass over the connection without waiting: expire the deadlines
    /// that are due, read what the socket has, and write what it takes. It
    /// reads no further once the next deadline of the connection has come,
    /// or `until`. Whether a frame is left that the socket did not take.
    fn pass(&mut self, until: Option<Instant>) -> bool {
        let Some(channel) = self.channel.as_mut() else {
            return false;
        };
        // A deadline that passed expires before anything is read or
        // written, so that its call reports its own timeout.
        let now = Instant::now();
        self.connection.handle_timeout(now);
        let due = self.connection.poll_timeout().into_iter().chain(until).min();
        // The input comes before the output. Nothing read the socket
        // between the calls, so it may hold the peer's last events and the
        // end of its input: those are queued, and the closure fails the
        // call before any of it is written.
        for read in 0..READS {
            if self.connection.close_reason().is_some() {
                break;
            }
            // The clock comes before every read after the first, which
            // follows `now`: a peer that sends without pause fills each
            // one, and the caller looks at the time only between passes.
            if read > 0 && due.is_some_and(|due| Instant::now() >= due) {
                break;
            }
            match channel.try_fill() {
                Ok(Some(0)) => self.connection.close(channel.inbound.eof()),
                Ok(Some(_)) => {
                    self.connection.handle_input(&mut channel.inbound);
                }
                Ok(None) => break,
                Err(error) => self.connection.close(error.into()),
            }
        }
        let mut writing = false;
        while let Some(transmit) = self.connection.poll_transmit(now, |()| true)
        {
            match channel.try_send(transmit.bytes, transmit.fds) {
                Ok(Some(n)) => self.connection.advance(n),
                Ok(None) => {
                    writing = true;
                    break;
                }
                Err(error) => {
                    let Channel { socket, inbound } = &mut *channel;
                    self.connection
                        .write_failed(error, inbound, |buf| socket.read(buf));
                }
            }
        }
        if self.connection.close_reason().is_some() {
            self.channel = None;
        }
        writing
    }

    /// Queue the events among the connection's outputs, and return the
    /// outcome of the request in flight if it is among them.
    fn route(&mut self) -> Option<Result<Box<RawValue>>> {
        let mut reply = None;
        while let Some(output) = self.connection.poll_output() {
            match output {
                Output::Reply((), result) => reply = Some(result),
                Output::Event(event)
                    if self.events.len() < self.options.event_capacity =>
                {
                    self.events.push_back(event);
                }
                Output::Event(_) | Output::EventDropped => self.dropped += 1,
            }
        }
        reply
    }

    /// Wait until the socket has input, or takes output while the
    /// connection is `writing`, or until the connection's next deadline or
    /// `until`, whichever comes first.
    fn park(&mut self, writing: bool, until: Option<Instant>) {
        let Some(channel) = self.channel.as_ref() else {
            return;
        };
        let mut interest = PollFlags::IN;
        if writing {
            interest |= PollFlags::OUT;
        }
        let wake =
            self.connection.poll_timeout().into_iter().chain(until).min();
        if let Err(error) = channel.wait(interest, wake) {
            self.connection.close(error.into());
            self.channel = None;
        }
    }
}
