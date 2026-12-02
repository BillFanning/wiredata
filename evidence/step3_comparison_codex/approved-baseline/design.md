# Listener recorder redesign proposal

Draft for approval, 2026-12-01. Scope: core redesign Step 3.

## Decision

Use one transition authority for admission, recorder progress, continuity, and accounting, with a separate driver that exclusively owns the actual file writer. Represent asynchronous operations as explicit outstanding effects. Retain gap history across writer transitions, and confirm recovery through the same operation used to confirm ordinary buffered output.

This targets LT-1, LT-2, LT-3, LT-7, and LR-3. A finding is closed only when its regression cases pass through the production path. The detailed [execution contract](contract.md) and [acceptance cases](acceptance.md) are part of this proposal.

## Diagnosis

The existing controller distributes its decisions across producer flags, controller fields, writer state, and completion paths. The original draft improves the vocabulary but still assumes that asynchronous close/open sequences are atomic, loses gap history in some transitions, and leaves failed write attempts incompletely accounted for.

The recurring weakness is that the same fact has several partial representations. Whether a recording is accepting bytes, recovering, draining an overflow, or stopping must be determined from one committed state. File operations still have unavoidable partial and uncertain outcomes; the design must represent those outcomes without inventing certainty.

## Chosen mechanisms

### One transition authority and one writer owner

The existing short gate lock protects a pure transition function. The producer uses it to admit an item or record its omission. The worker uses it to reserve an effect and later commit its completion. No file operation or await runs under this lock. Expensive formatting happens outside it; report payloads and work per transition are bounded.

The driver owns the writer. At most one file effect is outstanding per recorder. Each effect carries a private operation token, its expected writer generation, and the item or confirmation boundary it affects. A late or duplicate completion cannot reopen admission or settle bytes twice. The state contains writer identities and ownership obligations, not a second independently mutable copy of the writer's lifecycle.

### Typed lifecycle with persistent continuity

The lifecycle distinguishes Off, Faulted, and a live session. Within a live session, the first-open lifecycle can only wait or open. Once an open succeeds, the established lifecycle can wait, open, write, or close. A successful first open transfers the session into the established lifecycle exactly once.

Each live session also carries typed admission and stop intent, continuity, the outstanding effect, and byte accounts. These are bounded components of one state, updated together. Constructors and the transition function enforce their allowed combinations. There are no independent mutable booleans for accepting, overflow, closing a gap, or having opened before.

Continuity is Healthy, Missing, or Recovering. Missing owns a gap episode. Recovering additionally owns the first eligible recovery item's position and, if overflow happens before confirmation, one provisional later loss. That later loss becomes a separate gap only if a confirmed recorded interval separates it from the earlier gap; otherwise the two merge. This preserves useful backlog without prematurely claiming recovery.

### Explicit byte ownership

For a recording session, offered payload bytes partition into queued, in flight, buffered but unconfirmed, confirmed, discarded, and uncertain. Offers while Off or Faulted, and after the Stop admission cutoff, are outside that session's offered total.

A payload that may have been partly written belongs to uncertain if the write fails without a trustworthy accepted-prefix receipt. It never becomes definitely discarded. Unattempted queued payload is discarded on failure. Raw-plus-index failure is conservatively uncertain even if raw bytes may already exist. A successful best-effort cleanup after a failed operation does not retroactively upgrade uncertain bytes.

Raw counts use received payload bytes. Display counts use rendered UTF-8 payload bytes. Queue overhead, sidecar bytes, and generated gap annotations are separate resource/file-size quantities. Stream positions remain in received-stream coordinates and must not be calculated by adding rendered lengths.

### One confirmation rule

Successful flush and successful finalization both confirm the operation's buffered payload boundary. If that boundary includes the recovery candidate, the same transition closes the old gap at the candidate's position. A finalize during rotation or Stop has the same confirmation effect as a periodic flush.

After the first successful recovery payload write, request a flush before writing another payload, unless an already-required finalization will provide that confirmation. This adds one deliberate flush per successful recovery attempt and shortens the provisional interval. It does not impose a wall-clock bound on slow storage.

A display gap annotation is issued once before that candidate's write in the segment. It is provisional until confirmation; partial file output cannot be rolled back. Event-log recovery is committed only after confirmation.

### Uniform failures and stop

A gap episode has an identity, original reason, optional earliest affected position, and bounded detail. Its creation increments the episode count exactly once. Retries and added details do not increment it. Retry backoff resets on confirmed recovery, not on an open that immediately fails to restore recording.

Stop closes admission at the same gate as Offer. Accepted backlog is drained through the ordinary write, rotation, and confirmation rules. Stop suppresses recovery retries. Finalization returns a typed internal outcome distinguishing clean completion, failed completion, and abandonment, projected into existing public results.

Existing outer stop deadlines remain authoritative. A deadline does not assert that a blocked write has ended. The owner retains outstanding resource obligations until work exits; shutdown ownership and global worker limits remain with the surrounding lifecycle work.

### One Begin decision

User Begin and automated Begin use one decision function with an explicit origin. Automated Begin starts an Off recording, is idempotent for a live recording, and does not retry Faulted. Missing settings create a remembered Faulted condition even when no recorder was created. User Begin may retry after settings are corrected. Rule firings remain counted; repeated failures do not spam diagnostics.

## Compatibility decisions

| Surface | Decision |
|---|---|
| Raw bytes, index syntax, display annotation syntax, filenames | Preserve existing formats and segment policies. No frame wrapper or schema migration. |
| Exported recording APIs and report variants | Preserve signatures and variants. Use a private ordered update envelope for extra details, with a legacy projection for existing public consumers. Both projections use the same transition outcomes. |
| Acquisition | Preserve non-blocking admission and short gate locking. No file I/O on the producer. |
| First-open failures | Retry with First semantics until an open actually succeeds. Existing overwrite policy remains in force. |
| Recovery reporting | Change from successful write to successful flush/finalize. No hard one-second recovery promise. |
| Fault count and instability | Count distinct gap episodes; separately identify terminal begin and stop failures. Slow retry remains latched until Stop once unstable. |
| Rule and Idle Begin | Suppress automatic retries of Faulted until an explicit Stop/rearm or user retry. Preserve user retry. |
| Overflow while recovering | Preserve one unresolved episode until confirmation determines whether a distinct later gap exists. Count a later gap only on that determination. |
| Close failure detail | Deliver a diagnostic and event-log detail through the private update stream without opening a duplicate gap. |
| Bounded report overflow | Count missing notices and expose incomplete continuity evidence. A run with incomplete evidence cannot pass the continuity soak check. |

These behavior changes require corresponding Listener spec and ADR amendments when implemented. They do not authorize a public API break. The extra recovery flush needs a throughput check, especially under repeated faults.

## Defect mapping

| Past class or finding | Design feature | Mechanical check |
|---|---|---|
| LT-1 repeated retries counted as faults | Episode creation owns counting; retry only changes deadline | Long-outage and repeated failed-probe traces |
| LT-2 first retry incorrectly uses Recovery | First-open lifecycle has no Recovery constructor | Fail First repeatedly, then succeed without a marker |
| LT-3 loss starts too late | One minimum-position rule over discarded and uncertain intervals | Overflow followed by earlier write/flush failure |
| LT-7 overflow close detail disappears | Failure outcome contains detail; private report adapter consumes it | Close failure reaches both diagnostic and event log |
| LR-3 repeated rule Begin retries a refusal | Begin origin and remembered Faulted condition | Raw and Display, match and Idle, user retry |
| Prior admission race | Offer and admission change commit under one gate | Concurrency model and real threaded adapter tests |
| Prior lost finalize errors and flush starvation | Common confirmation/failure path; due flush precedes next payload | Rotation, Stop, persistent-backlog cases |
| Partial I/O and double counting | In-flight ownership and terminal uncertain classification | Partial write, index failure, duplicate completion |

## Scope and remaining risks

This step preserves sidecar-first acquisition and existing file preparation. It does not promise atomic file-plus-index creation; acquisition repair remains a separately approved step. It does not add wire decoding or generated schemas: Listener's received bytes remain opaque, and no duplicated wire schema is being redesigned here.

Filesystem and device failures can leave uncertain bytes and provisional display annotations on disk. Flush is an OS handoff, not power-loss durability. Stuck I/O can outlive logical Stop. Bounded report delivery can lose evidence, but must no longer lose it silently. The reducer cannot prove that a driver executed an effect correctly; scripted I/O, concurrency tests, and file-backed integration tests cover that boundary.

Approval adopts these decisions and the attached acceptance contract. Implementation follows only after that approval.

## Implementation sequence after approval

1. Land the deterministic regression fixtures and independent reference model, including the disputed recovery-overflow traces. Establish the existing file/format compatibility cases before changing the controller.
2. Introduce private state, accounting, and effect types with their transition tests. Keep the production driver unchanged until the adapter can switch ownership coherently.
3. Connect the driver and gate to the transition authority. Land admission/open behavior, common write/confirmation handling, then rotation/Stop handling in small tested commits. During migration, only one authority may decide a given recorder's state.
4. Connect Begin origin and report adapters, then run concurrency, fault-injection, file-backed, and soak checks. Record approved behavioral decisions in the Listener spec and ADR, and close findings only with their regression evidence.

Both candidate implementations use the same contract and fixtures. Any discovered ambiguity is resolved in that shared contract before comparing results.
