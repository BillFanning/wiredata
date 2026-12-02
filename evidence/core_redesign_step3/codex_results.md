# Step 3 implementation evidence

Candidate branch: `codex/step3-recorder`, based on `616d1d6`.
Prepared 2026-12-01. This is the implementation record for this candidate;
selection against another implementation remains a separate review.

## Review commits

- `56f551e`: portable barrier-controlled writer fixture.
- `b37f214`: recorder transition authority, accounting, confirmed continuity and pipeline integration.
- `65b12a2`: contract cases, fuzz/CI wiring and measurement workload.
- `bbf0726`: reproduced backward-clock recovery defect and forward-period guard.
- `863e679`: soak harness consumes the final-summary evidence flag directly.

Documentation is a separate follow-up commit. Nothing has been pushed or merged.
The spec header/revision-note update awaits the separately required approval.

## Mechanism and compatibility

One mutex protects admission, owned-item reservations, payload accounts,
continuity episodes and the report queue. The worker owns the writer and awaits
one operation at a time. Queue transfer does not release the item reservation;
dropping the allocation does. Raw and Display charge backing allocation capacity
plus fixed per-item overhead. Payload accounts use lengths, excluding annotation
and index output. The fixed overhead is a logical budget, not a process-RSS bound;
writer buffers, pipeline retention and OS caches are separate.

Recovery is confirmed by flush/finalize. An overflow after an eligible candidate
stays provisional until confirmation, then becomes its own episode. Failure merges
it back into the existing episode. First-open retries keep First preparation.
Retries do not create episodes or reset backoff. A Stop cutoff closes admission
before waiting for the worker, and a failed accepted drain cannot report clean Stop.

The approved amendments are implemented directly: report variants instead of a
projection, compile-time Loom mutex substitution, and retirement generation
identity only where work can outlive its session. User Begin may retry Faulted;
automatic byte and Idle Begin are suppressed until Stop rearms them. Lost notices
remain a latched fact in snapshots and final summaries, and disqualify soak evidence.

Raw, sidecar and Display file formats, append/refuse behavior, acquisition order,
rotation naming and soft size caps retain their existing implementations. Public
report/result/snapshot structs gain information inside the unpublished listener
crate. The spec amendment is prepared; its header has deliberately not been bumped
because the working agreement requires separate approval.

## Acceptance coverage

The shared barrier fixture is in `listener/tests/support/recording_script.rs`.
It independently releases open, marker, payload, flush and close operations and
can record a simulated output prefix or simulate an index failure after payload output.
The new production-controller cases live in `listener/tests/recorder_contract.rs`.

| Cases | Evidence |
|---|---|
| A01, A03–A16 | Barrier-driven production controller; A04 also uses real Raw segments and sidecars with and without hourly rotation. A11 directly exercises size-cap finalization; existing rotation tests exercise the shared period-close path. |
| A02 | Existing real-thread overflow/open ordering regressions retained; Loom also explores gate ordering. |
| A17 | Existing continuously ready backlog/overdue-flush regression retained. |
| A18–A19 | Pending open, retry, payload, flush, overflow close and Stop finalization; rotation-open failure discards only unattempted backlog. |
| A20 (amended) | Existing bounded shutdown tests require an incomplete finalization result on timeout. Abandoned-worker ownership remains Step 4. |
| A21 (amended) | Pipeline replacement generation rejects the old retirement's runtime events while retaining its diagnostics and fault/evidence totals. |
| A22–A23 | Real Raw/Display file refusals and missing settings via byte and Idle rules; explicit retry and Stop/rearm. |
| A24 | State tests cover empty items, exact budgets, spare allocation capacity, checked overflow and failed enqueue; existing soft-cap tests retained. |
| A25, A27, A29 | Existing backward-clock rotation, distinct-episode instability, and no-payload/no-position regressions retained. A new barrier case reproduces backward-clock recovery and requires the latest successfully opened period. |
| A26 | Repeated failed candidate confirmations retain one episode and increasing backoff. |
| A28, A30 (amended) | Stalled report delivery; permanent missing-notice count; real pipeline diagnostics/event-log path; snapshot-to-summary propagation; verifier rejection. |

The property oracle tracks individual offered items and their classifications,
independently summing production's aggregate accounts after every event. It splits
dispatch and completion so offers and Stop can interleave, and checks reservation
bounds, admission and episode opening/terminal balance. The same bounded event
harness is a fuzz target. It does not model the filesystem or every rotation rule;
the deterministic driver and file tests cover those boundaries.

Loom explores the actual state mutex with a modeled reserve/commit handoff. Tokio's
queue implementation and filesystem behavior are outside Loom; real-thread and
barrier tests complement it. This is bounded exploration, not a proof of all
possible schedules.

## Verification and measurements

Completed locally on Windows, Rust stable 1.99:

- Listener and wiredata-soak full suites passed: 734 Listener unit cases, the
  existing integration suites and 11 verifier library/binary cases. Two existing
  Listener benchmark cases and the long manual soak remain intentionally ignored.
- Additional focused checks passed: 20 barrier contract
  cases, 9 transition-state cases, all 74 pipeline cases, the 512-trace property
  test, and all 3 Loom models.
- Workspace clippy with warnings denied, workspace formatting, documentation
  identifier checks, rustdoc with warnings denied, and dependency policy passed.
  Dependency policy reported duplicate-dependency warnings.
- The new fuzz target compiled. A coverage-guided fuzz campaign was not run
  locally; the existing Linux nightly job discovers and runs it with the other
  fuzz targets. Property testing is not presented as a substitute for that run.

The release example writes 64 MiB (8,192 items of 8 KiB) through real OS files
with a 256 KiB writer buffer and a 1 MiB item budget. Each batch contains 64
items. The recovery workload fails every 256th payload attempt; retry delays and
instability throttling are disabled only for this measurement. Three measured
runs gave:

| Workload | Median offered MiB/s (range) | Payload attempts | Flush/close calls | Segments | Peak retained item budget |
|---|---:|---:|---:|---:|---:|
| Healthy | 316.33 (285.72–351.07) | 8,192 | 1 | 1 | 528,384 bytes |
| Repeated faults/recovery | 252.20 (157.40–289.83) | 8,192 | 64 | 33 | 528,384 bytes |

Each healthy run confirmed all 67,108,864 payload bytes. Each fault run created
32 episodes and settled 253,952 bytes confirmed, 66,854,912 uncertain, zero
discarded. Thirty-one recovery candidates confirmed; the final failed attempt
was followed by reopen and then Stop without another payload. Uncertainty
includes physically written bytes whose confirmation was interrupted.

The 64 calls include failure cleanup and segment closing, not just added recovery
flushes. These short, cache-sensitive runs include open/close/failure overhead and
shared-machine contention, so the rate difference cannot isolate the cost of one
extra flush or establish a performance regression against the previous controller.
The observed call counts establish that healthy recording did not flush per item.
This custom writer does not include timestamp-sidecar or full-pipeline overhead.

The existing Windows external soak harness passed a 60-second loopback run at
4 channels × 1,000 datagrams/second, recording Raw and Display. Its generator
emitted 60,001 records per stream: all 240,004 were verified, with zero records
excused by gaps. Listener exited 0. Eight recording files totalled 47.8 MiB;
peak sampled private memory was 7.2 MiB. Every Display file was nonempty (the
sequence verifier validates Raw, not Display rendering).

The harness copy used hidden process windows and unique channel names; its first
launch lacked the generator binary, so that test Listener was stopped and the
missing binaries built before the successful run in a fresh directory. The
successful run used commit `65b12a2`, before the subsequent recovery-period guard;
that isolated backward-clock path has its own deterministic regression. After
that fix, all 20 contract cases, workspace clippy and formatting passed again.
The added harness summary check was separately executed against the saved healthy
output and a synthetic incomplete summary, accepting the former and rejecting
the latter. The recordings, manifest, sampled memory, console output and channel-filtered event
log are retained under `target/step3-soak-final` in this worktree. This short run
is an integration check, not a multi-hour leak or removable-drive test.

## Remaining risks

- Successful flush/finalize is not an fsync or a stable-storage guarantee.
- A partial write or index error makes the whole attempted item uncertain; a
  failed confirmation also makes the whole unconfirmed window uncertain. Bytes
  can exist on disk without being confirmed. Gap endpoints are conservative
  continuity evidence, not an exact missing-byte count.
- Notice delivery can overflow. The design discloses that loss rather than
  claiming a complete history; event-log delivery has its own existing bounds.
- Step 4 still owns global resource permits, abandonment retention and shutdown
  deadlines. OS I/O that never returns is not solved by this transition design.
- Custom RecordItem implementations must describe retained allocation capacity;
  the compatibility default reports payload length. Production Raw and Display
  override it.
- The deterministic and model checks do not replace long hardware soaks or
  cross-platform CI. No result here selects a winner in the two-candidate review.
