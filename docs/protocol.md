# Protocol clients

`qapi-protocol` targets the protocol of the QEMU baseline
([codegen.md](codegen.md#inputs)). It provides
Unix-socket clients for three kinds of caller ([Runtimes](#runtimes)): async
on Tokio, behind the default `tokio` feature, async on async-io for smol and
async-std, and blocking with no runtime. It also provides
bounded mock sessions, without depending on systemd, Kubernetes or guest
hardware. Each connection speaks
its own peer's release, older ones included, as their schemas describe them
(see [Types and errors](#types-and-errors)). The tests cover older releases
through their schemas and the mock sessions; the opt-in live tests run against
the binaries you give them ([testing.md](testing.md)).

## Runtimes

The clients come in three kinds, each behind a feature, and the features
add up:

| Feature | Clients | Socket, clock and timers | The QMP connection's I/O |
| --- | --- | --- | --- |
| `tokio`, the default | `Qmp` and `qga::Qga` | Tokio's | a driver task that the constructors spawn on Tokio |
| `async-io` | the same `Qmp` and `qga::Qga`, from `async_io::connect` and `async_io::connect_qga` | [async-io](https://docs.rs/async-io)'s, which smol and async-std run on | a driver future that the caller spawns on its executor |
| `blocking` | `blocking::Qmp` and `blocking::Qga` | the standard library's socket and clock, and `poll` | none: each call does its I/O on the calling thread |

The three share one implementation of the protocol's rules: an engine
without I/O holds the handshakes, admission, request IDs, routing, events
and deadlines, and each kind of client only moves its bytes and reads its
clock.

The async `Qmp`, `Qga`, `QmpEvents` and `QmpDriver` are the same types on
Tokio and on async-io, so code that takes a `&Qmp` does not depend on the
runtime that drives it. `Qmp::handshake(socket, options)` and
`Qga::handshake(socket, options)` take a connected socket of either, which
the sealed `Socket` trait names: `tokio::net::UnixStream`, or
`async_io::Async<std::os::unix::net::UnixStream>`. A build with `async-io`
and without `tokio` uses only Tokio's channels (`tokio::sync`), which work
on any executor, and a build with `blocking` alone does not depend on
Tokio.

async-io's reactor runs on a thread of its own when no executor drives it,
so its clients also work under an executor that is not built on async-io,
Tokio's included, at the cost of that thread's wake-ups.

With the `stream` feature, `QmpEvents` is also a `futures_core::Stream`,
which ends as `recv` does.

The sections below describe the async clients;
[Blocking clients](#blocking-clients) says what differs for the blocking
ones.

## Connecting and configuration

`Qmp::new(path)` returns a QMP client and its event receiver, `QmpEvents`.
`Qga::new(path)` returns a sequential guest-agent client.
`from_stream(stream)` takes an already-connected Unix socket instead, and the
`*_with_options` constructors take `ClientOptions`. Options set connect,
handshake and command timeouts, maximum JSON message size, the QMP event
buffer capacity, and whether the client learns the peer's commands while
connecting (`probe_commands`, see [The peer's commands](#the-peers-commands)).
`ClientOptions` is `#[non_exhaustive]`: start from
`ClientOptions::default()` and set its fields, or chain its `with_*` methods.
On Linux, a `path` that begins with a NUL byte names a socket in the abstract
namespace, where QEMU listens with `abstract=on`.

Defaults are 5 seconds for connect, 10 seconds for the complete handshake,
30 seconds for commands, 128 buffered events with a 1 MiB per-event bound,
8 MiB per JSON message, and learning the peer's commands. JSON size excludes
the final line terminator. Both compact and pretty-printed QMP objects are
accepted, with LF or CRLF termination. Invalid UTF-8, malformed envelopes, truncated EOF and oversized
frames close the connection; the client never drains an endless oversized
frame waiting for a newline.

A connect waits for a listener whose backlog is full, for the connect
timeout at most, and then fails with `TimeoutPhase::Connect`. QEMU's monitor
listens with a backlog of one and serves one client at a time, so its
backlog is full while others already wait for it. The connect completes once
there is room, and the handshake timeout then covers the wait for the
monitor's greeting.

Every deadline also holds against a peer that sends without pause, which
keeps each read of its client ready, so that the client never has to wait. A
client looks at its clock again after a bounded amount of input, and an
async one returns to its executor then: neither its own timeout nor the
executor's other tasks wait for the peer to stop. A guest agent is not
trusted, so its socket is where this matters most.

The client never parses a message's envelope into a `serde_json::Value` tree,
which can take many times its JSON's size in memory: it reads the envelope as
borrowed raw JSON and gives the payload's bytes to the return type to decode.
Plain structs, enums and lists decode straight from those bytes. Unions and
structs with flattened bases buffer the members that they, their bases or their
branches name as a `Value` while they decode, as in the replies of
`query-qmp-schema` and `query-cpus-fast`, and skip any other member unread.
Alternates and members whose type changed between releases buffer their own
value; the message size limit bounds them.
The raw calls decode into the type the caller names, which may be a `Value`.

QMP validates the typed greeting and sends a correlated `qmp_capabilities`
request. It enables OOB only if advertised. A missing, malformed or incorrectly
correlated capabilities acknowledgement fails the handshake. Events arriving
during negotiation are queued for the client within the configured buffer:
the first `event_capacity` of them are kept, and the others are dropped and
counted by `dropped_events()`. `greeting()`
exposes the peer's version, package string and advertised capabilities.

## The peer's commands

A release number does not say everything a peer can run: a QEMU built
without a feature lacks its commands (the schema's build conditions), a
distribution may carry another release's changes, and a guest agent's
administrator can disable commands (`--block-rpcs`, `--allow-rpcs`). So each
connection asks once, while connecting. A QMP client sends one
`query-commands` after `qmp_capabilities`, never `query-qmp-schema`: a single
round trip whose reply names QEMU's commands in a few kilobytes, also before
the machine exists (`--preconfig`). A guest agent's commands, enabled and
disabled, come with the `guest-info` reply that the handshake reads for its
version, at no extra cost. A reply with another ID than the request's fails
the handshake with `ProtocolViolation::CommandsReplyId`.

Every call checks the list before anything is sent. A typed call is refused
first for its release (`Unavailability::Release`), then for the
list: `Unavailability::NotOffered` for a command the peer did not name, or
`Unavailability::Disabled` for one a guest agent lists as disabled, both as
`Error::Unavailable` with the command, the peer's version and the reason. A
raw call checks its name against the list. The list only refuses: a typed
command that the peer's release lacks stays refused even if the peer lists
it, since its arguments are encoded for that release; send a backported
command with `execute_raw`. The checks are set lookups and leave the
connection usable.

`commands()` returns the list as `PeerCommands`. `supports::<C>()` says
whether the peer can run the typed command `C`, and
`require(&[Required::of::<A>(), Required::of::<B>()])` checks several at once,
typically right after connecting, and fails with `Error::MissingCommands`
listing every command the peer cannot run with its reason.

A QEMU that answers `query-commands` with an error leaves `commands()` at
`None`: the client keeps the checks against the release alone, as it does for
a guest agent whose `guest-info` lists no commands, or a list that does not
name `guest-info` itself. `ClientOptions::probe_commands` set to false (or
`with_probe_commands(false)`) skips the query and saves its round trip.

## QMP requests and lifecycle

The connection's driver owns the socket and routing table: `from_stream` and
the connecting constructors spawn it on tokio, and `Qmp::handshake` and
`async_io::connect` return it
as a `QmpDriver` future for code that runs it itself, such as on a `LocalSet`,
on another executor or next to its own work. Until the driver runs, no request is sent and no
deadline expires. Reads and partial writes progress independently, so a large
upload cannot prevent reading an earlier reply. Request IDs belong to the
connection. Typed calls use `qapi::commands` and decode the reply into
`QapiCommand::Returns` in the peer's version scope, which selects the return
type of the peer's release for a command whose return type changed.
`execute_raw(name, args)` runs a command by name with a JSON object of
arguments (`{}` for none) and decodes the reply into the caller's type in the
peer's version scope, as the guest agent's `execute_raw` does;
`execute_raw_oob` sends it as `exec-oob`. The client builds the envelope and
owns its ID, so the name and the arguments are all a caller can get wrong: an
empty name or arguments that are not an object fail before any socket I/O.
Unknown response IDs of any JSON type are dropped as required by QMP. An
ID-less server parser error closes the connection while preserving its error
class and description.

`execute_raw_with_fds` (and its `getfd(name, fd)` shorthand) attaches file
descriptors to an in-band command as SCM_RIGHTS, the way QEMU's `getfd` and
`add-fd` read them: the driver sends them with the frame's first bytes in one
`sendmsg`, then the rest with ordinary writes. One message carries at most 253
descriptors (Linux's `SCM_MAX_FD`); a request with more is refused before
anything is sent. The descriptors are moved in and closed once sent, or when
the request is refused or expires.

Admission is bounded to eight unanswered in-band commands
(`QMP_QUEUE_CAPACITY`), following QEMU's recommendation for keeping OOB
responsive. A separate eight-command bound limits OOB requests. Requests that
wait for a slot queue in the driver, out-of-band ones before in-band ones.
Slots belong to dispatched requests, not their callers: cancelling a future
cannot free a slot while QEMU may still be executing it. Requests cancelled
while still queued are skipped. `queue_depth()` counts dispatched requests,
including OOB and requests whose callers were cancelled.

Command deadlines cover admission, queued writes and waiting for a reply. They
can be configured per connection, or per call: each call has a `_with_timeout`
form (`execute_with_timeout`, `execute_oob_with_timeout`,
`execute_raw_with_timeout`, `execute_raw_oob_with_timeout`) and
`execute_raw_with_fds_and_timeout` that of `execute_raw_with_fds`. A deadline that elapses before the request is
dispatched fails with `TimeoutPhase::BeforeDispatch` and leaves the connection
healthy. If a dispatched command expires, the call fails with
`TimeoutPhase::AfterDispatch` and the connection closes, because the remote
outcome and queue occupancy are unknown. The call whose deadline elapsed
always gets that timeout, never the disconnect it caused; pending callers
still within their deadlines get `Error::Disconnected` holding it. No
automatic retry occurs: cancellation, timeout or disconnect never proves that
a command did not execute.

`shutdown(&self)` works through `Arc<Qmp>`, wakes both dispatched callers and
those still queued, closes the socket and ends the driver. It is async because
it waits for the driver to close the socket, while the guest agent's
`shutdown(&mut self)`, on a client with one owner and no task, only drops the
socket. Dropping the owner ends the driver with the same cleanup. `is_closed()`,
`close_reason()` and `closed().await` expose connection lifecycle. Pending
callers share the original failure via `Error::Disconnected`.

A peer may answer a call and send its last events right before it hangs up, as
QEMU does after `quit`. They still arrive when a failed write is the first sign
of the hangup. The closure is then the one that a read finds, and the failed
write only if it finds none.

The connection ends in one order, also when its driver is dropped: the socket
closes, the closure is on record, and only then do the pending calls fail and
the events end. A caller that sees either can rely on `is_closed()` and
reconnect at once. Once `closed().await` returns, no more replies or events
arrive: a call that still waits fails, and once `try_recv()` returns `None`, no
event follows.

Events within `max_event_bytes` are parsed once and delivered without blocking
replies. `QmpEvents::recv().await` waits for the next one and returns `None`
once the connection is closed and the queue drained; `try_recv()` takes one
only if it is queued. Dropping the event receiver does not disconnect QMP. Buffer overflow
or an event exceeding `max_event_bytes` drops that event, unparsed;
`dropped_events()` counts these losses, so consumers can detect loss and refresh
state. QEMU itself also rate-limits some events: this stream is not a durable
lifecycle journal. Event timestamps support QEMU's `-1` unavailable-time values.

An event's `data` stays raw JSON, since only the caller knows its type, and the
client's version scope does not reach the caller's decode. Decode it inside
`qapi::with_version(qmp.version(), || ...)`, so that the peer's release selects
the payload layout and checks it; outside any scope a decode takes the newest
layout unchecked. `QmpEvent::new` and `Timestamp::new` build an event, such as
one a caller records alongside the peer's.

## QGA requests and lifecycle

QGA sends an OS-random 64-bit guest-sync-delimited nonce. It flushes parser state
at every `0xFF` sentinel and ignores stale, malformed or mismatched replies until
the nonce matches. The same handshake deadline also bounds guest-info discovery.
A guest-info version that `qapi::parse_qga_version` refuses fails connection
establishment with `Error::AgentVersion`.

The client needs qemu-ga 1.1 or later, the first with guest-sync-delimited.
An older agent, or one started with the command disabled (`--block-rpcs`,
`--allow-rpcs`), answers it with a `CommandNotFound` error and no sentinel;
the handshake fails at once with `Error::SyncUnsupported` holding that reply,
instead of waiting for its deadline.

QGA calls use `&mut self` and `qapi::qga::commands`, or a command that a crate
implements `QapiCommand` for by hand, as for one that its own agent adds. The
trait gives defaults to all but `Returns`, `NAME` and `AVAILABLE_SINCE`. The
session is taken out of the client before socket I/O and restored only after a
complete valid response, or after a timeout before any byte of the request was
written. A timeout after that, cancellation, malformed JSON or I/O failure
therefore closes the socket instead of letting a late reply satisfy the next
command. Reconnect to perform synchronization again. Closing a socket does not
roll back guest-side resources or effects; a known file handle may require
explicit cleanup through a newly synchronized connection. A valid agent error or
a typed payload decoding error leaves an aligned session usable. `is_closed()`
and `shutdown()` expose this state explicitly.

The guest agent runs inside the guest and is not trusted. Its replies are
limited to `max_message_bytes` and decoded straight into their return type.
`execute_with_reply_limit` raises the limit for one call:
`qga::FILE_READ_REPLY_BYTES` admits the base64 reply of a `guest-file-read` of
the agent's 48 MiB maximum count. Requests are limited to `max_message_bytes`
as well, and a larger one fails with `InvalidRequestKind::RequestTooLarge`
before anything is sent. Write a large file in several `guest-file-write` calls on its
handle: under the default limit, a chunk of up to 6 MiB less 1 KiB fits its
base64 request. Raising `max_message_bytes` instead admits larger requests,
but also larger replies from the guest for every call.

Commands with `success-response: false`, such as guest-shutdown and guest-suspend,
use `send_no_response` instead of `execute`. Success means only that the request
bytes were written; no remote success acknowledgement exists. This operation
closes the socket so a possible error reply cannot contaminate a later call.
Typed QMP and QGA calls evaluate OOB and reply flags for their connected peer's
release, including historical additions and removals of those flags.

## Blocking clients

`blocking::Qmp` and `blocking::Qga` are for code without an async runtime: a
command-line tool, a test, or one thread of a synchronous program. They
start no thread. `connect(path)` and `connect_with_options` connect and
handshake, and `from_stream` and `from_stream_with_options` take a connected
`std::os::unix::net::UnixStream`, which the client puts in nonblocking mode.
Every call takes `&mut self`, does its I/O on the calling thread, and returns
once its reply arrived or its deadline passed. To share a client between
threads, put it in a `Mutex`.

The options, the checks before a request is sent, the size limits, the
deadlines and the errors are those of the async clients. What differs:

- One call ends before the next begins, so the QMP client leaves out-of-band
  execution off: it does not enable the `oob` capability, and it has no
  `execute_oob` calls and no `queue_depth()`.
- Nothing reads the socket between calls. The events that arrive during a
  call are queued, at most `event_capacity` of them. `try_event()` reads what
  the socket has now, without waiting, and returns the next queued event.
  `wait_event(timeout)` waits for one: `Ok(None)` when none arrived in time,
  and `Error::Disconnected` once the connection is closed and the queue is
  empty. A client that only watches events calls `wait_event` in a loop.
- A call reads what the peer sent before it writes its request, and again
  after a failed write. So the last events and the closure of a peer that
  went away are seen first: the call fails with `Error::Disconnected` holding
  that closure, not with the error of a write to a closed socket.
- A call waits in `poll` for the socket or its deadline, whichever comes
  first.
- `shutdown(&mut self)` closes the socket at once. `is_closed()` and
  `close_reason()` report the state; there is no `closed()` to wait on.

The blocking guest agent client has the calls of the async one without
`async`: `execute`, `execute_with_reply_limit`, `execute_raw` and
`send_no_response`.

## Types and errors

Each connection serializes requests and decodes typed replies using its own
peer's `version()`.
For a guest agent, that is the agent's own version, which can differ from QEMU's.
Direct serialization can use the synchronous
`qapi::with_version(version, || ...)` scope or `qapi::to_value(version, &value)`;
outside any scope a version-gated type fails with an error naming
`qapi::with_version`. `qapi::to_value` reports a type, variant or field that
the release lacks as `qapi::EncodeError::Unavailable`, which the clients
return as `Error::Unavailable`.

Responses require exactly one of `return` or a well-formed `error`. Missing
return values are never success. An empty object maps to Rust `()` only when
that is the actual return type; other failed decodes are not retried as null.

`Error` is `#[non_exhaustive]`. Its variants tell the kind of failure apart,
and with it whether the request reached the peer and the connection survived.
The clients and mock sessions create these errors: variants with named fields
cannot be built outside the crate, so fields can be added to them later.

| Variant | Meaning | Connection |
| --- | --- | --- |
| `Remote` | The peer ran the command and returned an error reply | usable |
| `Unavailable` | The command, or a type, variant or field it uses, is not in the peer's release, or the peer did not list the command or has it disabled (`Unavailability`); nothing was sent | usable |
| `MissingCommands` | `require` found commands the peer cannot run, listed with their reasons; nothing was sent | usable |
| `Encode` | The request could not be serialized; nothing was sent | usable |
| `InvalidRequest(kind)` | The request or the options are invalid; `InvalidRequestKind` names the rule; nothing was sent | usable |
| `Decode` | A well-formed reply does not match the return type | usable |
| `Timeout { phase }` | A deadline elapsed in the `Connect`, `Handshake`, `BeforeDispatch` or `AfterDispatch` phase | usable after `BeforeDispatch` |
| `Malformed` | The peer sent invalid JSON | closed |
| `MessageTooLarge { limit }` | A message from the peer exceeds the limit in effect | closed |
| `Protocol(violation)` | The peer sent valid JSON that breaks the protocol; `ProtocolViolation` names the rule | closed |
| `AgentVersion` | The guest agent reported a version that is not a release number | closed |
| `SyncUnsupported` | The guest agent refused guest-sync-delimited; it predates qemu-ga 1.1 or has the command disabled | closed |
| `SyncNonce` | The operating system could not supply the guest agent's random sync nonce | closed |
| `Io` | Connecting, reading or writing failed | closed |
| `Closed` | The connection was already closed | closed |
| `Disconnected` | The connection failed while the call was pending; it holds the original failure | closed |

`InvalidRequestKind` and `ProtocolViolation` are `#[non_exhaustive]` enums with
a variant per rule, carrying what the rule concerns: the command name for a
command that refuses OOB or sends no success response, the size and limit of
a request that is too large, the descriptor count, the option that is out of
range. A mock session reports a request that breaks the protocol as `Protocol`
too, such as `exec-oob` before the client enabled OOB.

`RemoteError` retains the exact string `class` and `desc` of an error reply,
including new error classes; `known_class()` maps a class that QEMU
defines to the protocol's own `ErrorClass`, and `RemoteError::new(class,
desc)` builds one.

`Greeting`, `VersionInfo`, `QemuVersion`, `QmpEvent`, `Timestamp` and
`RemoteError` are `#[non_exhaustive]`, with readable fields, so a release can
add a member that QEMU adds.

These API choices are deliberate: `RemoteError.class` is a string,
`Timestamp.microseconds` is signed, deserialized return types are owned and
`'static`, `Qmp::shutdown` takes `&self` and `Qga::shutdown` is synchronous. Consumers should use the
connection's version and lifecycle rather than a process-global snapshot.

See [testing.md](testing.md) for fault tests, the core checks and smoke tests
against real QEMU binaries. The mock `server` sessions need the `mock` feature
and run on Tokio.
They share the bounded framing and validation helpers, including explicit
response IDs for out-of-order tests, and `QmpSession::split` gives a reader and
a writer for a mock that reads commands in one task while another writes.
`QmpSession::negotiate` also answers the client's `query-commands`, so a mock's
later reads see only its test's commands: by default with `CommandNotFound`,
which leaves the client checking against the release alone, or with the names
given to `offer_commands`. `probes()` counts the queries it answered. For a
client that turns the query off, `expect_probe(false)` keeps `negotiate` from
waiting for it; otherwise `negotiate` keeps that client's first command for
the next read. A mock guest agent lists its commands in the `guest-info` reply
it sends.

A mock answers either as values or as wire JSON, and the choice matters.
`QmpSession::send_reply::<C>(&returns)` takes the command's own
`QapiCommand::Returns` and serializes it for the release the mock advertised
in `send_greeting`, so the fixture states what the peer reports and the wire
layout follows that release. It is the default for a test whose subject is the
behaviour driven by a reply: a renamed or added field reaches such a fixture as
a compile error or an `Encode` error, instead of as a reply that still looks
reasonable and no longer decodes. The mock also refuses to answer a command it
did not just receive, which catches a fixture that replies to the wrong one.

A command that returns nothing has `()` for its `Returns`, and the typed
reply answers it with `{}`, as QEMU does, rather than the `null` a bare serde
unit would give. Such a fixture is still worth typing: if that command later
returns data, its `Returns` stops being `()` and the fixture stops compiling,
where a hand-written `{}` would keep passing against a reply that has grown
fields. `{}` is chosen by the `()` type and not by the encoded value, so a
return type whose own null is a value keeps it.

`send_reply` answers the command just read, under its id. A mock that reads
several commands before answering, or answers them out of order, uses
`send_reply_with_id` with the id of the `ParsedCommand` it is answering; that
form does not check the reply against the last command read, because it need
not be answering it. An out-of-band command is answered like any other. The
version is recorded on the writer, so the `QmpWriter` from `QmpSession::split`
can answer typed while the reader half reads. `QgaSession` answers typed too,
but a guest agent advertises its version in its own `guest-info` reply rather
than in a greeting, so set it with `set_version`; without it a typed reply is
refused rather than guessed. The name is checked before the version, so
answering the wrong command reports that first.

`send_return` with a hand-written `Value` stays correct where the generated
types cannot state the reply, or where the wire bytes are themselves the
subject. A malformed reply a client must reject is not a value those types can
hold, and the `guest-info` reply establishes the release a typed reply would
encode for. A typed reply shows which field a release selects, but it encodes
and decodes through the same definition, so it cannot show that the field's
name on the wire is QEMU's: asserting that spelling needs a hand-written
oracle, and `qapi::to_value` is the way to assert a decoded value against it.
