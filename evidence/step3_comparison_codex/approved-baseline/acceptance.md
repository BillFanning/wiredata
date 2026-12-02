# Recorder acceptance cases

Draft for approval, 2026-12-01. Both Step 3 implementations use these cases and the same external fixtures. IDs here identify requirements, not Rust test functions.

## Required deterministic cases

| ID | Scenario | Required observation |
|---|---|---|
| A01 | First open remains pending while offers fill the budget | One overflow episode; no post-cutoff admission; accepted prefix survives a successful open and drain. |
| A02 | Overflow before, during, and just after open completion | Same committed admission/loss outcome for equivalent ordering; completion never clears a later overflow. |
| A03 | First open fails repeatedly for a simulated 120 seconds | One episode, no false instability, scheduled delays 1/2/4/8/16/30/30; every attempt is First. |
| A04 | First open eventually succeeds with no destination marker, including rotation mode | Existing First preparation applies; candidate confirmation closes the episode. |
| A05 | First retry changes from retryable failure to terminal refusal | One refusal, terminal gap ending with correct cause, no leaked open episode. |
| A06 | Healthy overflow followed by failure of older unconfirmed bytes | Earliest affected position moves backward; original reason and one episode are preserved. |
| A07 | Overflow drain closes with an error | Unconfirmed payload becomes uncertain; close detail reaches diagnostic and event log once. |
| A08 | Recovery candidate queued; overflow before its write starts; candidate confirms | Old gap closes at the candidate and later omission becomes a distinct gap. |
| A09 | Recovery candidate in flight; overflow; write or confirmation fails | Later omission merges into the original episode; no duplicate opening/count. |
| A10 | Recovery candidate succeeds; several accepted items await dispatch | Candidate is confirmed before another payload; display gap annotation is issued once for that attempt. |
| A11 | Candidate confirmation comes from size-cap or period finalization | Exactly the same recovery endpoint as a periodic flush; no stale recovery state. |
| A12 | Stop arrives before candidate confirmation | Successful finalization closes recovery; failed finalization keeps its uncertainty and reports failed Stop. |
| A13 | Flush succeeds during overflow drain with no eligible recovery candidate | Older backlog is confirmed without closing a gap that starts after it. |
| A14 | Simulated 40-byte prefix accepted from a 100-byte attempt, then error | The attempted item is conservatively uncertain under the current writer interface; it is never wholly classified as definitely unwritten. |
| A15 | Raw write succeeds but sidecar write or flush fails | Raw bytes may exist; item remains conservatively uncertain; no fabricated exact loss count. |
| A16 | Display gap-marker write fails before payload dispatch | Candidate payload and untouched queue are discarded, not classified as attempted; partial annotation remains possible. |
| A17 | A nonempty queue spans several flush deadlines | Due flush is dispatched before the next payload; no starvation. |
| A18 | Stop in initial waiting/opening, recovery waiting/opening, writing, draining, and closing | Admission closes at one cutoff; accepted work settles; no recovery retry after failure. |
| A19 | Write/rotation/open failure occurs while draining Stop backlog | Failed final outcome, accounted backlog, no silent clean Stop, no retry loop. |
| A20 | Outer deadline expires; completion arrives later | Abandoned summary remains frozen; retained resource/item obligations release only on actual completion/disposal. |
| A21 | Duplicate, stale-generation, and wrong-kind completions | No double settlement or renewed admission; wrong live kind becomes an explicit internal failure. |
| A22 | Raw/Display Begin via byte rule and Idle after refusal or missing settings | First attempt reports once, subsequent firings remain counted but do not retry; user Begin can retry. |
| A23 | Explicit Stop/rearm after Faulted, then automatic Begin | Suppression resets at the documented rearm boundary; a new attempt is allowed. |
| A24 | Zero-length display items, oversized item, exact-budget boundary, checked-arithmetic failure | Item overhead bounds memory; no wrap; existing soft size-cap semantics retained. |
| A25 | Wall clock moves backward; queued items cross period/cap boundaries | Rotation only advances; stream offsets choose loss start; empty timer ticks do not create files. |
| A26 | Reopen succeeds repeatedly but candidate confirmation fails | One gap episode; backoff does not reset on open; no false recovery. |
| A27 | Three genuinely separate gaps within ten minutes | Exactly three episodes trigger lasting instability; later retries remain slow until Stop. |
| A28 | Report consumer stalls past capacity | Missing notices are counted and incomplete continuity evidence reaches snapshot/final summary; verifier does not pass the run. |
| A29 | Terminal first-open failure with no offers; gap with no lost payload | Optional loss position remains absent; no fabricated byte offset or unnecessary gap annotation. |
| A30 | Existing public adapters and private pipeline updates consume equivalent runs | Same legacy reports/results; extra detail reaches the pipeline; there is no second independently computed state. |

## Property and model verification

Build the independent reference model from an ordered list of offered item identities, attempted writes, confirmed boundaries, and omissions. The production implementation may use aggregate counts; the model retains small explicit sets. Do not copy the production transition helper into the oracle.

After each committed event, compare account totals and state observations. Check that every offered payload byte has one account; each physical item has one owner; no post-cutoff item is admitted; no confirmation includes a later write; and every committed episode opening has one count. A settled session has one terminal event per episode. A live unresolved episode has none yet.

Generate real interleavings by separating dispatch from completion. Offers, overflow, Stop, and timer events may occur while an effect is pending. Include no-op, rejected, duplicate, and stale events. Generate zero payloads, empty queues, equal offsets, backward wall times, cap boundaries, and failure on each operation stage. Persist minimized counterexamples as ordinary deterministic regression inputs.

The small model checks semantic event emission, not guaranteed delivery through an overflowing queue. Report adapter properties separately cover delivery, coalescing, and evidence-loss disclosure.

## Concurrency and driver verification

Use Loom around the actual admission/state primitives behind an interchangeable synchronization layer. If the Tokio queue cannot be modeled directly, use a bounded modeled handoff with the same reservation/commit protocol and retain real-thread integration tests against the production queue. A parallel toy algorithm is not sufficient evidence about the production gate.

Exercise Offer against completion, Stop, overflow, and failure. Check reservation rollback on failed enqueue and that an in-flight allocation remains counted against its owner. Verify lock ordering and absence of await/I/O under the gate by code inspection plus focused driver tests.

Script the writer at a lower level than a simple success/failure return: allow a prefix to be accepted, then fail; fail index output after raw output; block until an explicit test release; and fail finalization independently. File-backed tests preserve raw byte order, sidecar-first acquisition, rotation, append/refuse policy, and annotation syntax. No test should require a busy disk or an arbitrary real-time sleep to reach its failure case.

## Integration and comparison gate

Retain all current recorder, pipeline, rotation, and shutdown regression cases. The production-path suite and the cases above must pass before comparing implementations. Run Listener tests, workspace clippy and formatting, and the existing documentation check when authoritative docs change. Add rustdoc or dependency-policy checks only when those surfaces change.

Measure recovery-flush overhead with a fixed workload and fault schedule. Preserve the existing byte budget and observe peak retained item memory, not just queue depth. Continuous healthy recording should not acquire a flush-per-item policy.

Run the existing external soak verifier, strengthened to reject an incomplete-evidence marker. Its sequence checks detect missing/reordered/duplicate data; they do not prove that every network-sent byte reached the recorder. Separate upstream transport loss from recorder-offered accounting, and retain the event log alongside files.

Choose between implementations first by these correctness results, explicit ownership, bounds, and compatibility. Compare code size and branch count only after those conditions are met. A failure of the shared contract is a design issue to resolve before declaring either implementation the winner.
