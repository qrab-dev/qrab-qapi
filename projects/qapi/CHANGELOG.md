# Changelog

All notable changes to `qrab-qapi` are recorded here, newest first. The
format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
the version numbers follow the policy in the repository's
`docs/versioning.md`. Each entry names the QEMU baseline, the newest QEMU
release that its types are generated from.

## Unreleased

The generated sources are unchanged.

- Decode errors for unknown enum values and union discriminators,
  and unexpected command return values, escape and bound peer text.
- A member that QEMU moved between a union's own members and its
  branches decodes into one of the two fields: the one that has it in
  the scoped peer's release, or unscoped in the newest. It decoded into
  both, and the value could then not be serialized for that peer:
  `blockdev-add` arguments with `aio`, decoded as a current peer sends
  them, failed with `EncodeError::Unavailable` for
  `BlockdevOptions.aio`. The types this fixes are `BlockdevOptions`
  (`aio`, its own member until 2.8, then of the file drivers'
  branches), `CpuInfo` (`pc`, `nip`, `npc` and `PC`, its own until 2.6,
  then of the branches), `SchemaInfo` (`features`, of the object and
  command branches until 5.0, then its own) and `SevInfo` (`handle` and
  `policy`, its own until 9.1, then of the `sev` branch). A value
  outside its lifetime that no branch has, as in a recorded reply of
  another release, stays in the type's own field.
- `device_add` decoded for a 2.8 peer keeps `bus` in `arguments`: 2.8
  does not declare it, and the `bus` field starts at 2.9.
- An object whose discriminator and another member are both invalid is
  refused with the discriminator's error, where it was refused with
  the other member's.
- A deprecation warning that cannot be written to standard error, a
  pipe that nothing reads or a file on a full disk, is dropped. It
  panicked inside the serializer, for every value with the deprecated
  item from then on. The line goes to the process's standard error
  itself, so a test harness that captures output no longer holds it.
- Requires the `qrab-qapi-macros` release whose expansion does the
  above.

## 0.2.1

QEMU baseline: 11.1.4. The generated sources are unchanged.

- Decoding a union or a struct with flattened bases keeps only the
  members that it names. An unknown member that a guest agent pads a
  reply with no longer becomes a `serde_json::Value` tree several times
  its size: an 8 MiB `guest-get-cpustats` reply padded so peaked at
  385 MiB, and now decodes in the memory of a plain struct.
  `query-qmp-schema` decodes in about half the time. A type that names
  no members, such as the free-form arguments of `device_add`, keeps
  every member, as before.
- Member names decode without an allocation each, so a large reply such
  as `qom-list-types` decodes as fast as an equivalent `serde` derive.
- Decode errors that quote a peer's value show it escaped and bounded,
  at most 512 bytes, and an array where an object belongs is named as
  an array instead of quoted.
- Requires `qrab-qapi-macros` 0.2.0 exactly, whose expansion does the
  above, and `qrab-qapi-core` 0.1.1.

## 0.2.0

QEMU baseline: 11.1.4.

- Breaking: QEMU 11.1.4 makes `VhostStatus`'s `protocol-features`
  optional, present only for vhost-user devices, so
  `VhostStatus::protocol_features` is now `Option<VhostDeviceProtocols>`,
  added in 11.1.4. The required shape of QEMU 7.2.0 to 11.1.3 stays as
  `protocol_features_legacy`, marked "removed in QEMU 11.1.4". Decoding
  `x-query-virtio-status` from an 11.1.4 peer no longer fails when the
  field is absent.
- QEMU 10.0.16 is pinned too; it changes no type.
- The `schema-docs` feature requires `qrab-qapi-codegen` 0.2.0, whose
  embedded pins are the ones these sources are generated from.

## 0.1.1

QEMU baseline: 11.1.3.

- The runtime moves to the new crate `qrab-qapi-core`: the traits
  `QapiCommand`, `PreconfigSafe` and `QapiEvent`, the version contexts and
  `parse_qga_version`. This crate requires it and re-exports every item at
  the same path, so code that names them through `qapi::` does not change.

## 0.1.0

The first release. QEMU baseline: 11.1.3.

- QMP and guest agent (QGA) types generated from the QAPI schemas of every
  stable QEMU release that `qrab-qapi-codegen` pins: QMP from QEMU 1.0, where
  its schema first appears, and QGA from 0.15, through 11.1.3. Every command,
  event, type, field and variant records the releases that have it, and
  serialization for a peer refuses what the peer's release lacks.
- Rust `#[deprecated]` follows the baseline: what QEMU 11.1.3 no longer has
  is marked "removed in QEMU X", and what it deprecates "deprecated since
  QEMU X".
- Every generated struct and enum is `#[non_exhaustive]`. A struct whose
  fields are all `Option`, or that has none, implements `Default`; any other
  struct has `new`, which takes its non-`Option` fields in declaration order.
- The `QapiCommand`, `QapiEvent`, `PreconfigSafe` and `QapiFlatUnion` traits,
  and the version contexts of serialization: `with_version`, `to_value` with
  its `EncodeError`, `set_qemu_version` and `parse_qga_version`.
- The opt-in `schema-docs` feature: with `QRAB_QAPI_SCHEMA_DOCS` set as well,
  the build regenerates the types with QEMU's GPL-2.0-or-later schema
  documentation, for local reading only.
