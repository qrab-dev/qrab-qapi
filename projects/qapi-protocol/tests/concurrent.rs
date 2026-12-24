mod support;
use qapi_protocol::{
    ClientOptions, Error, InvalidRequestKind, QMP_QUEUE_CAPACITY, Qmp,
    QmpDriver, QmpEvents, TimeoutPhase, server::QmpSession,
};
use serde_json::{Value, json};
use std::{
    future::Future,
    io::Read,
    os::unix::net::UnixStream,
    pin::{Pin, pin},
    sync::{Arc, OnceLock},
    task::{Context, Wake, Waker},
    time::Duration,
};

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
const SHORT: Duration = Duration::from_millis(20);

#[tokio::test]
async fn pipelined_replies_are_routed_out_of_order() {
    let (client, _, mut peer) = support::qmp(ClientOptions::default()).await;
    let client = Arc::new(client);
    let mut tasks = Vec::new();
    for index in 0..8 {
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            let response = client
                .execute_raw::<Value>("echo", json!({"index": index}))
                .await
                .unwrap();
            assert_eq!(response, json!(index));
        }));
    }
    let mut requests = Vec::new();
    for _ in 0..8 {
        requests.push(peer.recv_command_full().await.unwrap());
    }
    for request in requests.into_iter().rev() {
        peer.send_return_with_id(
            request.arguments["index"].clone(),
            request.id,
        )
        .await
        .unwrap();
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(client.queue_depth(), 0);
    client.shutdown().await;
}

#[tokio::test]
async fn cancelled_sent_commands_keep_remote_queue_slots() {
    let (client, _, mut peer) = support::qmp(ClientOptions::default()).await;
    let client = Arc::new(client);
    let mut tasks = Vec::new();
    for _ in 0..QMP_QUEUE_CAPACITY {
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            client.execute_raw::<Value>("slow", json!({})).await
        }));
    }
    let mut requests = Vec::new();
    for _ in 0..8 {
        requests.push(peer.recv_command_full().await.unwrap());
    }
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    let other = client.clone();
    let ninth = tokio::spawn(async move {
        other.execute_raw::<Value>("ninth", json!({})).await
    });
    assert!(
        tokio::time::timeout(
            Duration::from_millis(50),
            peer.recv_command_full()
        )
        .await
        .is_err()
    );
    assert_eq!(client.queue_depth(), 8);
    let first = requests.remove(0);
    peer.send_return_with_id(json!({}), first.id).await.unwrap();
    let request = peer.recv_command_full().await.unwrap();
    assert_eq!(request.name, "ninth");
    for request in requests {
        peer.send_return_with_id(json!({}), request.id).await.unwrap();
    }
    peer.send_return_with_id(json!({}), request.id).await.unwrap();
    ninth.await.unwrap().unwrap();
    assert_eq!(client.queue_depth(), 0);
    client.shutdown().await;
}

#[tokio::test]
async fn oob_bypasses_saturated_normal_admission_and_shutdown_wakes_everyone() {
    let (client, _, mut peer) = support::qmp(ClientOptions::default()).await;
    let client = Arc::new(client);
    let mut tasks = Vec::new();
    for _ in 0..9 {
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            client.execute_raw::<Value>("slow", json!({})).await
        }));
    }
    for _ in 0..8 {
        peer.recv_command_full().await.unwrap();
    }
    let other = client.clone();
    let oob = tokio::spawn(async move {
        other.execute_raw_oob::<Value>("query-yank", json!({})).await
    });
    let request = peer.recv_command_full().await.unwrap();
    assert!(request.oob);
    peer.send_return_with_id(json!([]), request.id).await.unwrap();
    assert_eq!(oob.await.unwrap().unwrap(), json!([]));
    // This is real client shutdown, not killing the mock server as a
    // workaround.
    client.shutdown().await;
    assert!(client.is_closed(), "shutdown waits for the driver");
    for task in tasks {
        assert!(matches!(task.await.unwrap(), Err(Error::Disconnected(_))));
    }
    assert_eq!(client.queue_depth(), 0);
    assert!(peer.recv_command().await.is_err());
}

#[tokio::test]
async fn command_deadline_includes_waiting_for_admission() {
    let (client, _, mut peer) = support::qmp(ClientOptions::default()).await;
    let client = Arc::new(client);
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let client = client.clone();
        tasks.push(tokio::spawn(async move {
            client.execute_raw::<Value>("slow", json!({})).await
        }));
    }
    for _ in 0..8 {
        peer.recv_command_full().await.unwrap();
    }
    let result = client
        .execute_raw_with_timeout::<Value>(
            "never-send",
            json!({}),
            Duration::from_millis(20),
        )
        .await;
    assert!(matches!(
        result,
        Err(Error::Timeout { phase: TimeoutPhase::BeforeDispatch, .. })
    ));
    assert!(
        !client.is_closed(),
        "timing out before dispatch must not close the session"
    );
    client.shutdown().await;
    for task in tasks {
        assert!(task.await.unwrap().is_err());
    }
}

#[tokio::test]
async fn timing_out_after_dispatch_says_so_and_closes_the_session() {
    let (client, _, mut peer) = support::qmp(ClientOptions::default()).await;
    let deadline = Duration::from_secs(60);
    let (result, ()) = tokio::join!(
        client.execute_raw_with_timeout::<Value>("slow", json!({}), deadline),
        async {
            peer.recv_command().await.unwrap();
            tokio::time::pause();
            tokio::time::advance(deadline).await;
        }
    );
    assert!(matches!(
        result,
        Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. })
    ));
    assert!(client.is_closed());
    assert!(matches!(
        &*client.closed().await,
        Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. }
    ));
}

#[qapi::qapi(command, returns = "()", allow_oob)]
struct SlowOob {}

#[tokio::test]
async fn every_call_kind_takes_a_deadline_of_its_own() {
    type Call = fn(Arc<Qmp>) -> BoxFuture<qapi_protocol::Result<()>>;
    let calls: [(&str, Call); 5] = [
        ("execute", |qmp| {
            Box::pin(async move {
                qmp.execute_with_timeout(&SlowOob {}, SHORT).await
            })
        }),
        ("execute_oob", |qmp| {
            Box::pin(async move {
                qmp.execute_oob_with_timeout(&SlowOob {}, SHORT).await
            })
        }),
        ("execute_raw", |qmp| {
            Box::pin(async move {
                qmp.execute_raw_with_timeout::<Value>("slow", json!({}), SHORT)
                    .await
                    .map(drop)
            })
        }),
        ("execute_raw_oob", |qmp| {
            Box::pin(async move {
                qmp.execute_raw_oob_with_timeout::<Value>(
                    "slow",
                    json!({}),
                    SHORT,
                )
                .await
                .map(drop)
            })
        }),
        ("execute_raw_with_fds", |qmp| {
            Box::pin(async move {
                let fd = std::fs::File::open("/dev/null").unwrap().into();
                qmp.execute_raw_with_fds_and_timeout::<Value>(
                    "getfd",
                    json!({}),
                    vec![fd],
                    SHORT,
                )
                .await
                .map(drop)
            })
        }),
    ];
    // The connection's own deadline would outlast the test.
    let options = ClientOptions::default()
        .with_command_timeout(Duration::from_secs(3600));
    for (name, call) in calls {
        let (client, _, mut peer) = support::qmp(options.clone()).await;
        let calling = async {
            tokio::join!(call(Arc::new(client)), peer.recv_command()).0
        };
        let result = tokio::time::timeout(Duration::from_secs(60), calling)
            .await
            .unwrap_or_else(|_| {
                panic!("{name} kept the connection's deadline")
            });
        // On a busy machine it can pass before the request is sent.
        assert!(
            matches!(result, Err(Error::Timeout { .. })),
            "{name}: {result:?}"
        );
    }
}

#[tokio::test]
async fn a_deadline_beyond_the_clock_is_refused_before_anything_is_sent() {
    let (client, _, mut peer) = support::qmp(ClientOptions::default()).await;
    let refused = client
        .execute_raw_with_timeout::<Value>("slow", json!({}), Duration::MAX)
        .await;
    assert!(
        matches!(
            refused,
            Err(Error::InvalidRequest(
                InvalidRequestKind::TimeoutTooLarge { .. }
            ))
        ),
        "{refused:?}"
    );
    assert!(!client.is_closed());
    drop(client);
    assert!(peer.recv_command().await.is_err(), "it was sent");
}

// The expiry of a dispatched request closes the connection. Its call reports
// the timeout, not that closure, whichever worker runs the driver. On a busy
// machine, the deadline can also pass before the request is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_call_reports_its_own_timeout_on_any_worker() {
    for _ in 0..100 {
        let (client, _, mut peer) =
            support::qmp(ClientOptions::default()).await;
        let client = Arc::new(client);
        let caller = client.clone();
        let call = tokio::spawn(async move {
            caller
                .execute_raw_with_timeout::<Value>(
                    "slow",
                    json!({}),
                    Duration::from_millis(5),
                )
                .await
        });
        let result = call.await.unwrap();
        // The connection ends here at the latest, and with it the wait for
        // a request that was never sent.
        drop(client);
        let expected = match peer.recv_command().await {
            Ok(_) => TimeoutPhase::AfterDispatch,
            Err(_) => TimeoutPhase::BeforeDispatch,
        };
        assert!(
            matches!(result, Err(Error::Timeout { phase, .. }) if phase == expected),
            "{expected:?}: {result:?}"
        );
    }
}

#[tokio::test]
async fn cancelled_unanswered_request_still_has_a_background_deadline() {
    let options =
        ClientOptions::default().with_command_timeout(Duration::from_secs(2));
    let (client, _, mut peer) = support::qmp(options).await;
    let client = Arc::new(client);
    let other = client.clone();
    let task = tokio::spawn(async move {
        other.execute_raw::<Value>("slow", json!({})).await
    });
    peer.recv_command().await.unwrap();
    task.abort();
    let _ = task.await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(3)).await;
    let reason = client.closed().await;
    assert!(matches!(
        &*reason,
        Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. }
    ));
    assert_eq!(client.queue_depth(), 0);
    assert!(
        client.execute_raw::<Value>("query-status", json!({})).await.is_err()
    );
}

#[tokio::test]
async fn event_overflow_and_dropped_receivers_do_not_break_commands() {
    let options = ClientOptions::default().with_event_capacity(2);
    let (client, events, mut peer) = support::qmp(options).await;
    let client = Arc::new(client);
    for _ in 0..10 {
        peer.send_event("STOP", json!({})).await.unwrap();
    }
    let other = client.clone();
    let call = tokio::spawn(async move {
        other.execute_raw::<Value>("ping", json!({})).await
    });
    peer.recv_command().await.unwrap();
    peer.send_return(json!({})).await.unwrap();
    call.await.unwrap().unwrap();
    assert_eq!(client.dropped_events(), 8);
    drop(events);
    peer.send_event("STOP", json!({})).await.unwrap();
    let other = client.clone();
    let call = tokio::spawn(async move {
        other.execute_raw::<Value>("ping", json!({})).await
    });
    peer.recv_command().await.unwrap();
    peer.send_return(json!({})).await.unwrap();
    call.await.unwrap().unwrap();
    assert_eq!(client.dropped_events(), 8, "no one waits for this one");
    client.shutdown().await;
}

#[tokio::test]
async fn oversized_events_are_not_retained_in_the_event_queue() {
    let options = ClientOptions::default().with_max_event_bytes(256);
    let (client, mut events, mut peer) = support::qmp(options).await;
    let client = Arc::new(client);
    peer.send_event("LARGE", json!({"data":"x".repeat(1024)})).await.unwrap();
    let other = client.clone();
    let call = tokio::spawn(async move {
        other.execute_raw::<Value>("ping", json!({})).await
    });
    peer.recv_command().await.unwrap();
    peer.send_return(json!({})).await.unwrap();
    call.await.unwrap().unwrap();
    assert_eq!(client.dropped_events(), 1);
    assert!(events.try_recv().is_none());
    client.shutdown().await;
}

#[tokio::test]
async fn a_request_cancelled_while_queued_is_never_sent() {
    use tokio::io::AsyncBufReadExt;
    let (client, _, mut reader, mut writer) =
        support::raw_qmp(ClientOptions::default()).await;
    let client = Arc::new(client);
    let other = client.clone();
    let upload = tokio::spawn(async move {
        other
            .execute_raw::<Value>(
                "upload",
                json!({"data":"x".repeat(4*1024*1024)}),
            )
            .await
    });
    // The driver is writing the upload, which the socket cannot hold, so
    // the next request waits in its queue.
    assert!(!reader.fill_buf().await.unwrap().is_empty());
    let other = client.clone();
    let cancelled = tokio::spawn(async move {
        other.execute_raw::<Value>("cancelled", json!({})).await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancelled.abort();
    let _ = cancelled.await;
    let other = client.clone();
    let after = tokio::spawn(async move {
        other.execute_raw::<Value>("after", json!({})).await
    });
    let first = support::read(&mut reader).await;
    assert_eq!(first["execute"], "upload");
    support::write(&mut writer, json!({"return":{},"id":first["id"]})).await;
    let next = support::read(&mut reader).await;
    assert_eq!(next["execute"], "after");
    support::write(&mut writer, json!({"return":{},"id":next["id"]})).await;
    upload.await.unwrap().unwrap();
    after.await.unwrap().unwrap();
    assert_eq!(client.queue_depth(), 0);
}

// Once a dispatched request has expired, the connection is done: a request
// that reaches the driver before it notices the expiry is not sent either.
#[tokio::test]
async fn no_request_is_sent_after_a_dispatched_one_expired() {
    for _ in 0..16 {
        let (client, _, mut peer) =
            support::qmp(ClientOptions::default()).await;
        let client = Arc::new(client);
        let other = client.clone();
        let expiring = tokio::spawn(async move {
            other
                .execute_raw_with_timeout::<Value>(
                    "slow",
                    json!({}),
                    Duration::from_secs(1),
                )
                .await
        });
        peer.recv_command().await.unwrap();
        tokio::time::pause();
        let other = client.clone();
        let late = tokio::spawn(async move {
            other.execute_raw::<Value>("late", json!({})).await
        });
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(matches!(
            expiring.await.unwrap(),
            Err(Error::Timeout { phase: TimeoutPhase::AfterDispatch, .. })
        ));
        assert!(late.await.unwrap().is_err());
        match peer.recv_command().await {
            Err(_) => {}
            Ok((name, _)) => {
                panic!("{name} was sent after the session expired")
            }
        }
        tokio::time::resume();
    }
}

/// A waker that notes what `look` sees when it is first woken, which is the
/// earliest that a task waiting there could look, on any runtime.
struct AtWake<T, F> {
    look: F,
    seen: OnceLock<T>,
}

impl<T, F> AtWake<T, F>
where
    T: Send + Sync + 'static,
    F: Fn() -> T + Send + Sync + 'static,
{
    /// Poll `future`, which must wait, with a waker that will `look`.
    fn on(future: Pin<&mut impl Future>, look: F) -> Arc<Self> {
        let at_wake = Arc::new(Self { look, seen: OnceLock::new() });
        let waker = Waker::from(at_wake.clone());
        assert!(future.poll(&mut Context::from_waker(&waker)).is_pending());
        at_wake
    }
}

impl<T, F> Wake for AtWake<T, F>
where
    T: Send + Sync + 'static,
    F: Fn() -> T + Send + Sync + 'static,
{
    fn wake(self: Arc<Self>) {
        self.seen.get_or_init(|| (self.look)());
    }
}

/// A client whose driver the test runs itself, with its mock peer and a
/// second handle on the peer's end of the socket.
async fn with_driver()
-> (Arc<Qmp>, QmpEvents, QmpDriver, QmpSession, Arc<UnixStream>) {
    let (client, server) = UnixStream::pair().unwrap();
    client.set_nonblocking(true).unwrap();
    server.set_nonblocking(true).unwrap();
    let handle = Arc::new(server.try_clone().unwrap());
    let from_std = tokio::net::UnixStream::from_std;
    let mut peer = QmpSession::from_stream(from_std(server).unwrap());
    let (client, ()) = tokio::join!(
        Qmp::handshake(from_std(client).unwrap(), ClientOptions::default()),
        async {
            peer.send_greeting(11, 1, 3).await.unwrap();
            peer.negotiate().await.unwrap();
        }
    );
    let (client, events, driver) = client.unwrap();
    (Arc::new(client), events, driver, peer, handle)
}

/// Whether the client closed its end of the socket: the peer's input, read
/// here to its end, has one.
fn closed_by_client(mut peer: &UnixStream) -> bool {
    let mut input = [0; 1024];
    loop {
        match peer.read(&mut input) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

#[tokio::test]
async fn the_socket_closes_before_the_events_end_and_the_closure_is_reported() {
    let (client, mut events, driver, _peer, socket) = with_driver().await;
    let mut end = pin!(async { tokio::join!(client.closed(), events.recv()) });
    let at_end = AtWake::on(end.as_mut(), move || closed_by_client(&socket));
    tokio::join!(driver, client.shutdown());
    assert_eq!(at_end.seen.get(), Some(&true));
    assert!(end.await.1.is_none());
}

// A driver is dropped with its runtime, by an abort, or as the branch of a
// `select!` that lost.
#[tokio::test]
async fn a_dropped_driver_fails_every_call_and_ends_the_events() {
    let (client, mut events, driver, mut peer, socket) = with_driver().await;
    let driver = tokio::spawn(driver);
    // One more than there are slots, so that one waits in the driver.
    let calls: Vec<_> = (0..=QMP_QUEUE_CAPACITY)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move {
                client.execute_raw::<Value>("slow", json!({})).await
            })
        })
        .collect();
    for _ in 0..QMP_QUEUE_CAPACITY {
        peer.recv_command_full().await.unwrap();
    }
    assert_eq!(client.queue_depth(), QMP_QUEUE_CAPACITY);
    let mut end = pin!(events.recv());
    let at_end = AtWake::on(end.as_mut(), move || closed_by_client(&socket));
    driver.abort();
    assert!(driver.await.unwrap_err().is_cancelled());
    assert_eq!(at_end.seen.get(), Some(&true), "the socket closes first");
    let closed = |result: qapi_protocol::Result<Value>| {
        matches!(
            result,
            Err(Error::Disconnected(reason)) if matches!(*reason, Error::Closed)
        )
    };
    for call in calls {
        assert!(closed(call.await.unwrap()));
    }
    assert!(end.await.is_none());
    assert!(client.is_closed());
    assert!(matches!(client.close_reason().as_deref(), Some(Error::Closed)));
    assert_eq!(client.queue_depth(), 0);
    assert!(closed(client.execute_raw("late", json!({})).await));
    // Nothing is left to stop, and nothing to wait for.
    client.shutdown().await;
}

#[tokio::test]
async fn dropping_the_client_ends_the_driver_and_the_events() {
    let (client, mut events, mut driver, _peer, socket) = with_driver().await;
    drop(client);
    let ended =
        tokio::time::timeout(Duration::from_secs(60), &mut driver).await;
    assert!(ended.is_ok(), "the driver still runs");
    assert!(closed_by_client(&socket));
    assert!(events.recv().await.is_none());
}

#[tokio::test]
async fn the_queue_depth_is_current_when_a_call_returns() {
    let (client, _events, mut driver, mut peer, _) = with_driver().await;
    let mut call = pin!(client.execute_raw::<Value>("ping", json!({})));
    let depth = client.clone();
    let at_reply = AtWake::on(call.as_mut(), move || depth.queue_depth());
    let answered = async {
        peer.recv_command().await.unwrap();
        assert_eq!(client.queue_depth(), 1);
        peer.send_return(json!({})).await.unwrap();
        while at_reply.seen.get().is_none() {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        () = &mut driver => panic!("the driver ended"),
        () = answered => {}
    }
    assert_eq!(at_reply.seen.get(), Some(&0));
    call.await.unwrap();
}
