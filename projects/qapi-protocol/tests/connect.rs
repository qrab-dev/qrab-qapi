//! A listener whose backlog is full makes a connect wait, on every client:
//! until there is room, or until the connect timeout. QEMU's monitor
//! socket is such a listener while it serves one client and others already
//! wait for it.
//!
//! Every client also connects to a socket of Linux's abstract namespace,
//! which a path that begins with a NUL byte names, and refuses options that
//! cannot work.
use qapi_protocol::{
    ClientOptions, Error, InvalidRequestKind, Qmp, TimeoutPhase, async_io,
    blocking, qga::Qga, server::QmpSession,
};
use std::{
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// A listener with a backlog of zero and one connection that nobody
/// accepted, which fills it: the next connect finds no room.
struct Busy {
    _dir: tempfile::TempDir,
    path: PathBuf,
    listener: UnixListener,
    _waiting: UnixStream,
}

fn busy() -> Busy {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("busy.sock");
    let listener = UnixListener::bind(&path).unwrap();
    rustix::net::listen(&listener, 0).unwrap();
    let waiting = UnixStream::connect(&path).unwrap();
    Busy { _dir: dir, path, listener, _waiting: waiting }
}

const TIMEOUT: Duration = Duration::from_millis(80);

fn options() -> ClientOptions {
    ClientOptions::default().with_connect_timeout(TIMEOUT)
}

fn timed_out<T>(result: Result<T, Error>, start: Instant) {
    assert!(
        matches!(
            result,
            Err(Error::Timeout { phase: TimeoutPhase::Connect, .. })
        ),
        "{:?}",
        result.err()
    );
    assert!(start.elapsed() >= TIMEOUT, "the connect did not wait");
}

/// Accept the connection that waited once `delay` passed, which makes room
/// for one more, and serve that one as a QMP peer until it closes.
fn make_room(listener: UnixListener, delay: Duration) -> JoinHandle<()> {
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        let (_waited, _) = listener.accept().unwrap();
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
            assert!(matches!(session.recv_command().await, Err(Error::Closed)));
        });
    })
}

#[tokio::test]
async fn the_tokio_clients_wait_for_room_until_the_connect_timeout() {
    let busy = busy();
    let start = Instant::now();
    timed_out(Qmp::connect_with_options(&busy.path, options()).await, start);
    let start = Instant::now();
    timed_out(Qga::connect_with_options(&busy.path, options()).await, start);
}

#[test]
fn the_async_io_clients_wait_for_room_until_the_connect_timeout() {
    let busy = busy();
    smol::block_on(async {
        let start = Instant::now();
        timed_out(async_io::connect(&busy.path, options()).await, start);
        let start = Instant::now();
        timed_out(async_io::connect_qga(&busy.path, options()).await, start);
    });
}

#[test]
fn the_blocking_clients_wait_for_room_until_the_connect_timeout() {
    let busy = busy();
    let start = Instant::now();
    timed_out(
        blocking::Qmp::connect_with_options(&busy.path, options()),
        start,
    );
    let start = Instant::now();
    timed_out(
        blocking::Qga::connect_with_options(&busy.path, options()),
        start,
    );
}

/// Long enough that the first attempt of every client finds no room.
const DELAY: Duration = Duration::from_millis(100);

#[tokio::test]
async fn a_tokio_client_connects_once_there_is_room() {
    let Busy { _dir, path, listener, _waiting } = busy();
    let peer = make_room(listener, DELAY);
    let (qmp, _events) = Qmp::new(&path).await.unwrap();
    assert_eq!(qmp.version(), (11, 1, 3));
    drop(qmp);
    tokio::task::spawn_blocking(|| peer.join().unwrap()).await.unwrap();
}

#[test]
fn an_async_io_client_connects_once_there_is_room() {
    let Busy { _dir, path, listener, _waiting } = busy();
    let peer = make_room(listener, DELAY);
    smol::block_on(async {
        let (qmp, _events, driver) =
            async_io::connect(&path, ClientOptions::default()).await.unwrap();
        assert_eq!(qmp.version(), (11, 1, 3));
        // Nothing was sent: dropping the driver closes the socket.
        drop(driver);
    });
    peer.join().unwrap();
}

#[test]
fn a_blocking_client_connects_once_there_is_room() {
    let Busy { _dir, path, listener, _waiting } = busy();
    let peer = make_room(listener, DELAY);
    let qmp = blocking::Qmp::connect(&path).unwrap();
    assert_eq!(qmp.version(), (11, 1, 3));
    drop(qmp);
    peer.join().unwrap();
}

/// A listener in the abstract namespace, where QEMU listens with
/// `abstract=on`, that serves each connection as a QMP peer until it
/// closes: the path that names it, a NUL byte and then the name.
#[cfg(target_os = "linux")]
fn abstract_listener(name: &str) -> PathBuf {
    use std::os::{
        linux::net::SocketAddrExt,
        unix::{ffi::OsStrExt, net::SocketAddr},
    };
    // The name is the test's own: the namespace is the machine's.
    let name = format!("qrab-qapi-test-{}-{name}", std::process::id());
    let address = SocketAddr::from_abstract_name(&name).unwrap();
    let listener = UnixListener::bind_addr(&address).unwrap();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            listener.set_nonblocking(true).unwrap();
            let listener =
                tokio::net::UnixListener::from_std(listener).unwrap();
            loop {
                let mut session = QmpSession::accept(&listener).await.unwrap();
                session.send_greeting(11, 1, 3).await.unwrap();
                session.negotiate().await.unwrap();
                assert!(matches!(
                    session.recv_command().await,
                    Err(Error::Closed)
                ));
            }
        });
    });
    PathBuf::from(std::ffi::OsStr::from_bytes(format!("\0{name}").as_bytes()))
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_tokio_client_connects_to_an_abstract_name() {
    let path = abstract_listener("tokio");
    let (qmp, _events) = Qmp::new(&path).await.unwrap();
    assert_eq!(qmp.version(), (11, 1, 3));
}

#[cfg(target_os = "linux")]
#[test]
fn an_async_io_client_connects_to_an_abstract_name() {
    let path = abstract_listener("async-io");
    smol::block_on(async {
        let (qmp, _events, _driver) =
            async_io::connect(&path, ClientOptions::default()).await.unwrap();
        assert_eq!(qmp.version(), (11, 1, 3));
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_blocking_client_connects_to_an_abstract_name() {
    let path = abstract_listener("blocking");
    let qmp = blocking::Qmp::connect(&path).unwrap();
    assert_eq!(qmp.version(), (11, 1, 3));
}

// `Duration::MAX` does not mean "no timeout": the clock cannot hold its end.
// A Tokio channel panics without capacity, and with more than its limit.
#[tokio::test]
async fn every_client_refuses_options_that_cannot_work() {
    let default = ClientOptions::default;
    let (zero, max) = (Duration::ZERO, Duration::MAX);
    for (name, options) in [
        ("connect_timeout", default().with_connect_timeout(zero)),
        ("connect_timeout", default().with_connect_timeout(max)),
        ("handshake_timeout", default().with_handshake_timeout(zero)),
        ("handshake_timeout", default().with_handshake_timeout(max)),
        ("command_timeout", default().with_command_timeout(zero)),
        ("command_timeout", default().with_command_timeout(max)),
        ("max_message_bytes", default().with_max_message_bytes(0)),
        ("max_event_bytes", default().with_max_event_bytes(0)),
        ("event_capacity", default().with_event_capacity(0)),
        ("event_capacity", default().with_event_capacity(usize::MAX)),
    ] {
        // The peer is gone, so a client that connects fails at once.
        let stream = || tokio::net::UnixStream::pair().unwrap().0;
        let std_stream = || UnixStream::pair().unwrap().0;
        for (client, refused) in [
            (
                "Qmp",
                Qmp::from_stream_with_options(stream(), options.clone())
                    .await
                    .err(),
            ),
            (
                "Qga",
                Qga::from_stream_with_options(stream(), options.clone())
                    .await
                    .err(),
            ),
            (
                "blocking::Qmp",
                blocking::Qmp::from_stream_with_options(
                    std_stream(),
                    options.clone(),
                )
                .err(),
            ),
            (
                "blocking::Qga",
                blocking::Qga::from_stream_with_options(
                    std_stream(),
                    options.clone(),
                )
                .err(),
            ),
        ] {
            assert!(
                matches!(
                    refused,
                    Some(Error::InvalidRequest(InvalidRequestKind::Options {
                        option,
                        ..
                    })) if option == name
                ),
                "{client}, {name}: {refused:?}"
            );
        }
    }
}
