# Source relationship

The identified incumbent is machine-tools commit
`fa8f4160b8a7fd1560189536e231a9103a5fcb63`, `slots.py` SHA256
`f8ded8be54e1a9d92ff5ee63940051703c0804fbb2cf85eaf6a76c3912a270af`.
Its whole-slot function is at494–517, allocation/preview calls at732/652,
state projection at1063 and parent-link function at922–945. Existing native
`rust-slots-delivery` retains compatibility compute and the sole final publisher.

The controls reuse published fixture inputs and the authored legal 8.7-total
minimum counterexample. The test-only incumbent model reproduces that reached
harm; it does not assert universal Python equivalence. The original reference trace
and aggregate rotation-room output were read as evidence, never executed or
copied into this repository. No private weights, runtime records or sessions are
included. The production library has no Python, parser or external dependency.

No host/Cargo/publication integration is included. This repository establishes
neither a binding nor operating adoption. Ordered entry vectors in this library
are not a replacement JSON schema. The original resource publication signature
excludes credit, so a credit-only age increment is not itself a signature edge.

## Current production reference

Production was re-read at machine-tools
`580324186f1c086e92db7fa35244ba715bca929b`. The incumbent `slots.py` cited above
no longer exists there: it was retired by
`b30874a3137f834a9566d5e8419a88e4ae6740b7`, so the pinned file and line numbers
are historical evidence only. Ordered-part capture and repeated-minimum
normalization were resolved in `rust-slots-delivery` by
`72c8fbf2df0f87fea91131e25a5a96c882b05762`; this crate's ordered entries are not
needed for that and must not be bound to it.

Production's spare rotation, when its host configuration selects it, is its own
reducer in `rust-slots-delivery/src/inference/spare_rotation.rs`. It persists a separate
`_spare_rotation` object (schema 1: `hold_passes`, `waits`, `held`), and current
sources carry a numeric `pass_index` instead of the per-instance credit object
this candidate encodes. The candidate's tagged numeric credits therefore have no
reader, migration or rollback path in current production. See REPRESENTATION.md.

Membus v2 storage and reads (SDK lineage ancestral to Membus
`b9efc4e18f8dadc0958acf8313803fde5be7cfa8`, whose keys-only prefix scans walk a
key directory) and the qualified Codex `0.172.0` codec and rate history are used
only inside machine-tools. This crate opens no store, bus or model protocol, and
has no database, Membus or Codex dependency; `tests/boundary.rs` refuses any
package other than this crate in its manifest or lockfile.

## Stage producer relationship

`src/stage.rs` models the stage contract of machine-tools `a8d722e1063447d0f689cc1333726a02a12709c1`
(`rust-slots-delivery/src/host/stage_producer.rs`, `stage_events.rs`, `stage_sources.rs`):
the quota/rotation/demand horizons, the 60 s attestation freshness, the before/after
coverage fence, the recognized event names and demand instance normalization. It is a
pure reimplementation from read evidence, not a copy, and production does not call it.
It does not read Membus, the demand directory, provider meters or the status
executable, and it does not supply the missing demand source or account capacities that
keep the live preview incomplete. No binding or live command switch is established here.

## Native record binding relationship

`src/native.rs` models, from read evidence, the record contracts published by machine-tools
`a8d722e1063447d0f689cc1333726a02a12709c1`: `rust-slots-delivery/src/host/stage_sources.rs`
(coverage `native-source-window/v1` at `coverage/<source>`, event keys
`event/<ms:016>/<position:020>-<sha256(line)>`, demand keys `demand/<sha256(instance)>`,
quota state rows `state/<profile>` checked against the owner's receipt within 300 s),
`stage_producer.rs` (before/after coverage fence) and `storage/membus_v2.rs`
`publish_source_window` (publisher identity in coverage, version guards, exact readback).
`Plan::transaction` emits the serde wire form of Membus `src/types/core.rs` and
`src/transport/http/transaction.rs` at Membus `04a6950` (`Ack::Flush`,
`ExpectedVersion::{Absent, Version}`, `MutationOp::Put`, byte-array keys, `lease_guards`).
Rotation subjects are the owner's `pillar` field. The `native-slots-stage/v1` receipt is
defined here; production has no reader or writer for it, no host calls this module and no
live command is switched. The JSON reader/writer and SHA-256 are local, so the crate stays
dependency-free and opens no store or embedded database (FD-34).

## Grant accounting relationship

`src/grants.rs` reads, from evidence, the record contract written by lineup commit
`75970b6079b740bc740ce7cf05dd3f1ba66db69b`: `src/membus/v2/task_grant.rs` (custody
`task-grant/{id}`, `lineup.task-grant-custody.v1`, releases keyed by grant generation, the
ticket's `requester_share` and `requester_release` fields, `charged_uses` as the original
vector less the current grant's released share), `src/membus/v2/admission/records.rs`
(`meta/ranked-capacity`, `lineup.capacity-cut.v1`, vectors in units of 1/1024, native
`uses` quantities) and `src/membus/v2.rs` (`ticket/{id}`, `launch/{id}`, terminal states).
It is a pure reimplementation, not a copy; those names reach it only through the caller's
`Contract`, and the tests supply them as fixtures. The scheduler remains the only writer of
tickets, launches and custody and the only admission authority; this module accounts what it
wrote and publishes the `native-slots-grants/v1` receipt, which no production reader consumes
yet. No host calls it and no live command is switched.
