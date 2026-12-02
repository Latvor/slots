# Slots allocator candidate (Archived)

> **Status: Archived / unadopted pure policy candidate.** Superseded in production by
> `machine-tools/rust-slots-delivery`, which owns live slot allocation, preview,
> compatibility computation, and final publication. This crate is retained only as
> a standalone reference implementation and control suite; do not adopt or mix it
> with production state without an explicit migration covering preview, committed
> allocation, and publication.

This focused, dependency-free Rust library evaluates whole-slot allocation and
consumes supplied parent links and stopped observations. It performs no I/O,
launches no work and selects no operating policy or caller. The source is an
archived, unadopted candidate, not an installed production replacement.

`Allocator::new(tenure)` requires an explicit positive policy choice. Its
`whole_slots(parts, credit, minimums, order)` method returns slots and numeric
credit. Ordered entry vectors represent the identified incumbent caller's objects,
which machine-tools has since retired; current production has no binding for
this candidate (see [SOURCE.md](SOURCE.md)). Discard the returned credit for a
preview; persist it only with the legitimate committed pass. See
[REPRESENTATION.md](REPRESENTATION.md) before considering a binding or migration.

`slot_holders` consumes already-resolved instance and parent identities. It drops
only children with supplied `ConfirmedStopped` evidence. Its observation enum is
a consumer boundary, not a canonical runtime reader or authentication mechanism.
The canonical runtime adapter and actual caller adoption remain unavailable.

`stage::produce` is a pure stage snapshot producer for one pass clock. The caller
reads each owner's coverage attestation, the quota and rotation event windows, demand
rows and inference pool measurements, then the attestations again, under its own pass
lock, and supplies them in memory. The producer refuses a stage whose coverage moved
between the two reads, keeps only recognized events inside each window (quota 1 h,
rotation 2 h, demand 180 s), keys demand by normalized instance and orders everything
canonically. A source is covered only by a complete attestation reaching back over its
horizon and ending at most 60 s before the clock; an absent attestation never certifies
an empty window. Incomplete stages are still produced for previews, but
`Snapshot::require_complete` refuses them with every gap (for example absent demand or
an unknown pool capacity). `Snapshot::canonical`, `digest` and `stage::parity` let a
caller compare a native stage with an existing producer before switching a live
command. Pool, profile, subject and instance names are opaque caller strings. The
module opens no store, bus, file, process or clock; reading the sources, holding the
pass lock and switching any scheduled command remain the host's job.

`native` binds operating quota caller snapshots and stage transitions to the native
Membus v2 record contracts without holding a bus client. The host supplies each read
record's namespace, key, exact value bytes and committed version. `native::bind`
accepts only the owners' `native-source-window/v1` coverage at `coverage/<source>`
and rows at the keys those owners derive (`event/<ms>/<position>-<sha256>`,
`demand/<sha256(instance)>`); a foreign, duplicated, re-keyed, renamed or zero-version
record, a coverage record naming another source, a fence that moved between reads, or
a demand prefix that differs from its attested row count refuses the whole bind.
`native::caller_snapshot` binds the quota owner's `state/<profile>` projections,
fenced by `coverage/quota-state`, to one pass clock and refuses absent, incomplete,
stale (over 300 s), ahead, moved, empty or miscounted state. `native::plan` turns a
complete stage and a caller snapshot from the same clock into one guarded `/v2/tx`
body that advances the single `stage/receipt` record (`native-slots-stage/v1`): the
receipt names its owner, the replaced receipt version, every source coverage version,
the caller snapshot version and digest, and the SHA-256 of the embedded canonical
stage. A first receipt is guarded `Absent`; later ones are guarded at the version read,
and a receipt owned by another owner, at the same or a later clock, in another
protocol, not in canonical form, or whose stage no longer matches its digest is
refused. `native::confirm` accepts a commit only with the exact planned bytes read
back at the committed versions. Identical inputs plan identical bytes.

Run `cargo test -j 4 --offline --locked --all-targets` with the committed
dependency-free lockfile. Windows MSVC builds need an existing configured MSVC/SDK
environment; this library selects or installs no compiler toolchain. Reuse the
crate's `target/` directory for builds and keep test logs separately. The allocator controls
discriminate an identified incumbent starvation cycle, tenure churn, compatibility inputs,
capacity/minimum precedence, rounding, preview, numeric migration/rollback and
stopped/unknown/absent distinctions. They do not execute Python or operating data. `tests/stage.rs` covers stage
coverage, windows, demand, pools, refusals and canonical parity; `tests/native.rs`
covers native record binding, caller snapshots, stage receipt transitions and every
fail-closed mismatch; `tests/boundary.rs` also refuses file, process, network, clock and
embedded database use in library sources and retired names in library and test sources.
