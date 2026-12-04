//! A member that a release moved between a struct and one of its
//! flattened fields decodes into one of them: the one of the peer's
//! release, so that the value encodes for that peer again.

// The tests use items and members of older releases, which the newest
// release no longer has and which are therefore deprecated.
#![allow(deprecated)]

use qapi::__private::{QapiMembers, Takes};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

const NEWEST: (u32, u32, u32) = (11, 1, 4);

/// Decode `wire` as a peer of `version` sent it, and check that the value
/// encodes to `wire` for that peer.
#[track_caller]
fn round_trip<T: DeserializeOwned + Serialize>(
    version: (u32, u32, u32),
    wire: &Value,
) -> T {
    let value: T =
        qapi::with_version(version, || serde_json::from_value(wire.clone()))
            .unwrap();
    assert_eq!(&qapi::to_value(version, &value).unwrap(), wire);
    value
}

/// Decode `wire` as a peer of `version` sent it, or outside a version
/// scope.
#[track_caller]
fn decode<T: DeserializeOwned>(
    version: Option<(u32, u32, u32)>,
    wire: &Value,
) -> T {
    match version {
        Some(version) => {
            qapi::with_version(version, || serde_json::from_value(wire.clone()))
        }
        None => serde_json::from_value(wire.clone()),
    }
    .unwrap()
}

/// Decode `wire` outside a version scope, and check that the value encodes
/// to `wire` for the newest release.
#[track_caller]
fn unscoped_round_trip<T: DeserializeOwned + Serialize>(wire: &Value) -> T {
    let value: T = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(&qapi::to_value(NEWEST, &value).unwrap(), wire);
    value
}

#[test]
fn a_member_that_moved_into_a_branch_decodes_where_the_peer_has_it() {
    // QEMU 9.1 made `SevInfo` a union and moved `handle` and `policy`
    // into its `sev` branch.
    let before = json!({
        "enabled": true, "api-major": 1, "api-minor": 2, "build-id": 3,
        "state": "running", "handle": 4, "policy": 5,
    });
    let mut after = before.clone();
    after["sev-type"] = json!("sev");

    let info: qapi::SevInfo = round_trip((9, 0, 0), &before);
    assert_eq!((info.handle, info.policy), (Some(4), Some(5)));
    assert!(info.u.is_none());

    let in_the_branch = |info: qapi::SevInfo| {
        assert_eq!((info.handle, info.policy), (None, None));
        let Some(qapi::SevInfoBranch::Sev(guest)) = info.u else {
            panic!("{:?}", info.u)
        };
        assert_eq!((guest.handle, guest.policy), (4, 5));
    };
    in_the_branch(round_trip((9, 1, 0), &after));
    in_the_branch(round_trip(NEWEST, &after));
    in_the_branch(unscoped_round_trip(&after));

    // `CpuInfo` got its union, with the program counter in the branch of
    // each architecture, in 2.6.
    let before = json!({
        "CPU": 0, "current": true, "halted": false, "thread_id": 7,
        "qom_path": "/machine/unattached/device[0]", "pc": 4096,
    });
    let mut after = before.clone();
    after["arch"] = json!("x86");
    let info: qapi::CpuInfo = round_trip((2, 5, 0), &before);
    assert_eq!(info.pc, Some(4096));
    assert!(info.u.is_none());
    let info: qapi::CpuInfo = round_trip((2, 12, 0), &after);
    assert_eq!(info.pc, None);
    assert!(matches!(
        info.u,
        Some(qapi::CpuInfoBranch::X86(qapi::CpuInfoX86 { pc: 4096, .. }))
    ));
}

#[test]
fn a_branch_does_not_take_the_member_that_its_union_has() {
    // `aio` was a member of every `BlockdevOptions` until 2.8, which gave
    // it to the `file` branch and its like.
    let wire = json!({"driver": "file", "filename": "/x.img", "aio": "native"});
    let file_aio = |options: &qapi::BlockdevOptions| match options.u.as_deref()
    {
        Some(qapi::BlockdevOptionsBranch::File(file)) => file.aio.clone(),
        other => panic!("{other:?}"),
    };
    let options: qapi::BlockdevOptions = round_trip((2, 7, 0), &wire);
    assert!(matches!(options.aio, Some(qapi::BlockdevAioOptions::Native)));
    assert!(file_aio(&options).is_none());
    for options in [
        round_trip::<qapi::BlockdevOptions>((2, 8, 0), &wire),
        round_trip(NEWEST, &wire),
        unscoped_round_trip(&wire),
    ] {
        assert!(options.aio.is_none());
        assert!(matches!(
            file_aio(&options),
            Some(qapi::BlockdevAioOptions::Native)
        ));
    }

    // The other way around: 5.0 moved `features` from the `object` and
    // `command` branches of `SchemaInfo` into the union itself.
    let object = json!({
        "name": "T", "meta-type": "object", "members": [], "features": ["f"],
    });
    let features = |info: &qapi::SchemaInfo| match &info.u {
        Some(qapi::SchemaInfoBranch::Object(object)) => object.features.clone(),
        Some(qapi::SchemaInfoBranch::Command(command)) => {
            command.features.clone()
        }
        other => panic!("{other:?}"),
    };
    let info: qapi::SchemaInfo = round_trip((4, 2, 0), &object);
    assert!(info.features.is_none());
    assert_eq!(features(&info), Some(vec!["f".to_owned()]));
    for info in [
        round_trip::<qapi::SchemaInfo>((5, 0, 0), &object),
        round_trip(NEWEST, &object),
        unscoped_round_trip(&object),
    ] {
        assert_eq!(info.features, Some(vec!["f".to_owned()]));
        assert!(features(&info).is_none());
    }
    let command = json!({
        "name": "c", "meta-type": "command", "arg-type": "a",
        "ret-type": "r", "allow-oob": false, "features": ["f"],
    });
    let info: qapi::SchemaInfo = round_trip((4, 2, 0), &command);
    assert!(info.features.is_none());
    assert_eq!(features(&info), Some(vec!["f".to_owned()]));
    let info: qapi::SchemaInfo = round_trip(NEWEST, &command);
    assert_eq!(info.features, Some(vec!["f".to_owned()]));
    assert!(features(&info).is_none());
}

#[test]
fn a_command_decoded_from_a_current_peer_encodes_for_it() {
    // The nested `file` child holds `aio`, which the options around it
    // had until 2.8.
    let wire = json!({
        "driver": "qcow2", "node-name": "n0",
        "file": {"driver": "file", "filename": "/x.img", "aio": "native"},
    });
    round_trip::<qapi::commands::BlockdevAdd>((10, 0, 0), &wire);
    unscoped_round_trip::<qapi::commands::BlockdevAdd>(&wire);
}

#[test]
fn a_recorded_reply_keeps_the_member_that_no_branch_takes() {
    // Unscoped decoding reads the newest shape, in which `handle` is the
    // `sev` branch's. A reply recorded before 9.1 has no `sev-type`, so no
    // branch: the removed member holds the value instead of dropping it.
    let recorded = json!({
        "enabled": true, "api-major": 1, "api-minor": 2, "build-id": 3,
        "state": "running", "handle": 4, "policy": 5,
    });
    let info: qapi::SevInfo = serde_json::from_value(recorded).unwrap();
    assert_eq!((info.handle, info.policy), (Some(4), Some(5)));
    assert!(info.u.is_none());

    // So does `aio` next to a driver whose branch never had it.
    let recorded = json!({
        "driver": "null-co", "aio": "threads",
    });
    let options: qapi::BlockdevOptions =
        serde_json::from_value(recorded).unwrap();
    assert!(matches!(options.aio, Some(qapi::BlockdevAioOptions::Threads)));
}

#[test]
fn a_free_form_map_takes_the_argument_that_the_peer_does_not_model() {
    // `device_add` models `bus` from 2.9 on. Before, it was one of the
    // arguments that the schema left out.
    let wire = json!({"driver": "e1000", "id": "net0", "bus": "pci.0"});
    let command: qapi::commands::DeviceAdd = round_trip((2, 8, 0), &wire);
    assert!(command.bus.is_none());
    assert_eq!(
        command.arguments.map(Value::Object),
        Some(json!({"bus": "pci.0"}))
    );
    for command in [
        round_trip::<qapi::commands::DeviceAdd>((2, 9, 0), &wire),
        unscoped_round_trip(&wire),
    ] {
        assert_eq!(command.bus.as_deref(), Some("pci.0"));
        assert!(command.arguments.is_none_or(|arguments| arguments.is_empty()));
    }
}

#[test]
fn a_type_says_how_it_holds_a_member_of_an_object() {
    let object = |value: Value| match value {
        Value::Object(object) => object,
        other => panic!("{other}"),
    };
    let empty = serde_json::Map::new();
    qapi::with_version((9, 1, 0), || {
        let takes = |wire, branch| {
            qapi::SevInfoBranch::takes(wire, Some(branch), &empty)
        };
        assert_eq!(takes("handle", "sev"), Takes::Member);
        assert_eq!(takes("handle", "sev-snp"), Takes::Nothing);
        assert_eq!(takes("snp-policy", "sev"), Takes::Nothing);
        assert_eq!(takes("pad", "sev"), Takes::Nothing);
        // A struct answers for the branch that the object selects.
        let takes = |wire, object: &serde_json::Map<String, Value>| {
            qapi::SevInfo::takes(wire, None, object)
        };
        let sev = object(json!({"sev-type": "sev"}));
        let snp = object(json!({"sev-type": "sev-snp"}));
        assert_eq!(takes("handle", &sev), Takes::Member);
        assert_eq!(takes("handle", &snp), Takes::Nothing);
        assert_eq!(takes("snp-policy", &snp), Takes::Member);
        // An object that names no branch has none, and neither has one
        // whose tag does not decode.
        assert_eq!(takes("handle", &empty), Takes::Nothing);
        let unknown = object(json!({"sev-type": "other"}));
        assert_eq!(takes("handle", &unknown), Takes::Nothing);
    });
    qapi::with_version((9, 0, 0), || {
        // The struct's own member, whatever the object says.
        let sev = object(json!({"sev-type": "sev"}));
        assert_eq!(qapi::SevInfo::takes("handle", None, &sev), Takes::Member);
        assert_eq!(qapi::SevInfo::takes("pad", None, &sev), Takes::Nothing);
    });
    qapi::with_version((4, 2, 0), || {
        let takes = qapi::SchemaInfoObject::takes("features", None, &empty);
        assert_eq!(takes, Takes::Member);
        let takes =
            qapi::SchemaInfoBranch::takes("features", Some("object"), &empty);
        assert_eq!(takes, Takes::Member);
    });
    qapi::with_version((5, 0, 0), || {
        let takes = qapi::SchemaInfoObject::takes("features", None, &empty);
        assert_eq!(takes, Takes::Nothing);
        let takes =
            qapi::SchemaInfoBranch::takes("features", Some("object"), &empty);
        assert_eq!(takes, Takes::Nothing);
        // The union's own member.
        let takes = qapi::SchemaInfo::takes("features", None, &empty);
        assert_eq!(takes, Takes::Member);
    });
    // Unscoped, the members of the newest release.
    let takes = qapi::SchemaInfoObject::takes("features", None, &empty);
    assert_eq!(takes, Takes::Nothing);
    let takes = qapi::SchemaInfoObject::takes("members", None, &empty);
    assert_eq!(takes, Takes::Member);
    // A free-form map holds whatever is left.
    let takes = <serde_json::Map<String, Value>>::takes("any", None, &empty);
    assert_eq!(takes, Takes::Rest);
    let takes = qapi::commands::DeviceAdd::takes("any", None, &empty);
    assert_eq!(takes, Takes::Rest);
    let takes = qapi::commands::DeviceAdd::takes("driver", None, &empty);
    assert_eq!(takes, Takes::Member);
}

// The pinned history has neither of the next two moves: a member with two
// representations of its own that then moves into a branch, and a member
// that moves into a flattened base.

#[qapi::qapi]
enum Tag {
    #[qapi(name = "sized")]
    Sized,
    #[qapi(name = "plain")]
    Plain,
}

#[qapi::qapi]
struct SizedBranch {
    #[qapi(added = "5.0.0")]
    size: Option<u64>,
}

#[qapi::qapi]
struct PlainBranch {
    label: Option<String>,
}

#[qapi::qapi(union_branch)]
enum Branch {
    #[qapi(name = "sized")]
    Sized(SizedBranch),
    #[qapi(name = "plain")]
    Plain(PlainBranch),
}

#[qapi::qapi]
struct Resized {
    #[qapi(discriminator)]
    kind: Tag,
    #[qapi(added = "2.0.0", removed = "5.0.0")]
    size: Option<u64>,
    #[qapi(name = "size", removed = "2.0.0")]
    size_legacy: Option<String>,
    #[qapi(flatten, union)]
    u: Option<Branch>,
}

#[test]
fn the_representations_of_a_member_leave_its_name_to_a_branch() {
    let value: Resized =
        round_trip((1, 0, 0), &json!({"kind": "sized", "size": "big"}));
    assert_eq!(value.size_legacy.as_deref(), Some("big"));
    let wire = json!({"kind": "sized", "size": 3});
    let value: Resized = round_trip((2, 0, 0), &wire);
    assert_eq!(value.size, Some(3));
    assert!(matches!(value.u, Some(Branch::Sized(SizedBranch { size: None }))));
    // From 5.0 on, and unscoped in the newest release, neither
    // representation is the struct's.
    for value in
        [round_trip::<Resized>((5, 0, 0), &wire), unscoped_round_trip(&wire)]
    {
        assert_eq!((value.size, value.size_legacy.as_deref()), (None, None));
        assert!(matches!(
            value.u,
            Some(Branch::Sized(SizedBranch { size: Some(3) }))
        ));
    }
    // The branch of the other tag has no such member, and the peer's
    // release no representation: the value is refused, as it is for a
    // struct that has the name alone.
    let error = qapi::with_version((5, 0, 0), || {
        serde_json::from_value::<Resized>(json!({"kind": "plain", "size": 3}))
    })
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Resized.size is not available in QEMU 5.0.0"
    );
}

#[qapi::qapi]
struct Base {
    id: i64,
    #[qapi(added = "3.0.0")]
    label: Option<String>,
}

#[qapi::qapi]
struct Derived {
    #[qapi(removed = "3.0.0")]
    label: Option<String>,
    #[qapi(flatten)]
    base: Base,
}

#[test]
fn a_member_that_moved_into_a_base_decodes_where_the_peer_has_it() {
    let wire = json!({"id": 1, "label": "x"});
    let value: Derived = round_trip((2, 0, 0), &wire);
    assert_eq!(value.label.as_deref(), Some("x"));
    assert!(value.base.label.is_none());
    let value: Derived = round_trip((3, 0, 0), &wire);
    assert!(value.label.is_none());
    assert_eq!(value.base.label.as_deref(), Some("x"));
    let value: Derived = serde_json::from_value(wire).unwrap();
    assert!(value.label.is_none());
    assert_eq!(value.base.label.as_deref(), Some("x"));
}

#[qapi::qapi(simple_union(removed = "6.2.0"))]
struct Nested {
    #[qapi(name = "type", discriminator)]
    kind: Tag,
    #[qapi(removed = "2.0.0")]
    label: Option<String>,
    #[qapi(flatten, union)]
    u: Option<Branch>,
}

#[test]
fn a_branch_under_data_takes_no_member_of_the_object_around_it() {
    // In the layout of a simple union the branch's `label` is a member of
    // `data`. The one beside it is the struct's, which keeps a value that
    // no flattened field takes.
    let wire = json!({
        "type": "plain", "label": "outer", "data": {"label": "inner"},
    });
    let value: Nested =
        qapi::with_version((3, 0, 0), || serde_json::from_value(wire)).unwrap();
    assert_eq!(value.label.as_deref(), Some("outer"));
    assert!(matches!(
        value.u,
        Some(Branch::Plain(PlainBranch { label: Some(ref label) })) if label == "inner"
    ));
    // In the flat layout the branch has the name.
    let value: Nested =
        round_trip((7, 0, 0), &json!({"type": "plain", "label": "inner"}));
    assert!(value.label.is_none());
    assert!(matches!(
        value.u,
        Some(Branch::Plain(PlainBranch { label: Some(ref label) })) if label == "inner"
    ));
}

/// A branch type written by hand, which does not name its members.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
enum ByHand {
    Sized(serde_json::Map<String, Value>),
}

impl qapi::QapiFlatUnion for ByHand {
    fn deserialize_variant(
        discriminator: &str,
        map: serde_json::Map<String, Value>,
    ) -> Result<Self, serde_json::Error> {
        assert_eq!(discriminator, "sized");
        Ok(Self::Sized(map))
    }
}

#[qapi::qapi]
struct Custom {
    #[qapi(discriminator)]
    kind: Tag,
    id: i64,
    #[qapi(removed = "5.0.0")]
    size: Option<i64>,
    #[qapi(flatten, union)]
    u: Option<ByHand>,
}

#[test]
fn a_branch_type_written_by_hand_decodes_the_whole_object() {
    // The expansion cannot ask such a type for its members, so the branch
    // has the object as the peer sent it, the discriminator and the
    // struct's members included, and the struct keeps its own.
    let wire = json!({"kind": "sized", "id": 1, "size": 2, "more": true});
    let Value::Object(object) = wire.clone() else { unreachable!() };
    for version in [Some((4, 0, 0)), Some((5, 0, 0)), None] {
        let value: Custom = decode(version, &wire);
        assert_eq!((value.id, value.size), (1, Some(2)), "{version:?}");
        assert_eq!(value.u, Some(ByHand::Sized(object.clone())), "{version:?}");
    }
}

/// A branch payload written by hand, which reads the discriminator.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ReadsKind {
    #[serde(skip_serializing)]
    kind: String,
    other: i64,
}

#[qapi::qapi(union_branch)]
enum ReadsKindBranch {
    #[qapi(name = "sized")]
    Sized(ReadsKind),
    #[qapi(name = "plain")]
    Plain(PlainBranch),
}

#[qapi::qapi]
struct Read {
    #[qapi(discriminator)]
    kind: Tag,
    id: i64,
    #[qapi(flatten, union)]
    u: Option<ReadsKindBranch>,
}

#[test]
fn a_branch_payload_written_by_hand_decodes_the_whole_object() {
    // Nor can the expansion ask a payload that a branch enum of its own
    // holds.
    let value: Read =
        unscoped_round_trip(&json!({"kind": "sized", "id": 1, "other": 3}));
    assert_eq!(value.id, 1);
    let Some(ReadsKindBranch::Sized(payload)) = value.u else {
        panic!("the branch is `sized`")
    };
    assert_eq!(payload, ReadsKind { kind: "sized".to_owned(), other: 3 });
    // The branch beside it names its members, and decodes those.
    let value: Read =
        unscoped_round_trip(&json!({"kind": "plain", "id": 1, "label": "l"}));
    assert!(matches!(
        value.u,
        Some(ReadsKindBranch::Plain(PlainBranch { label: Some(ref label) })) if label == "l"
    ));
}

/// A flattened base written by hand.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ByHandBase {
    id: i64,
}

#[qapi::qapi]
struct OverByHandBase {
    #[qapi(removed = "3.0.0")]
    label: Option<String>,
    #[qapi(added = "3.0.0")]
    note: Option<String>,
    #[qapi(flatten)]
    base: ByHandBase,
}

#[test]
fn a_base_written_by_hand_takes_no_member_of_the_struct() {
    // The struct's fields keep their values, also outside their
    // lifetimes, and the base decodes the rest.
    let wire = json!({"id": 1, "label": "x", "note": "n"});
    for version in [Some((2, 0, 0)), Some((3, 0, 0)), None] {
        let value: OverByHandBase = decode(version, &wire);
        assert_eq!(
            (value.label.as_deref(), value.note.as_deref()),
            (Some("x"), Some("n")),
            "{version:?}"
        );
        assert_eq!(value.base, ByHandBase { id: 1 }, "{version:?}");
    }
}

#[qapi::qapi]
enum SubTag {
    #[qapi(name = "p1")]
    P1,
    #[qapi(name = "p2")]
    P2,
}

#[qapi::qapi]
struct HasX {
    #[qapi(added = "3.0.0")]
    x: Option<i64>,
}

#[qapi::qapi]
struct NoX {
    y: Option<i64>,
}

#[qapi::qapi(union_branch)]
enum Inner {
    #[qapi(name = "p1")]
    P1(HasX),
    #[qapi(name = "p2")]
    P2(NoX),
}

#[qapi::qapi]
struct Mid {
    #[qapi(discriminator)]
    sub: SubTag,
    #[qapi(flatten, union)]
    u: Option<Inner>,
}

#[qapi::qapi(union_branch)]
enum Outer {
    #[qapi(name = "sized")]
    Inside(Mid),
    #[qapi(name = "plain")]
    Plain(PlainBranch),
}

#[qapi::qapi]
struct Top {
    #[qapi(discriminator)]
    kind: Tag,
    #[qapi(removed = "3.0.0")]
    x: Option<i64>,
    #[qapi(flatten, union)]
    u: Option<Outer>,
}

#[qapi::qapi]
struct OverMid {
    #[qapi(removed = "3.0.0")]
    x: Option<i64>,
    #[qapi(flatten)]
    base: Mid,
}

#[test]
fn a_union_inside_a_flattened_field_takes_the_members_of_its_branch() {
    // 3.0 moved `x` from the struct into the `p1` branch of the union
    // inside its branch, or inside its base.
    let inside = |mid: &Mid| match &mid.u {
        Some(Inner::P1(branch)) => branch.x,
        Some(Inner::P2(_)) => None,
        None => panic!("the object names a branch"),
    };
    let top = |value: &Top| match &value.u {
        Some(Outer::Inside(mid)) => (value.x, inside(mid)),
        _ => panic!("the object names the branch `sized`"),
    };
    let p1 = json!({"kind": "sized", "sub": "p1", "x": 1});
    assert_eq!(top(&round_trip((2, 0, 0), &p1)), (Some(1), None));
    assert_eq!(top(&round_trip((3, 0, 0), &p1)), (None, Some(1)));
    assert_eq!(top(&unscoped_round_trip(&p1)), (None, Some(1)));
    // The `p2` branch has no `x`, so the struct keeps the value of an
    // object that a peer before 3.0 sent.
    let p2 = json!({"kind": "sized", "sub": "p2", "x": 1});
    assert_eq!(top(&round_trip((2, 0, 0), &p2)), (Some(1), None));
    for version in [Some((3, 0, 0)), None] {
        assert_eq!(top(&decode(version, &p2)), (Some(1), None), "{version:?}");
    }

    let over = |value: &OverMid| (value.x, inside(&value.base));
    let p1 = json!({"sub": "p1", "x": 1});
    assert_eq!(over(&round_trip((2, 0, 0), &p1)), (Some(1), None));
    assert_eq!(over(&round_trip((3, 0, 0), &p1)), (None, Some(1)));
    assert_eq!(over(&unscoped_round_trip(&p1)), (None, Some(1)));
    let p2 = json!({"sub": "p2", "x": 1});
    assert_eq!(over(&round_trip((2, 0, 0), &p2)), (Some(1), None));
    for version in [Some((3, 0, 0)), None] {
        assert_eq!(over(&decode(version, &p2)), (Some(1), None), "{version:?}");
    }
}

#[qapi::qapi]
struct NeedsSize {
    size: u64,
}

#[qapi::qapi(union_branch)]
enum NeedsBranch {
    #[qapi(name = "sized", removed = "5.0.0")]
    Sized(NeedsSize),
    #[qapi(name = "plain")]
    Plain(PlainBranch),
}

#[qapi::qapi]
struct OwnNewer {
    #[qapi(discriminator)]
    kind: Tag,
    #[qapi(added = "5.0.0")]
    size: Option<u64>,
    #[qapi(flatten, union)]
    u: Option<NeedsBranch>,
}

#[test]
fn a_member_that_the_struct_and_its_branch_both_have_decodes_into_both() {
    // 5.0 removed the `sized` branch, which required `size`, and gave the
    // struct a `size`.
    let wire = json!({"kind": "sized", "size": 3});
    let value: OwnNewer = round_trip((4, 0, 0), &wire);
    assert!(value.size.is_none());
    assert!(matches!(value.u, Some(NeedsBranch::Sized(NeedsSize { size: 3 }))));
    // Unscoped decoding reads the branch of an object that a peer before
    // 5.0 sent, and the struct's member is one of the newest release. No
    // release has both, and neither goes without the value: the object
    // decodes as it did before the members left the branch's object.
    let value: OwnNewer = decode(None, &wire);
    assert_eq!(value.size, Some(3));
    assert!(matches!(value.u, Some(NeedsBranch::Sized(NeedsSize { size: 3 }))));
}

#[qapi::qapi]
enum Arch {
    #[qapi(name = "sized")]
    Sized,
    #[qapi(name = "plain")]
    Plain,
}

#[qapi::qapi]
struct ArchBranch {
    arch: String,
}

#[qapi::qapi(union_branch)]
enum LaterArch {
    #[qapi(name = "sized", added = "6.0.0")]
    Sized(ArchBranch),
    #[qapi(name = "sized", removed = "6.0.0")]
    SizedLegacy(SizedBranch),
    #[qapi(name = "plain")]
    Plain(PlainBranch),
}

#[qapi::qapi]
struct FormerTag {
    #[qapi(discriminator(removed = "3.0.0"), removed = "6.0.0")]
    arch: Option<Arch>,
    #[qapi(discriminator, added = "3.0.0")]
    target: Option<Tag>,
    #[qapi(flatten, union)]
    u: Option<LaterArch>,
}

#[test]
fn a_former_discriminator_leaves_its_name_to_a_branch() {
    // `arch` selected the branch until 3.0 and left the struct in 6.0,
    // which gave the `sized` branch a member of that name: a string that
    // is no `Arch`.
    let wire = json!({"target": "sized", "arch": "any"});
    for value in
        [round_trip::<FormerTag>((6, 0, 0), &wire), unscoped_round_trip(&wire)]
    {
        assert!(value.arch.is_none());
        assert!(matches!(
            value.u,
            Some(LaterArch::Sized(ArchBranch { ref arch })) if arch == "any"
        ));
    }
    // Before, it is the discriminator, and then a member like any other.
    let value: FormerTag =
        round_trip((2, 0, 0), &json!({"arch": "plain", "label": "l"}));
    assert!(matches!(value.arch, Some(Arch::Plain)));
    assert!(matches!(value.u, Some(LaterArch::Plain(_))));
    let value: FormerTag =
        round_trip((4, 0, 0), &json!({"target": "plain", "arch": "sized"}));
    assert!(matches!(value.arch, Some(Arch::Sized)));
    assert!(matches!(value.u, Some(LaterArch::Plain(_))));
}

#[qapi::qapi]
struct Labelled {
    id: i64,
    label: Option<String>,
}

#[qapi::qapi]
struct OverLabelled {
    label: Option<String>,
    #[qapi(flatten)]
    base: Labelled,
}

#[test]
fn a_member_that_the_struct_and_its_base_both_have_decodes_into_the_struct() {
    // No release has both, so no schema says which holds the value: the
    // struct's field decodes it and the base the rest, as before.
    let wire = json!({"id": 1, "label": "x"});
    for value in [
        round_trip::<OverLabelled>((4, 0, 0), &wire),
        unscoped_round_trip(&wire),
    ] {
        assert_eq!(value.label.as_deref(), Some("x"));
        assert_eq!(value.base.id, 1);
        assert!(value.base.label.is_none());
    }
}

#[qapi::qapi(union_branch)]
enum FreeBranch {
    #[qapi(name = "sized")]
    Sized(serde_json::Map<String, Value>),
    #[qapi(name = "plain")]
    Plain(PlainBranch),
}

#[qapi::qapi]
struct Free {
    #[qapi(discriminator)]
    kind: Tag,
    id: i64,
    #[qapi(removed = "5.0.0")]
    size: Option<i64>,
    #[qapi(flatten, union)]
    u: Option<FreeBranch>,
}

#[test]
fn a_free_form_branch_holds_the_members_that_the_struct_leaves() {
    // A branch that is a map of JSON values holds each member that is none
    // of the struct's in the peer's release, so the value encodes for the
    // peer again: `size` is the struct's until 5.0, and then one of the
    // members that the map holds.
    let wire = json!({"kind": "sized", "id": 1, "size": 2, "more": true});
    let rest = |value: &Free| match &value.u {
        Some(FreeBranch::Sized(rest)) => Value::Object(rest.clone()),
        other => panic!("{other:?}"),
    };
    let value: Free = round_trip((4, 0, 0), &wire);
    assert_eq!(value.size, Some(2));
    assert_eq!(rest(&value), json!({"more": true}));
    for value in
        [round_trip::<Free>((5, 0, 0), &wire), unscoped_round_trip(&wire)]
    {
        assert!(value.size.is_none());
        assert_eq!(rest(&value), json!({"size": 2, "more": true}));
    }
}

#[qapi::qapi]
struct OverTypedMap {
    #[qapi(removed = "3.0.0")]
    flag: Option<bool>,
    #[qapi(flatten)]
    rest: std::collections::BTreeMap<String, String>,
}

#[test]
fn a_map_of_another_type_takes_no_member_of_the_struct() {
    // Only a map of JSON values holds a member of any type. A map of
    // strings is a base written by hand: the struct's field keeps its
    // value, also outside its lifetime, and the map decodes the rest.
    let wire = json!({"flag": true, "name": "n"});
    for version in [Some((2, 0, 0)), Some((3, 0, 0)), None] {
        let value: OverTypedMap = decode(version, &wire);
        assert_eq!(value.flag, Some(true), "{version:?}");
        assert_eq!(
            value.rest,
            [("name".to_owned(), "n".to_owned())].into(),
            "{version:?}"
        );
    }
}
