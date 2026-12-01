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

Run `cargo test -j 4 --offline --locked --all-targets` with the committed
dependency-free lockfile. Windows MSVC builds need an existing configured MSVC/SDK
environment; this library selects or installs no compiler toolchain. Reuse the
crate's `target/` directory for builds and keep test logs separately. The controls
discriminate an identified incumbent starvation cycle, tenure churn, compatibility inputs,
capacity/minimum precedence, rounding, preview, numeric migration/rollback and
stopped/unknown/absent distinctions. They do not execute Python or operating data.
