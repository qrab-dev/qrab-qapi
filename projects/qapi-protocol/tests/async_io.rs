//! The async clients on async-io, under smol: the calls, deadlines and
//! errors of the tokio clients, with the QMP driver placed by the caller.
//! Each test's peer runs on a thread of its own, and each test that spawns
//! its driver does so on an executor of its own ([`run`]).
mod support;
use qapi::{
    commands::{QueryStatus, Stop},
    qga::commands::GuestPing,
};
use qapi_protocol::{
    ClientOptions, Error, ProtocolViolation, Qmp, QmpDriver, QmpEvents,
    TimeoutPhase, async_io,
    qga::Qga,
    server::{QgaSession, QmpSession},
};
use serde_json::{Value, json};
use smol::{
    Async, Executor, Timer,
    future::{FutureExt, zip},
    stream::StreamExt,
};
use std::{
    future::{Future, poll_fn},
    io::Write,
    os::unix::net::{UnixListener, UnixStream},
    pin::pin,
    sync::Arc,
    task::Poll,
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Run a test on an executor of its own, on the test's thread. The tasks
/// of `smol::spawn` all run on the one thread of smol's global executor,
/// where the busy driver of one test would delay the deadlines of another.
fn run<F, Fut>(test: F)
where
    F: FnOnce(Arc<Executor<'static>>) -> Fut,
    Fut: Future<Output = ()>,
{
    let executor = Arc::new(Executor::new());
    smol::block_on(executor.run(test(executor.clone())));
}

/// Wait for the peer's thread without blocking the test's executor, whose
/// driver the peer may wait for.
async fn joined(peer: JoinHandle<()>) {
    smol::unblock(move || peer.join().unwrap()).await;
}

/// A QMP client on an async-io socket, whose mock peer runs `script` after
/// the handshake.
async fn qmp<F, Fut>(
    options: ClientOptions,
    script: F,
) -> (Qmp, QmpEvents, QmpDriver, JoinHandle<()>)
where
    F: FnOnce(QmpSession) -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let (stream, peer) = support::qmp_peer(script);
    let socket = Async::new(stream).unwrap();
    let (qmp, events, driver) = Qmp::handshake(socket, options).await.unwrap();
    (qmp, events, driver, peer)
}

/// A guest agent client on an async-io socket, whose mock peer runs
/// `script` after the handshake.
async fn qga<F, Fut>(options: ClientOptions, script: F) -> (Qga, JoinHandle<()>)
where
    F: FnOnce(QgaSession) -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let info = json!({"version": "11.1.3", "supported_commands": []});
    let (stream, peer) = support::qga_peer(info, script);
    let socket = Async::new(stream).unwrap();
    (Qga::handshake(socket, options).await.unwrap(), peer)
}

/// `future`, unless `duration` passes first.
async fn within<F: Future>(duration: Duration, future: F) -> Option<F::Output> {
    async { Some(future.await) }
        .or(async {
            Timer::after(duration).await;
            None
        })
        .await
}

/// The end of the input, which a mock sees once its client closed.
async fn closed(session: &mut QmpSession) {
    assert!(matches!(session.recv_command().await, Err(Error::Closed)));
}

#[test]
fn calls_and_events_run_with_the_driver_spawned_on_smol() {
    run(|executor| async move {
        let (qmp, mut events, driver, peer) =
            qmp(ClientOptions::default(), |mut session| async move {
                assert_eq!(
                    session.recv_command().await.unwrap().0,
                    "query-status"
                );
                session.send_event("STOP", json!({})).await.unwrap();
                session
                    .send_return(json!({"running": false, "status": "paused"}))
                    .await
                    .unwrap();
                closed(&mut session).await;
            })
            .await;
        let driver = executor.spawn(driver);
        assert_eq!(qmp.version(), (11, 1, 3));
        let status = qmp.execute(&QueryStatus::default()).await.unwrap();
        assert!(!status.running);
        assert_eq!(events.recv().await.unwrap().event, "STOP");
        assert_eq!(qmp.queue_depth(), 0);
        qmp.shutdown().await;
        // The driver ends with the connection, and the events with it.
        driver.await;
        assert!(events.recv().await.is_none());
        assert!(matches!(
            qmp.execute(&Stop::default()).await,
            Err(Error::Disconnected(reason)) if matches!(*reason, Error::Closed)
        ));
        joined(peer).await;
    });
}

#[test]
fn the_driver_runs_next_to_the_calls_without_a_task() {
    smol::block_on(async {
        let (qmp, mut events, driver, peer) =
            qmp(ClientOptions::default(), |mut session| async move {
                for reply in ["first", "second"] {
                    session.recv_command().await.unwrap();
                    session.send_event("TICK", json!({})).await.unwrap();
                    session.send_return(json!(reply)).await.unwrap();
                }
                closed(&mut session).await;
            })
            .await;
        let calls = async {
            for reply in ["first", "second"] {
                let value: String =
                    qmp.execute_raw("query-name", json!({})).await.unwrap();
                assert_eq!(value, reply);
            }
            // The events as a stream, with the `stream` feature.
            assert_eq!(events.next().await.unwrap().event, "TICK");
            assert_eq!(events.next().await.unwrap().event, "TICK");
            qmp.shutdown().await;
            assert!(events.next().await.is_none());
        };
        zip(driver, calls).await;
        peer.join().unwrap();
    });
}

#[test]
fn nothing_is_sent_until_the_driver_runs() {
    run(|executor| async move {
        let (qmp, _events, driver, peer) =
            qmp(ClientOptions::default(), |mut session| async move {
                // The call that was dropped before the driver ran never
                // arrives.
                assert_eq!(session.recv_command().await.unwrap().0, "cont");
                session.send_return(json!({})).await.unwrap();
                closed(&mut session).await;
            })
            .await;
        let unsent = qmp.execute_raw::<Value>("stop", json!({}));
        assert!(within(Duration::from_millis(50), unsent).await.is_none());
        executor.spawn(driver).detach();
        qmp.execute_raw::<Value>("cont", json!({})).await.unwrap();
        drop(qmp);
        joined(peer).await;
    });
}

#[test]
fn concurrent_calls_get_their_own_replies_in_any_order() {
    run(|executor| async move {
        let (qmp, _events, driver, peer) =
            qmp(ClientOptions::default(), |mut session| async move {
                let first = session.recv_command_full().await.unwrap();
                let second = session.recv_command_full().await.unwrap();
                assert_ne!(first.id, second.id);
                for command in [second, first] {
                    session
                        .send_return_with_id(json!(command.name), command.id)
                        .await
                        .unwrap();
                }
                closed(&mut session).await;
            })
            .await;
        executor.spawn(driver).detach();
        let (stop, cont) = zip(
            qmp.execute_raw::<String>("stop", json!({})),
            qmp.execute_raw::<String>("cont", json!({})),
        )
        .await;
        assert_eq!(stop.unwrap(), "stop");
        assert_eq!(cont.unwrap(), "cont");
        drop(qmp);
        joined(peer).await;
    });
}

#[test]
fn getfd_carries_its_descriptor_and_plain_commands_carry_none() {
    run(|executor| async move {
        let (stream, peer) = support::getfd_peer(b"through the descriptor");
        let socket = Async::new(stream).unwrap();
        let (qmp, _events, driver) =
            Qmp::handshake(socket, ClientOptions::default()).await.unwrap();
        executor.spawn(driver).detach();
        let (read, write) = rustix::pipe::pipe().unwrap();
        let mut write = std::fs::File::from(write);
        write.write_all(b"through the descriptor").unwrap();
        qmp.getfd("tap0", read).await.unwrap();
        // The peer closed its copy before answering, and the client its
        // own once sent, so no reader is left.
        let error = write.write_all(b"x").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        let status = qmp.execute(&QueryStatus::default()).await.unwrap();
        assert!(status.running);
        drop(qmp);
        joined(peer).await;
    });
}

#[test]
fn input_is_read_while_a_large_request_waits_for_the_socket() {
    const EVENTS: u64 = 2048;
    const BLOB: usize = 1024 * 1024;
    run(|executor| async move {
        let options = ClientOptions::default().with_event_capacity(4);
        let (qmp, mut events, driver, peer) =
            qmp(options, |session| async move {
                let (mut reader, mut writer) = session.split();
                // More than the socket holds in either direction, all of
                // it written before the peer reads the request.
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
                assert_eq!(
                    command.arguments["blob"].as_str().unwrap().len(),
                    BLOB
                );
                writer
                    .send_return_with_id(json!({}), command.id)
                    .await
                    .unwrap();
                assert!(matches!(
                    reader.recv_command_full().await,
                    Err(Error::Closed)
                ));
            })
            .await;
        executor.spawn(driver).detach();
        qmp.execute_raw::<Value>(
            "blob-write",
            json!({"blob": "x".repeat(BLOB)}),
        )
        .await
        .unwrap();
        assert_eq!(qmp.dropped_events(), EVENTS - 4);
        for index in 0..4 {
            assert_eq!(events.recv().await.unwrap().data["index"], index);
        }
        drop(qmp);
        joined(peer).await;
    });
}

#[test]
fn a_dispatched_call_that_times_out_closes_the_connection() {
    run(|executor| async move {
        let (qmp, _events, driver, peer) =
            qmp(ClientOptions::default(), |mut session| async move {
                // The first call's deadline passed before it was written.
                assert_eq!(session.recv_command().await.unwrap().0, "cont");
                // No reply: the driver closes the socket at the deadline.
                closed(&mut session).await;
            })
            .await;
        let driver = executor.spawn(driver);
        assert!(matches!(
            qmp.execute_raw_with_timeout::<Value>(
                "stop",
                json!({}),
                Duration::ZERO
            )
            .await,
            Err(Error::Timeout { phase: TimeoutPhase::BeforeDispatch, .. })
        ));
        assert!(!qmp.is_closed());
        let start = Instant::now();
        assert!(matches!(
            qmp.execute_raw_with_timeout::<Value>(
                "cont",
                json!({}),
                Duration::from_millis(50)
            )
            .await,
            Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. })
        ));
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert!(matches!(
            *qmp.closed().await,
            Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. }
        ));
        driver.await;
        joined(peer).await;
    });
}

#[test]
fn a_peer_that_closes_inside_a_reply_fails_the_call_with_the_truncation() {
    run(|executor| async move {
        let (stream, peer) = support::peer(|stream| async move {
            use tokio::io::AsyncWriteExt;
            let (read, mut write) = stream.into_split();
            let mut read = tokio::io::BufReader::new(read);
            support::write(&mut write, support::greeting()).await;
            let capabilities = support::read(&mut read).await;
            // The async client enables the OOB that the greeting offers.
            assert_eq!(capabilities["arguments"], json!({"enable": ["oob"]}));
            support::write(&mut write, json!({"return": {}, "id": 0})).await;
            let query = support::read(&mut read).await;
            support::write(&mut write, support::probe_refusal(&query["id"]))
                .await;
            support::read(&mut read).await;
            write.write_all(b"{\"return\":").await.unwrap();
        });
        let socket = Async::new(stream).unwrap();
        let (qmp, _events, driver) =
            Qmp::handshake(socket, ClientOptions::default()).await.unwrap();
        executor.spawn(driver).detach();
        assert!(matches!(
            qmp.execute(&Stop::default()).await,
            Err(Error::Disconnected(reason))
                if matches!(*reason, Error::Protocol(ProtocolViolation::Truncated))
        ));
        joined(peer).await;
    });
}

// As with tokio, whose socket finds what arrived in another way.
#[test]
fn a_failed_write_loses_no_reply_and_no_event_that_arrived() {
    run(|_| async move {
        let (answer, answers) = tokio::sync::oneshot::channel();
        let (qmp, mut events, driver, peer) =
            qmp(ClientOptions::default(), |mut session| async move {
                assert_eq!(session.recv_command().await.unwrap().0, "quit");
                answers.await.unwrap();
                session.send_return(json!({})).await.unwrap();
                session.send_event("SHUTDOWN", json!({})).await.unwrap();
            })
            .await;
        let mut driver = pin!(driver);
        let mut quit = pin!(qmp.execute_raw::<Value>("quit", json!({})));
        // One turn of the driver sends `quit`. The next one comes after the
        // peer answered and hung up, and another call was made.
        poll_fn(|cx| {
            assert!(quit.as_mut().poll(cx).is_pending());
            assert!(driver.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        answer.send(()).unwrap();
        joined(peer).await;
        let status = qmp.execute_raw::<Value>("query-status", json!({}));
        let (status, ()) = zip(status, driver).await;
        assert_eq!(quit.await.unwrap(), json!({}));
        assert_eq!(events.try_recv().unwrap().event, "SHUTDOWN");
        assert!(matches!(
            status,
            Err(Error::Disconnected(reason))
                if matches!(*reason, Error::Closed)
        ));
    });
}

#[test]
fn a_silent_peer_times_out_the_handshake() {
    smol::block_on(async {
        let options = ClientOptions::default()
            .with_handshake_timeout(Duration::from_millis(50));
        let (client, _peer) = UnixStream::pair().unwrap();
        let start = Instant::now();
        assert!(matches!(
            Qmp::handshake(Async::new(client).unwrap(), options.clone()).await,
            Err(Error::Timeout { phase: TimeoutPhase::Handshake, .. })
        ));
        assert!(start.elapsed() >= Duration::from_millis(50));
        let (client, _peer) = UnixStream::pair().unwrap();
        assert!(matches!(
            Qga::handshake(Async::new(client).unwrap(), options).await,
            Err(Error::Timeout { phase: TimeoutPhase::Handshake, .. })
        ));
    });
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
    smol::block_on(async {
        let (qmp, _events, driver) =
            async_io::connect(&path, ClientOptions::default()).await.unwrap();
        let calls = async {
            qmp.execute(&Stop::default()).await.unwrap();
            qmp.shutdown().await;
        };
        zip(driver, calls).await;
        let mut qga = async_io::connect_qga(&path, ClientOptions::default())
            .await
            .unwrap();
        assert_eq!(qga.version(), (11, 1, 3));
        qga.execute(&GuestPing::default()).await.unwrap();

        let missing = dir.path().join("missing.sock");
        assert!(matches!(
            async_io::connect(&missing, ClientOptions::default()).await,
            Err(Error::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound
        ));
        assert!(matches!(
            async_io::connect_qga(&missing, ClientOptions::default()).await,
            Err(Error::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound
        ));
    });
    peer.join().unwrap();
}

#[test]
fn guest_agent_calls_run_and_an_error_reply_keeps_the_session() {
    smol::block_on(async {
        let (mut qga, peer) =
            qga(ClientOptions::default(), |mut session| async move {
                assert_eq!(
                    session.recv_command().await.unwrap().0,
                    "guest-ping"
                );
                session.send_return(json!({})).await.unwrap();
                session.recv_command().await.unwrap();
                session
                    .send_error("GenericError", "no such handle")
                    .await
                    .unwrap();
                session.recv_command().await.unwrap();
                session.send_return(json!({"count": 0})).await.unwrap();
            })
            .await;
        assert_eq!(qga.version(), (11, 1, 3));
        qga.execute(&GuestPing::default()).await.unwrap();
        let read = json!({"handle": 1});
        match qga.execute_raw::<Value>("guest-file-read", read.clone()).await {
            Err(Error::Remote(error)) => {
                assert_eq!(error.desc, "no such handle");
            }
            other => panic!("{other:?}"),
        }
        assert!(!qga.is_closed());
        let reply: Value =
            qga.execute_raw("guest-file-read", read).await.unwrap();
        assert_eq!(reply["count"], 0);
        peer.join().unwrap();
    });
}

#[test]
fn a_guest_agent_call_that_times_out_or_is_dropped_closes_the_session() {
    smol::block_on(async {
        let options = ClientOptions::default()
            .with_command_timeout(Duration::from_millis(50));
        let (mut timed, peer) = qga(options, |mut session| async move {
            assert_eq!(session.recv_command().await.unwrap().0, "guest-ping");
            // No reply: the session ends at the call's deadline.
            assert!(session.recv_command().await.is_err());
        })
        .await;
        let start = Instant::now();
        assert!(matches!(
            timed.execute(&GuestPing::default()).await,
            Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. })
        ));
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert!(timed.is_closed());
        assert!(matches!(
            timed.execute(&GuestPing::default()).await,
            Err(Error::Closed)
        ));
        peer.join().unwrap();

        let (mut dropped, peer) =
            qga(ClientOptions::default(), |mut session| async move {
                session.recv_command().await.unwrap();
                assert!(session.recv_command().await.is_err());
            })
            .await;
        let ping = GuestPing::default();
        let call = dropped.execute(&ping);
        assert!(within(Duration::from_millis(50), call).await.is_none());
        assert!(dropped.is_closed(), "a late reply could be the next call's");
        peer.join().unwrap();
    });
}

/// async-io's reactor runs on a thread of its own when no executor of its
/// family drives it, so the clients also work under another runtime.
#[tokio::test]
async fn the_clients_run_under_an_executor_that_is_not_async_ios() {
    let (qmp, mut events, driver, peer) =
        qmp(ClientOptions::default(), |mut session| async move {
            session.recv_command().await.unwrap();
            session.send_event("STOP", json!({})).await.unwrap();
            session.send_return(json!({})).await.unwrap();
            assert_eq!(session.recv_command().await.unwrap().0, "cont");
            closed(&mut session).await;
        })
        .await;
    let driver = tokio::spawn(driver);
    qmp.execute(&Stop::default()).await.unwrap();
    assert_eq!(events.recv().await.unwrap().event, "STOP");
    // The deadline is async-io's timer, not tokio's.
    assert!(matches!(
        qmp.execute_raw_with_timeout::<Value>(
            "cont",
            json!({}),
            Duration::from_millis(50)
        )
        .await,
        Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. })
    ));
    driver.await.unwrap();
    peer.join().unwrap();
}

/// The mock's typed reply reaches the async-io client unchanged: the mock is
/// always Tokio, so each client runtime needs its own proof.
#[test]
fn a_typed_reply_reaches_the_async_io_client() {
    run(|executor| async move {
        let (qmp, _events, driver, peer) =
            qmp(ClientOptions::default(), |mut session| async move {
                assert_eq!(
                    session.recv_command().await.unwrap().0,
                    "query-status"
                );
                let status =
                    qapi::StatusInfo::new(false, qapi::RunState::Paused);
                session.send_reply::<QueryStatus>(&status).await.unwrap();
                // `stop` returns nothing: the void reply must be {} here too.
                assert_eq!(session.recv_command().await.unwrap().0, "stop");
                session.send_reply::<Stop>(&()).await.unwrap();
                closed(&mut session).await;
            })
            .await;
        let driver = executor.spawn(driver);
        let status = qmp.execute(&QueryStatus::default()).await.unwrap();
        assert!(!status.running);
        assert!(matches!(status.status, qapi::RunState::Paused));
        qmp.execute(&Stop::default()).await.unwrap();
        qmp.shutdown().await;
        driver.await;
        peer.join().unwrap();
    });
}
