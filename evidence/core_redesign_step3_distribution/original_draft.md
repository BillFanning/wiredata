# Core redesign, step 3: the recorder state machine

Draft for approval, 2026-12-01. Nothing here is built yet. Once approved, this
is the contract both implementations of step 3 are judged against (the
bake-off): the states, every transition, the byte accounting, and the tests a
version must pass. It replaces the controller's flags (`gap`, `closing_gap`,
`ever_opened`, `overflowed`, `accepting`, `last_fault`, `unflushed_since`) with
one state, in `listener/src/record/controller.rs`.

It closes LT-1, LT-2, LT-3, LT-7 and LR-3 (the 2026-11-29 review), and must
keep every recorder behaviour the ledger (`core_redesign_evidence.txt`) says
was fixed before.

## What stays

- The producer never blocks and never waits on a file (§100). A full budget
  starts a gap; it does not stall reception.
- During a gap bytes are omitted, never buffered.
- One gap stays open until recording has resumed; a fault inside a gap does not
  open a second one.
- The sidecar-first open order in `record/file.rs` is not touched: it prevents
  data loss.
- Rotation only moves forward (§59). The size cap and the rotation period end a
  segment the same way they do now.
- The gate lock (aab5720) stays the one place the producer and the controller
  meet. It is held for field updates, the non-blocking enqueue and a report
  push, never across an await or I/O.

## States

One recording is always in exactly one of these:

| State | Meaning | Producer | What the window shows |
|---|---|---|---|
| `Off` | Not recording. | Drops; nothing is lost because nothing was asked for. | Disabled |
| `Starting` | Enabled; no segment has ever opened. The first open is due or being made. | Queues. | Enabled |
| `StartWaiting { reason, attempt }` | The first open failed in a way that may clear (folder missing, file busy). No segment has ever opened. | Drops; the drop is counted as the gap. | Gap(reason) |
| `Writing` | A segment is open and accepting. | Queues. | Enabled |
| `Draining { lost_from }` | The budget overflowed at `lost_from`. The queued items, which precede the loss, are being written; then the segment ends. | Drops, widening the loss. | Gap(QueueOverflow) |
| `Gap { reason, lost_from, attempt }` | No segment. Bytes are omitted. A reopen is scheduled. | Drops, widening the loss. | Gap(reason) |
| `Resuming { reason, lost_from }` | A segment reopened after a gap. Items are written, but the gap stays open until a write after the reopen is confirmed on disk. | Queues. | Gap(reason) |
| `Faulted { detail }` | The first open failed in a way retrying cannot fix (refused overwrite, destination is a file, in use by another recording). Waits for the user. | Drops. | Faulted |
| `Stopping` | Writing the accepted backlog and finalizing. | Drops. | (unchanged until done) |

`StartWaiting` is new. Today a retryable first failure enters a gap, and every
retry is then a Recovery open, which demands a marker only a first open writes
(LT-2). Splitting it out makes "First until a segment has ever opened" a
property of the state, not of a flag.

## Byte accounting

Every offered byte is in exactly one of these, and moves only forward:

| Account | Bytes that are | Enters from | Leaves to |
|---|---|---|---|
| queued | accepted by the producer, not yet written | offered | written, discarded |
| written | handed to the file, not yet confirmed | queued | confirmed, uncertain |
| confirmed | on disk: a flush or finalize after them succeeded | written | (final) |
| discarded | never written: dropped by the producer in a gap, or drained from the queue when a gap began | offered, queued | (final) |
| uncertain | written, but the flush or finalize after them failed | written | (final) |

- **Lost range.** A gap's lost range is every discarded or uncertain byte from
  the moment it opens. `lost_from` is the earliest of them, whichever side saw
  it first: the producer's overflow, the controller's drained backlog, or the
  first unconfirmed byte when a write, flush or close fails. It only ever moves
  earlier (LT-3; `note_gap_start` and `widen_gap_start` become one rule).
- **Closing a gap.** `GapClosed { start: lost_from, end }` is reported when the
  first item written after the reopen is confirmed. `end` is that item's
  position. Opening a file is not recovery.
- **The invariant.** offered = queued + written + confirmed + discarded +
  uncertain, at every step. Debug builds assert it after each transition; the
  model test checks it on every generated trace.

## Faults and the retry pace

- **A fault opens a gap or starts the wait for a first open.** A failed retry
  inside a gap, or inside `StartWaiting`, is not another fault. It only advances
  the backoff: 1 s, doubling to 30 s (ADR-043, `crate::retry`). (LT-1: every
  failed retry counted, so a 3 s outage marked the recording unstable.)
- **Instability counts gaps.** Three gaps within ten minutes mark the recording
  unstable, and retries slow to five minutes until it is stopped, as now.
- **The first open's kind.** `First` (overwrite policy, folder and marker
  created) until a segment has ever opened, in `Starting` and `StartWaiting`
  alike. `Recovery` only after that.

## Transitions

Events: `Offer`, `Overflow` (from the producer, under the gate), `OpenOk`,
`OpenRetryable(reason)`, `OpenTerminal`, `WriteOk`, `WriteFail`, `FlushOk`,
`FlushFail`, `CloseOk`, `CloseFail`, `RetryDue`, `PeriodDue` (rotation),
`CapDue` (size cap), `QueueEmpty`, `Stop`.

| # | From | Event | To | Effects |
|---|---|---|---|---|
| 1 | `Off` | enable | `Starting` | First open due now. |
| 2 | `Starting` | `OpenOk` | `Writing` | `SegmentOpened(First)`. |
| 3 | `Starting` | `OpenRetryable(r)` | `StartWaiting { r, 1 }` | Fault counted. Queue discarded, `lost_from` = first queued byte. `GapOpened(r)`. Retry after 1 s. |
| 4 | `Starting`, `StartWaiting` | `OpenTerminal` | `Faulted` | Queue discarded. `CouldNotBegin(detail)`. |
| 5 | `StartWaiting` | `RetryDue`, then `OpenOk` | `Resuming { r, lost_from }` | `SegmentOpened(First)`: the folder and marker are made and the overwrite policy applies. |
| 6 | `StartWaiting` | `RetryDue`, then `OpenRetryable` | `StartWaiting { r, n+1 }` | Backoff only; not a fault. |
| 7 | `Writing` | `Offer` within budget | `Writing` | Item queued. |
| 8 | `Writing`, `Resuming` | `Overflow` at X | `Draining { X }` | Under the gate: producer stops; `GapOpened(QueueOverflow)` reported now, since the controller may be stuck in a write. |
| 9 | `Writing` | `WriteOk` | `Writing` | Bytes written. |
| 10 | `Writing`, `Resuming`, `Draining` | `WriteFail`, `FlushFail` | `Gap { WriteFailed, lost_from, 1 }` | Fault counted unless already in a gap's accounting (from `Draining` it is the same gap: reason stays QueueOverflow, the failure is added to its detail). Segment finalized best-effort; written bytes become uncertain; queue discarded. `lost_from` = earliest of all. One `GapOpened` per gap. |
| 11 | `Writing` | `FlushOk` | `Writing` | Written bytes confirmed. |
| 12 | `Writing`, `Resuming` | `PeriodDue`, `CapDue` | (same) | Segment closed and the next opened (`Rotation`, `SizeCap`). On `CloseFail` or an open failure: row 10 with reason `WriteFailed` or `OpenFailed`. |
| 13 | `Draining { X }` | `QueueEmpty`, then `CloseOk` | `Gap { QueueOverflow, X, 1 }` | Fault counted. The backlog is confirmed. Retry after 1 s. |
| 14 | `Draining { X }` | `QueueEmpty`, then `CloseFail` | `Gap { QueueOverflow, min(X, first unconfirmed), 1 }` | As row 13, and the close failure is reported as part of this gap: `GapDetail { detail }` (LT-7: the detail was built and thrown away). |
| 15 | `Gap` | `RetryDue`, then `OpenOk` | `Resuming { reason, lost_from }` | `SegmentOpened(Recovery)`. Producer let in. |
| 16 | `Gap` | `RetryDue`, then `OpenRetryable` | `Gap { …, n+1 }` | Backoff only; not a fault. |
| 17 | `Gap` | `RetryDue`, then `OpenTerminal` | `Gap { OpenFailed, …, n+1 }` | After a segment has opened, nothing is terminal: it keeps retrying, as now. |
| 18 | `Resuming` | first `WriteOk` | `Resuming` | The gap mark (`.disp`) is written before the item, as now. |
| 19 | `Resuming` | `FlushOk` after a write | `Writing` | `GapClosed { reason, lost_from, end }`. |
| 20 | `Gap`, `StartWaiting`, `Draining` | `Offer` | (same) | Dropped and discarded; `lost_from` kept earliest. |
| 21 | any but `Off`, `Faulted` | `Stop` | `Stopping` | Backlog written under the rotation and size-cap rules, then finalized. |
| 22 | `Stopping` | done | `Off` | A gap still open, or a `Resuming` whose write was never confirmed: `GapEndedByStop { reason, lost_from }`. A failed finalize is the stop's fault. |
| 23 | `Faulted` | user's Record | `Starting` | Only the user's toggle retries a faulted recording. |

Rows not listed are impossible, and the model test asserts it: for example,
`Recovery` before any segment has opened, a second `GapOpened` inside one gap,
or the producer queuing in `Gap`, `Draining`, `StartWaiting` or `Faulted`.

## Begins from rules and Idle (LR-3)

A match rule's or Idle's Record Begin acts only on a recording that is `Off`.
It does not retry a `Faulted` one, or one that could not begin because no
destination is set: the first such Begin of a run says so once, and later
ones are counted, as the firing limit's are. Only the user's Record retries
(row 23). Today every matching read retried a refused overwrite, logging ten
errors a second.

## Tests a version must pass

Written before the code, in `listener/src/record/controller.rs` unless named:

1. **Model test** (proptest-state-machine): random traces of the events above
   against a small reference model of this table, with a scripted
   `SegmentSource` that can fail any open, write, flush or close. After every
   step: the accounting invariant holds; the state matches the model;
   `lost_from` is the earliest lost byte; each gap has exactly one `GapOpened`
   and at most one `GapClosed` or `GapEndedByStop`; faults counted equal gaps
   opened; no `Recovery` open precedes the first successful open.
2. **Loom** on the gate: the producer's `Offer` and `Overflow` racing the
   controller's gap entry and reopen. No item is queued after the gate closes;
   an item is either queued or counted lost, never both or neither.
3. **LT-1:** the destination missing for 120 s: one fault, retries at 1, 2, 4,
   8, 16, 30, 30 … s, not unstable, recording resumes within 30 s of the folder
   returning.
4. **LT-2:** the folder missing at the first open, then created without a
   marker: the next retry is a `First` open, writes the marker and the recording
   begins. Also with rotation on.
5. **LT-3:** an overflow at X, then the pending write fails, discarding the
   backlog from U < X: one `GapOpened`, and the gap's start is U.
6. **LT-7:** an overflow, then the segment's close fails: the failure reaches a
   report and a diagnostic.
7. **Resume confirmation:** a reopen whose first flush fails keeps the gap open
   and does not report `GapClosed`.
8. **LR-3** (in `runtime/pipeline.rs`): a Record Begin rule on a recording whose
   overwrite was refused produces one error for the run; later firings add
   none and are counted; the user's Record still retries.
9. **Soak** (`wiredata-soak`, unchanged): every byte sent is either in the
   `.raw` or inside a logged gap.

## Behaviour changes to approve

- `GapClosed` is reported when the first write after a reopen is confirmed, up
  to one flush interval (1 s) later than now, instead of when it is written.
- A recording that could not make its first open, and is waiting to retry,
  shows Gap with its reason, as today, but retries as a first open.
- Instability counts gaps, not retries, so an outage of any length is one
  fault.
- A rule or Idle Begin no longer retries a faulted recording.
- A close failure at the end of an overflow is reported (new `GapDetail`
  report, which the pipeline turns into a diagnostic and an event-log line).
