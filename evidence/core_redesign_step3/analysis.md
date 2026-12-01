# Review analysis of the original Step 3 draft

Prepared 2026-12-01. This analysis assesses the preserved [original draft](original_draft.md) against repository baseline `b6a46dc551009804466d4996b0a9e4c496b6456b`. The replacement proposal is in [design](design.md); source support is in [evidence](evidence.md).

## Verdict

The original draft selects the right problems and several useful mechanisms. It is not yet a sufficiently complete shared implementation contract. Its transition table excludes events that current behavior allows, and several claimed invariants contradict its own rows. These are design defects in the proposal, not claims that a new implementation has already failed.

The replacement retains its scope and compatibility goals. It adds explicit asynchronous effects, owned byte accounts, and recovery context. Its main cost is a small amount of additional state to distinguish genuine recovery from a provisional write.

## What the original gets right

First-open retries need a distinct lifecycle so a failed initial attempt cannot accidentally become a Recovery open. The proposed StartWaiting state identifies that problem accurately.

Recovery should require evidence that output was successfully flushed. The distinction between opening a file and restoring useful recording is essential, especially during repeated disk failures.

The producer must remain independent of disk latency. Preserving the gate and reporting overflow before the worker catches up protects acquisition and retains a prior concurrency fix.

Separating uncertain payload from definitely discarded payload is a sound accounting direction. The original also correctly requires historical regression cases, a state-machine oracle, failure injection, and concurrency verification before implementation.

## Findings and their resolution

| Finding | Concrete counterexample | Replacement decision |
|---|---|---|
| Reachable events are declared impossible | Starting accepts offers; its pending open can outlast a full queue, but Starting plus Overflow has no row | Admission applies during all eligible phases; pending open and completion are distinct events |
| Recovery overflow duplicates a gap | Resuming plus Overflow emits a new GapOpened and replaces the original boundary before confirmation | Retain a provisional later loss; split only after a confirmed interval, otherwise merge |
| State payloads do not retain required facts | StartWaiting later needs a loss start; Resuming needs its candidate endpoint; Stopping needs prior continuity | Typed session context carries these facts across phase changes |
| Partial failure has no precise account | A write accepts a prefix, or raw succeeds before index failure | Explicit in-flight account; unknown attempted outcome becomes uncertain |
| Confirmation differs by exit path | A recovery candidate is confirmed by rotation finalize, but the table stays Resuming | One confirmation transition shared by flush, rotation, and Stop |
| Fault-count invariant is false mid-trace | GapOpened occurs at overflow; count changes only when draining finishes | Episode creation and counting commit atomically |
| First retry becomes terminal without ending its episode | StartWaiting opens a gap, then terminal failure enters Faulted | Typed terminal episode cause and settled-session invariant |
| Retry reset point is unspecified | Open repeatedly succeeds, but each first flush fails | Reset backoff only on confirmed recovery |
| Bounded delivery is confused with exact reporting | Existing unread-report queue drops oldest entries at its fixed cap | State owns counts; missing notices make evidence explicitly incomplete |

The partial-write example does not require a new accepted-byte API to be correct. Conservative uncertainty is sufficient. Calling uncertain data definitely absent would not be sufficient, even if the accounting equation still balanced numerically.

## Important qualifications to the initial review

Merely retaining the original gap during a recovery overflow is not the complete fix. A later successful flush can establish real recorded data between two losses. Always merging them would hide that separation. The replacement therefore delays the split decision until confirmation, with bounded provisional metadata.

Similarly, fault counting cannot always happen at the first observation of a provisional later loss: its status as a separate episode is still unknown. The exact invariant is that every committed GapOpened has one episode count. A later promotion retains the original loss time for the instability window.

The existing soak verifier is useful external evidence, but it is not a full byte-accounting oracle. It checks generator sequence continuity across recorded segments and logged recovery boundaries. It must also reject missing report evidence, and its network-sent sequence space must not be confused with bytes actually offered to the recorder.

## Tradeoffs in the replacement

| Choice | Benefit | Cost or limitation |
|---|---|---|
| Separate lifecycle and continuity within one transition authority | Preserves history across open, drain, and Stop without one enormous flat enum | Cross-component invariants still need constructors, assertions, and model checks |
| One provisional later loss | Correctly distinguishes recovery from repeated failure without dropping useful backlog | Adds merge/promotion logic that must be covered by explicit traces |
| Immediate confirmation after the first recovery payload | Shortens uncertainty and prevents repeated marker emission | Adds flush overhead during recovery; no guarantee against blocked storage |
| Conservative whole-item uncertainty | Works with current writer interfaces and raw/index failure semantics | Can overstate the possibly missing range; cannot give exact durable byte counts |
| Private ordered update envelope | Preserves public signatures and enum variants while delivering added detail | Requires one carefully tested adapter and one selected consumer |
| Explicit report-loss signal | Prevents a successful-looking continuity claim after notice loss | Does not reconstruct lost events or guarantee delivery after process death |

No claim is made that changing flags to enums alone removes the bugs. The useful change is concentrating ownership and mutation, making in-flight work explicit, and verifying transitions that cross producer/worker boundaries.

## Approval recommendation

Approve the replacement only with its execution and acceptance contracts attached. The choices requiring an explicit behavior decision are confirmation timing, episode-based instability, provisional-loss promotion, rule Begin suppression/rearm, and reporting incomplete continuity evidence.

After approval, implement in small changes and run the shared cases through production adapters. Preserve existing tests and file behavior. Do not mark LT-1, LT-2, LT-3, LT-7, or LR-3 closed merely because their labels appear in a step or because a reference model agrees with a copy of itself.
