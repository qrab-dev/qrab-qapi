//! A flattened struct or a union buffers only the members it, its bases or
//! its branches name: a peer's unknown member is skipped as it is read.
use qapi::{
    __private::{QapiMembers, deserialize_object},
    QapiFlatUnion, RunState,
    commands::DeviceAdd,
    qga::{GuestCpuStats, GuestCpuStatsBranch, commands::GuestFstrimReturns},
};
use serde_json::json;

fn knows_a_and_b(wire: &str) -> bool {
    matches!(wire, "a" | "b")
}

#[test]
fn only_known_members_are_kept() {
    let map = deserialize_object(
        &mut serde_json::Deserializer::from_str(
            r#"{"a": 1, "pad": [[[0, 0, {"x": "y"}]]], "b": {"c": 2}}"#,
        ),
        "S",
        knows_a_and_b,
    )
    .unwrap();
    assert_eq!(serde_json::Value::Object(map), json!({"a": 1, "b": {"c": 2}}));
}

#[test]
fn anything_but_an_object_names_what_it_found() {
    for (json, found) in [
        ("3", "3"),
        ("[1,\"x\", [2]]", "an array"),
        ("\"s\"", "\"s\""),
        ("null", "null"),
        ("true", "true"),
        ("-1.5", "-1.5"),
    ] {
        let error = deserialize_object(
            &mut serde_json::Deserializer::from_str(json),
            "S",
            knows_a_and_b,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with(&format!("S: expected an object, found {found}")),
            "{json}: {error}"
        );
    }
}

#[test]
fn a_union_knows_its_members_and_each_branch_s() {
    assert!(GuestCpuStats::knows("type"));
    assert!(GuestCpuStats::knows("user"));
    assert!(GuestCpuStatsBranch::knows("idle"));
    assert!(!GuestCpuStats::knows("pad"));
}

#[test]
fn a_padded_guest_reply_decodes_without_its_padding() {
    let reply = json!([{
        "type": "linux", "cpu": 3, "user": 1, "nice": 2, "system": 4,
        "idle": 5, "pad": vec![0; 100_000],
    }]);
    let stats: Vec<GuestCpuStats> = qapi::with_version((10, 2, 0), || {
        serde_json::from_str(&reply.to_string())
    })
    .unwrap();
    match &stats[..] {
        [
            GuestCpuStats {
                u: Some(GuestCpuStatsBranch::Linux(linux)), ..
            },
        ] => {
            assert_eq!((linux.cpu, linux.user, linux.idle), (3, 1, 5));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn free_form_members_are_all_kept() {
    // `device_add` flattens a map of the arguments beyond the schema, which
    // has no member list: every member stays.
    let add: DeviceAdd = qapi::with_version((10, 2, 0), || {
        serde_json::from_value(json!({
            "driver": "virtio-net-pci", "id": "net0", "netdev": "tap0",
            "mac": "52:54:00:12:34:56",
        }))
    })
    .unwrap();
    let arguments = add.arguments.unwrap();
    assert_eq!(arguments["netdev"], "tap0");
    assert_eq!(arguments["mac"], "52:54:00:12:34:56");
}

fn long_peer_text() -> String {
    format!("peer\n\u{1b}\u{202e}{}", "x".repeat(100_000))
}

fn assert_bounded_error(error: serde_json::Error) {
    let message = error.to_string();
    assert!(!message.contains(['\n', '\u{1b}', '\u{202e}']));
    assert!(message.len() < 1_024, "error retained {} bytes", message.len());
    assert!(message.contains("peer"));
    assert!(message.contains("more bytes"));
}

#[test]
fn unknown_enum_value_quotes_bounded_peer_text() {
    assert_bounded_error(
        serde_json::from_value::<RunState>(json!(long_peer_text()))
            .unwrap_err(),
    );
}

#[test]
fn unknown_union_discriminator_quotes_bounded_peer_text() {
    let error = qapi::with_version((10, 2, 0), || {
        GuestCpuStatsBranch::deserialize_variant(
            &long_peer_text(),
            serde_json::Map::new(),
        )
    })
    .unwrap_err();
    assert_bounded_error(error);
}

#[test]
fn unexpected_unit_return_quotes_bounded_peer_text() {
    let error = qapi::with_version((1, 2, 0), || {
        serde_json::from_value::<GuestFstrimReturns>(
            json!({"unexpected":long_peer_text()}),
        )
    })
    .unwrap_err();
    assert_bounded_error(error);
}
