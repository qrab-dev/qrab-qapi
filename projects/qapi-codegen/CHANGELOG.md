# Changelog

All notable changes to `qrab-qapi-codegen` are recorded here, newest first.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the version numbers follow the policy in the repository's
`docs/versioning.md`.

## Unreleased

The output for the pinned QEMU releases is unchanged.

- A command whose return type is renamed in two or more releases, each
  new type the same on the wire as the one before, keeps its return
  types in order, each from the release that the one before it starts
  in. The second coalescing used a position that the first had made
  stale: the generator panicked with an index out of bounds, or wrote a
  return type with the release of another.
- A command that names a struct of its own Rust name as its arguments
  in some of the struct's releases only, with other arguments in the
  rest, is one command type with a `Command` suffix over its whole
  lifetime, and the struct is data alone. The struct was a command too,
  under the struct's name as its wire name or with the lifetime of the
  struct, beside a second command type for the other releases.

## 0.2.0

- The embedded `qemu-versions.lock` pins QEMU 10.0.16 and 11.1.4, the new
  newest pin, so the default output is the `qrab-qapi` 0.2.0 sources.
  `qrab-qapi` 0.2.0 requires this release exactly.

## 0.1.0

The first release.

- A parser of QEMU's QAPI schema language for every stable QEMU release
  pinned in the embedded `qemu-versions.lock`, from 0.15.0 through 11.1.3,
  following the grammar of each release.
- The generator: it lowers each release to a Rust IR, merges the releases
  into one registry in which every type, field, variant and command flag
  carries its QEMU version lifetime, and writes the QMP and QGA modules of
  `qrab-qapi`. The library's API is `unified::generate`, with the release
  pins of `versions` and the errors they report.
- The `qapi-codegen` command line: `--qga` for the guest agent schema,
  `--versions-file` for another set of releases and `--schema-docs` for
  QEMU's schema documentation as rustdoc, whose output must not be
  published.
