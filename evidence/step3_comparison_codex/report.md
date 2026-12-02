effort# Step 3 recorder comparison

Prepared 2026-12-01. This is a comparison of pinned implementations, not a merge or a specification amendment.

**Recommendation: use Codex `07d5fa2` as the implementation starting point.** The parallel implementation at `f70df17` is a credible redesign, but it does not meet the approved contract as submitted. If `f70df17` must remain the integration base, repair the failures below before adopting it. Preserve the shared regressions whichever implementation is selected.

| Candidate | Commit | Relationship |
|---|---|---|
| A — Codex | `07d5fa2` | Six implementation/evidence commits after the approved contract |
| B — parallel effort | `f70df17` | Implements the acceptance groundwork introduced by `3def680` |
| Common base | `616d1d6` | Approved design and amendments |

The governing documents are included under `approved-baseline/`; its amendments override the earlier package wording. Source locations below are relative to `listener/src` in the indicated pinned candidate.

## What the comparison establishes

The final runs used separate, uniquely named worktrees. The production implementations were unchanged. The only tracked edit in each worktree adds a child test module inside the existing pipeline test module. Tests, fixtures, measurement code and observation adapters are supplied with this report. No fixes were applied to either candidate; no branch was merged or pushed.

Initial exploratory runs used pre-existing comparison worktrees. Another process changed those worktrees during the run. Those results were excluded from the final verdict; the reported results were rerun in new worktrees with production diffs checked.

The common recorder suite combines the parallel effort's public-surface acceptance fixture with Codex's barrier fixture and regression cases. The same source runs against both candidates. Adapters only rename observations and widen account values to u128. An unavailable lifetime gap count remains unavailable; the adapter never reconstructs it from a lossy report stream.

Some literal tests required implementation choices absent from the contract: suppressing repeated detail notices, putting the missing-notice warning first, carrying a typed reason on every detail, or using particular diagnostic wording. The contract-level suite retains episode counts/endpoints, accounts, detail delivery and evidence-loss assertions, but accepts both presentations. A recorder without a public lifetime counter can still run the behavioral cases; the missing authoritative count is evaluated separately below. Original cross-suite sources and the explicit transformations are retained for review.

## Results

| Check | A — `07d5fa2` | B — `f70df17` |
|---|---:|---:|
| Shared recorder cases and generated model | 69 passed | 63 passed, **6 failed** |
| Shared pipeline cases | 9 passed | 8 passed, **1 failed** |
| Shared incomplete-evidence verifier case | 1 passed | **1 failed** |
| Existing listener integration tests | 21 passed, 1 ignored | 21 passed, 1 ignored |
| Existing soak-library unit tests | 10 passed | 10 passed |
| Native Loom models | 3 passed | 2 passed |
| Workspace Clippy, all targets, warnings denied | Passed | Passed |
| Workspace formatting check | Passed | Passed |
| Documentation identifier checks | 2 passed | 2 passed |

There are **eight failing shared checks in B, representing seven root causes**; the summary and verifier failures are two observations of F7. A passes all 79 shared checks. This is a count of test cases, not 79 independent correctness proofs.

The full listener-library runs also exercised each candidate's existing unit and native model tests. With the first six shared pipeline cases installed, A reported 741 passed and two existing ignored; B reported 772 passed, one shared-case failure and two existing ignored. Three further pipeline cases were subsequently added and the complete nine-case shared pipeline suite was rerun. Native tests did not fail. Different native test counts and trace generators are not comparable quality scores.

Logs identify the pinned source paths and individual failures. A pipeline invocation that selected zero cases was rejected as evidence; the replacement run explicitly reports nine cases. Separate target directories are recommended for reproduction to avoid output-cache interference between active checkouts.

## Reproduced failures in B

Each scenario below passes on A. The synthetic exhaustion case is a mechanical boundary test, not a claim that an ordinary recording will produce exabytes of input.

| ID | Contract | Reproduction and observed failure | Cause in `f70df17` |
|---|---|---|---|
| F1 | A18, failed Stop | Overflow starts closing a segment; Stop begins while that close is pending; the close fails. Finalization reports no fault. | `controller/machine.rs:847`: the failed overflow-close branch widens uncertainty and schedules recovery policy but does not set the Stop failure. Other failure branches do. |
| F2 | A25, forward-only rotation | A segment is in period `2026-12-01_20`; after a failure the clock maps to `2026-12-01_10`. Recovery requests the older period. | `controller/machine.rs:568`: recovery selects the current wall-clock period without preserving the latest established period. Ordinary item-driven rotation has a forward check; recovery bypasses it. |
| F3 | A24, retained memory bound | Offer a production Raw item with one payload byte in a Vec whose capacity is 4,096 bytes, against a 128-byte budget. B admits it. | `controller.rs:61` and `controller/machine.rs:364`: the reservation charges length plus overhead, not retained capacity. The in-flight reservation fix alone does not bound actual retained allocation. |
| F4 | A10/A24/A29, recovery evidence | Recover from a failed write, offer an empty item, then stop. B emits a gap annotation and a recovery closure even though no new payload byte was recovered. | `controller/machine.rs:376`: the first accepted item becomes the candidate without a nonempty-payload condition. |
| F5 | Failure accounting and admission | Fail a write, then block best-effort finalization of the failed writer. While cleanup is blocked, the failed item's bytes are still in-flight rather than uncertain, and admission has not been closed by that failure. | `controller.rs:465`: disposal is awaited before the failure is committed to the machine. A hung cleanup therefore delays the admission/accounting transition indefinitely. |
| F6 | A24, explicit arithmetic failure | Offer two synthetic logical lengths of `usize::MAX - 128` with zero queue budget. B keeps only the first offered/discarded total and remains live. | `controller/machine.rs:345`: failure of checked addition becomes ordinary overflow and silently omits the new offer from accounting instead of an explicit terminal accounting failure. |
| F7 | A28, incomplete evidence | Deliver the lost-report notification through the real pipeline, export the completed run summary, and verify otherwise-valid data with an incomplete-evidence summary marker. B omits the summary flag and its verifier accepts that marker as ordinary text. | `runtime/run_summary.rs` lacks the evidence flag; the B verifier recognizes its event-log wording only, and the B soak script does not check the final summary. These are two failing checks of one incomplete end-to-end requirement. |

F1 and F7 can give an operator unjustified confidence in a completed run. F2 and F4 violate rotation/continuity semantics. F3 and F5 weaken the memory and failure-state guarantees that motivated the redesign. F6 is low practical frequency but directly contradicts the requested mechanical handling of exhaustion.

F3 uses the actual Raw item type with deliberately spare allocation capacity. Current UDP/serial producers copy the received slice into a Vec, so the probe does not establish that every ordinary transport chunk has this excess capacity. It establishes that the recorder's stated retained-memory bound depends on a producer allocation assumption it does not enforce.

## Additional source findings

**Lifetime episode totals still depend on report delivery in B.** The machine retains a rolling instability history, but it has no authoritative lifetime gap counter. The pipeline increments its run tally when it receives a fault event derived from a delivered report (`runtime/pipeline.rs:1056`). Dropping gap-opening reports can therefore undercount the final tally. This is a source-confirmed gap in contract §137, separate from the reproduced summary-flag failure. Merely adding a public accessor would not fix it; the count must originate at committed episode creation and survive notice loss and retirement.

**B's metadata bound is incomplete.** Its report queue bounds the number of reports, but stores arbitrary-length error strings (`controller/machine.rs:183`). A caps retained detail strings. B also keeps every episode timestamp within the instability window after instability has already latched (`controller/machine.rs:1005`). The default retry policy limits the practical rate; an explicit bounded representation would make the guarantee independent of timing configuration.

**B calls item methods and drops queued values under the gate.** Admission invokes the item length method under the machine lock, and queue discard drops items there (`controller/machine.rs:340,917`). These are cheap for the present built-in items, but custom RecordItem callbacks/destructors can block or reenter. A evaluates item costs and disposes payload ownership outside its gate. This is a maintainability/extension risk; no production deadlock was demonstrated.

The sequential item identifier in B also uses unchecked increment. The exhaustion probe above exercises the offered-byte total, not that separate identifier. Do not treat the probe as coverage of all arithmetic boundaries.

## What is good in each implementation

B has the simpler ownership arrangement: the queue, reservations and transition decisions live under one lock, with one worker executing typed effects outside it. Its explicit pending-operation variants reject mismatched completions. It provides typed causes on detail reports, and its native independent model exercises 2,000 generated traces, including size caps. Its original acceptance cases cover a substantial number of difficult production paths.

A has the stronger demonstrated failure semantics and ownership bounds. It commits uncertainty/admission changes before disposal, charges the production Raw/Display allocation capacities, retains lifetime episode counts independently of notices, preserves forward recovery periods, and carries incomplete evidence through summaries and verification. Its native model runs 512 traces and also has a fuzz entry point.

A pays for that in additional coordination: the payload channel and transition state must agree through a reservation/commit protocol. Its three Loom models cover that protocol and selected races; they are not a proof of every Tokio scheduling behavior. Its detail reports are less structured, and repeated retry details can consume more notice capacity. These are reasonable improvements to consider without replacing the controller wholesale.

The shared generated workload uses 128 fixed seeds, 160 events per seed, independently planned I/O outcomes, and a per-item settled-account oracle. It checks conservation during the trace, final byte fates, attempted-write order/uniqueness, and balanced episode endings. It does **not** independently predict every admission decision or every intermediate gap endpoint. Both candidates passing it while targeted cases fail is evidence that model coverage matters more than the label “model tested.”

## Design verdict

Both implementations improve the original design by centralizing transitions. B nevertheless retains the same kind of structural weakness in smaller form: special-case close handling bypasses the common failure rule, recovery bypasses ordinary rotation's invariant, and asynchronous cleanup postpones a transition that must already be visible. A state-machine enum does not eliminate bugs when important invariants still live in separate branches.

For further work, keep the failure/confirmation outcome rules common to all close reasons; represent a recovery candidate as necessarily nonempty; make retained cost explicit for the owned allocation; and make accounting exhaustion terminal. The regression cases should exercise those boundaries through the driver as well as through the state reducer.

## Acceptance coverage

| Cases | Shared coverage and limit |
|---|---|
| A01–A05 | Admission around open, repeated First attempts, real destination preparation with/without rotation, terminal refusal. |
| A06–A09 | Earlier uncertainty, overflow close failure, provisional later loss, split versus merged episodes. Lifetime tally independent of notice delivery remains a separate source finding for B. |
| A10–A16 | Recovery confirmation order, cap/period/Stop confirmation, older backlog, partial writes, simulated sidecar failure, marker failure, empty candidate probe. Simulated sidecar failures do not emulate every filesystem failure mode. |
| A17–A19 | Due flush fairness, Stop at pending effects, accepted backlog, failing write/open/close during Stop. |
| A20 | Amended Step 3 requirement only: timeout cannot be a clean finalization. Abandoned-worker ownership remains Step 4. |
| A21 | Amended requirement: real old-recorder retirement cannot fault the replacement. No synthetic operation-token API was introduced. |
| A22–A23 | Raw and Display; byte and Idle rules; missing settings and actual file refusal; explicit retry and Stop rearm. |
| A24–A27 | Empty/oversized/exact-budget items, retained Raw capacity, synthetic lifetime arithmetic exhaustion, backward clock including recovery, retry backoff and genuine episode instability. |
| A28–A30 | Notice overflow, real pipeline diagnostic/event-log handling, summary/verifier loss marker, no fabricated loss position when nothing was lost. |

## Measurements

The identical release-mode file workload offers 64 MiB as 8,192 items, batches 64 offers, uses a 1 MiB item budget and a 256 KiB writer buffer, and runs on a single-thread Tokio runtime. The recovery workload injects a failed write every 256th attempt; retry delay and instability throttling are disabled for that measurement. Three runs per candidate were alternated A/B, B/A, A/B.

| Offered throughput, MiB/s | A median (range) | B median (range) |
|---|---:|---:|
| Healthy | 907.24 (816.18–1,383.38) | 1,161.08 (802.90–1,206.62) |
| Repeated recovery | 213.91 (193.79–312.06) | 223.15 (148.71–247.41) |

**These short, noisy runs do not establish a speed winner.** They are a mechanism sanity check on one Windows machine, with filesystem caching and possible background load. They do not isolate the cost of the extra recovery flush against the pre-redesign implementation or measure the entire Raw/Display pipeline.

For both candidates, every healthy run made one segment and one final flush, confirmed all 67,108,864 offered bytes, and reported no uncertainty or discard. Every recovery run made 33 segments, 8,192 write attempts and 64 flush/finalize calls; both reported 253,952 confirmed, 66,854,912 uncertain and zero discarded bytes. This conservative uncertainty is expected after repeated failures of unconfirmed windows; physical bytes written are not equivalent to confirmed bytes.

Peak retained-item reservation was 528,384 bytes in every run, under the 1 MiB budget, plus the separately reported 262,144-byte writer buffer. This metric is a reservation counter, not process memory, and does not replace F3's spare-capacity test. Healthy recording did not flush per item. A reported 32 recovery episodes; B's absent lifetime accessor is left as unavailable, not reconstructed by the measurement adapter.

The external soak ran each candidate sequentially for 60 seconds with four UDP channels at 1,000 datagrams/second/channel, recording both Raw and Display. Both used identical generator and verifier binaries; the common verifier is A's stricter version. Each recorded and verified **240,000 Raw records**, with zero sequence omissions and zero omissions excused by logged gaps. Each produced four nonempty Display files and exited cleanly. The sampled private-memory peaks were **6.9 MiB for A and 7.2 MiB for B**; these ten-second samples are not instantaneous peaks or evidence of long-term leak freedom.

Initial sandboxed attempts could not write the normal Windows application log. An environment-variable redirect did not change Windows' known-folder resolution and left the verifier looking in the wrong folder. Those attempts are excluded from the final soak evidence. The final runs used the approved sandbox exception, normal event logging, unique channel names and fresh output directories; both had empty listener stderr and passed every harness check. Only their synthetic test-channel log lines are distributed.

This healthy one-minute integration run checks sustained loopback delivery, recording and orderly shutdown. It does not replace the injected-failure cases, a multi-hour soak, hardware tests, or semantic verification of Display rendering.

## Remaining limits

- This is Windows-local evidence. No Linux/macOS CI result or hardware/removable-drive soak is claimed.
- This comparison did not run a coverage-guided fuzz campaign. Shared fixed-seed generation and each candidate's native property tests are different evidence.
- A successful flush/finalize is not an fsync or stable-storage guarantee. Whole attempted items and unconfirmed windows can remain conservatively uncertain even when bytes physically exist.
- Custom RecordItem implementations in A must report retained capacity correctly; its compatibility default cannot discover an arbitrary custom allocation.
- Step 4 still owns abandoned-worker retention, global permits and shutdown deadlines. Neither design makes a permanently stuck OS I/O operation complete.
- The separate specification-version approval remains outstanding. This comparison changes no version or authoritative behavior document.

See README for reproduction commands and the file manifest for exact supplied artifacts. The comparison should be rerun after fixing B; these results are about the pinned commits, not future versions of either design.
