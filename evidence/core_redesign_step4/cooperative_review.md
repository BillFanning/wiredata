# Cooperative A/C review — 2026-12-05

Scope: uncommitted A (`target/worktrees/step4-codex`) and C (`target/worktrees/step4-claude-solo`), both based on `5003e6a`. B is withdrawn. This is a checkpoint review, not acceptance of Step 4.

## Judgment

Codex currently prefers **C as the structural foundation**: its explicit Phase and reconciliation path give lifecycle changes a clearer home. C has incorporated A's physical serial-open guard, endpoint claims, accepted configuration and retained incomplete-stop evidence. A's distributed fields and permanent finalization latch require more rework. Neither candidate yet proves the physical recorder lifetime or full admission contract.

## Codex review of C

| Severity | Finding and evidence | Status |
|---|---|---|
| High | `set_reconnect_policy` clears retry metadata without revoking the admitted open in `admit_open`; `finish_start` can publish the old attempt after policy changes. | Source finding in C; the equivalent A behavior reproduced with a failing regression, then repaired. |
| High | Reconnect bounds `drain_handle` with a timeout and proceeds to open. Stop's work unit also ends when the pipeline returns, even if recorder close was abandoned. Neither path proves the physical recorder operation ended. | Source finding; needs deterministic blocked-recorder and runtime-abort acceptance cases. |
| Medium | `admit_open` takes the previous handle and changes Phase before `tokio::spawn`, without checking for a current runtime. Calling it without one can panic after mutation. | Source finding; Stop already has the corresponding preflight check. |
| Contract gap | `stop_unit` increments without a limit. The advertised global limit therefore bounds new open admission, not total outstanding work. | Needs reservation/transfer or a documented and tested upper bound. |

C's private test pools are useful for isolation, but production-built integration tests should prove that two Listener instances actually share the process registry. A singleton pointer test alone does not prove that wiring.

## Claude review of A

Claude's earlier review correctly identified that dropped Stop observers could strand the transition, and that the unresolved-finalization latch never clears after eventual physical completion. A repaired the observer ownership issue and shared five public-API acceptance cases; C adopted the same ownership principle. The permanent latch remains unresolved. The terminal CLI review failed, but interactive Claude subsequently supplied the cross-review in `.exchange/20261205-1830Z-claude-step4-cross-review.md`. Claude also identified Stop refusal during A reconnect draining, caller-owned Starts that can remain Starting after ticket disposal, and missing cancellation results for queued older Starts. Both reviewers now prefer C as the foundation. Claude reports fixing C omission of incomplete reconnect drains from shutdown accounting using A approach. These C changes have not been independently revalidated by Codex.

## Changes shared this round

A revokes admitted reconnect operations when policy is disabled; re-enabling policy does not restore an old operation's publication right. Manual Starts are unaffected. A retains opening exclusion through disposal, and Stop waits on that obligation even after policy revocation has returned the logical state to Faulted.

The shared Stop fixture now uses an immediately discarded binding instead of explicit `drop`, accommodating C's non-Drop observer result without changing the case.

A and C agree that a held observer alone does not make Stop incomplete. Physical work and any resource-bearing output must both be disposed before a clean Stop. A's unopened ticket and C's admission-started worker are different obligations and must not be treated as equivalent by a fixture.

No commits, pushes or version changes were made. The remaining recorder ownership, admission-result, reserved Stop-lane and independent model requirements are still acceptance work, not waived requirements.

## Follow-up division

Claude owns the reserved Stop lane and typed cancellation results. Codex will implement aggregate StartAll against a separate C-derived snapshot after the admitted-command/result interface is shared. Physical recorder lifetime remains a separate unresolved requirement; a sidecar file lock does not replace channel exclusion or capacity accounting. The reciprocal reviews are complete for this checkpoint; implementation acceptance is not.

Validation of A after this round: 764 library tests passed, two ignored; all five shared integration cases passed. Workspace clippy with warnings denied, formatting, rustdoc with warnings denied, and diff whitespace checks passed. The A30 assertion now matches the stream-offset field rather than a bare number that can occur in timestamps or random channel IDs.


## Follow-up checkpoint: aggregate work and C physical review

Codex created `target/worktrees/step4-codex-aggregate` and implemented an independent aggregate-result collector in `listener/src/runtime/batch.rs`. Its nine tests pass, including property-generated completion order, concurrent completion, cancellation, unread-result capacity, and empty/refused batches. Workspace clippy, formatting and rustdoc passed on the initial snapshot. The isolated candidate has since been refreshed from C's immutable 2215Z checkpoint; renewed validation is pending. Production StartAll integration remains pending the common admission/result-envelope layer owned by Claude.

Codex read and answered C's Stop-lane, physical-I/O, two-Listener and self-review handoffs. The physical lock guard now sits inside the blocking call, which addresses the original lifetime hazard for those calls. Remaining source concerns are the sampled counter instead of a global permit reservation, synchronous lock acquisition in direct recorder constructors, and an unbounded gather copy for large inputs.

A deterministic probe additionally demonstrated that cancelling a flush future and reusing its PhysicalFile permits a later write to overtake it: `secondfirst` was written instead of `firstsecond`. This is a primitive cancellation-safety defect; current controller reachability has not been established. The probe and failure log were shared with Claude, and the temporary failing test was removed from the candidate. A retained pending operation or enforced refusal of reuse would close this class of bug. The physical-I/O changes have not received full acceptance.

The reliable-result capacity audit must include every command producing non-coalescible outcomes, not only Start and StartAll. Batch membership must follow the complete commit-and-start workflow so a failed commit cannot be reported as a successful start on old configuration.

Refreshed candidate validation: 799 library tests passed, two ignored, and all six integration cases passed. Workspace clippy, formatting, rustdoc and diff whitespace checks passed. The temporary physical cancellation probe is absent from the candidate; its separate failure log remains available. Production aggregate integration is still awaiting the common result-envelope checkpoint.


## Integrated StartAll checkpoint (2026-12-06)

The isolated Codex aggregate candidate now builds on C's immutable 0230Z checkpoint. StartAll publishes one ordered aggregate through the command's existing result slot. Validation, commit and open failures are member failures; cancelled members do not emit separate cancellation updates. Configuration updates still apply when Stop cancels the associated start. Active member settlement follows the awaited open operation identity, preventing a late withdrawn result from settling a newer member.

Acceptance cases cover duplicate inputs and mixed outcomes, empty batches, one-slot retention through cancellation and unread results, late completion without duplicate publication, and driver Stop during reconnect without a late success or retry event. Validation: 819 library tests passed, two ignored; six Step 4 integration tests passed; workspace clippy, candidate formatting, workspace rustdoc and diff whitespace checks passed.

The incremental four-file patch is `.exchange/codex-startall-on-c0230.patch`, apply-checked against reconstructed C 0230Z, and has been sent to Claude for reciprocal review. This supersedes the earlier integration-pending status. Physical reservation work remains separate and unaccepted. Outstanding command slots do not imply a fixed byte bound: profile/channel cardinality is still uncapped. No commits, pushes, specification amendments or version changes were made.

## Batch ownership hardening (2026-12-06)

Three further driver regressions cover a withheld old open result delivered during a newer batch on the same channel, invalid configuration without commit/start side effects, and GUI receiver disconnection without cancelling the open or leaking its slot. They pass without production changes.

A temporary build weakened the operation-identity guard and freed result slots before consumption. Separate targeted test runs failed at the intended assertions: the stale result erased the newer operation, and the unread aggregate lost its slot. Both mutations were restored. The restored library suite passed 822 tests, with two ignored; workspace clippy, candidate formatting and diff whitespace checks passed.

The tests-only follow-up is `.exchange/codex-startall-hardening-tests.patch`, applied after the original integration delta. Both patches are with Claude for review. This checks receiver disconnection, not whole-runtime shutdown; physical reservation and fallback-close guarantees still require his separate implementation and review.
