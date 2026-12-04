//! Compile a command whose newer return type its older one is on the wire
//! from a release, as `query-target`'s `QemuTargetInfo` is `TargetInfo`
//! from 3.0: the enum of both, whose newer variant starts at that release.
mod common;
use common::{generate, git, run_fixture, write_module};
use std::path::{Path, PathBuf};

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

/// A QEMU tree in `repo` with a tag for each release, whose schema follows
/// `common`.
fn releases(repo: &Path, common: &str, releases: &[(&str, &str)]) {
    std::fs::create_dir_all(repo.join("qapi")).unwrap();
    git(repo, &["init", "-q"]);
    for (tag, schema) in releases {
        std::fs::write(
            repo.join("qapi/qapi-schema.json"),
            format!("{common}\n{schema}"),
        )
        .unwrap();
        git(repo, &["add", "."]);
        git(
            repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                tag,
            ],
        );
        git(repo, &["tag", tag]);
    }
}

#[test]
fn a_coalesced_return_type_is_the_returns_type_of_a_build_from_its_release() {
    let workspace = workspace();
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("schema");
    releases(
        &repo,
        "{'enum':'Arch','data':['x86','arm']}",
        &[
            (
                "v5.0.0",
                "{'struct':'TargetInfo','data':{'arch':'str'}}
                 {'command':'query-target','returns':'TargetInfo'}",
            ),
            (
                "v6.0.0",
                "{'struct':'TargetInfo','data':{'arch':'Arch'}}
                 {'command':'query-target','returns':'TargetInfo'}",
            ),
            (
                "v10.1.0",
                "{'struct':'QemuTargetInfo','data':{'arch':'Arch'}}
                 {'command':'query-target','returns':'QemuTargetInfo'}",
            ),
        ],
    );
    let output = generate(&repo, &["v5.0.0", "v6.0.0", "v10.1.0"]).unwrap();
    assert!(
        output.commands.contains(
            r#"#[qapi(returns(added = "6.0.0", value = "QemuTargetInfo"))]"#
        ),
        "{}",
        output.commands
    );
    let fixture = temp.path().join("fixture");
    write_module(&fixture.join("src/generated"), output);
    let prelude = r#"
use qapi::{QapiCommand, with_version};
mod generated;
pub use generated::*;
use generated::commands::QueryTarget;
type Returns = <QueryTarget as QapiCommand>::Returns;
fn decode(version: (u32, u32, u32), arch: &str) -> Returns {
    with_version(version, || serde_json::from_value(serde_json::json!({ "arch": arch }))).unwrap()
}
"#;
    // The full history keeps the enum, whose newer variant starts where the
    // types agree.
    run_fixture(
        &workspace,
        &fixture,
        &format!(
            "{prelude}{}",
            r#"
fn main() {
    use generated::commands::QueryTargetReturns;
    assert!(matches!(decode((5, 0, 0), "x86"), QueryTargetReturns::V5_0_0(TargetInfo { .. })));
    match decode((9, 2, 0), "arm") {
        QueryTargetReturns::V6_0_0(QemuTargetInfo { arch: Arch::Arm }) => {}
        other => panic!("{other:?}"),
    }
}
"#
        ),
    );
}

/// A return type renamed in two releases running: each name returns from
/// the release of the one before it, and the type that then changes keeps
/// its own.
#[test]
fn return_types_renamed_in_successive_releases_keep_their_order() {
    let workspace = workspace();
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("schema");
    releases(
        &repo,
        "",
        &[
            (
                "v9.0.0",
                "{'struct':'InfoA','data':{'a':'int'}}
                 {'command':'query-info','returns':'InfoA'}",
            ),
            (
                "v9.1.0",
                "{'struct':'InfoB','data':{'a':'int'}}
                 {'command':'query-info','returns':'InfoB'}",
            ),
            (
                "v9.2.0",
                "{'struct':'InfoC','data':{'a':'int'}}
                 {'command':'query-info','returns':'InfoC'}",
            ),
            (
                "v10.0.0",
                "{'struct':'InfoD','data':{'a':'int','b':'str'}}
                 {'command':'query-info','returns':'InfoD'}",
            ),
        ],
    );
    let output =
        generate(&repo, &["v9.0.0", "v9.1.0", "v9.2.0", "v10.0.0"]).unwrap();
    let history: Vec<&str> = output
        .commands
        .lines()
        .filter(|line| line.starts_with("#[qapi(returns"))
        .collect();
    assert_eq!(
        history,
        [
            r#"#[qapi(returns = "InfoD")]"#,
            r#"#[qapi(returns(added = "9.0.0", value = "InfoB"))]"#,
            r#"#[qapi(returns(added = "9.1.0", value = "InfoC"))]"#,
            r#"#[qapi(returns(added = "10.0.0", value = "InfoD"))]"#,
            r#"#[qapi(returns_enum = "QueryInfoReturns")]"#,
        ]
    );
    let fixture = temp.path().join("fixture");
    write_module(&fixture.join("src/generated"), output);
    run_fixture(
        &workspace,
        &fixture,
        r#"
use qapi::{QapiCommand, with_version};
mod generated;
pub use generated::*;
use generated::commands::{QueryInfo, QueryInfoReturns};
type Returns = <QueryInfo as QapiCommand>::Returns;
fn decode(version: (u32, u32, u32), reply: serde_json::Value) -> Returns {
    with_version(version, || serde_json::from_value(reply)).unwrap()
}
fn main() {
    use serde_json::json;
    assert!(matches!(
        decode((9, 0, 0), json!({"a": 1})),
        QueryInfoReturns::V9_0_0(InfoB { a: 1 })
    ));
    for version in [(9, 1, 0), (9, 2, 0)] {
        assert!(matches!(
            decode(version, json!({"a": 2})),
            QueryInfoReturns::V9_1_0(InfoC { a: 2 })
        ));
    }
    match decode((10, 0, 0), json!({"a": 3, "b": "x"})) {
        QueryInfoReturns::V10_0_0(InfoD { a: 3, b }) => assert_eq!(b, "x"),
        other => panic!("{other:?}"),
    }
}
"#,
    );
}
