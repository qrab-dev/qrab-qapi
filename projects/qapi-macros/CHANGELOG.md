# Changelog

All notable changes to `qrab-qapi-macros` are recorded here, newest first.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the version numbers follow the policy in the repository's
`docs/versioning.md`.

## Unreleased

- Unknown enum values and union discriminators, and nonempty replies
  to commands without a return value, quote escaped and bounded peer
  text in their decode errors.
- A member that a release moved between a type's own members and a
  flattened field, a union branch or a base, decodes into the field of
  the release that decoding reads the object as: the scoped peer's, or
  unscoped the newest. The type's own field takes a member of that
  release and leaves any other to the flattened field that has it. The
  type's own field took the member in every release, a branch took it
  as well and a base never, so the value failed to serialize for the
  same peer, which has the member in one place. Where no flattened
  field has the member, the type's own field keeps it as before.
- A flattened map of JSON values, a `serde_json::Map` or a `BTreeMap`
  or `HashMap` of `String` to `serde_json::Value`, holds each member
  that the type's own fields leave: also one that the type declares
  for another release only. As the payload of a union branch enum it
  no longer holds the union's own members.
- A union's branch decodes the members that the union's own fields
  leave, and no longer the whole object. A type that the macro did not
  expand decodes what it did: a branch type with its own
  `QapiFlatUnion`, or a payload inside a branch enum, the whole
  object, and a base the members that are not the struct's own.
- A union reads its discriminator before its members decode, so an
  object with a bad discriminator and another bad member reports the
  discriminator.
- The expansion asks the flattened types through `takes`, `Takes` and
  `take_member`, new items of `qrab-qapi`'s hidden `__private` module.
- The run-time deprecation warning is written to standard error without
  `eprintln!`, and dropped when it cannot be written. Where standard
  error is a pipe that nothing reads, or a file on a full disk, it
  panicked inside the serializer: on the first value with the
  deprecated item and, the `Once` poisoned, on each one after it. The
  warning is now a write to the process's standard error itself, which
  the test harness's output capture does not hold.

## 0.2.0

A new minor because `qrab-qapi` 0.2.1 adopts it: the expansion uses
items of `qrab-qapi`'s hidden `__private` module that 0.2.1 adds, and
`qrab-qapi` requires this crate exactly (docs/versioning.md).

- Unions and structs with flattened bases read the JSON object member by
  member and keep only the members that the type, its bases and its
  branches name: the others are parsed and dropped. They read the whole
  object into a `serde_json::Value` tree before, unknown members
  included, and a union copied it twice more for its branch. A union
  now hands its object to the branch instead of copying it.
- Member names and string enum values are read without an allocation
  each when the deserializer can lend the text, as `serde_json` does
  for text without escapes.
- The decode errors that quote a peer's value, an alternate that no
  variant accepts and a flattened struct given no object, show it
  escaped and bounded.

## 0.1.0

The first release.

- The `#[qapi(...)]` attribute of the types that `qrab-qapi-codegen`
  generates for `qrab-qapi`. It expands string enums, alternates, the enums
  of union branches, structs with their flattened bases and unions, and
  command and event types into Serde implementations that check the QEMU
  version lifetime of each type and member against the peer's version, and
  implements `QapiCommand` and `QapiEvent` for commands and events.
- A type or member that the newest pinned release no longer has, or
  deprecates, gets Rust `#[deprecated]` with a note naming the release.
