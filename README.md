# Slots (`slots-allocator`)

> **Status: Active dependency-free contract library (`native`) + unadopted root policy candidate (`Allocator`, `slot_holders`).**
> - **Active in production:** `machine-tools/rust-slots-delivery` (and installed `slots` / `slots-host` binaries) actively pins `slots-allocator` and consumes `slots_allocator::native` (`SOURCE_WINDOW_PROTOCOL`, `BindError`, `Record`, `decode_source_window`) for typed Membus v2 source-window binding and protocol validation.
> - **Unadopted policy candidate:** Live whole-slot allocation, preview, compatibility computation, and final publication remain owned by `machine-tools/rust-slots-delivery`. The root `Allocator` / `slot_holders` policy candidate is retained as a standalone reference implementation and control suite; do not mix its tagged-credit state with production state without an explicit migration covering preview, committed allocation, and publication.

This focused, dependency-free Rust library provides pure, I/O-free native source-window contracts (`native`), pass snapshot/grant/cache/deadline/reservation modules (`stage`, `grants`, `cache`, `deadline`, `reservation`), and the unadopted whole-slot allocation reference (`Allocator`, `slot_holders`). It performs no I/O, launches no work, and selects no operating policy or caller.

`Allocator::new(tenure)` requires an explicit positive policy choice. Its
`whole_slots(parts, credit, minimums, order)` method returns slots and numeric
credit. Ordered entry vectors represent the identified incumbent caller's objects,
which `machine-tools` has since retired; current production has no binding for
the root `Allocator` / `slot_holders` candidate (historical `SOURCE.md` and `REPRESENTATION.md` were retired into
Membus `repo-slots`). Discard the returned credit for a
preview; persist it only with the legitimate committed pass. Consult Membus
`repo-slots` before considering a binding or migration for `Allocator`.

`slot_holders` consumes already-resolved instance and parent identities. It drops
only children with supplied `ConfirmedStopped` evidence. Its observation enum is
a consumer boundary, not a canonical runtime reader or authentication mechanism.
The canonical runtime adapter and production caller binding for `slot_holders` remain unadopted.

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
an unknown pool capacity). `Snapshot::canonical`, `digest` and `stage::parity` compare
two `stage::Snapshot` values for deterministic parity (with capacity-relative `free` and
`draining`); comparing against a live target-relative producer requires a host-supplied
projection that maps its inputs into a `Snapshot` and keeps target-relative fields distinct.
Pool, profile, subject and instance names are opaque caller strings; no subject string
is reserved. The rotation hold summary (`RotationCounts::holds`, the canonical
`rotations.holds`) counts a hold whose event names no subject under `"?"`, the same key
as a hold that names `"?"` itself, while the retained rotation rows keep an absent
subject (`null`) apart from every name. `Snapshot::hold_identities` reads those rows over
the whole rotation window and reports unattributed holds separately from holds keyed by
each exact subject, including `""` and `"?"`, each with its count and first and last
times. It is computed on request and adds nothing to the canonical stage text, its
digest or the `native-slots-stage/v1` receipt. The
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
body that advances the single `stage/receipt` record (`native-slots-stage/v1`) while
fencing the source coverage and caller state versions it read: the
receipt names its owner, the replaced receipt version, every source coverage version,
the caller snapshot version and digest, and the SHA-256 of the embedded canonical
stage. A first receipt is guarded `Absent`; later ones are guarded at the version read,
and a receipt owned by another owner, at the same or a later clock, in another
protocol, not in canonical form, or whose stage no longer matches its digest is
refused. `native::confirm` accepts a commit only with the exact planned bytes read
back at the committed versions. Identical inputs plan identical bytes.

`grants` accounts submit-and-sleep agent-slot release apart from the compute grant a
dispatched job keeps. An agent may carry its own agent unit inside a build or test job's
vector; after the scheduler records a job-keyed handoff and releases that share from the
job's current grant (job key, grant generation and fence attempt), the payload keeps the
rest of its original vector and the freed unit can admit another agent. The host reads the
scheduler's capacity cut and its ticket, launch and custody rows at one Membus v2 read
sequence; every key layout, schema and state name arrives through the caller's
`grants::Contract`. `grants::account` reports `occupied_agent_slots`,
`sleeping_handed_off_agents` (distinct requesters with no share still charged) and
`retained_compute_grants` separately, with configured capacity, external capacity,
original demand, released shares and measured occupancy, and per-job phases
(`plain`, `foreground`, `handed-off`, `released`, `waiting`, `settled`). It refuses any
inconsistency among the rows read: a ticket that uncharges a share no custody release
covers, a custody release the ticket still charges, a release filed under another
generation, fenced to another attempt or ahead of the current grant, custody whose ticket
was not read, custody holding another requester, share or original vector, and any
snapshot whose charges do not balance; hosts verify completeness against the scheduler's
running ticket set with `grants::account_with_running_census`. `grants::plan` publishes
one guarded `grants/receipt` record (`native-slots-grants/v1`) fenced on both the receipt
and the committed versions of every capacity, ticket, launch and custody row accounted,
carrying the canonical accounting, its digest and each job's phase change since the
replaced receipt, which records when a handoff and a release took effect. Replaying an
unchanged snapshot, as after a requester crash, a repeated release or a host restart
between commit and confirmation, plans `Current` and writes nothing only while a valid
receipt of the same owner whose digest matches the accounting survives at the receipt
key. With no resident receipt the same snapshot plans `Initial` under an `Absent` guard
and publishes a new receipt, refused when its canonical bytes exceed
`grants::MAX_RECEIPT_BYTES` (4 MiB). The new receipt keeps the accounting, custody
handoff and release times included, but names no predecessor and records every job's
phase change from nothing: equal accounting cannot reconstruct the replaced receipt's
version or the phase changes it recorded. `grants::confirm` accepts only the exact bytes
at the committed (or still-resident) version.

Run `cargo test -j 4 --offline --locked --all-targets` with the committed
dependency-free lockfile. Windows MSVC builds need an existing configured MSVC/SDK
environment; this library selects or installs no compiler toolchain. Reuse the
crate's `target/` directory for builds and keep test logs separately. The allocator controls
discriminate an identified incumbent starvation cycle, tenure churn, compatibility inputs,
capacity/minimum precedence, rounding, preview, numeric migration/rollback and
stopped/unknown/absent distinctions. They do not execute Python or operating data. `tests/stage.rs` covers stage
coverage, windows, demand, pools, refusals, canonical parity and rotation hold identity,
pinning the canonical text and v1 receipt bytes of a stage whose holds name no subject,
`""`, `"?"` and repeated names; `tests/native.rs`
covers native record binding, caller snapshots, stage receipt transitions and every
fail-closed mismatch, and carries holds naming no subject, `"?"` and `""` through native
acquisition, planning, receipt parsing and confirmed readback, refusing cross-confirmation
once their times swap; `tests/grants.rs` drives a scheduler model through handoff, release,
re-grant, capacity changes and requester crashes before and after handoff and release, and
checks the accounting identities, single release per generation and receipt idempotency,
and that a lost receipt republishes `Initial` without its predecessor or recorded phase
changes; `tests/boundary.rs` also refuses file, process, network, clock and
embedded database use in library sources, retired and barred names in library and test
sources, and any scheduler name in library sources.

Architecture, contracts, and module relationships for this repository are maintained natively in Membus (`repo-slots`).
