# Step 3 contract amendments

Agreed 2026-12-01, after review of the package. These amend the
[design](design.md), [execution contract](contract.md) and
[acceptance cases](acceptance.md). Where a statement there differs from this
page, this page is the contract.

## 1. Report variants are added directly

The private ordered update envelope and its legacy projection are dropped. The
pipeline is the production consumer of recorder reports; the new detail (the
close failure at the end of an overflow, terminal-episode notices, missing
notices) is added as `RecorderReport` variants, and the pipeline's exhaustive
match is updated. This is a recorded exception to the package's
API-compatibility constraint: new variants can break an exhaustive match
outside the crate, and listener is not published, so none exists.

Acceptance case **A30 is replaced**: each new report variant reaches the
diagnostics and the event log, through the pipeline's real report handling.

## 2. Loom by conditional imports

Loom runs against the real admission and state primitives, substituted by
conditional imports, with no synchronization traits and no runtime
indirection. Every primitive the tested algorithm synchronizes through is
substituted: the gate lock, the atomics read alongside it (such as the queued
byte count and the unstable flag), and the threads the test spawns. Anything
left outside Loom is invisible to its exploration.

The producer enqueues through a Tokio channel, which Loom cannot model. As the
acceptance cases already allow, that handoff is modeled with the same
reserve-then-commit protocol, and real-thread tests run against the production
queue.

## 3. The Step 3 and Step 4 boundary

Step 3 owns admission, byte accounting, gap episodes, confirmation, and the
recorder's drain and finalize outcomes. Step 4 owns shutdown deadlines,
retention of abandoned workers, global permits, and lifecycle completion that
arrives late.

- Step 3 keeps one integration requirement: a timeout is never reported as a
  clean finalize.
- Acceptance case **A20 moves to Step 4**, except for that requirement.
- **Operation tokens are required only where work can outlive its session.**
  The controller is one worker awaiting one operation at a time and handling
  its result itself; explicit in-flight ownership covers it. The one place
  work does outlive its session is the pipeline's retirement of a recorder:
  after a Stop and a Record on the same tap, a new recorder starts while the
  old one is still finalizing (`listener/src/runtime/pipeline.rs`, recorder
  retirement). A generation check there keeps the old recorder's late reports
  and completion from landing on the new one. Acceptance case **A21** tests
  that case, not synthetic duplicate completions inside one controller.
- Checked arithmetic at admission and accounting boundaries stays.
- Both implementations use the same fixtures and acceptance suite.

## 4. Specification and measurement

- The observable behaviour changes go into the listener spec and an ADR when
  implemented, with the version bump approved separately: recovery confirmed
  by a flush or finalize, with a flush right after the first recovered write;
  episode-based instability; rule and Idle Begin not retrying a faulted
  recording; the incomplete-evidence flag in snapshots and the final summary;
  and the soak verifier refusing to certify a run that has it.
- The throughput check covers healthy steady-state recording and repeated
  recovery attempts, including peak retained memory. The extra flush stays
  confined to recovery; healthy recording never flushes per item.
