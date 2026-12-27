# Changelog

All notable changes to `qrab-qapi-protocol` are recorded here, newest first.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the version numbers follow the policy in the repository's
`docs/versioning.md`.

## Unreleased

- A QMP connection ends in one order, also when its driver is dropped: the
  socket closes, `Qmp::is_closed` and `Qmp::close_reason` say so, and only
  then do the pending calls fail and the events end. Before, a call failed
  before the client said that it was closed, so on a multi-thread runtime a
  caller that checked `is_closed` to decide whether to reconnect could find
  the connection open. When a running driver was dropped, `Qmp::closed` could
  return before the socket had closed.
- A QMP call that one thread makes while the connection ends on another fails
  with `Error::Disconnected`. Before, it could wait forever, which was rare.
- A write that fails because the peer hung up no longer discards what the
  peer sent before. With QEMU, `quit` could fail although it was answered,
  and the last events, such as `SHUTDOWN`, could be lost. The blocking QMP
  client could lose the last events in the same way. The reason for the
  closure is now the one that a read finds, such as `Error::Closed`, and the
  failed write only if it finds none.

## 0.2.3

- Mock sessions answer a command with its own `QapiCommand::Returns` type:
  `server::QmpSession::send_reply`, `send_reply_with_id` for a mock that
  reads several commands before answering or answers them out of order,
  `server::QmpWriter::send_reply_with_id` for the half that `split` returns,
  and `server::QgaSession::send_reply`. The reply is serialized for the
  release the mock advertised in its greeting, so a fixture states what the
  peer reports and the wire layout follows that release; a field the release
  lacks is an encode error rather than a reply the client cannot decode. A
  command that returns nothing is answered with `{}`, as QEMU answers it;
  that belongs to a `()` return type alone, so a return type whose own null
  is a value keeps it. `send_reply` refuses a reply for a command the
  session did not read; the `send_reply_with_id` forms name the command they
  answer and do not check it. A guest agent reports its version in its own
  `guest-info` reply rather than a greeting, so `QgaSession::set_version`
  records it, and `QmpWriter::set_version` records one for a writer that
  `split` returned or a mock that sends no greeting. `send_return` with a
  hand-written value remains right where the wire bytes are themselves
  under test.
- Blocking clients, behind the new `blocking` feature: `blocking::Qmp` and
  `blocking::Qga` on the standard library's socket, with no async runtime
  and no thread. Their calls take `&mut self` and run one at a time, with
  the options, checks, deadlines and errors of the async clients. The QMP
  client queues the events that arrive during a call for `try_event` and
  `wait_event`, and leaves out-of-band execution off. A build with
  `blocking` alone does not depend on tokio.
- The async clients on async-io, for smol, async-std and other executors,
  behind the new `async-io` feature. `async_io::connect` returns the same
  `Qmp`, `QmpEvents` and `QmpDriver` as `Qmp::handshake`, for the caller to
  spawn the driver, and `async_io::connect_qga` the same `qga::Qga`.
  `Socket` is implemented for
  `async_io::Async<std::os::unix::net::UnixStream>`. Without the `tokio`
  feature, such a build uses only `tokio::sync`.
- `Qga::handshake` takes a connected socket of any supported runtime, as
  `Qmp::handshake` does.
- The new `stream` feature implements `futures_core::Stream` for
  `QmpEvents`.
- A connect to a listener whose backlog is full waits for room until the
  connect timeout, and then fails with `TimeoutPhase::Connect`, on every
  runtime. QEMU's monitor listens with a backlog of one, so this is a
  client that connects while the monitor serves one and others wait. The
  tokio clients failed there at once, with an `Io` error of the kind
  `WouldBlock`.
- A handshake and a guest agent call return at their deadline also while
  the peer sends without pause, and an async one lets the other tasks of
  its executor run meanwhile: it returns to the executor after a
  millisecond of reads that found input at once. Against a peer that sent
  faster than the client read, the QMP handshake did not notice its
  deadline, and a guest agent call noticed it late.
- A request without descriptors is sent with `MSG_NOSIGNAL`, as one with
  descriptors was. The tokio clients wrote it through tokio, which with the
  standard library of Rust 1.88, the crate's minimum, is a `write`: to a
  peer that had closed, it raised SIGPIPE in a process that does not ignore
  the signal.
- The QMP handshake keeps the first `event_capacity` events that arrive
  during it, and counts the others in `dropped_events()`. It held every one
  in memory until the handshake ended.
- The manifest requires what the crate uses: tokio 1.27 and serde_json
  1.0.29, where it accepted any 1.x.
- Each test target names the features it needs, so the tests of the
  published package build under any feature set. Those that use the mock
  sessions did not compile outside the repository.
- The package has examples: `tokio`, `smol` and `blocking`.
- docs.rs builds every feature and marks the items that need one.
- The package ships `LICENSE-docs`, the CC-BY-4.0 licence that
  `NOTICE` cites for the documentation and that no package held
  before.

## 0.2.2

- `RemoteError`'s message, and so that of `Error::Remote`, shows the
  peer's class and description escaped and bounded: control characters,
  line and paragraph separators and bidirectional formatting characters
  as `\u{..}` escapes, each cut once 512 bytes are shown, with a count
  of the bytes left out. A guest agent chooses both, so a host that logs
  the error no longer takes the guest's line breaks or terminal escapes
  into its log. The `class` and `desc` fields keep the text verbatim;
  read them, not the message, to match on it.
- QMP requests that wait for a slot cost O(log N) to queue, take and
  expire, instead of a pass over the whole queue on every driver
  iteration: 60,000 queued commands took 88 s against a peer that
  answered at once, and now take 0.36 s.
- Framing skips through string bodies with `memchr`, a new dependency
  that `serde_json` already has, and reads up to 64 KiB at a time: a
  48 MiB `guest-file-read` reply decodes in about half the time.
- `ClientOptions::event_capacity` states the event queue's worst case:
  about 2 GiB at the defaults, for a consumer that stops reading.
- Requires `qrab-qapi-core` 0.1.1.

## 0.2.1

- The client sends file descriptors with rustix instead of nix, which is
  no longer a dependency.
- `Qmp::handshake` returns the client, its events and the connection's
  `QmpDriver`, a future that does the connection's I/O and deadlines, for
  code that runs it itself, such as on a `LocalSet`. `from_stream` and the
  connecting constructors still spawn it on tokio. The new `Socket` trait,
  which is sealed, names the sockets it takes: tokio's `UnixStream`.
- Out-of-band requests are sent before queued in-band ones.
- The QMP client's admission, deadlines and routing run in a sans-IO engine,
  which the coming blocking and async-io clients are to share. The `tokio`
  feature no longer enables tokio's `macros`.

## 0.2.0

- Breaking: the crate depends on `qrab-qapi-core` instead of `qrab-qapi`.
  The typed calls take any `qapi_core::QapiCommand`, and `Error::Encode`
  wraps `qapi_core::EncodeError`. `qrab-qapi` re-exports both from 0.1.1
  on, so its types work as before. With `qrab-qapi` 0.1.0, which defined
  them itself, typed calls do not compile: update it to 0.1.1.
- A breaking release of `qrab-qapi`, such as a QEMU refresh with a removal,
  no longer needs a release of this crate.
- Breaking: `RemoteError::known_class` returns the new `ErrorClass`, the
  error classes of QEMU and its guest agent, instead of
  `qapi::QapiErrorClass`. `RemoteError::class` still holds the string.
- The client decodes the handshake's `guest-info` reply itself.

## 0.1.0

The first release, requiring `qrab-qapi` 0.1.

- `Qmp` and `qga::Qga`, async clients for QEMU's QMP monitor and the QEMU
  guest agent over Unix sockets, on Tokio. Each connection negotiates its
  peer's version and checks typed requests and replies against it. The
  clients also send raw commands by name, and the QMP client receives events
  through `QmpEvents`, runs out-of-band commands when the peer offers them
  and passes file descriptors with a command.
- While connecting, a client learns the commands that its peer offers: QMP
  from one `query-commands`, the guest agent from the `guest-info` reply
  that the handshake already reads. Any other command is refused before
  anything is sent, as `Error::Unavailable` with its `Unavailability`
  reason. `commands`, `supports` and `require` read the list, and
  `ClientOptions::probe_commands` turns the query off.
- The clients are behind the `tokio` feature, which is on by default.
  Without it, the crate builds only the types that need no runtime, such as
  `Error`, `ClientOptions` and `PeerCommands`, and depends on neither Tokio,
  nix nor getrandom.
- Bounded mock QMP and guest agent servers for tests, in the `server` module
  behind the `mock` feature, which enables `tokio`.
- `Error` says which failures leave a connection usable.
