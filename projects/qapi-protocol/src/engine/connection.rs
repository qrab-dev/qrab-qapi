//! The QMP connection after the handshake: admission, request IDs, one
//! frame written at a time, reply routing, events, deadlines and closure.
use crate::{
    ClientOptions, Error, InvalidRequestKind, ProtocolViolation, QmpEvent,
    Result, TimeoutPhase,
    engine::{Inbound, encode, qmp::event},
    wire,
};
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    io,
    os::fd::OwnedFd,
    sync::Arc,
    time::{Duration, Instant},
};

/// QEMU recommends at most eight unanswered in-band commands so it continues
/// reading OOB requests. See the vendored docs/interop/qmp-spec.rst.
pub const QMP_QUEUE_CAPACITY: usize = 8;
pub(crate) const OOB_CAPACITY: usize = 8;
/// Linux's SCM_MAX_FD: `sendmsg` refuses more descriptors in one message.
pub(crate) const MAX_FDS: usize = 253;
/// The most reads after a failed write, so that a peer that takes no more
/// input but sends without pause cannot keep the connection from closing.
/// They hold far more than a socket buffer of the default size.
const LAST_READS: usize = 64;

/// A request for the connection: the command object without its ID, the
/// descriptors to send with its first bytes, whether it is out of band,
/// and its deadline.
pub(crate) struct Request {
    pub json: Value,
    pub fds: Vec<OwnedFd>,
    pub oob: bool,
    pub deadline: Instant,
}

/// What the client routes after an input. `W` is the client's waiter, such
/// as the sender of a reply channel.
pub(crate) enum Output<W> {
    /// The outcome of the request that `W` waits for.
    Reply(W, Result<Box<RawValue>>),
    Event(QmpEvent),
    /// An event dropped unparsed, as larger than the event limit.
    EventDropped,
}

/// The bytes to write next. The descriptors go with the first of them, in
/// one `sendmsg`, and are empty once a byte of the frame has left.
pub(crate) struct Transmit<'a> {
    pub bytes: &'a [u8],
    pub fds: &'a [OwnedFd],
}

struct Queued<W> {
    json: Value,
    fds: Vec<OwnedFd>,
    oob: bool,
    deadline: Instant,
    waiter: W,
}

/// The queue's length at which it first drops the requests whose waiter is
/// gone, before they come up.
const SWEEP_FLOOR: usize = 32;

/// The requests waiting for a slot, each class (in-band, OOB) in submit
/// order, and their deadlines, earliest first: taking the next request or
/// the earliest deadline costs O(log n) in the queue's length, and
/// expiring a request O(log n), not a pass over the queue.
struct Queue<W> {
    next: u64,
    classes: [BTreeMap<u64, Queued<W>>; 2],
    deadlines: BTreeSet<(Instant, u64)>,
    // The length at which `sweep` next passes over the queue: twice the
    // shortest since the last pass, and SWEEP_FLOOR at least.
    sweep_at: usize,
}

impl<W> Queue<W> {
    fn new() -> Self {
        Self {
            next: 0,
            classes: [BTreeMap::new(), BTreeMap::new()],
            deadlines: BTreeSet::new(),
            sweep_at: SWEEP_FLOOR,
        }
    }

    fn len(&self) -> usize {
        self.classes[0].len() + self.classes[1].len()
    }

    /// Drop the requests whose waiter is gone, with their descriptors, once
    /// the queue reaches twice the shortest it has been since the last
    /// sweep, and [`SWEEP_FLOOR`] at least. While no slot frees, as when the
    /// peer stops answering, nothing comes up to be dropped; this bounds
    /// what such requests hold to that length, at O(1) per request, since
    /// the queue doubles between two sweeps.
    fn sweep(&mut self, live: &mut impl FnMut(&W) -> bool) {
        if self.len() < self.sweep_at {
            return;
        }
        let deadlines = &mut self.deadlines;
        for class in &mut self.classes {
            class.retain(|sequence, request| {
                let keep = live(&request.waiter);
                if !keep {
                    deadlines.remove(&(request.deadline, *sequence));
                }
                keep
            });
        }
        self.sweep_at = (2 * self.len()).max(SWEEP_FLOOR);
    }

    fn push(&mut self, request: Queued<W>) {
        let sequence = self.next;
        self.next += 1;
        self.deadlines.insert((request.deadline, sequence));
        self.classes[usize::from(request.oob)].insert(sequence, request);
    }

    fn has(&self, oob: bool) -> bool {
        !self.classes[usize::from(oob)].is_empty()
    }

    /// The first request of a class.
    fn pop(&mut self, oob: bool) -> Option<Queued<W>> {
        let (sequence, request) = self.classes[usize::from(oob)].pop_first()?;
        self.deadlines.remove(&(request.deadline, sequence));
        self.shrunk();
        Some(request)
    }

    /// Keep `sweep_at` at twice the shortest length since the last sweep.
    fn shrunk(&mut self) {
        self.sweep_at = self.sweep_at.min((2 * self.len()).max(SWEEP_FLOOR));
    }

    fn earliest(&self) -> Option<Instant> {
        self.deadlines.first().map(|(deadline, _)| *deadline)
    }

    /// The requests whose deadline `now` reached, in submit order.
    fn expire(&mut self, now: Instant) -> Vec<Queued<W>> {
        let mut expired = Vec::new();
        while let Some(&(deadline, sequence)) = self.deadlines.first()
            && deadline <= now
        {
            self.deadlines.pop_first();
            let request = self.classes[0]
                .remove(&sequence)
                .or_else(|| self.classes[1].remove(&sequence))
                .expect("a queued deadline has its request");
            expired.push((sequence, request));
        }
        self.shrunk();
        // The deadlines are in time order, which a request with a shorter
        // timeout than an earlier one breaks; the callers see submit order.
        expired.sort_unstable_by_key(|(sequence, _)| *sequence);
        expired.into_iter().map(|(_, request)| request).collect()
    }

    /// Every request, in submit order.
    fn drain(&mut self) -> Vec<Queued<W>> {
        self.deadlines.clear();
        self.sweep_at = SWEEP_FLOOR;
        let [in_band, oob] = &mut self.classes;
        let mut all: Vec<_> = std::mem::take(in_band)
            .into_iter()
            .chain(std::mem::take(oob))
            .collect();
        all.sort_unstable_by_key(|(sequence, _)| *sequence);
        all.into_iter().map(|(_, request)| request).collect()
    }
}

struct Pending<W> {
    deadline: Instant,
    oob: bool,
    waiter: W,
}

struct Writing {
    id: u64,
    bytes: Vec<u8>,
    offset: usize,
    fds: Vec<OwnedFd>,
}

/// The QMP connection that a finished handshake leaves.
///
/// The client [`submit`](Self::submit)s requests, writes what
/// [`poll_transmit`](Self::poll_transmit) gives it and records each write
/// with [`advance`](Self::advance), or with
/// [`write_failed`](Self::write_failed), passes what it reads to
/// [`handle_input`](Self::handle_input), wakes at
/// [`poll_timeout`](Self::poll_timeout) to call
/// [`handle_timeout`](Self::handle_timeout), and routes
/// [`poll_output`](Self::poll_output). Time comes from the client, so a
/// runtime's own clock drives the deadlines. Run the expiry first when it
/// is due, so that a call whose deadline passed reports its timeout, not
/// the closure it caused.
///
/// The rules:
///
/// - At most [`QMP_QUEUE_CAPACITY`] in-band and as many OOB requests are
///   dispatched at a time. A dispatched request keeps its slot until its
///   reply or its deadline, also when its caller stopped waiting, since the
///   peer may still run it.
/// - OOB requests go before queued in-band ones, since OOB exists to
///   overtake a busy in-band queue; each class goes in submit order, each
///   request as soon as its class has a slot. A queued request whose waiter
///   is gone is dropped when it comes up, or earlier when the queue grows.
/// - IDs count from 1; the handshake used 0. Other IDs, and IDs that are no
///   number, are not this client's and are ignored.
/// - A queued request whose deadline passes fails with
///   [`TimeoutPhase::BeforeDispatch`] and the connection stays. A dispatched
///   one fails with [`TimeoutPhase::AfterDispatch`] and closes the
///   connection, since its outcome and the peer's queue are then unknown;
///   every other waiter gets [`Error::Disconnected`] holding that timeout.
/// - A reply that arrives before its request is fully written, an error
///   reply without an ID (a parser error), a response without an ID, an
///   invalid event or a malformed reply close the connection.
pub(crate) struct QmpConnection<W> {
    limit: usize,
    event_limit: usize,
    oob: bool,
    last_id: u64,
    queued: Queue<W>,
    pending: HashMap<u64, Pending<W>>,
    // Dispatched requests per class, in-band then OOB.
    in_flight: [usize; 2],
    writing: Option<Writing>,
    outputs: VecDeque<Output<W>>,
    closed: Option<Arc<Error>>,
}

impl<W> QmpConnection<W> {
    /// The connection of a handshake that negotiated `oob`, with the events
    /// that the handshake kept as its first outputs.
    pub fn new(
        options: &ClientOptions,
        oob: bool,
        events: Vec<QmpEvent>,
    ) -> Self {
        Self {
            limit: options.max_message_bytes,
            event_limit: options.max_event_bytes,
            oob,
            last_id: 0,
            queued: Queue::new(),
            pending: HashMap::new(),
            in_flight: [0, 0],
            writing: None,
            outputs: events.into_iter().map(Output::Event).collect(),
            closed: None,
        }
    }

    /// Queue a request. It is refused, with its waiter back, when it cannot
    /// be sent: too large, OOB without the peer's consent, with too many
    /// descriptors, or on a closed connection.
    pub fn submit(
        &mut self,
        request: Request,
        waiter: W,
    ) -> std::result::Result<(), (W, Error)> {
        if let Err(error) = check(
            &request.json,
            request.fds.len(),
            request.oob,
            self.oob,
            self.limit,
        ) {
            return Err((waiter, error));
        }
        if let Some(reason) = &self.closed {
            return Err((waiter, Error::Disconnected(reason.clone())));
        }
        self.queued.push(Queued {
            json: request.json,
            fds: request.fds,
            oob: request.oob,
            deadline: request.deadline,
            waiter,
        });
        Ok(())
    }

    /// The bytes to write next, starting the next request that can go when
    /// no frame is being written. `live` says whether a waiter still waits;
    /// queued requests of those that do not are dropped.
    pub fn poll_transmit(
        &mut self,
        now: Instant,
        mut live: impl FnMut(&W) -> bool,
    ) -> Option<Transmit<'_>> {
        self.handle_timeout(now);
        if self.closed.is_some() {
            return None;
        }
        self.queued.sweep(&mut live);
        if self.writing.is_none() {
            self.start_next(&mut live);
        }
        self.writing.as_ref().map(|frame| Transmit {
            bytes: &frame.bytes[frame.offset..],
            fds: &frame.fds,
        })
    }

    fn start_next(&mut self, live: &mut impl FnMut(&W) -> bool) {
        while let Some(oob) = self.next_class() {
            let Queued { mut json, fds, oob, deadline, waiter } =
                self.queued.pop(oob).expect("the class has a queued request");
            // A request whose waiter is gone is dropped when it comes up.
            if !live(&waiter) {
                continue;
            }
            let Some(id) = self.last_id.checked_add(1) else {
                let reason =
                    Arc::new(Error::Protocol(ProtocolViolation::IdsExhausted));
                self.outputs.push_back(Output::Reply(
                    waiter,
                    Err(Error::Disconnected(reason.clone())),
                ));
                self.fail(reason);
                return;
            };
            self.last_id = id;
            json["id"] = json!(id);
            let bytes = match encode(&json, self.limit) {
                Ok(bytes) => bytes,
                Err(error) => {
                    self.outputs.push_back(Output::Reply(waiter, Err(error)));
                    continue;
                }
            };
            self.pending.insert(id, Pending { deadline, oob, waiter });
            self.in_flight[usize::from(oob)] += 1;
            self.writing = Some(Writing { id, bytes, offset: 0, fds });
            return;
        }
    }

    /// The class to dispatch from next: OOB while it has a slot and a queued
    /// request, else in-band while it has.
    fn next_class(&self) -> Option<bool> {
        [true, false].into_iter().find(|&oob| {
            self.in_flight[usize::from(oob)] < capacity(oob)
                && self.queued.has(oob)
        })
    }

    /// Record that `written` bytes of the last transmit left. The
    /// descriptors went with the first of them and are closed here; the
    /// peer holds its own copies.
    pub fn advance(&mut self, written: usize) {
        let Some(frame) = self.writing.as_mut() else {
            return;
        };
        if written > 0 {
            frame.fds.clear();
        }
        frame.offset += written;
        debug_assert!(frame.offset <= frame.bytes.len());
        if frame.offset >= frame.bytes.len() {
            self.writing = None;
        }
    }

    /// Handle every whole message among the bytes read so far, and say
    /// whether there was any. One that is too large closes the connection,
    /// as one that breaks the protocol does.
    pub fn handle_input(&mut self, inbound: &mut Inbound) -> bool {
        let mut any = false;
        while self.closed.is_none() {
            match inbound.frame(self.limit) {
                Ok(Some(frame)) => self.handle_frame(&frame),
                Ok(None) => break,
                Err(error) => self.close(error),
            }
            any = true;
        }
        any
    }

    /// Handle one message from the peer. A message that breaks the
    /// protocol closes the connection with that error.
    fn handle_frame(&mut self, bytes: &[u8]) {
        if self.closed.is_some() {
            return;
        }
        if let Err(error) = self.frame(bytes) {
            self.fail(Arc::new(error));
        }
    }

    fn frame(&mut self, bytes: &[u8]) -> Result<()> {
        let envelope = wire::envelope(bytes)?;
        if envelope.event.is_some() {
            let output = event(bytes, &envelope, self.event_limit)?
                .map_or(Output::EventDropped, Output::Event);
            self.outputs.push_back(output);
            return Ok(());
        }
        if envelope.id.is_none() {
            // QEMU may report a parser error before reading a request ID. It
            // cannot be correlated, so close and retain its cause.
            return match wire::response(&envelope) {
                Err(error @ Error::Remote(_)) => Err(error),
                _ => Err(Error::Protocol(ProtocolViolation::MissingResponseId)),
            };
        }
        let Some(id) = envelope.numeric_id() else {
            return Ok(());
        };
        if !self.pending.contains_key(&id) {
            return Ok(());
        }
        if self.writing.as_ref().is_some_and(|frame| frame.id == id) {
            return Err(Error::Protocol(ProtocolViolation::EarlyResponse));
        }
        // Only the payload is kept, as raw JSON for the caller to decode.
        let response = wire::response(&envelope).map(RawValue::to_owned);
        if !matches!(response, Ok(_) | Err(Error::Remote(_))) {
            return response.map(drop);
        }
        let request = self.pending.remove(&id).expect("the ID is pending");
        self.in_flight[usize::from(request.oob)] -= 1;
        self.outputs.push_back(Output::Reply(request.waiter, response));
        Ok(())
    }

    /// The earliest deadline of a queued or dispatched request.
    pub fn poll_timeout(&self) -> Option<Instant> {
        let dispatched = self.pending.values().map(|request| request.deadline);
        self.queued.earliest().into_iter().chain(dispatched).min()
    }

    /// Expire the deadlines that `now` reached, and say whether there was
    /// any: queued requests fail before dispatch and the connection stays;
    /// dispatched ones fail after it and close the connection.
    pub fn handle_timeout(&mut self, now: Instant) -> bool {
        if self.closed.is_some() {
            return false;
        }
        let queued = self.queued.expire(now);
        let any = !queued.is_empty();
        for request in queued {
            self.outputs.push_back(Output::Reply(
                request.waiter,
                Err(Error::Timeout { phase: TimeoutPhase::BeforeDispatch }),
            ));
        }
        let mut expired: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, request)| request.deadline <= now)
            .map(|(id, _)| *id)
            .collect();
        if expired.is_empty() {
            return any;
        }
        expired.sort_unstable();
        for id in expired {
            let request = self.pending.remove(&id).expect("the ID is pending");
            self.outputs.push_back(Output::Reply(
                request.waiter,
                Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch }),
            ));
        }
        self.fail(Arc::new(Error::Timeout {
            phase: TimeoutPhase::AfterDispatch,
        }));
        true
    }

    /// Close the connection: an I/O failure, the end of the input or a local
    /// shutdown. Every waiter fails with [`Error::Disconnected`] holding
    /// `reason`.
    pub fn close(&mut self, reason: Error) {
        self.fail(Arc::new(reason));
    }

    /// Close the connection because a write failed with `error`, but first
    /// handle what has arrived: a peer that hung up, which fails the write,
    /// may have answered and sent its last events before that. The reason is
    /// then how the input ends, as when a read finds the hangup, and `error`
    /// if the input goes on. `read` reads from the socket without waiting.
    pub fn write_failed(
        &mut self,
        error: io::Error,
        inbound: &mut Inbound,
        mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
    ) {
        let mut reason = error.into();
        for _ in 0..LAST_READS {
            match read(inbound.space()) {
                Ok(0) => {
                    reason = inbound.eof();
                    break;
                }
                Ok(n) => inbound.filled(n),
                Err(error) => {
                    if error.kind() != io::ErrorKind::WouldBlock {
                        reason = error.into();
                    }
                    break;
                }
            }
            self.handle_input(inbound);
            // Input that breaks the protocol has closed the connection.
            if self.closed.is_some() {
                return;
            }
        }
        self.close(reason);
    }

    fn fail(&mut self, reason: Arc<Error>) {
        if self.closed.is_some() {
            return;
        }
        let mut pending: Vec<(u64, Pending<W>)> =
            self.pending.drain().collect();
        pending.sort_unstable_by_key(|(id, _)| *id);
        for (_, request) in pending {
            self.outputs.push_back(Output::Reply(
                request.waiter,
                Err(Error::Disconnected(reason.clone())),
            ));
        }
        for request in self.queued.drain() {
            self.outputs.push_back(Output::Reply(
                request.waiter,
                Err(Error::Disconnected(reason.clone())),
            ));
        }
        self.writing = None;
        self.in_flight = [0, 0];
        self.closed = Some(reason);
    }

    pub fn poll_output(&mut self) -> Option<Output<W>> {
        self.outputs.pop_front()
    }

    pub fn close_reason(&self) -> Option<&Arc<Error>> {
        self.closed.as_ref()
    }

    /// Dispatched requests awaiting a reply, whose callers may have stopped
    /// waiting.
    #[cfg(any(feature = "tokio", feature = "async-io", test))]
    pub fn queue_depth(&self) -> usize {
        self.pending.len()
    }
}

/// Whether a request can be sent, as [`QmpConnection::submit`] checks it
/// before queueing it, for a client to check first: its JSON fits `limit`
/// without its ID, it is in-band unless the peer `negotiated` OOB, and its
/// `fds` fit one message.
pub(crate) fn check(
    json: &Value,
    fds: usize,
    oob: bool,
    negotiated: bool,
    limit: usize,
) -> Result<()> {
    encode(json, limit)?;
    if oob && !negotiated {
        return Err(Error::InvalidRequest(
            InvalidRequestKind::OobNotNegotiated,
        ));
    }
    if fds > MAX_FDS {
        return Err(Error::InvalidRequest(InvalidRequestKind::TooManyFds {
            count: fds,
            max: MAX_FDS,
        }));
    }
    Ok(())
}

/// The deadline of a caller's `timeout` for a call or a wait, which starts
/// at `now`.
pub(crate) fn deadline(now: Instant, timeout: Duration) -> Result<Instant> {
    now.checked_add(timeout).ok_or(Error::InvalidRequest(
        InvalidRequestKind::TimeoutTooLarge { timeout },
    ))
}

fn capacity(oob: bool) -> usize {
    if oob { OOB_CAPACITY } else { QMP_QUEUE_CAPACITY }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(oob: bool) -> QmpConnection<u32> {
        QmpConnection::new(&ClientOptions::default(), oob, Vec::new())
    }

    fn request(name: &str, oob: bool, deadline: Instant) -> Request {
        let verb = if oob { "exec-oob" } else { "execute" };
        Request { json: json!({verb: name}), fds: Vec::new(), oob, deadline }
    }

    /// Write every frame that can go now, whole, and return their JSON.
    fn write_all(
        connection: &mut QmpConnection<u32>,
        now: Instant,
    ) -> Vec<Value> {
        let mut frames = Vec::new();
        while let Some(transmit) = connection.poll_transmit(now, |_| true) {
            let bytes = transmit.bytes.to_vec();
            connection.advance(bytes.len());
            let json =
                bytes.strip_suffix(b"\r\n").expect("a CRLF ends a frame");
            frames.push(serde_json::from_slice(json).unwrap());
        }
        frames
    }

    fn outputs(
        connection: &mut QmpConnection<u32>,
    ) -> Vec<(u32, Result<String>)> {
        let mut replies = Vec::new();
        while let Some(output) = connection.poll_output() {
            if let Output::Reply(waiter, result) = output {
                replies.push((waiter, result.map(|raw| raw.get().to_owned())));
            }
        }
        replies
    }

    fn reply(id: u64) -> Vec<u8> {
        format!(r#"{{"return": {{}}, "id": {id}}}"#).into_bytes()
    }

    #[test]
    fn requests_get_ids_from_one_and_replies_route_by_id() {
        let mut connection = connection(false);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        for waiter in 0..3 {
            connection
                .submit(request("query-status", false, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        let frames = write_all(&mut connection, now);
        let ids: Vec<&Value> =
            frames.iter().map(|frame| &frame["id"]).collect();
        assert_eq!(ids, [&json!(1), &json!(2), &json!(3)]);
        assert_eq!(frames[0]["execute"], "query-status");
        assert_eq!(connection.queue_depth(), 3);
        connection.handle_frame(br#"{"return": "third", "id": 3}"#);
        connection.handle_frame(br#"{"return": "not ours", "id": "3"}"#);
        connection.handle_frame(br#"{"return": "unknown", "id": 9}"#);
        connection.handle_frame(br#"{"return": "first", "id": 1}"#);
        let replies = outputs(&mut connection);
        assert_eq!(replies.len(), 2);
        assert!(matches!(&replies[0], (2, Ok(raw)) if raw == r#""third""#));
        assert!(matches!(&replies[1], (0, Ok(raw)) if raw == r#""first""#));
        assert_eq!(connection.queue_depth(), 1);
        assert!(connection.close_reason().is_none());
    }

    /// Fail the second of two writes, and return what the calls and the
    /// event queue get and why the connection closed. `read` stands for the
    /// socket.
    fn after_a_failed_write(
        read: impl FnMut(&mut [u8]) -> io::Result<usize>,
    ) -> (Vec<String>, Arc<Error>) {
        let mut connection = connection(false);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        for waiter in 1..=2 {
            connection
                .submit(request("quit", false, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
            let left = connection.poll_transmit(now, |_| true).unwrap();
            let left = left.bytes.len();
            connection.advance(if waiter == 1 { left } else { 3 });
        }
        let error = io::ErrorKind::BrokenPipe.into();
        connection.write_failed(error, &mut Inbound::new(), read);
        assert!(connection.poll_transmit(now, |_| true).is_none());
        let mut outcomes = Vec::new();
        while let Some(output) = connection.poll_output() {
            outcomes.push(match output {
                Output::Reply(waiter, Ok(raw)) => format!("{waiter}: {raw}"),
                Output::Reply(waiter, Err(Error::Disconnected(_))) => {
                    format!("{waiter}: disconnected")
                }
                Output::Reply(waiter, Err(error)) => {
                    panic!("{waiter}: {error:?}")
                }
                Output::Event(event) => event.event,
                Output::EventDropped => "dropped".to_owned(),
            });
        }
        (outcomes, connection.close_reason().unwrap().clone())
    }

    #[test]
    fn what_arrived_before_a_write_failed_is_handled_before_the_closure() {
        use io::ErrorKind::{BrokenPipe, ConnectionReset, WouldBlock};
        let reply = "{\"return\": {}, \"id\": 1}\r\n";
        let event = "{\"event\": \"SHUTDOWN\", \"data\": {}, \
                     \"timestamp\": {\"seconds\": 1, \"microseconds\": 2}}\r\n";
        let whole = format!("{reply}{event}");
        // An event after what breaks the protocol is no longer handled.
        let broken = format!("{{\"return\": {{}}}}\r\n{event}");
        let truncated = &whole[..whole.len() - 9];
        let answered = ["1: {}", "SHUTDOWN", "2: disconnected"];
        let neither = ["1: disconnected", "2: disconnected"];
        // What the reads return after the input, and why the connection
        // closes: for how the input ends, also when it breaks the protocol,
        // and for the failed write only if the input goes on.
        type Case<'a> = (&'a str, Option<io::ErrorKind>, &'a [&'a str], Error);
        let violation = Error::Protocol;
        let cases: [Case; 6] = [
            (&whole, None, &answered, Error::Closed),
            (&whole, Some(ConnectionReset), &answered, {
                Error::Io(ConnectionReset.into())
            }),
            (&whole, Some(WouldBlock), &answered, Error::Io(BrokenPipe.into())),
            ("", None, &neither, Error::Closed),
            (truncated, None, &["1: {}", "2: disconnected"], {
                violation(ProtocolViolation::Truncated)
            }),
            (&broken, None, &neither, {
                violation(ProtocolViolation::MissingResponseId)
            }),
        ];
        for (input, end, expected, closed_for) in cases {
            // The input comes in reads of any length.
            let mut left = input.as_bytes();
            let (outcomes, reason) = after_a_failed_write(|buf| {
                let n = left.len().min(7);
                if n == 0
                    && let Some(kind) = end
                {
                    return Err(kind.into());
                }
                buf[..n].copy_from_slice(&left[..n]);
                left = &left[n..];
                Ok(n)
            });
            assert_eq!(outcomes, expected, "{input} {end:?}");
            assert_eq!(
                format!("{reason:?}"),
                format!("{closed_for:?}"),
                "{input} {end:?}"
            );
        }
    }

    // A peer can stop taking input and still send.
    #[test]
    fn a_peer_that_sends_without_pause_does_not_hold_a_failed_write() {
        let mut reads = 0;
        let (_, reason) = after_a_failed_write(|buf| {
            reads += 1;
            assert!(reads <= 1000, "the connection does not close");
            buf.fill(b'\n');
            Ok(buf.len())
        });
        assert!(matches!(&*reason, Error::Io(_)), "{reason:?}");
    }

    #[test]
    fn a_frame_is_written_in_parts_and_its_descriptors_go_with_the_first() {
        let mut connection = connection(false);
        let now = Instant::now();
        let (read, write) = rustix::pipe::pipe().unwrap();
        let mut getfd = request("getfd", false, now + Duration::from_secs(5));
        getfd.json["arguments"] = json!({"fdname": "tap0"});
        getfd.fds = vec![read, write];
        connection.submit(getfd, 7).map_err(|(_, error)| error).unwrap();
        let transmit = connection.poll_transmit(now, |_| true).unwrap();
        let whole = transmit.bytes.to_vec();
        assert_eq!(transmit.fds.len(), 2);
        connection.advance(3);
        let transmit = connection.poll_transmit(now, |_| true).unwrap();
        assert_eq!(transmit.bytes, &whole[3..]);
        assert!(
            transmit.fds.is_empty(),
            "the descriptors went with the first bytes"
        );
        let rest = transmit.bytes.len();
        connection.advance(rest);
        assert!(connection.poll_transmit(now, |_| true).is_none());
        assert_eq!(connection.queue_depth(), 1);
    }

    #[test]
    fn eight_in_band_and_eight_oob_requests_are_dispatched_at_a_time() {
        let mut connection = connection(true);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        for waiter in 0..10 {
            let oob = waiter == 9;
            let name = if oob { "migrate-pause" } else { "query-status" };
            connection
                .submit(request(name, oob, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        // The OOB request goes first; the ninth in-band one waits for a slot.
        let frames = write_all(&mut connection, now);
        assert_eq!(frames.len(), 9);
        assert_eq!(frames[0]["exec-oob"], "migrate-pause");
        assert_eq!(frames[0]["id"], 1);
        assert_eq!(connection.queue_depth(), 9);
        connection.handle_frame(&reply(2));
        let frames = write_all(&mut connection, now);
        assert_eq!(frames.len(), 1, "a reply frees one in-band slot");
        assert_eq!(frames[0]["execute"], "query-status");
        assert_eq!(frames[0]["id"], 10);
    }

    #[test]
    fn out_of_band_requests_go_before_queued_in_band_ones() {
        let mut connection = connection(true);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        for (waiter, name, oob) in [
            (0, "query-status", false),
            (1, "stop", false),
            (2, "migrate-pause", true),
            (3, "query-yank", true),
        ] {
            connection
                .submit(request(name, oob, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        let names: Vec<String> = write_all(&mut connection, now)
            .iter()
            .map(|frame| {
                let name =
                    frame["exec-oob"].as_str().or(frame["execute"].as_str());
                name.unwrap().to_owned()
            })
            .collect();
        assert_eq!(
            names,
            ["migrate-pause", "query-yank", "query-status", "stop"]
        );
    }

    #[test]
    fn in_band_requests_go_while_the_oob_slots_are_full() {
        let mut connection = connection(true);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        for waiter in 0..9 {
            connection
                .submit(request("migrate-pause", true, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        connection
            .submit(request("query-status", false, deadline), 9)
            .map_err(|(_, error)| error)
            .unwrap();
        let frames = write_all(&mut connection, now);
        assert_eq!(frames.len(), 9, "the ninth OOB request waits for a slot");
        assert_eq!(frames[8]["execute"], "query-status");
        connection.handle_frame(&reply(1));
        let frames = write_all(&mut connection, now);
        assert_eq!(frames[0]["exec-oob"], "migrate-pause");
        assert_eq!(frames[0]["id"], 10);
    }

    #[test]
    fn a_queued_request_whose_waiter_is_gone_is_dropped() {
        let mut connection = connection(false);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        for waiter in 0..3 {
            connection
                .submit(request("query-status", false, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        let mut ids = Vec::new();
        while let Some(transmit) =
            connection.poll_transmit(now, |waiter| *waiter != 1)
        {
            let bytes = transmit.bytes.to_vec();
            connection.advance(bytes.len());
            ids.push(
                serde_json::from_slice::<Value>(&bytes).unwrap()["id"].clone(),
            );
        }
        assert_eq!(ids, [json!(1), json!(2)], "waiter 1 got no ID");
        assert!(outputs(&mut connection).is_empty(), "and no reply");
        assert_eq!(connection.poll_timeout(), Some(deadline));
    }

    #[test]
    fn a_full_queue_drops_gone_waiters_and_closes_their_descriptors() {
        let mut connection = connection(false);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(30);
        let in_band = fill_in_band_slots(&mut connection, now, deadline);
        // The peer answers nothing, so no queued request comes up.
        abandoned_getfds_are_swept(&mut connection, now, deadline, in_band);
        assert_eq!(connection.queued.len(), 0);
        assert_eq!(connection.poll_timeout(), Some(deadline));
    }

    #[test]
    fn the_sweep_follows_the_queue_down_after_a_burst() {
        let mut connection = connection(false);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(30);
        let in_band = fill_in_band_slots(&mut connection, now, deadline);
        // A burst of 10,000 live requests, swept as it grows, expires
        // before any is dispatched.
        let burst_deadline = now + Duration::from_secs(1);
        for waiter in in_band..in_band + 10_000 {
            connection
                .submit(request("query-status", false, burst_deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
            assert!(connection.poll_transmit(now, |_| true).is_none());
        }
        let later = now + Duration::from_secs(2);
        assert!(connection.poll_transmit(later, |_| true).is_none());
        assert_eq!(connection.queued.len(), 0);
        abandoned_getfds_are_swept(&mut connection, later, deadline, in_band);
    }

    /// Dispatch QMP_QUEUE_CAPACITY live requests, which fill the in-band
    /// slots, and return how many.
    fn fill_in_band_slots(
        connection: &mut QmpConnection<u32>,
        now: Instant,
        deadline: Instant,
    ) -> u32 {
        let in_band = QMP_QUEUE_CAPACITY as u32;
        for waiter in 0..in_band {
            connection
                .submit(request("query-status", false, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        assert_eq!(write_all(connection, now).len(), in_band as usize);
        in_band
    }

    /// Queue SWEEP_FLOOR getfd requests with a socket each, whose callers
    /// stop waiting as ones with a shorter timeout would, and check that
    /// the next transmit closes every socket. The waiters below
    /// `live_below` still wait.
    fn abandoned_getfds_are_swept(
        connection: &mut QmpConnection<u32>,
        now: Instant,
        deadline: Instant,
        live_below: u32,
    ) {
        use std::{io::Read, os::unix::net::UnixStream};
        let first = 1_000_000;
        let mut peers = Vec::new();
        for waiter in first..first + SWEEP_FLOOR as u32 {
            let (ours, peer) = UnixStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            let mut getfd = request("getfd", false, deadline);
            getfd.json["arguments"] = json!({"fdname": format!("fd{waiter}")});
            getfd.fds = vec![OwnedFd::from(ours)];
            connection
                .submit(getfd, waiter)
                .map_err(|(_, error)| error)
                .unwrap();
            peers.push(peer);
        }
        let live = |waiter: &u32| *waiter < live_below;
        assert!(connection.poll_transmit(now, live).is_none());
        for mut peer in peers {
            assert_eq!(peer.read(&mut [0]).unwrap(), 0, "its end was closed");
        }
    }

    #[test]
    fn a_dispatched_request_keeps_its_slot_after_its_waiter_is_gone() {
        let mut connection = connection(false);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        for waiter in 0..9 {
            connection
                .submit(request("query-status", false, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        assert_eq!(write_all(&mut connection, now).len(), 8);
        // Every caller stops waiting: the peer may still run what it read.
        assert!(connection.poll_transmit(now, |_| false).is_none());
        assert_eq!(connection.queue_depth(), 8);
        connection.handle_frame(&reply(4));
        assert!(
            matches!(outputs(&mut connection)[..], [(3, Ok(_))]),
            "the reply goes to its waiter, which the client may then discard"
        );
    }

    #[test]
    fn a_queued_request_that_times_out_leaves_the_connection_up() {
        let mut connection = connection(false);
        let now = Instant::now();
        let soon = now + Duration::from_millis(10);
        let later = now + Duration::from_secs(10);
        for waiter in 0..9 {
            let deadline = if waiter == 8 { soon } else { later };
            connection
                .submit(request("query-status", false, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        assert_eq!(write_all(&mut connection, now).len(), 8);
        assert_eq!(connection.poll_timeout(), Some(soon));
        connection.handle_timeout(soon);
        assert!(matches!(
            outputs(&mut connection)[..],
            [(8, Err(Error::Timeout { phase: TimeoutPhase::BeforeDispatch }))]
        ));
        assert!(connection.close_reason().is_none());
        assert_eq!(connection.poll_timeout(), Some(later));
    }

    #[test]
    fn a_deadline_inside_a_long_queue_expires_alone_and_the_rest_keep_order() {
        let mut connection = connection(false);
        let now = Instant::now();
        let soon = now + Duration::from_millis(10);
        let later = now + Duration::from_secs(10);
        for waiter in 0..1000 {
            let deadline = if waiter == 500 { soon } else { later };
            connection
                .submit(request("query-status", false, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        assert_eq!(write_all(&mut connection, now).len(), 8);
        assert_eq!(connection.poll_timeout(), Some(soon));
        connection.handle_timeout(soon);
        assert!(matches!(
            outputs(&mut connection)[..],
            [(
                500,
                Err(Error::Timeout { phase: TimeoutPhase::BeforeDispatch })
            )]
        ));
        assert_eq!(connection.poll_timeout(), Some(later));
        // Answer every request as it goes: the others follow in submit order.
        let mut answered = Vec::new();
        let mut id = 0;
        loop {
            for _ in write_all(&mut connection, soon) {}
            if connection.queue_depth() == 0 {
                break;
            }
            id += 1;
            connection.handle_frame(&reply(id));
            answered.extend(
                outputs(&mut connection).into_iter().map(|(waiter, _)| waiter),
            );
        }
        let expected: Vec<u32> =
            (0..1000).filter(|&waiter| waiter != 500).collect();
        assert_eq!(answered, expected);
        assert!(connection.close_reason().is_none());
    }

    #[test]
    fn a_dispatched_request_that_times_out_closes_the_connection() {
        let mut connection = connection(false);
        let now = Instant::now();
        let soon = now + Duration::from_millis(10);
        let later = now + Duration::from_secs(10);
        for (waiter, deadline) in [(0, later), (1, soon), (2, later)] {
            connection
                .submit(request("query-status", false, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        assert_eq!(write_all(&mut connection, now).len(), 3);
        connection
            .submit(request("query-status", false, later), 3)
            .map_err(|(_, error)| error)
            .unwrap();
        connection.handle_timeout(soon);
        let replies = outputs(&mut connection);
        assert!(matches!(
            replies[0],
            (1, Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch }))
        ));
        let others: Vec<u32> = replies[1..]
            .iter()
            .map(|(waiter, result)| {
                assert!(matches!(
                    result,
                    Err(Error::Disconnected(reason))
                        if matches!(**reason, Error::Timeout { phase: TimeoutPhase::AfterDispatch })
                ));
                *waiter
            })
            .collect();
        assert_eq!(others, [0, 2, 3], "the dispatched, then the queued");
        assert!(connection.close_reason().is_some());
        assert_eq!(connection.queue_depth(), 0);
    }

    #[test]
    fn nothing_is_dispatched_after_a_dispatched_deadline_passed() {
        let mut connection = connection(false);
        let now = Instant::now();
        let soon = now + Duration::from_millis(10);
        connection
            .submit(request("query-status", false, soon), 0)
            .map_err(|(_, error)| error)
            .unwrap();
        assert_eq!(write_all(&mut connection, now).len(), 1);
        connection
            .submit(
                request("query-status", false, soon + Duration::from_secs(10)),
                1,
            )
            .map_err(|(_, error)| error)
            .unwrap();
        // The client polls to write before its timer fired.
        assert!(connection.poll_transmit(soon, |_| true).is_none());
        assert!(matches!(
            outputs(&mut connection)[..],
            [(0, Err(Error::Timeout { .. })), (1, Err(Error::Disconnected(_)))]
        ));
    }

    #[test]
    fn a_reply_before_its_request_is_written_closes_the_connection() {
        let mut connection = connection(false);
        let now = Instant::now();
        connection
            .submit(
                request("query-status", false, now + Duration::from_secs(5)),
                0,
            )
            .map_err(|(_, error)| error)
            .unwrap();
        connection.poll_transmit(now, |_| true).unwrap();
        connection.advance(1);
        connection.handle_frame(&reply(1));
        assert!(matches!(
            connection.close_reason().map(|reason| &**reason),
            Some(Error::Protocol(ProtocolViolation::EarlyResponse))
        ));
        assert!(matches!(
            outputs(&mut connection)[..],
            [(0, Err(Error::Disconnected(_)))]
        ));
    }

    #[test]
    fn a_response_without_an_id_closes_the_connection() {
        let mut connection = connection(false);
        connection
            .handle_frame(br#"{"error": {"class": "GenericError", "desc": "JSON parse error"}}"#);
        assert!(matches!(
            connection.close_reason().map(|reason| &**reason),
            Some(Error::Remote(error)) if error.desc == "JSON parse error"
        ));
        let mut connection = self::connection(false);
        connection.handle_frame(br#"{"return": {}}"#);
        assert!(matches!(
            connection.close_reason().map(|reason| &**reason),
            Some(Error::Protocol(ProtocolViolation::MissingResponseId))
        ));
    }

    #[test]
    fn an_error_reply_goes_to_its_waiter_and_a_malformed_one_closes() {
        let mut connection = connection(false);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        for waiter in 0..2 {
            connection
                .submit(request("query-status", false, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        write_all(&mut connection, now);
        connection.handle_frame(
            br#"{"error": {"class": "GenericError", "desc": "no"}, "id": 1}"#,
        );
        assert!(matches!(
            &outputs(&mut connection)[..],
            [(0, Err(Error::Remote(error)))] if error.class == "GenericError"
        ));
        assert!(connection.close_reason().is_none());
        connection.handle_frame(
            br#"{"return": 1, "error": {"class": "GenericError", "desc": "no"}, "id": 2}"#,
        );
        assert!(matches!(
            connection.close_reason().map(|reason| &**reason),
            Some(Error::Protocol(ProtocolViolation::ResponseShape))
        ));
        let mut connection = self::connection(false);
        connection.handle_frame(b"{\"return\":");
        assert!(matches!(
            connection.close_reason().map(|reason| &**reason),
            Some(Error::Malformed(_))
        ));
    }

    #[test]
    fn events_are_outputs_after_those_of_the_handshake() {
        let options = ClientOptions::default().with_max_event_bytes(80);
        let stop: QmpEvent = serde_json::from_str(
            r#"{"event": "STOP", "timestamp": {"seconds": 1, "microseconds": 2}}"#,
        )
        .unwrap();
        let mut connection: QmpConnection<u32> =
            QmpConnection::new(&options, false, vec![stop]);
        connection.handle_frame(
            br#"{"event": "RESUME", "timestamp": {"seconds": 3, "microseconds": 4}}"#,
        );
        let large = format!(
            r#"{{"event": "BLOB", "data": {{"x": "{}"}}, "timestamp": {{"seconds": 1, "microseconds": 2}}}}"#,
            "y".repeat(80)
        );
        connection.handle_frame(large.as_bytes());
        let mut events = Vec::new();
        while let Some(output) = connection.poll_output() {
            events.push(match output {
                Output::Event(event) => Some(event.event),
                Output::EventDropped => None,
                Output::Reply(..) => panic!("no request was sent"),
            });
        }
        assert_eq!(events, [Some("STOP".into()), Some("RESUME".into()), None]);
        connection.handle_frame(
            br#"{"event": "STOP", "id": 1, "timestamp": {"seconds": 1, "microseconds": 2}}"#,
        );
        assert!(matches!(
            connection.close_reason().map(|reason| &**reason),
            Some(Error::Protocol(ProtocolViolation::EventWithResponseFields))
        ));
    }

    #[test]
    fn requests_that_cannot_be_sent_are_refused_with_their_waiter() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let options = ClientOptions::default().with_max_message_bytes(64);
        let mut connection: QmpConnection<u32> =
            QmpConnection::new(&options, false, Vec::new());
        let mut large = request("query-status", false, deadline);
        large.json["arguments"] = json!({"padding": "x".repeat(64)});
        assert!(matches!(
            connection.submit(large, 1),
            Err((
                1,
                Error::InvalidRequest(
                    InvalidRequestKind::RequestTooLarge { .. }
                )
            ))
        ));
        assert!(matches!(
            connection.submit(request("migrate-pause", true, deadline), 2),
            Err((
                2,
                Error::InvalidRequest(InvalidRequestKind::OobNotNegotiated)
            ))
        ));
        let mut many = request("add-fd", false, deadline);
        many.fds = (0..=MAX_FDS)
            .map(|_| std::fs::File::open("/dev/null").unwrap().into())
            .collect();
        assert!(matches!(
            connection.submit(many, 3),
            Err((
                3,
                Error::InvalidRequest(InvalidRequestKind::TooManyFds {
                    count: 254,
                    max: 253
                })
            ))
        ));
        connection.close(Error::Closed);
        assert!(matches!(
            connection.submit(request("query-status", false, deadline), 4),
            Err((4, Error::Disconnected(reason))) if matches!(*reason, Error::Closed)
        ));
    }

    #[test]
    fn a_request_too_large_with_its_id_fails_alone() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        let mut tight = request("query-status", false, deadline);
        tight.json["arguments"] = json!({"padding": ""});
        let size = serde_json::to_vec(&tight.json).unwrap().len();
        let options = ClientOptions::default().with_max_message_bytes(size);
        let mut connection: QmpConnection<u32> =
            QmpConnection::new(&options, false, Vec::new());
        connection.submit(tight, 0).map_err(|(_, error)| error).unwrap();
        connection
            .submit(request("stop", false, deadline), 1)
            .map_err(|(_, error)| error)
            .unwrap();
        let frames = write_all(&mut connection, now);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["id"], 2, "the refused request used ID 1");
        assert!(matches!(
            outputs(&mut connection)[..],
            [(
                0,
                Err(Error::InvalidRequest(
                    InvalidRequestKind::RequestTooLarge { .. }
                ))
            )]
        ));
        assert!(connection.close_reason().is_none());
    }

    #[test]
    fn running_out_of_ids_closes_the_connection() {
        let mut connection = connection(false);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        connection.last_id = u64::MAX - 1;
        for waiter in 0..2 {
            connection
                .submit(request("query-status", false, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        let frames = write_all(&mut connection, now);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["id"], u64::MAX);
        let replies = outputs(&mut connection);
        assert_eq!(replies.len(), 2);
        assert!(replies.iter().all(|(_, result)| matches!(
            result,
            Err(Error::Disconnected(reason))
                if matches!(**reason, Error::Protocol(ProtocolViolation::IdsExhausted))
        )));
        assert!(matches!(
            connection.close_reason().map(|reason| &**reason),
            Some(Error::Protocol(ProtocolViolation::IdsExhausted))
        ));
    }

    #[test]
    fn closing_fails_every_waiter_with_the_reason() {
        let mut connection = connection(false);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        for waiter in 0..10 {
            connection
                .submit(request("query-status", false, deadline), waiter)
                .map_err(|(_, error)| error)
                .unwrap();
        }
        write_all(&mut connection, now);
        connection.close(Error::Closed);
        let replies = outputs(&mut connection);
        assert_eq!(replies.len(), 10);
        assert!(replies.iter().all(|(_, result)| matches!(
            result,
            Err(Error::Disconnected(reason)) if matches!(**reason, Error::Closed)
        )));
        assert_eq!(connection.queue_depth(), 0);
        assert!(connection.poll_transmit(now, |_| true).is_none());
        assert!(connection.poll_timeout().is_none());
        // Messages after the closure change nothing.
        connection.handle_frame(&reply(1));
        assert!(connection.poll_output().is_none());
    }

    #[test]
    fn the_timeout_is_the_earliest_deadline_queued_or_dispatched() {
        let mut connection = connection(false);
        let now = Instant::now();
        assert!(connection.poll_timeout().is_none());
        let dispatched = now + Duration::from_secs(3);
        connection
            .submit(request("query-status", false, dispatched), 0)
            .map_err(|(_, error)| error)
            .unwrap();
        write_all(&mut connection, now);
        assert_eq!(connection.poll_timeout(), Some(dispatched));
        let queued = now + Duration::from_secs(1);
        connection
            .submit(request("query-status", false, queued), 1)
            .map_err(|(_, error)| error)
            .unwrap();
        assert_eq!(connection.poll_timeout(), Some(queued));
    }
}
