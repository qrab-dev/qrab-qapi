use qapi_protocol::{
    Error, ProtocolViolation, Qmp,
    qga::Qga,
    server::{QgaSession, QmpSession},
};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::net::UnixListener;

static COUNTER: AtomicU64 = AtomicU64::new(0);
fn unique_socket() -> String {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("/tmp/qrab-mock-{}-{}.sock", std::process::id(), id)
}

// ── Mock QMP Server Tests ──

#[tokio::test]
async fn mock_qmp_negotiate() {
    let sock = unique_socket();
    let listener = UnixListener::bind(&sock).unwrap();

    let server = tokio::spawn(async move {
        let mut session = QmpSession::accept(&listener).await.unwrap();
        session.send_greeting(11, 1, 3).await.unwrap();
        session.negotiate().await.unwrap();

        // Receive query-status
        let (name, _args) = session.recv_command().await.unwrap();
        assert_eq!(name, "query-status");
        session
            .send_return(serde_json::json!({
                "running": true,
                "status": "running"
            }))
            .await
            .unwrap();
    });

    let (qmp, _events) = Qmp::new(std::path::Path::new(&sock)).await.unwrap();
    assert_eq!(qmp.version(), (11, 1, 3));

    let status: qapi::StatusInfo =
        qmp.execute(&qapi::commands::QueryStatus::default()).await.unwrap();
    assert!(status.running);

    qmp.shutdown().await;
    server.await.unwrap();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mock_qmp_error_response() {
    let sock = unique_socket();
    let listener = UnixListener::bind(&sock).unwrap();

    let server = tokio::spawn(async move {
        let mut session = QmpSession::accept(&listener).await.unwrap();
        session.send_greeting(11, 1, 3).await.unwrap();
        session.negotiate().await.unwrap();

        let (name, _args) = session.recv_command().await.unwrap();
        assert_eq!(name, "query-status");
        session
            .send_error("GenericError", "something went wrong")
            .await
            .unwrap();
    });

    let (qmp, _events) = Qmp::new(std::path::Path::new(&sock)).await.unwrap();
    let result: Result<qapi::StatusInfo, _> =
        qmp.execute(&qapi::commands::QueryStatus::default()).await;
    match result {
        Err(e) => assert!(
            e.to_string().contains("something went wrong"),
            "Got: {}",
            e
        ),
        Ok(_) => panic!("Expected error"),
    }

    qmp.shutdown().await;
    server.await.unwrap();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mock_qmp_event() {
    let sock = unique_socket();
    let listener = UnixListener::bind(&sock).unwrap();

    let server = tokio::spawn(async move {
        let mut session = QmpSession::accept(&listener).await.unwrap();
        session.send_greeting(11, 1, 3).await.unwrap();
        session.negotiate().await.unwrap();

        // Send an event then a command response
        session.send_event("STOP", serde_json::json!({})).await.unwrap();

        let (name, _) = session.recv_command().await.unwrap();
        assert_eq!(name, "query-status");
        session
            .send_return(
                serde_json::json!({"running": false, "status": "paused"}),
            )
            .await
            .unwrap();
    });

    let (qmp, mut events) =
        Qmp::new(std::path::Path::new(&sock)).await.unwrap();

    let status: qapi::StatusInfo =
        qmp.execute(&qapi::commands::QueryStatus::default()).await.unwrap();
    assert!(!status.running);

    // The event should have been received
    let evt =
        tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(evt.event, "STOP");

    qmp.shutdown().await;
    server.await.unwrap();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mock_qmp_session_and_its_halves_are_debug() {
    let (_client, server) = tokio::net::UnixStream::pair().unwrap();
    let session = QmpSession::from_stream(server);
    assert!(format!("{session:?}").starts_with("QmpSession"));
    let (reader, writer) = session.split();
    assert_eq!(format!("{reader:?}"), "QmpReader { oob: false, .. }");
    assert!(format!("{writer:?}").starts_with("QmpWriter"));
}

// ── Mock QGA Server Tests ──

#[tokio::test]
async fn mock_qga_sync_and_ping() {
    let sock = unique_socket();
    let listener = UnixListener::bind(&sock).unwrap();

    let server = tokio::spawn(async move {
        let mut session = QgaSession::accept(&listener).await.unwrap();
        let sync_id = session.handle_sync().await.unwrap();
        assert!(sync_id != 0, "Sync ID should be non-zero");

        // Expect guest-info (auto-sent by Qga::new)
        let (name, _args) = session.recv_command().await.unwrap();
        assert_eq!(name, "guest-info");
        session
            .send_return(serde_json::json!({
                "version": "11.1.3",
                "supported_commands": [
                    {"name": "guest-ping", "enabled": true, "success-response": true},
                    {"name": "guest-info", "enabled": true, "success-response": true}
                ]
            }))
            .await
            .unwrap();

        // Expect guest-ping
        let (name, _args) = session.recv_command().await.unwrap();
        assert_eq!(name, "guest-ping");
        session.send_return(serde_json::json!({})).await.unwrap();
    });

    let mut qga = Qga::new(std::path::Path::new(&sock)).await.unwrap();
    assert_eq!(qga.version(), (11, 1, 3));

    // Execute guest-ping
    qga.execute(&qapi::qga::commands::GuestPing::default()).await.unwrap();

    server.await.unwrap();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mock_qga_session_is_debug() {
    let (_client, server) = tokio::net::UnixStream::pair().unwrap();
    let session = QgaSession::from_stream(server);
    assert!(format!("{session:?}").starts_with("QgaSession"));
}

// ── Typed replies ──
//
// These mirror the field shape that QEMU 10.1 renamed: one wire name,
// `node-name`, carried by a different Rust field on each side of the
// release. A fixture that writes the JSON by hand cannot tell the two
// apart; `send_reply` serializes for the release the mock advertised.

#[qapi::qapi(added = "1.0.0")]
struct ReplyShared {
    #[qapi(name = "node-name", added = "10.1.0")]
    node_name: Option<String>,
    #[qapi(name = "node-name", removed = "10.1.0")]
    node_name_legacy: Option<String>,
}

#[qapi::qapi(
    command,
    name = "test-reply",
    added = "1.0.0",
    returns = "ReplyShared"
)]
struct TestReply {}

/// A mock and a client over a socket pair, with the mock's greeting at
/// `version` and capabilities negotiated.
async fn paired(version: (u32, u32, u32)) -> (Qmp, QmpSession) {
    let (client, server) = tokio::net::UnixStream::pair().unwrap();
    let mut peer = QmpSession::from_stream(server);
    let (client, ()) = tokio::join!(Qmp::from_stream(client), async {
        peer.send_greeting(version.0, version.1, version.2).await.unwrap();
        peer.negotiate().await.unwrap();
    });
    (client.unwrap().0, peer)
}

#[tokio::test]
// The legacy alternate of a renamed field is what these assert on.
#[allow(deprecated)]
async fn send_reply_round_trips_the_commands_own_return_type() {
    let (client, mut peer) = paired((11, 1, 3)).await;
    let server = tokio::spawn(async move {
        assert_eq!(peer.recv_command().await.unwrap().0, "test-reply");
        peer.send_reply::<TestReply>(&ReplyShared {
            node_name: Some("iscsi-root".into()),
            node_name_legacy: None,
        })
        .await
        .unwrap();
        peer
    });
    let reply = client.execute(&TestReply::default()).await.unwrap();
    assert_eq!(reply.node_name.as_deref(), Some("iscsi-root"));
    assert_eq!(reply.node_name_legacy, None);
    client.shutdown().await;
    server.await.unwrap();
}

#[tokio::test]
// The legacy alternate of a renamed field is what these assert on.
#[allow(deprecated)]
async fn send_reply_uses_the_advertised_releases_field_for_one_wire_name() {
    // The pre-10.1 peer carries the same wire name in the legacy field, and
    // the client decodes it there.
    let (client, mut peer) = paired((10, 0, 13)).await;
    let server = tokio::spawn(async move {
        assert_eq!(peer.recv_command().await.unwrap().0, "test-reply");
        peer.send_reply::<TestReply>(&ReplyShared {
            node_name: None,
            node_name_legacy: Some("iscsi-root".into()),
        })
        .await
        .unwrap();
        peer
    });
    let reply = client.execute(&TestReply::default()).await.unwrap();
    assert_eq!(reply.node_name_legacy.as_deref(), Some("iscsi-root"));
    assert_eq!(reply.node_name, None);
    client.shutdown().await;
    server.await.unwrap();
}

#[tokio::test]
// The legacy alternate of a renamed field is what these assert on.
#[allow(deprecated)]
async fn send_reply_refuses_a_field_the_advertised_release_lacks() {
    // The drift a hand-written Value cannot catch: `node_name` does not
    // exist before 10.1, so a 10.0 mock must not be able to answer with it.
    let (client, mut peer) = paired((10, 0, 13)).await;
    let server = tokio::spawn(async move {
        assert_eq!(peer.recv_command().await.unwrap().0, "test-reply");
        let error = peer
            .send_reply::<TestReply>(&ReplyShared {
                node_name: Some("iscsi-root".into()),
                node_name_legacy: None,
            })
            .await
            .expect_err("10.0 predates the 10.1 node_name field");
        assert!(
            matches!(error, Error::Encode(_)),
            "expected an encode error, got {error:?}"
        );
        // Nothing was sent, so the mock can still answer correctly.
        peer.send_reply::<TestReply>(&ReplyShared {
            node_name: None,
            node_name_legacy: Some("iscsi-root".into()),
        })
        .await
        .unwrap();
        peer
    });
    let reply = client.execute(&TestReply::default()).await.unwrap();
    assert_eq!(reply.node_name_legacy.as_deref(), Some("iscsi-root"));
    client.shutdown().await;
    server.await.unwrap();
}

#[tokio::test]
// The legacy alternate of a renamed field is what these assert on.
#[allow(deprecated)]
async fn send_reply_refuses_to_answer_a_different_command() {
    let (client, mut peer) = paired((11, 1, 3)).await;
    let server = tokio::spawn(async move {
        assert_eq!(peer.recv_command().await.unwrap().0, "query-status");
        let error = peer
            .send_reply::<TestReply>(&ReplyShared {
                node_name: Some("iscsi-root".into()),
                node_name_legacy: None,
            })
            .await
            .expect_err("the session received query-status, not test-reply");
        assert!(
            matches!(
                error,
                Error::Protocol(ProtocolViolation::UnexpectedCommand {
                    expected: "test-reply",
                    ref found,
                    oob: false,
                    ..
                }) if found == "query-status"
            ),
            "expected an unexpected-command violation, got {error:?}"
        );
        peer.send_error("GenericError", "not answering").await.unwrap();
        peer
    });
    let status = client
        .execute_raw::<serde_json::Value>("query-status", serde_json::json!({}))
        .await;
    assert!(status.is_err(), "the mock answered with an error reply");
    client.shutdown().await;
    server.await.unwrap();
}

/// A command whose return type is not `()` and still encodes as null.
/// Hand-written because the generated types have no such return type: the
/// point is that only `()` is answered with `{}`.
#[derive(serde::Serialize, Default)]
struct TestNullable {}

impl qapi::QapiCommand for TestNullable {
    type Returns = Option<u32>;
    const NAME: &'static str = "test-nullable";
    const AVAILABLE_SINCE: (u32, u32, u32) = (1, 0, 0);
}

#[qapi::qapi(command, name = "test-void", added = "1.0.0", returns = "()")]
struct TestVoid {}

#[qapi::qapi(
    command,
    name = "test-oob",
    added = "1.0.0",
    returns = "ReplyShared",
    allow_oob
)]
struct TestOob {}

#[tokio::test]
async fn send_reply_answers_a_void_command_the_way_qemu_does() {
    // `()` is what serde writes as null; QEMU sends {} for a command that
    // returns nothing, and a fixture must not state a reply QEMU never sends.
    let (client, mut peer) = paired((11, 1, 3)).await;
    let server = tokio::spawn(async move {
        assert_eq!(peer.recv_command().await.unwrap().0, "test-void");
        peer.send_reply::<TestVoid>(&()).await.unwrap();
        peer
    });
    let raw: serde_json::Value =
        client.execute_raw("test-void", serde_json::json!({})).await.unwrap();
    assert_eq!(raw, serde_json::json!({}), "a void reply is an empty object");
    assert!(!raw.is_null(), "and must not be null");
    client.shutdown().await;
    server.await.unwrap();
}

#[tokio::test]
#[allow(deprecated)]
async fn send_reply_with_id_answers_pipelined_commands_out_of_order() {
    let (client, mut peer) = paired((11, 1, 3)).await;
    let server = tokio::spawn(async move {
        // Read both before answering either, then answer in reverse.
        let first = peer.recv_command_full().await.unwrap();
        let second = peer.recv_command_full().await.unwrap();
        assert_eq!(
            (first.name.as_str(), second.name.as_str()),
            ("test-reply", "test-reply")
        );
        peer.send_reply_with_id::<TestReply>(
            &ReplyShared {
                node_name: Some("second".into()),
                node_name_legacy: None,
            },
            second.id.clone(),
        )
        .await
        .unwrap();
        peer.send_reply_with_id::<TestReply>(
            &ReplyShared {
                node_name: Some("first".into()),
                node_name_legacy: None,
            },
            first.id.clone(),
        )
        .await
        .unwrap();
        peer
    });
    // Each caller must get the reply tagged with its own request's id.
    let command = TestReply::default();
    let (a, b) =
        tokio::join!(client.execute(&command), client.execute(&command));
    let (a, b) = (a.unwrap(), b.unwrap());
    let mut names =
        [a.node_name.clone().unwrap(), b.node_name.clone().unwrap()];
    names.sort();
    assert_eq!(names, ["first".to_owned(), "second".to_owned()]);
    client.shutdown().await;
    server.await.unwrap();
}

#[tokio::test]
#[allow(deprecated)]
async fn send_reply_answers_an_out_of_band_command() {
    let (client, mut peer) = paired((11, 1, 3)).await;
    let server = tokio::spawn(async move {
        let command = peer.recv_command_full().await.unwrap();
        assert_eq!(command.name, "test-oob");
        assert!(command.oob, "the client sent it out of band");
        peer.send_reply::<TestOob>(&ReplyShared {
            node_name: Some("oob-node".into()),
            node_name_legacy: None,
        })
        .await
        .unwrap();
        peer
    });
    let reply = client.execute_oob(&TestOob::default()).await.unwrap();
    assert_eq!(reply.node_name.as_deref(), Some("oob-node"));
    client.shutdown().await;
    server.await.unwrap();
}

#[tokio::test]
#[allow(deprecated)]
async fn the_writer_half_from_split_replies_typed() {
    let (client, peer) = paired((11, 1, 3)).await;
    // The greeting recorded the release on the writer, so the half that
    // split hands out can still serialize for it.
    let (mut reader, mut writer) = peer.split();
    let server = tokio::spawn(async move {
        let command = reader.recv_command_full().await.unwrap();
        assert_eq!(command.name, "test-reply");
        writer
            .send_reply_with_id::<TestReply>(
                &ReplyShared {
                    node_name: Some("from-the-writer".into()),
                    node_name_legacy: None,
                },
                command.id.clone(),
            )
            .await
            .unwrap();
        (reader, writer)
    });
    let reply = client.execute(&TestReply::default()).await.unwrap();
    assert_eq!(reply.node_name.as_deref(), Some("from-the-writer"));
    client.shutdown().await;
    server.await.unwrap();
}

#[tokio::test]
async fn a_guest_agent_replies_typed_at_the_version_it_reports() {
    let sock = unique_socket();
    let listener = UnixListener::bind(&sock).unwrap();
    let server = tokio::spawn(async move {
        let mut session = QgaSession::accept(&listener).await.unwrap();
        session.handle_sync().await.unwrap();
        assert_eq!(session.recv_command().await.unwrap().0, "guest-info");
        // guest-info stays hand-written: it is the agent's version oracle,
        // and set_version records the version it just reported.
        session.set_version(11, 1, 3);
        session
            .send_return(serde_json::json!({
                "version": "11.1.3",
                "supported_commands": [
                    {"name": "guest-ping", "enabled": true, "success-response": true},
                    {"name": "guest-info", "enabled": true, "success-response": true}
                ]
            }))
            .await
            .unwrap();
        // guest-ping returns nothing, so this also proves the void reply.
        assert_eq!(session.recv_command().await.unwrap().0, "guest-ping");
        session
            .send_reply::<qapi::qga::commands::GuestPing>(&())
            .await
            .unwrap();
        session
    });
    let mut qga = Qga::new(std::path::Path::new(&sock)).await.unwrap();
    assert_eq!(qga.version(), (11, 1, 3));
    qga.execute(&qapi::qga::commands::GuestPing::default()).await.unwrap();
    server.await.unwrap();
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn a_guest_agent_refuses_a_typed_reply_before_it_reports_a_version() {
    let sock = unique_socket();
    let listener = UnixListener::bind(&sock).unwrap();
    let server = tokio::spawn(async move {
        let mut session = QgaSession::accept(&listener).await.unwrap();
        session.handle_sync().await.unwrap();
        assert_eq!(session.recv_command().await.unwrap().0, "guest-info");
        // The name is checked before the version, so answering the wrong
        // command reports that rather than the missing version.
        let wrong = session
            .send_reply::<qapi::qga::commands::GuestPing>(&())
            .await
            .expect_err("guest-info is not guest-ping");
        assert!(
            matches!(
                wrong,
                Error::Protocol(ProtocolViolation::UnexpectedCommand {
                    expected: "guest-ping",
                    ..
                })
            ),
            "expected an unexpected-command violation, got {wrong:?}"
        );
        // Answer guest-info without recording a version.
        session
            .send_return(serde_json::json!({
                "version": "11.1.3",
                "supported_commands": [
                    {"name": "guest-ping", "enabled": true, "success-response": true},
                    {"name": "guest-info", "enabled": true, "success-response": true}
                ]
            }))
            .await
            .unwrap();
        assert_eq!(session.recv_command().await.unwrap().0, "guest-ping");
        // Now the name matches, and an agent that recorded no version
        // cannot serialize for one: it says so instead of guessing.
        let error = session
            .send_reply::<qapi::qga::commands::GuestPing>(&())
            .await
            .expect_err("no version was recorded");
        assert!(
            matches!(
                error,
                Error::Protocol(ProtocolViolation::MissingGreeting)
            ),
            "expected a missing-greeting violation, got {error:?}"
        );
    });
    let mut qga = Qga::new(std::path::Path::new(&sock)).await.unwrap();
    let _ = qga.execute(&qapi::qga::commands::GuestPing::default()).await;
    server.await.unwrap();
    let _ = std::fs::remove_file(&sock);
}

/// The `{}` reply belongs to `()` alone. A return type that encodes as
/// null carries its own null, which is a value the peer would send.
#[tokio::test]
async fn only_a_unit_return_type_is_answered_with_an_empty_object() {
    let (client, peer) = paired((11, 1, 3)).await;
    let peer = tokio::spawn(async move {
        let mut peer = peer;
        peer.recv_command_full().await.unwrap();
        peer.send_reply::<TestNullable>(&None).await.unwrap();
        peer
    });
    let raw: serde_json::Value = client
        .execute_raw("test-nullable", serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(raw, serde_json::Value::Null, "its null is a value");
    client.shutdown().await;
    peer.await.unwrap();
}
