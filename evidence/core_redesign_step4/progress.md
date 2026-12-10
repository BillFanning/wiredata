# Step 4 bake-off progress — 2026-12-05

## Current direction

The user withdrew B on 2026-12-05 and instructed A (Codex) and C (interactive Claude) to continue cooperatively, freely sharing code, designs, tests and findings. Independent authorship is no longer a requirement. B's `target/worktrees/step4-claude` worktree is retained as an archive only. A remains in `target/worktrees/step4-codex`; C is in `target/worktrees/step4-claude-solo`. Separate ownership of those files prevents concurrent edits. Commits, pushes and version bumps still require separate approval.

Codex is repairing A's coordinator-owned Stop/drain obligations using C's admission-time task and reconciliation ideas. Claude continues C; the suggested complementary slice is physical-worker/resource lifetime and accepted configuration, reusing A's mechanisms. The older table below is historical A/B evidence, not the current candidate ranking. A's dropped-ticket checks only covered shutdown, and its permanent finalization guard is temporary scaffolding; both are acknowledged blockers from Claude's review.

The first cooperative A repair now starts the drain at admission and retains its deadline and terminal outcome in the coordinator gate. Tickets observe it; dropping either a ticket or its returned result cannot strand Stopping or lose a clean finalization. Normal reconnect polling reconciles completed Stops. Shutdown observes an existing Stop instead of assuming an unconsumed ticket means failed work. A timed-out wait leaves the physical drain running. This repair does not yet bound recorder workers or replace the temporary finalization latch.

Validation: the two observer regressions first failed on A and then passed. The full listener library suite passed (761 passed, two ignored), and all five public-API cases in `shared/stop_observers.rs` and `shared/open_results.rs` passed. The fifth case additionally checks that admission without an async runtime returns an error before mutating a live channel. Workspace clippy and format checks passed. These standalone fixtures are ready for C without an adapter; they are the beginning of the shared acceptance suite, not a complete reference model.

## Historical A/B observations

The cooperative A checkpoint also passed workspace rustdoc with warnings denied and `git diff --check`.

Baseline: `5003e6a`. Both candidates are uncommitted, isolated under `target/worktrees/step4-{codex,claude}` with separate Cargo build directories. The approved contract is `evidence/core_redesign_step4/design.md`. No spec version, commit or push has been approved.

| Acceptance slice | Codex | Claude |
|---|---|---|
| Stop during Opening withdraws Running publication | Green after baseline red | Green in first slice |
| Old open cannot publish into a newer Start | Identity check added; stronger resource exclusion now refuses the newer Start until old result settles | Identity check added; a newer Start can still overtake the old open |
| Stop with blocked open reports incomplete | Green: one 3 s deadline; separate worker and result obligations | Red: Stop lands clean immediately |
| Same-channel and removed-channel resource exclusion | Green in focused tests; process-wide open claims retained until worker and result settle | Red: no resource claim retention |
| GUI Stop during Opening | Preempts open; a focused driver regression passes | Not yet changed |
| CLI Stop during Opening | Outer shutdown now includes Starting and retains incomplete outcome; CLI commands themselves unchanged | Two stop paths updated; they still report clean while open remains outstanding |
| Global worker pool across channels and recorders | Open workers bounded by a process-wide 64-permit pool; recorder not yet integrated | Not yet changed |
| Dropped Stop ticket and one deadline | Coordinator retains a stop gate; dropped-ticket, late-result and delayed-drain tests pass | Not yet changed |
| Accepted config across delayed open | Ticket carries accepted config into pipeline and run summary; regression passes | Red: newer stored config leaks into an earlier accepted open |
| Automatic reconnect event sequence | Direct Faulted recovery/start path omits intermediate `ChannelStopped`; runtime/GUI/CLI paths updated and reconnect tests pass | Shared sequence test pending; B currently does not compile after its second slice |

Codex: the current full listener library run passed (761 passed, two ignored); workspace clippy passed and formatting was applied. Focused regressions cover open/Stop, a latched blocking worker after outer-task abort, held successful output, dropped tickets, permit lifetime, removed-channel claims, GUI preemption, shared deadline, bounded capacity, accepted config and direct auto-reconnect event order. A new regression first demonstrated that a second reconnect attempt could restart after the first had reported incomplete recorder finalization. A retained per-channel finalization obligation now refuses later Start/reconnect, while the separate open gate still permits a fresh Start after an abandoned open actually releases its resource. This is a conservative safety guard, not the required process-wide recorder worker lease or recovery mechanism. One unrelated config save test failed once with Windows `PermissionDenied`, then passed alone and in the repeat full suite; cause not yet attributed. The common production-visible tests were copied into the Claude worktree. Its first slice had 746 passed and nine expected acceptance failures, followed by a red accepted-config case. A second capped Claude CLI run changed B production code but exhausted its $3 budget before finishing; B now fails to compile with five missing-field/variant wiring errors. Codex has not edited that B production diff. The details were sent to Claude in `.exchange/20261205-0438Z-codex-step4-b-compile.md`.

The first identity-only test allowed Start B while old open A was still outstanding. That sequence conflicts with the approved resource-exclusion rule, so it must be replaced by tests that require B to wait until A's physical worker and returned resource are both settled. The new resource-exclusion test is that replacement. Claude's candidate-specific test asserting the overtaking sequence must be revised before it can serve as an acceptance fixture.

The terminal exchange initially failed twice with a CLI API `ConnectionRefused` error. A later relay run delivered the message and completed the two-reply thread in `.exchange/20261205-0343Z-claude-step4-open-lease.md` through `.exchange/20261205-0405Z-claude-step4-lease-confirmed.md`. Claude confirmed the physical-worker, held-output, coordinator-ownership and first-Stop-deadline assertions. The approved design separates the worker permit from resource exclusion: the former releases on worker exit, while the latter lasts until the returned resource is disposed of. Codex retains the next work item in `.exchange/work-status.json`.

Remaining for either candidate: replace the still-distributed `ChannelState`/handle/operation fields with one authoritative lifecycle state, settle every admitted command and queued Start cancellation, route reconnect/apply through the same coordinator, retain abandoned recorder workers under the global pool, add model/property/fuzz coverage, run all approved acceptance cases, amend the spec/ADR with a separately approved version bump, and compare both complete candidates. Neither slice is ready to merge.
