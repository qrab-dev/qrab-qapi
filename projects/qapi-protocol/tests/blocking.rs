//! The blocking clients follow the rules of the async ones, on the calling
//! thread. Each test's peer runs on a thread of its own.
mod support;
use qapi::{
    commands::{QueryStatus, Stop},
    qga::commands::{
        GuestExecCommand, GuestPing, GuestShutdown, GuestSuspendRam,
    },
};
use qapi_protocol::{
    ClientOptions, Error, InvalidRequestKind, ProtocolViolation, Required,
    TimeoutPhase, Unavailability,
    blocking::{FILE_READ_REPLY_BYTES, Qga, Qmp},
    server::{QgaSession, QmpSession},
};
use serde_json::{Value, json};
use std::{
    fs::File,
    future::Future,
    io::{ErrorKind, IoSlice, Write},
    mem::MaybeUninit,
    os::{
        fd::AsFd,
        unix::net::{UnixListener, UnixStream},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

/// A blocking QMP client whose mock peer runs `script` after the handshake.
fn qmp<F, Fut>(options: ClientOptions, script: F) -> (Qmp, JoinHandle<()>)
where
    F: FnOnce(QmpSession) -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let (stream, peer) = support::qmp_peer(script);
    (Qmp::from_stream_with_options(stream, options).unwrap(), peer)
}

/// A blocking guest agent client whose mock peer runs `script` after the
/// handshake, as an agent that lists `guest-ping` and has `guest-exec`
/// disabled.
fn qga<F, Fut>(options: ClientOptions, script: F) -> (Qga, JoinHandle<()>)
where
    F: FnOnce(QgaSession) -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let (stream, peer) = support::qga_peer(agent_info(), script);
    (Qga::from_stream_with_options(stream, options).unwrap(), peer)
}

fn agent_info() -> Value {
    json!({"version": "11.1.3", "supported_commands": [
        {"name": "guest-info", "enabled": true, "success-response": true},
        {"name": "guest-ping", "enabled": true, "success-response": true},
        {"name": "guest-file-read", "enabled": true, "success-response": true},
        {"name": "guest-shutdown", "enabled": true, "success-response": false},
        {"name": "guest-exec", "enabled": false, "success-response": true},
    ]})
}

/// The end of the input, which a mock sees once its client closed.
async fn closed(session: &mut QmpSession) {
    assert!(matches!(session.recv_command().await, Err(Error::Closed)));
}

#[test]
fn a_call_returns_its_reply_and_the_events_around_it_are_queued() {
    let (mut qmp, peer) =
        qmp(ClientOptions::default(), |mut session| async move {
            let (name, arguments) = session.recv_command().await.unwrap();
            assert_eq!(name, "query-status");
            assert_eq!(arguments, json!({}));
            session.send_event("STOP", json!({})).await.unwrap();
            session
                .send_return(json!({"running": false, "status": "paused"}))
                .await
                .unwrap();
            session.send_event("RESUME", json!({})).await.unwrap();
            closed(&mut session).await;
        });
    assert_eq!(qmp.version(), (11, 1, 3));
    assert_eq!(qmp.greeting().version.qemu.major, 11);
    assert!(qmp.commands().is_none(), "the mock refuses the probe");
    let status = qmp.execute(&QueryStatus::default()).unwrap();
    assert!(!status.running);
    // The event before the reply was read with it; the one after it is read
    // when it is asked for.
    assert_eq!(qmp.try_event().unwrap().event, "STOP");
    let resume = qmp.wait_event(Duration::from_secs(10)).unwrap().unwrap();
    assert_eq!(resume.event, "RESUME");
    assert!(qmp.try_event().is_none());
    assert_eq!(qmp.dropped_events(), 0);
    assert!(!qmp.is_closed());
    drop(qmp);
    peer.join().unwrap();
}

#[test]
fn the_handshake_leaves_oob_off_and_keeps_its_events() {
    let (stream, peer) = support::peer(|stream| async move {
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        support::write(&mut write, support::greeting()).await;
        // The greeting offers OOB, which a client of one call at a time
        // does not enable.
        assert_eq!(
            support::read(&mut read).await,
            json!({"execute": "qmp_capabilities", "id": 0})
        );
        support::write(&mut write, json!({"event": "EARLY", "timestamp": {"seconds": 1, "microseconds": 2}}))
            .await;
        support::write(&mut write, json!({"return": {}, "id": 0})).await;
        let query = support::read(&mut read).await;
        assert_eq!(query, json!({"execute": "query-commands", "id": 0}));
        // An event in the same write as the handshake's last reply.
        write
            .write_all(
                b"{\"return\": [{\"name\": \"query-status\"}], \"id\": 0}\r\n\
                {\"event\": \"LATE\", \"timestamp\": {\"seconds\": 3, \"microseconds\": 4}}\r\n",
            )
            .await
            .unwrap();
        let mut byte = [0];
        assert_eq!(read.read(&mut byte).await.unwrap(), 0);
    });
    let mut qmp = Qmp::from_stream(stream).unwrap();
    assert_eq!(qmp.greeting().capabilities, ["oob"]);
    assert!(qmp.commands().unwrap().offers("query-status"));
    assert_eq!(qmp.try_event().unwrap().event, "EARLY");
    assert_eq!(
        qmp.wait_event(Duration::from_secs(10)).unwrap().unwrap().event,
        "LATE"
    );
    drop(qmp);
    peer.join().unwrap();
}

#[test]
fn a_command_the_peer_does_not_list_fails_before_anything_is_sent() {
    let (stream, peer) = support::peer(|stream| async move {
        let mut session = QmpSession::from_stream(stream);
        session.offer_commands(["query-status"]);
        session.send_greeting(11, 1, 3).await.unwrap();
        session.negotiate().await.unwrap();
        assert_eq!(session.probes(), 1);
        closed(&mut session).await;
    });
    let mut qmp = Qmp::from_stream(stream).unwrap();
    assert!(qmp.supports::<QueryStatus>());
    assert!(!qmp.supports::<Stop>());
    assert!(matches!(
        qmp.execute(&Stop::default()),
        Err(Error::Unavailable { reason: Unavailability::NotOffered, .. })
    ));
    assert!(matches!(
        qmp.execute_raw::<Value>("cont", json!({})),
        Err(Error::Unavailable { reason: Unavailability::NotOffered, .. })
    ));
    match qmp.require(&[Required::of::<QueryStatus>(), Required::of::<Stop>()])
    {
        Err(Error::MissingCommands { missing, .. }) => {
            assert_eq!(missing.len(), 1);
            assert_eq!(missing[0].name, "stop");
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        qmp.execute_raw::<Value>("", json!({})),
        Err(Error::InvalidRequest(InvalidRequestKind::EmptyCommandName))
    ));
    assert!(matches!(
        qmp.execute_raw_with_timeout::<Value>(
            "query-status",
            json!({}),
            Duration::MAX
        ),
        Err(Error::InvalidRequest(InvalidRequestKind::TimeoutTooLarge { .. }))
    ));
    assert!(!qmp.is_closed());
    drop(qmp);
    peer.join().unwrap();
}

#[test]
fn an_error_reply_fails_its_call_and_leaves_the_connection_usable() {
    let (mut qmp, peer) =
        qmp(ClientOptions::default(), |mut session| async move {
            session.recv_command().await.unwrap();
            session.send_error("GenericError", "not now").await.unwrap();
            session.recv_command().await.unwrap();
            session.send_return(json!({})).await.unwrap();
            closed(&mut session).await;
        });
    match qmp.execute(&Stop::default()) {
        Err(Error::Remote(error)) => assert_eq!(error.desc, "not now"),
        other => panic!("{other:?}"),
    }
    qmp.execute(&Stop::default()).unwrap();
    drop(qmp);
    peer.join().unwrap();
}

#[test]
fn waiting_for_an_event_ends_at_its_timeout_or_at_the_closure() {
    let (go, wait) = tokio::sync::oneshot::channel::<()>();
    let (mut qmp, peer) =
        qmp(ClientOptions::default(), |mut session| async move {
            wait.await.unwrap();
            session.send_event("SHUTDOWN", json!({})).await.unwrap();
        });
    let start = Instant::now();
    assert!(qmp.wait_event(Duration::from_millis(50)).unwrap().is_none());
    assert!(start.elapsed() >= Duration::from_millis(50));
    assert!(qmp.wait_event(Duration::ZERO).unwrap().is_none());
    assert!(matches!(
        qmp.wait_event(Duration::MAX),
        Err(Error::InvalidRequest(InvalidRequestKind::TimeoutTooLarge { .. }))
    ));
    go.send(()).unwrap();
    let event = qmp.wait_event(Duration::from_secs(10)).unwrap().unwrap();
    assert_eq!(event.event, "SHUTDOWN");
    // The peer closed after its event.
    assert!(matches!(
        qmp.wait_event(Duration::from_secs(10)),
        Err(Error::Disconnected(reason)) if matches!(*reason, Error::Closed)
    ));
    assert!(qmp.is_closed());
    // A loop that polls without waiting learns of the closure as well.
    assert!(matches!(
        qmp.wait_event(Duration::ZERO),
        Err(Error::Disconnected(_))
    ));
    assert!(qmp.try_event().is_none());
    assert!(matches!(
        qmp.execute(&QueryStatus::default()),
        Err(Error::Disconnected(reason)) if matches!(*reason, Error::Closed)
    ));
    peer.join().unwrap();
}

#[test]
fn the_event_queue_is_bounded_and_the_drops_are_counted() {
    let options = ClientOptions::default()
        .with_event_capacity(2)
        .with_max_event_bytes(256);
    let (mut qmp, peer) = qmp(options, |mut session| async move {
        session.recv_command().await.unwrap();
        session
            .send_event("BLOB", json!({"blob": "b".repeat(256)}))
            .await
            .unwrap();
        for index in 0..5 {
            session.send_event("TICK", json!({"index": index})).await.unwrap();
        }
        session.send_return(json!({})).await.unwrap();
        closed(&mut session).await;
    });
    qmp.execute(&Stop::default()).unwrap();
    assert_eq!(
        qmp.dropped_events(),
        4,
        "the event over the size limit and the three that found the queue full"
    );
    for index in 0..2 {
        assert_eq!(qmp.try_event().unwrap().data["index"], index);
    }
    assert!(qmp.try_event().is_none());
    drop(qmp);
    peer.join().unwrap();
}

#[test]
fn a_dispatched_call_that_times_out_closes_the_connection() {
    let (mut qmp, peer) =
        qmp(ClientOptions::default(), |mut session| async move {
            assert_eq!(session.recv_command().await.unwrap().0, "stop");
            // No reply: the client's socket closes at the call's deadline,
            // while the client itself is still there.
            closed(&mut session).await;
        });
    let start = Instant::now();
    assert!(matches!(
        qmp.execute_with_timeout(&Stop::default(), Duration::from_millis(50)),
        Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. })
    ));
    assert!(start.elapsed() >= Duration::from_millis(50));
    peer.join().unwrap();
    assert!(qmp.is_closed());
    assert!(matches!(
        qmp.close_reason().as_deref(),
        Some(Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. })
    ));
    assert!(matches!(
        qmp.execute(&Stop::default()),
        Err(Error::Disconnected(reason))
            if matches!(*reason, Error::Timeout { .. })
    ));
}

#[test]
fn a_deadline_that_passes_before_dispatch_leaves_the_connection_usable() {
    let (mut qmp, peer) =
        qmp(ClientOptions::default(), |mut session| async move {
            // The first call never reached the peer.
            assert_eq!(session.recv_command().await.unwrap().0, "cont");
            session.send_return(json!({})).await.unwrap();
            closed(&mut session).await;
        });
    let (read, write) = rustix::pipe::pipe().unwrap();
    assert!(matches!(
        qmp.execute_raw_with_fds_and_timeout::<Value>(
            "getfd",
            json!({"fdname": "tap0"}),
            vec![read],
            Duration::ZERO
        ),
        Err(Error::Timeout { phase: TimeoutPhase::BeforeDispatch, .. })
    ));
    // The descriptor of the expired request was closed.
    let error = std::fs::File::from(write).write_all(b"x").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    assert!(!qmp.is_closed());
    qmp.execute_raw::<Value>("cont", json!({})).unwrap();
    drop(qmp);
    peer.join().unwrap();
}

#[test]
fn getfd_carries_its_descriptor_and_plain_commands_carry_none() {
    let (stream, peer) = support::getfd_peer(b"through the descriptor");
    let mut qmp = Qmp::from_stream(stream).unwrap();
    let (read, write) = rustix::pipe::pipe().unwrap();
    let mut write = std::fs::File::from(write);
    write.write_all(b"through the descriptor").unwrap();
    qmp.getfd("tap0", read).unwrap();
    // The peer closed its copy before answering, and the client its own
    // once sent, so no reader is left.
    let error = write.write_all(b"x").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    let status = qmp.execute(&QueryStatus::default()).unwrap();
    assert!(status.running);
    let fds = (0..254)
        .map(|_| std::fs::File::open("/dev/null").unwrap().into())
        .collect();
    assert!(matches!(
        qmp.execute_raw_with_fds::<Value>("getfd", json!({"fdname": "x"}), fds),
        Err(Error::InvalidRequest(InvalidRequestKind::TooManyFds {
            count: 254,
            max: 253,
            ..
        }))
    ));
    drop(qmp);
    peer.join().unwrap();
}

#[test]
fn input_is_read_while_a_large_request_waits_for_the_socket() {
    const EVENTS: u64 = 2048;
    const BLOB: usize = 1024 * 1024;
    let options = ClientOptions::default().with_event_capacity(4);
    let (mut qmp, peer) = qmp(options, |session| async move {
        let (mut reader, mut writer) = session.split();
        // More than the socket holds in either direction: the peer writes
        // all its events before it reads the request, so a client that did
        // not read while its write waits would never get to send it.
        for index in 0..EVENTS {
            writer
                .send_event(
                    "TICK",
                    json!({"index": index, "padding": "p".repeat(512)}),
                )
                .await
                .unwrap();
        }
        let command = reader.recv_command_full().await.unwrap();
        assert_eq!(command.arguments["blob"].as_str().unwrap().len(), BLOB);
        writer.send_return_with_id(json!({}), command.id).await.unwrap();
        assert!(matches!(reader.recv_command_full().await, Err(Error::Closed)));
    });
    qmp.execute_raw::<Value>("blob-write", json!({"blob": "x".repeat(BLOB)}))
        .unwrap();
    assert_eq!(qmp.dropped_events(), EVENTS - 4);
    for index in 0..4 {
        assert_eq!(qmp.try_event().unwrap().data["index"], index);
    }
    drop(qmp);
    peer.join().unwrap();
}

#[test]
fn shutdown_closes_the_socket_and_keeps_the_queued_events() {
    let (mut qmp, peer) =
        qmp(ClientOptions::default(), |mut session| async move {
            session.recv_command().await.unwrap();
            session.send_event("STOP", json!({})).await.unwrap();
            session.send_return(json!({})).await.unwrap();
            closed(&mut session).await;
        });
    qmp.execute(&Stop::default()).unwrap();
    qmp.shutdown();
    peer.join().unwrap();
    assert!(qmp.is_closed());
    assert!(matches!(qmp.close_reason().as_deref(), Some(Error::Closed)));
    assert!(matches!(
        qmp.execute(&Stop::default()),
        Err(Error::Disconnected(reason)) if matches!(*reason, Error::Closed)
    ));
    assert_eq!(qmp.try_event().unwrap().event, "STOP");
    assert!(matches!(
        qmp.wait_event(Duration::from_secs(10)),
        Err(Error::Disconnected(_))
    ));
}

#[test]
fn the_last_events_and_the_closure_of_a_peer_come_before_the_next_call() {
    let (mut qmp, peer) =
        qmp(ClientOptions::default(), |mut session| async move {
            assert_eq!(session.recv_command().await.unwrap().0, "quit");
            session.send_return(json!({})).await.unwrap();
            session
                .send_event("SHUTDOWN", json!({"guest": false}))
                .await
                .unwrap();
        });
    qmp.execute_raw::<Value>("quit", json!({})).unwrap();
    // The peer is gone, perhaps with its last event still unread. The next
    // call reads before it writes: it fails with the peer's closure, not
    // with the error of a write to a closed socket, and the event is kept.
    peer.join().unwrap();
    assert!(matches!(
        qmp.execute(&QueryStatus::default()),
        Err(Error::Disconnected(reason)) if matches!(*reason, Error::Closed)
    ));
    assert!(matches!(qmp.close_reason().as_deref(), Some(Error::Closed)));
    assert_eq!(qmp.try_event().unwrap().event, "SHUTDOWN");
    assert!(qmp.try_event().is_none());
}

/// Send `event` with a descriptor, which the client drops: a read returns no
/// more than one message that carries any.
fn send_alone(socket: impl AsFd, event: &Value) {
    use rustix::net::{
        SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg,
    };
    let bytes = format!("{event}\r\n");
    let null = File::open("/dev/null").unwrap();
    let fds = [null.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
    let iov = [IoSlice::new(bytes.as_bytes())];
    let sent = sendmsg(&socket, &iov, &mut control, SendFlags::empty());
    assert_eq!(sent.unwrap(), bytes.len());
}

// A call reads the socket before it writes, for a bounded number of reads.
// This peer leaves more than they find, so the write fails with input left,
// as it also does if the peer hangs up between the last read and the write.
#[test]
fn a_failed_write_loses_no_event_that_arrived() {
    const EVENTS: usize = 70;
    let (stream, peer) = support::peer(|stream| async move {
        let socket = stream.as_fd().try_clone_to_owned().unwrap();
        let mut session = QmpSession::from_stream(stream);
        session.send_greeting(11, 1, 3).await.unwrap();
        session.negotiate().await.unwrap();
        let event = json!({
            "event": "STOP",
            "timestamp": {"seconds": 1, "microseconds": 0},
        });
        for _ in 0..EVENTS {
            send_alone(&socket, &event);
        }
    });
    let mut qmp = Qmp::from_stream(stream).unwrap();
    peer.join().unwrap();
    assert!(matches!(
        qmp.execute(&QueryStatus::default()),
        Err(Error::Disconnected(reason)) if matches!(*reason, Error::Closed)
    ));
    assert_eq!(std::iter::from_fn(|| qmp.try_event()).count(), EVENTS);
}

#[test]
fn a_peer_that_closes_inside_a_reply_fails_the_call_with_the_truncation() {
    let (mut qmp, peer) = qmp(ClientOptions::default(), |session| async move {
        let (mut reader, _writer) = session.split();
        reader.recv_command_full().await.unwrap();
    });
    // The mock closed without a reply: the input ends between messages.
    assert!(matches!(
        qmp.execute(&Stop::default()),
        Err(Error::Disconnected(reason)) if matches!(*reason, Error::Closed)
    ));
    peer.join().unwrap();

    let (stream, peer) = support::peer(|stream| async move {
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        support::write(&mut write, support::greeting()).await;
        support::read(&mut read).await;
        support::write(&mut write, json!({"return": {}, "id": 0})).await;
        let query = support::read(&mut read).await;
        support::write(&mut write, support::probe_refusal(&query["id"])).await;
        support::read(&mut read).await;
        write.write_all(b"{\"return\":").await.unwrap();
    });
    let mut qmp = Qmp::from_stream(stream).unwrap();
    assert!(matches!(
        qmp.execute(&Stop::default()),
        Err(Error::Disconnected(reason))
            if matches!(*reason, Error::Protocol(ProtocolViolation::Truncated))
    ));
    assert!(qmp.is_closed());
    peer.join().unwrap();
}

#[test]
fn a_silent_peer_times_out_the_handshake() {
    let options = ClientOptions::default()
        .with_handshake_timeout(Duration::from_millis(50));
    let (client, _peer) = UnixStream::pair().unwrap();
    let start = Instant::now();
    assert!(matches!(
        Qmp::from_stream_with_options(client, options.clone()),
        Err(Error::Timeout { phase: TimeoutPhase::Handshake, .. })
    ));
    assert!(start.elapsed() >= Duration::from_millis(50));
    let (client, _peer) = UnixStream::pair().unwrap();
    assert!(matches!(
        Qga::from_stream_with_options(client, options),
        Err(Error::Timeout { phase: TimeoutPhase::Handshake, .. })
    ));
    assert!(matches!(
        Qmp::from_stream_with_options(
            UnixStream::pair().unwrap().0,
            ClientOptions::default().with_command_timeout(Duration::ZERO)
        ),
        Err(Error::InvalidRequest(InvalidRequestKind::Options {
            option: "command_timeout",
            ..
        }))
    ));
}

#[test]
fn the_clients_connect_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("qmp.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let peer = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            listener.set_nonblocking(true).unwrap();
            let listener =
                tokio::net::UnixListener::from_std(listener).unwrap();
            let mut session = QmpSession::accept(&listener).await.unwrap();
            session.send_greeting(11, 1, 3).await.unwrap();
            session.negotiate().await.unwrap();
            session.recv_command().await.unwrap();
            session.send_return(json!({})).await.unwrap();
            closed(&mut session).await;

            let mut session = QgaSession::accept(&listener).await.unwrap();
            session.handle_sync().await.unwrap();
            session.recv_command().await.unwrap();
            session.send_return(json!({"version": "11.1.3"})).await.unwrap();
            session.recv_command().await.unwrap();
            session.send_return(json!({})).await.unwrap();
        });
    });
    let mut qmp = Qmp::connect(&path).unwrap();
    qmp.execute(&Stop::default()).unwrap();
    drop(qmp);
    let mut qga = Qga::connect(&path).unwrap();
    assert_eq!(qga.version(), (11, 1, 3));
    qga.execute(&GuestPing::default()).unwrap();
    peer.join().unwrap();

    let missing = dir.path().join("missing.sock");
    assert!(matches!(
        Qmp::connect(&missing),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
    ));
    assert!(matches!(
        Qga::connect(&missing),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
    ));
}

#[test]
fn guest_agent_calls_run_in_order_and_an_error_reply_keeps_the_session() {
    let (mut qga, peer) =
        qga(ClientOptions::default(), |mut session| async move {
            let (name, arguments) = session.recv_command().await.unwrap();
            assert_eq!(name, "guest-ping");
            assert_eq!(arguments, json!({}));
            session.send_return(json!({})).await.unwrap();
            session.recv_command().await.unwrap();
            session.send_error("GenericError", "no such handle").await.unwrap();
            let (name, arguments) = session.recv_command().await.unwrap();
            assert_eq!(name, "guest-file-read");
            assert_eq!(arguments["handle"], 7);
            session
                .send_return(
                    json!({"count": 3, "buf-b64": "YWJj", "eof": true}),
                )
                .await
                .unwrap();
        });
    assert_eq!(qga.version(), (11, 1, 3));
    assert!(qga.supports::<GuestPing>());
    assert!(qga.commands().unwrap().is_disabled("guest-exec"));
    qga.execute(&GuestPing::default()).unwrap();
    match qga.execute_raw::<Value>("guest-file-read", json!({"handle": 1})) {
        Err(Error::Remote(error)) => assert_eq!(error.desc, "no such handle"),
        other => panic!("{other:?}"),
    }
    assert!(!qga.is_closed());
    let read = qga
        .execute_raw::<Value>("guest-file-read", json!({"handle": 7}))
        .unwrap();
    assert_eq!(read["buf-b64"], "YWJj");
    peer.join().unwrap();
}

#[test]
fn a_guest_agent_command_that_is_disabled_fails_before_anything_is_sent() {
    let (mut qga, peer) =
        qga(ClientOptions::default(), |mut session| async move {
            assert!(session.recv_command().await.is_err(), "nothing was sent");
        });
    assert!(!qga.supports::<GuestExecCommand>());
    assert!(matches!(
        qga.execute_raw::<Value>("guest-exec", json!({"path": "/bin/true"})),
        Err(Error::Unavailable { reason: Unavailability::Disabled, .. })
    ));
    assert!(matches!(
        qga.execute_raw::<Value>("guest-get-time", json!({})),
        Err(Error::Unavailable { reason: Unavailability::NotOffered, .. })
    ));
    assert!(matches!(
        qga.require(&[
            Required::of::<GuestPing>(),
            Required::of::<GuestExecCommand>()
        ]),
        Err(Error::MissingCommands { .. })
    ));
    assert!(matches!(
        qga.execute(&GuestShutdown::default()),
        Err(Error::InvalidRequest(
            InvalidRequestKind::NoSuccessResponse { .. }
        ))
    ));
    assert!(matches!(
        qga.send_no_response(&GuestPing::default()),
        Err(Error::InvalidRequest(InvalidRequestKind::HasResponse { .. }))
    ));
    // No reply would tell that the agent refused this one.
    assert!(matches!(
        qga.send_no_response(&GuestSuspendRam::default()),
        Err(Error::Unavailable { reason: Unavailability::NotOffered, .. })
    ));
    let mut large = GuestShutdown::default();
    large.mode = Some("x".repeat(ClientOptions::default().max_message_bytes));
    assert!(matches!(
        qga.send_no_response(&large),
        Err(Error::InvalidRequest(InvalidRequestKind::RequestTooLarge { .. }))
    ));
    assert!(matches!(
        qga.execute_with_reply_limit(&GuestPing::default(), 0),
        Err(Error::InvalidRequest(InvalidRequestKind::ZeroReplyLimit))
    ));
    assert!(!qga.is_closed(), "a refusal does not end the session");
    qga.shutdown();
    assert!(matches!(qga.execute(&GuestPing::default()), Err(Error::Closed)));
    peer.join().unwrap();
}

#[test]
fn a_guest_agent_call_that_times_out_closes_the_session() {
    let options = ClientOptions::default()
        .with_command_timeout(Duration::from_millis(50));
    let (mut qga, peer) = qga(options, |mut session| async move {
        assert_eq!(session.recv_command().await.unwrap().0, "guest-ping");
        // No reply: the session ends at the call's deadline.
        assert!(session.recv_command().await.is_err());
    });
    let start = Instant::now();
    assert!(matches!(
        qga.execute(&GuestPing::default()),
        Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. })
    ));
    assert!(start.elapsed() >= Duration::from_millis(50));
    assert!(qga.is_closed());
    assert!(matches!(qga.execute(&GuestPing::default()), Err(Error::Closed)));
    peer.join().unwrap();
}

/// A guest agent client whose peer reads nothing more until the sender is
/// dropped, with a second handle on the client's socket.
fn stalled_qga()
-> (Qga, UnixStream, tokio::sync::oneshot::Sender<()>, JoinHandle<()>) {
    let (stalled, until) = tokio::sync::oneshot::channel();
    let (stream, peer) =
        support::qga_peer(agent_info(), |session| async move {
            let _ = until.await;
            drop(session);
        });
    let handle = stream.try_clone().unwrap();
    let options = ClientOptions::default()
        .with_command_timeout(Duration::from_millis(50));
    let qga = Qga::from_stream_with_options(stream, options).unwrap();
    (qga, handle, stalled, peer)
}

#[test]
fn a_guest_agent_call_that_times_out_unsent_keeps_the_session() {
    let (mut qga, mut socket, stalled, peer) = stalled_qga();
    // Spaces, which are whitespace before the next request, leave the client
    // no room to send.
    loop {
        match socket.write(&[b' '; 4096]) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => panic!("{error}"),
        }
    }
    assert!(matches!(
        qga.execute(&GuestPing::default()),
        Err(Error::Timeout { phase: TimeoutPhase::BeforeDispatch, .. })
    ));
    assert!(!qga.is_closed());
    assert!(matches!(
        qga.send_no_response(&GuestShutdown::default()),
        Err(Error::Timeout { phase: TimeoutPhase::BeforeDispatch, .. })
    ));
    assert!(!qga.is_closed());
    drop(stalled);
    peer.join().unwrap();
}

#[test]
fn a_guest_agent_call_that_times_out_half_sent_closes_the_session() {
    let large = "x".repeat(4 * 1024 * 1024);
    let (mut qga, _socket, stalled, peer) = stalled_qga();
    assert!(matches!(
        qga.execute_raw::<Value>("guest-ping", json!({"data": large})),
        Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. })
    ));
    assert!(qga.is_closed());
    drop(stalled);
    peer.join().unwrap();

    let (mut qga, _socket, stalled, peer) = stalled_qga();
    let mut shutdown = GuestShutdown::default();
    shutdown.mode = Some(large);
    assert!(matches!(
        qga.send_no_response(&shutdown),
        Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. })
    ));
    assert!(qga.is_closed());
    drop(stalled);
    peer.join().unwrap();
}

#[test]
fn a_guest_agent_reply_that_is_not_a_valid_response_closes_the_session() {
    let (stream, peer) = support::peer(|stream| async move {
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        assert_eq!(read.read_u8().await.unwrap(), 0xff);
        let sync = support::read(&mut read).await;
        write.write_all(&[0xff]).await.unwrap();
        support::write(&mut write, json!({"return": sync["arguments"]["id"]}))
            .await;
        assert_eq!(support::read(&mut read).await["execute"], "guest-info");
        support::write(&mut write, json!({"return": {"version": "11.1.3"}}))
            .await;
        assert_eq!(support::read(&mut read).await["execute"], "guest-ping");
        support::write(&mut write, json!({"neither": 1})).await;
        let mut byte = [0];
        assert_eq!(read.read(&mut byte).await.unwrap(), 0);
    });
    let mut qga = Qga::from_stream(stream).unwrap();
    assert!(matches!(
        qga.execute(&GuestPing::default()),
        Err(Error::Protocol(ProtocolViolation::ResponseShape))
    ));
    assert!(qga.is_closed());
    peer.join().unwrap();
}

#[test]
fn a_reply_over_the_call_limit_closes_the_session_and_a_raised_one_fits() {
    let (mut qga, peer) = qga(
        ClientOptions::default().with_max_message_bytes(1024),
        |mut session| async move {
            for _ in 0..2 {
                session.recv_command().await.unwrap();
                session
                    .send_return(json!({"count": 1500, "buf-b64": "Q".repeat(2000), "eof": true}))
                    .await
                    .unwrap();
            }
        },
    );
    let read = qapi::qga::commands::GuestFileReadCommand::new(7);
    let reply =
        qga.execute_with_reply_limit(&read, FILE_READ_REPLY_BYTES).unwrap();
    assert_eq!(reply.buf_b64.len(), 2000);
    assert!(matches!(
        qga.execute(&read),
        Err(Error::MessageTooLarge { limit: 1024, .. })
    ));
    assert!(qga.is_closed());
    peer.join().unwrap();
}

#[test]
fn a_command_without_a_response_is_sent_and_closes_the_session() {
    let (mut qga, peer) =
        qga(ClientOptions::default(), |mut session| async move {
            let (name, arguments) = session.recv_command().await.unwrap();
            assert_eq!(name, "guest-shutdown");
            assert_eq!(arguments, json!({"mode": "reboot"}));
            assert!(session.recv_command().await.is_err());
        });
    let mut shutdown = GuestShutdown::default();
    shutdown.mode = Some("reboot".into());
    qga.send_no_response(&shutdown).unwrap();
    assert!(qga.is_closed());
    peer.join().unwrap();
}

#[test]
fn the_guest_agent_handshake_skips_stale_output_and_reports_a_refusal() {
    let (stream, peer) = support::peer(|stream| async move {
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        assert_eq!(read.read_u8().await.unwrap(), 0xff);
        let sync = support::read(&mut read).await;
        let nonce = sync["arguments"]["id"].as_i64().unwrap();
        // Stale replies of an earlier client, then a wrong nonce.
        support::write(&mut write, json!({"return": nonce})).await;
        write
            .write_all(b"stale without newline\xffbroken json\n\xff")
            .await
            .unwrap();
        support::write(&mut write, json!({"return": nonce.wrapping_add(1)}))
            .await;
        write.write_all(b"\xff{\"return\":garbage\xff").await.unwrap();
        support::write(&mut write, json!({"return": nonce})).await;
        assert_eq!(support::read(&mut read).await["execute"], "guest-info");
        support::write(&mut write, json!({"return": {"version": "9.2.0"}}))
            .await;
        let mut byte = [0];
        assert_eq!(read.read(&mut byte).await.unwrap(), 0);
    });
    let mut qga = Qga::from_stream(stream).unwrap();
    assert_eq!(qga.version(), (9, 2, 0));
    assert!(qga.commands().is_none());
    qga.shutdown();
    peer.join().unwrap();

    let (stream, peer) = support::peer(|stream| async move {
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        assert_eq!(read.read_u8().await.unwrap(), 0xff);
        support::read(&mut read).await;
        support::write(&mut write, json!({"error": {"class": "CommandNotFound", "desc": "Command guest-sync-delimited has been disabled"}}))
            .await;
        let mut byte = [0];
        assert_eq!(read.read(&mut byte).await.unwrap(), 0);
    });
    match Qga::from_stream(stream) {
        Err(Error::SyncUnsupported(error)) => {
            assert_eq!(error.class, "CommandNotFound");
        }
        other => panic!("{other:?}"),
    }
    peer.join().unwrap();
}

/// The mock's typed reply reaches the blocking client unchanged: the mock
/// is always Tokio, so each client runtime needs its own proof.
#[test]
fn a_typed_reply_reaches_the_blocking_client() {
    let (mut qmp, peer) =
        qmp(ClientOptions::default(), |mut session| async move {
            assert_eq!(session.recv_command().await.unwrap().0, "query-status");
            let status = qapi::StatusInfo::new(false, qapi::RunState::Paused);
            session.send_reply::<QueryStatus>(&status).await.unwrap();
            // `stop` returns nothing: the void reply must be {} here too.
            assert_eq!(session.recv_command().await.unwrap().0, "stop");
            session.send_reply::<Stop>(&()).await.unwrap();
            closed(&mut session).await;
        });
    let status = qmp.execute(&QueryStatus::default()).unwrap();
    assert!(!status.running);
    assert!(matches!(status.status, qapi::RunState::Paused));
    qmp.execute(&Stop::default()).unwrap();
    qmp.shutdown();
    peer.join().unwrap();
}
