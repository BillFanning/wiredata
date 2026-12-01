# Recorder execution contract

Draft for approval, 2026-12-01. This is the detailed contract for the [design](design.md). Names below describe proposed private types, not existing public APIs.

## Ownership and legal state

The producer and worker commit state transitions under the existing short gate lock. The worker alone executes file effects. The transition function emits bounded effect descriptions and structured notices; it does not await, touch files, format arbitrary strings, or call user code.

The top-level state is Off, Faulted with a completed-session summary, or a live session. A live session has the following components. They are changed only through the transition function.

| Component | Cases and ownership |
|---|---|
| Lifecycle | BeforeFirst contains Waiting or Opening. Established contains Waiting, Opening, Active, or Closing. Only a successful First completion constructs Established. |
| Admission | Accepting; Omitting with the cause and cutoff; or Stopped with the admission cutoff. Stop overrides either other case. |
| Intent | Run or StopRequested. StopRequested cannot schedule another recovery retry. |
| Continuity | Healthy; Missing with one gap episode; or Recovering with that episode, a candidate, and an optional provisional later loss. |
| Effect | Idle, Opening, Writing, Flushing, or Closing. Each outstanding effect owns a unique operation token and its affected item or confirmation boundary. |
| Accounting | Payload totals, queue reservations, current item ownership, earliest unconfirmed position, and bounded per-episode metadata. |

These are not independently assignable fields. BeforeFirst cannot hold an active writer or a Recovery request. Active requires an established writer identity. Closing owns that writer's disposal obligation. Omitting requires an unresolved loss episode or a provisional loss associated with recovery. A recovery candidate must have been accepted after a successful reopen reopened admission. Outstanding effect kind and lifecycle must agree. A StopRequested session never accepts another item.

Use nested enums and constructors for these constraints wherever practical; assert remaining cross-component invariants after every transition in debug/model runs. Do not expose a generic state setter. The finite state/event dispatch must enumerate variants without a wildcard that silently ignores newly added events.

The driver holds the actual writer while an effect executes. The state retains its identity and the obligation to handle the result. The worker never reacquires the gate while retaining another lock the producer needs. Publication and wakeup use the existing bounded/non-blocking mechanism; notification is a hint to inspect committed state, not the authority for whether overflow occurred.

## Positions and bounded ownership

Each Offer receives a monotonic session sequence, a received-stream position, and a payload length in that recorder's units. Sequence orders offers, including zero-length display items. Stream offset orders loss boundaries; the associated arrival time travels with that boundary. A backward wall-clock adjustment cannot move the chosen start forward.

Raw payload length is the received byte length. Display payload length is the rendered UTF-8 byte length. Display stream positions are provenance, not file offsets. Generated annotations and index entries are file output, not additional offered payload. Budget cost includes payload and per-item overhead; zero-length items therefore still consume bounded capacity.

The admission reservation travels with the queued or in-flight item until its payload allocation is released or transferred to another explicitly bounded owner. Removing an item from the queue does not make its retained allocation free. File buffers are bounded separately; buffered-payload accounting stores aggregate counts and boundaries rather than retaining a second payload copy.

Length/cost additions are checked before admission. Counter arithmetic must not wrap. An unrepresentable accounting update produces an explicit accounting failure and closes admission; it cannot silently classify the item as recorded. Size-cap comparisons use checked arithmetic and preserve the existing soft-cap treatment of a single oversized item.

## Byte accounts

Let O be payload offered while this recording session is enabled and before its Stop cutoff. At every committed transition:

```
O = Q + I + B + C + D + U
```

| Account | Meaning |
|---|---|
| Q | Accepted items not yet submitted to a payload write. |
| I | The current payload write attempt; its outcome has not been committed. |
| B | Successfully written payload not yet confirmed by a successful flush/finalize covering it. |
| C | Confirmed payload handed to the OS. This is not a stable-storage guarantee. |
| D | Payload known not to have been attempted, including rejected offers and discarded backlog. |
| U | Payload that may exist partially or wholly but cannot be confirmed after failure or abandonment. |

An Offer increments O and either Q or D atomically. Off/Faulted offers and offers after the Stop cutoff do not change O. A failed enqueue after reservation rolls it back and moves that offered payload to D with an explicit failure notice.

Dispatching a payload transfers Q to I. Successful completion transfers I to B. A failed payload attempt transfers I to U when the writer cannot prove a narrower outcome. If a preceding gap-marker operation fails before payload dispatch, the still-unattempted item goes to D. Remaining Q goes to D on segment failure. Existing B goes to U when its confirmation fails. C never moves backwards.

Raw write success followed by index-write failure is an attempted failure, not evidence that raw bytes are absent. Conservatively classifying the whole item U preserves current writer interfaces. A future trustworthy partial receipt could refine this partition, but is not required or assumed here.

A confirmation effect owns a boundary covering exactly the B that preceded it; no other writer operation runs concurrently. Success transfers that B to C. Failure transfers that B to U and starts or extends loss. Cleanup after a failed write is not a normal confirmation: it releases the resource and reports additional failure detail without upgrading U.

Uncertain and discarded totals are disjoint classifications of offered payload. A gap's range is a conservative continuity envelope, not an assertion that every byte in it is physically absent. Actual on-disk data can overlap an uncertain range. Never sum an envelope's width with D or U to obtain loss totals.

## Gap episodes and recovery candidates

A gap episode owns an identity, original reason, fault time, optional earliest affected position, and bounded detail. Empty-source faults may have no affected byte. Adding evidence takes the minimum stream offset and retains its associated time. Additional failures preserve the original reason and append/coalesce bounded detail.

Creating an episode commits its GapOpened event and increments the episode counter together. The ten-minute instability window uses episode fault times. Once instability is reached, slow retry remains latched until the session ends. Terminal Begin failures and failures while stopping are recorded separately; they do not falsify the episode-count invariant.

Opening a file never closes a gap. A successful reopen establishes an admission fence. The first accepted item after that fence becomes a recovery candidate, with its position retained even while queued. Pre-overflow backlog accepted before the fence can be written and confirmed but cannot close the gap.

Before the candidate payload is dispatched, emit its display gap annotation once if required. The candidate tracks whether that annotation was attempted, whether the payload was attempted, and whether the payload succeeded. Repeated successful writes cannot cause duplicate annotations: after candidate success, the scheduler confirms it before dispatching another payload. Raw has no annotation effect.

If overflow occurs before candidate confirmation, close admission immediately and retain one provisional later loss, starting at the first omitted offer. Emit a detail notice immediately because the worker may be stuck. Do not create a second episode yet. Further omitted offers extend that later loss; they allocate no additional records.

On confirmation covering the candidate, close the original episode at the candidate's position. If a provisional later loss exists, atomically promote it to a new episode, using its original omission time and position, and increment the episode count once. Admission remains closed while the pre-loss backlog drains. This can produce GapClosed followed by GapOpened in one committed transition.

If the candidate fails before confirmation, merge its uncertain/discarded range and any provisional later loss into the original episode. Emit no second GapOpened and do not increment the episode count. Reset the candidate; keep admission closed until a later successful reopen. Metadata is bounded to one episode, one candidate, and one provisional later loss.

If overflow occurs before any eligible recovery candidate was accepted, it simply extends the current episode. If overflow occurs while Healthy, it immediately creates an episode and counts it; accepted pre-overflow backlog still drains. A no-byte episode can close when a recovery candidate is confirmed without producing a display gap line.

## Event handling and scheduling

Completions and scheduling are separate events. A RetryDue event may dispatch an open; its completion is a later event. Rotation may dispatch a close, then an open after close completion. Neither sequence is an atomic transition across I/O.

| Event and applicable context | Committed action |
|---|---|
| User or automatic Begin while Off | Validate settings, create BeforeFirst, and enable admission. Missing settings produce Faulted and one refusal notice. |
| User Begin while Faulted | Revalidate current settings and create a new session if valid. A new user attempt may report a new refusal. |
| Automatic Begin while Faulted | Remain Faulted; count the firing/suppression without repeating the refusal. |
| Begin while live | Idempotent; no wait on file work or retirement. |
| Offer while Accepting, within budget | Enqueue and account atomically; establish a candidate if this is the first eligible recovery item. |
| Offer over budget in any accepting phase, including Opening | Close admission; record the omission using the episode/candidate rules above; retain accepted backlog. |
| Offer while Omitting | Add D and update the applicable loss boundary. |
| Offer while Off, Faulted, or Stopped admission | Ignore for the session's offered total. |
| RetryDue in Waiting, with Run intent and no effect | Dispatch First for BeforeFirst, Recovery for Established. Admission stays closed during a retry open. Initial opening may accept backlog. |
| Open success | Install the matching writer, establish the lifecycle if this was First, and report segment opening. Reopen admission only if Run intent still permits it and no overflow cutoff requires draining. |
| First open retryable failure | Discard Q, create or extend one episode, remain BeforeFirst Waiting, and schedule backoff if Run intent remains. |
| First open terminal failure | Discard Q, finish an existing episode with a terminal-begin cause, report refusal, and settle Faulted. No open episode survives the completed session. |
| Established open failure of either error class | Discard Q, create/extend loss, and wait with backoff; under Stop intent, settle the failed drain without retrying. |
| Dispatch payload with an active idle writer | Check rotation/cap first. If no boundary is needed, transfer the head Q item to I and dispatch the annotation/payload sequence. |
| Write success | Transfer I to B. If it was the candidate, require confirmation before another payload. Otherwise continue draining or ordinary scheduling. |
| Write failure | Classify I or the unattempted candidate as specified above; classify B and Q; retain/merge episode context; perform best-effort disposal once. |
| Flush due with an idle active writer | Dispatch confirmation before the next payload, including while draining overflow or Stop backlog. |
| Flush success | Confirm its B boundary; settle candidate and provisional loss if covered. No candidate or no payload means no recovery claim. |
| Flush failure | Classify B as U, discard Q, create/extend loss, and dispose the segment once. |
| Period/cap boundary before the next queued item | Retain that item in Q; dispatch Close. Success confirms B, then dispatch the ordinary Rotation/SizeCap open needed for backlog. Failure follows segment failure. |
| Overflow cutoff and no Q/I remains | Finalize the segment if present. Confirmation may resolve recovery. Wait before Recovery if Run intent remains; otherwise finish Stop. |
| Stop in any live phase | Set StopRequested and Stopped admission at the gate. Cancel pending retry scheduling; retain outstanding effects and accepted backlog. |
| Stop while Off or Faulted | Idempotently settle Off. Faulted clears its automatic-Begin suppression only on this explicit rearm boundary. |
| Normal Close success | Confirm its boundary, dispose the writer, then follow its continuation: rotation, overflow wait, or terminal settlement. |
| Close failure | Classify its B as U, add close detail, discard Q if continuation cannot proceed, and settle or retry according to intent. Never silently clean up the failure. |

Stop can finish an already-started open and drain accepted backlog. If initial backlog exists but First has not yet been dispatched, one First attempt may be made solely to drain it. Stop can also open a rotation/size-cap successor needed for accepted backlog. It never starts a recovery retry after failure. With no accepted backlog and no outstanding effect, it does not open an empty file just to stop it.

The worker's dispatch priority is: apply Stop intent; settle a matching completion; perform required candidate confirmation or overdue flush; finish a required boundary; then dispatch the next payload or due retry. A permanently nonempty queue cannot starve flush. A timer alone does not force empty period files; preserve the existing item-driven rotation policy and forward-only period selection.

A flush deadline that passes during a busy effect remains due until a flush/finalize services it or the segment is disposed. A timer wakeup while busy must not erase that obligation. Due state is derived from the retained monotonic deadline, not from a lossy wakeup message.

Timer/wakeup events that are no longer applicable are explicit no-ops. Repeated Stop and Begin have the behavior above. Duplicate/stale completions are rejected by token without state or byte mutation; the driver still owns safe disposal of any orphan result. A wrong completion kind for the live token is an internal fault: close admission, preserve ownership, and settle through failure handling. Do not panic or pretend it succeeded. Internal dispatch requests with unmet preconditions are rejected and exposed in debug/model checks.

This dispatch policy covers all event classes in all lifecycle phases. Implementation must enumerate them and test those rejection/no-op cases as well as successful transitions; generators must not filter out an inconvenient but reachable interleaving.

## Retry and termination outcomes

Backoff delays are 1, 2, 4, 8, 16, 30 seconds, then 30 seconds, measured from a completed failed attempt/disposal to the next scheduled attempt. Once unstable, use the existing five-minute interval. Reset ordinary backoff on confirmed recovery. A candidate that repeatedly writes successfully but fails confirmation stays in the same episode and continues backoff.

Stop uses the same confirmation path: a successful finalization covering the candidate emits recovery before terminal settlement. Any remaining episode then ends with a cause of Stop, terminal Begin refusal, or abandonment. Exactly one terminal event follows each episode in a settled session; unresolved live sessions may still have an open episode. Terminal cause is retained internally rather than calling every ending a successful Stop.

Internal finalization carries distinct data and resource outcomes. Clean means all accepted work is settled and the writer was disposed successfully. Failed includes discarded accepted backlog, uncertain payload, operation panic, or finalize error; previously completed historical gaps alone do not make a later clean Stop fail. Abandoned means the outer deadline expired while a resource obligation remained. It is never reported as clean.

On abandonment, terminal accounting conservatively classifies outstanding I/B as U and Q as D, then freezes the session summary. Physical ownership remains with the retiring worker until it releases its retained data and resource. Late completions only release those obligations; they do not rewrite the frozen public outcome. Do not implement abandonment by releasing a worker permit while the underlying task still runs. Integration uses the existing lifecycle owner and deadlines, with any missing global ownership work tracked in its own approved step.

## Reporting and public adapters

The reducer commits numbered internal updates containing existing public reports plus private detail and terminal-episode notices. The pipeline consumes that one stream and produces diagnostics/event-log lines. Existing public report methods remain a projection of the same stream, preserving exported signatures and variants. A recorder has one selected consumer; the private and legacy projections must not race to drain it.

Episode counters and final totals belong to the state, not to successful notice delivery. A bounded notice ring may coalesce repeated detail for one episode. If critical evidence cannot be retained, increment a monotonic missing-notice count and latch incomplete-continuity-evidence. The next snapshot/drain and final summary expose this condition; the event log records it when delivery resumes. This does not reconstruct dropped reports or guarantee delivery after process death.

Thus the model proves exact event creation. Adapter tests prove delivery while capacity suffices and explicit evidence-loss reporting when it does not. The soak verifier must fail or mark the run inconclusive on incomplete evidence, never certify continuity merely because surviving gaps can excuse missing data.

## Worked traces

| Trace | Required result |
|---|---|
| Initial open pending; queue fills; open succeeds | One overflow episode; admission stays closed; accepted prefix drains into the first segment; no Recovery before First succeeds. |
| Initial open fails twice; folder then becomes usable | One episode; all attempts remain First; first confirmed candidate closes it. |
| Gap starts at 0; recovery accepts bytes at 100; overflow at 300; candidate confirms | Close old gap at 100; create later gap at 300; keep draining accepted bytes before 300; count two episodes only after separation is established. |
| Same trace, but candidate/confirmation fails | One original episode spanning the uncertainty; no duplicate GapOpened; later loss merges. |
| Healthy overflow at 300; older unconfirmed data at 200 fails | One episode widened to 200, preserving the original overflow reason and adding write/flush detail. |
| Candidate succeeds; rotation finalization succeeds before periodic flush | Confirmation closes the gap at the candidate, then rotation proceeds. |
| Candidate succeeds; Stop finalization succeeds | Recovery closes at the candidate, then Stop settles; it is not falsely reported as stopping in that old gap. |
| First retry later becomes terminal | The episode ends with terminal-begin cause, Faulted retains the refusal, automated Begin remains suppressed. |
| Stop deadline expires during an attempted write | Frozen result is Abandoned with uncertainty; the late worker retains resource obligations until actual exit. |
