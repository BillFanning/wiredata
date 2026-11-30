# Core reliability redesign

**Status:** Proposal awaiting approval; no implementation authorized yet.  
**Date:** 2026-11-29. **Baseline:** `678bc09`.  
**Scope:** Talker, Listener, NMEA parsing, and their existing shared mechanisms.

## Diagnosis

The recurring findings indicate a **structural design weakness in coordinating
state, ownership, and completion**. The I/O problem is difficult, but it does not
explain repeated validation bypasses, stale completions, or successful reports
after failed cleanup. This is repairable architecture, not evidence that the
whole codebase needs replacement.

The [Phase 1 evidence ledger](core_redesign_evidence.txt) reconstructs 245 historical
product defects from 448 commits, including 113 explicitly linked to reviews.
Raw review reports are unavailable; these are neither outstanding-defect counts
nor verified high/medium-severity counts. No other AI's parallel investigation
artifacts were used.

| Primary cause | Review-linked / 113 | All / 245 | Proposed control and representative past finding |
|---|---:|---:|---|
| Concurrency, ordering, backpressure | 33 (29.2%) | 51 | Reserved completion capacity, revision checks, atomic admission; recorder race LR06, reordered updates LR39–40 |
| Distributed state, lifecycle, identity | 24 (21.2%) | 65 | Resource-carrying states and operation identities; mixed rollback LR31, stale reconnect LR46 |
| Errors, cleanup, finalization | 21 (18.6%) | 47 | Explicit finalization outcomes and bounded draining; deadlocked join EH74, false success LR22/LR37 |
| Partial I/O, framing, buffering | 12 (10.6%) | 19 | One stream owner and persistent bounded carry; three-read match MH60, misplaced recording boundaries LR19/LR33 |
| Validation and admission | 10 (8.8%) | 28 | One preparation boundary and bounded expansion; parser MH56–59, CLI bypass LR32, action expansion LR34 |
| Boundaries, arithmetic, units | 10 (8.8%) | 25 | Unit types, checked ranges, independent reference vectors; checksum byte order MH55, rate denominator LR05 |
| Duplicated policy | 3 (2.7%) | 10 | Shared policy functions and declarative tables; rendering defaults LR03, log loss LR07 |

The first three causes account for **69%** of review-linked defects. One especially
clear sequence is [a34d288](https://github.com/BillFanning/wiredata/commit/a34d288)
followed by [f73947c](https://github.com/BillFanning/wiredata/commit/f73947c): fixes
to result delivery, match limits, and finalization left distinct ordering,
expansion, and panic-outcome failures.

The current [Listener registry](../listener/src/runtime/listener.rs) still
represents lifecycle through a state enum, optional handles, a fault flag, and
reconnect fields. That is a maintenance risk, not a newly demonstrated defect.
Existing improvements are foundations: validated pipeline capacities, the
[recorder's unified admission lock](../listener/src/record/controller.rs),
Talker's [supervisor](../talker/src/core/supervisor.rs), and shared rolling-rate logic.

## Compatibility and decisions requiring approval

Keep public signatures, DTO fields, enum variants, profile schemas, CLI syntax,
wire bytes, and recording formats. Keep Talker's synchronous workers and
Listener's Tokio/blocking-serial split. Listener remains an opaque-byte receiver;
adding length-prefixed framing would violate its purpose. No general shared
runtime or new production dependency is proposed.

Public mutable configuration remains a compatibility facade. Private prepared
types protect operations; they cannot make every externally constructed DTO
valid. Preserve deliberately malformed NMEA construction for device testing
([NMEA ADR-058](../nmea0183/docs/ADR.md)); parser strictness does not become a
new transmit restriction.

Two behavior amendments are proposed:

1. **Bound accepted GUI work by reserved completion capacity.** Listener spec
   §99 and ADR-066 currently require an unbounded result lane. Replace that with
   never-dropping results for *admitted* work; when capacity is exhausted, retain
   the current explicit busy/retry behavior before side effects. This closes the
   remaining user-driven growth path without dropping committed results.
2. **Make Stop during opening an explicit cancellation transition.** Amend
   Listener spec §9 and ADR-052 to permit Starting → Stopping → Stopped. Stop
   revokes permission to publish Running immediately; an OS open may still finish
   later. Its resource is closed, never installed. Stopping persists until cleanup
   finishes or its existing grace expires; an abandoned operation remains owned
   and excludes a competing open on that channel. Shutdown still has a deadline.

These amend behavior, not enum shape or wire format. Existing shutdown budgets,
recording-gap policies, match limits, and overlap restrictions remain. Approval
of this proposal does not authorize document version bumps. Before implementing
an amendment, record the decision in the owning ADR and update the relevant spec
text; leave version numbers unchanged unless separately approved.

## Proposed mechanisms

### 1. Prepare once, then execute

Route GUI, CLI, profile loading, and public operational entry points through the
same pure preparation functions: resolve defaults, check limits and overlaps,
compile payloads/rules, and return an immutable prepared value or typed errors.
Prepare replacement settings before stopping or mutating a working channel.
External resource acquisition can still fail; preparation is not an I/O promise.

Only prepared values reach schedulers and pipelines. Distinguish requested,
confirmed, and unknown device settings; failed apply plus failed rollback must
produce unknown/faulted state, never confirmed old settings. Preserve channel
identity through preparation errors instead of compressing indices.

NMEA parsers share a total byte-oriented envelope reader: arbitrary input returns
a value or typed error, with work bounded by input size. Apply sentence-specific
checksum policy, followed by field parsing. Check ASCII and exact checksum width
before slicing. Preserve empty fields, extensible IDs, and current proprietary
exceptions, including checksum-free PRDID. Unspecified optional-checksum behavior
needs a separate decision, not an incidental parser change.

### 2. State owns resources; operations own completion

Use private lifecycle variants with their required data: Stopped, Opening with an
operation lease, Running with the live handle, Stopping with a drain owner, and
Faulted with an explicit cleanup status. Recorder, reconnect, and lifecycle each
have a small separate machine; do not create one enormous Cartesian-product enum.
Public state enums are projections.

Each machine has an exhaustive state/event match without a catch-all. Every pair
applies a transition, rejects it, or explicitly handles an idempotent request.
The compiler checks coverage; a reference model checks whether the chosen
transition is correct. Slow work produces events and never blocks the coordinator.

Tag work with channel identity, run generation, configuration revision, and
operation ID. Only a matching current operation may install a resource or change
confirmed state. Disable/reconfigure/stop invalidates affected work; stale
completion disposes of its resource. Retain fault and cleanup facts together,
including a faulted run whose recorder is still draining.

Opaque public start/stop tickets retain their signatures and gain private leases.
Dropping a ticket marks abandonment for reconciliation before the next operation
or status projection. Finalization is not inferred from Drop. Built-in
coordinators own and drive every admitted operation; external phase-API callers
must still drive the coordinator to observe completion.

### 3. Admission, results, and telemetry are different contracts

Reserve an operation/completion credit before admitting side effects. Use the
existing command capacity (64 in Listener) as the initial outstanding-operation
bound, covering queued, running, and completed-but-unconsumed work. A compound
command owns one result batch, bounded in cardinality by the existing channel
limit. Keep its credit until the batch is consumed or the consumer disconnects.
Do not dequeue ordinary commands when no credit is available: existing bounded
ingress then exposes busy/retry without generating an unbounded queue of errors.

Every admitted operation has exactly one terminal internal outcome: applied,
rejected, failed, cancelled, or abandoned. Public adapters expand that outcome
into existing update types. This is a process-local guarantee, not crash durability.
The operation count is bounded; profile/result metadata memory remains
proportional to accepted input sizes, not a claimed fixed byte ceiling.

Give built-in Stop/Shutdown paths an idempotent reserved signal, observed between
bounded work batches, independent of ordinary admission. Preserve the public raw
command sender; add compatible submission helpers for built-in callers. Callers
using the raw sender retain its existing queue-full contract. Owner disconnect
also requests shutdown, including in continuously busy send loops.

Periodic telemetry stays bounded and replaceable. Private envelopes carry
generation/revision/sequence plus fresh, cached, or retained provenance; delivery
filters obsolete updates before exposing existing public DTOs. Structural results
still precede periodic updates. One worker-owned totals ledger supplies live and
final counters, so dropping a notification cannot erase a failure or final total.

### 4. Atomic recorder admission and explicit finalization

Keep one synchronization boundary for recording state, byte acceptance, and gap
start. Enqueue and the transition to Gap are mutually exclusive; no await or file
I/O occurs while holding the gate. Bounded data/metadata permits travel with work
and release on success, error, cancellation, or discard. Raw and Display reuse the
same admission/finalization mechanism while keeping their distinct output policy.

One worker owns each writer and its rotation. Service due flush work before the
next data item. Centralize short-write, interrupted-write, zero-progress, and
partial-failure handling; preserve the first byte not known written as the gap
boundary. Stage fallible sidecar/destination preparation before destructive open
where the existing format permits; do not promise an atomic multi-file commit.

Explicit consuming finalization returns separate snapshot and close outcomes:
no resource was created, closed successfully, failed, timed out/abandoned, or
panicked. RAII releases handles and permits; it cannot guarantee an asynchronous
flush. Preserve each existing stop/log/runtime time budget, report incomplete
finalization, and retain ownership of abandoned work until it actually exits.
A separate process-wide worker permit survives abandonment and channel removal;
only actual worker exit releases it. Exhaustion refuses new work, so creating new
channels cannot accumulate abandoned workers through unlimited retries.

### 5. One stream cursor, bounded work, explicit units

Retain the existing bounded buffers and matcher/renderer ownership boundaries;
use a ring only where eviction benefits from it, not as a wholesale replacement.
The matcher owns
the newest longest-pattern-minus-one bytes, AnyByte run state, and Idle deadlines.
Process effects in the specified stream/rule order through one recording-control
path. Keep the existing 4,096-firings-per-read limit and account for action and
annotation expansion before allocating; share immutable action data.

Use private run/stream/file offsets, byte counts, display positions, and time-unit
types. Construct ranges with checked arithmetic; reject overflow rather than
wrap or silently relabel an offset. Use saturating arithmetic only for explicitly
saturating diagnostic counters. One clock policy supplies monotonic deadlines;
format-specific adapters own UTC/local and NMEA zone conversions.

**Chunk independence is conditional.** Assert equal raw recording bytes for valid
nonconflicting triggers below caps, with no loss and the same logical timed
events. Per-read overload caps, arrival timestamps, index blocks, and the specified
cross-read Mark placement are intentionally sensitive to read boundaries. Test
those against their own contracts; do not claim universal output equality.

### 6. Declarative data where it removes duplication

Keep Serde as the profile encode/decode schema. Use one internal declarative table
for repeated checksum metadata, byte-order rules, or enum-to-wire mappings where
both directions currently repeat facts; generate adapters from that table.
Do not introduce a general schema compiler or replace algorithms with a DSL.
Round trips alone cannot catch a shared wrong mapping: retain external golden
vectors for checksums, encodings, and timestamps.

Document invariants beside their owner. Invalid external input returns typed
errors mapped to existing public error surfaces; assertions check internal
invariants, not user-input validity. Shared crates keep their present boundaries.

## Verification and incremental delivery

After approval, maintain a regression checklist keyed to **every ledger record**:
existing case retained, missing case added, or documented obsolete/nonreproducible
disposition. Removed features stay removed. Each implementation commit includes
the affected regressions and generator/fault cases, not a later testing phase.

Use [Proptest](https://proptest-rs.github.io/proptest/proptest/state-machine.html)
for shrinking command/event traces against a small independent state model,
including illegal transitions, duplicate requests, stale completions, and ticket
drop. Also generate byte partitions, valid and malformed profiles/envelopes,
range boundaries, and fault schedules. Round-trip only the representable valid
subset; use canonical wire stability where numeric formatting is lossy.

Inject short/zero/interrupted writes, failures at every open/write/flush/rotation
step, queue saturation, panic, disconnect, and timeout. Use fake clocks and
barriers rather than sleep-dependent races. Assert resource counts, memory/work
bounds, no post-gap admission, and no stale resource installation. Apply
[Loom](https://docs.rs/loom/latest/loom/) to the small gate/lease protocol using
instrumented synchronization; it cannot verify uninstrumented Tokio or OS I/O.

Add isolated [cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz/setup.html)
targets for NMEA framing/fields, markers/profile preparation, matcher/renderer
chunks, and generated lifecycle events. Use Linux nightly fuzz CI with bounded
smoke runs; keep production on stable. Seed with minimized prior findings and
commit deterministic regressions for discoveries. Fuzzing is evidence, not proof.

Suggested commit-sized sequence (split further by crate when needed):

1. Record approved ADR/spec decisions, compatibility fixtures, and regression map.
2. Unify preparation and parser boundaries with public-API compatibility tests.
3. Convert lifecycle/operation ownership in one app at a time.
4. Introduce completion credits, cancellation signals, and stale-update filtering.
5. Consolidate recorder admission, I/O outcomes, and finalization.
6. Tighten stream/range contracts and declarative mappings.

Gate each slice on affected tests, workspace Clippy and formatting; add dependency
policy checks when test dependencies change. Before completion, run workspace
tests/builds, rustdoc, both NMEA Serde configurations, cross-platform CI, bounded
fuzzing, and affected throughput/shutdown checks. Preserve observable bytes and
document every intentional behavior difference against compatibility fixtures.

## Remaining risks

Types prevent missing-resource states and unit mixing inside the new boundary;
they do not prove parsers, transition policies, or OS behavior correct. Model and
property tests address those residual errors. Public mutable DTOs, raw command
senders, and externally driven tickets require boundary checks and retain the
limitations described above.

A stalled driver/file operation cannot be forcibly cancelled safely. Bounded
abandonment may leave a channel unavailable until its old worker exits; loss and
incomplete finalization must remain visible. Disk failure, process crash, and
multi-file atomicity cannot be eliminated by this refactor. Existing workload
limits and timing-dependent presentation prevent universal chunk invariance.
The unreproduced GUI/FTDI freeze has no established cause and is not claimed fixed.

**Approval requested:** this design, including the two stated behavior amendments.
Implementation, spec/ADR edits, dependency changes, and commits wait for approval.
