# Recorder redesign supporting evidence

Prepared 2026-12-01. Repository baseline: `b6a46dc551009804466d4996b0a9e4c496b6456b`. Paths below are relative to the wiredata workspace; line numbers refer to that baseline. Excerpts are included so the review remains understandable without repository access. They support the stated observations, not proof of the proposed replacement.

## Admission while the first open is pending

Source: `listener/src/record/controller.rs`, lines 278 onward and 1642 onward.

The initial gate enables acceptance. Existing concurrency fixtures fill the queue while the first segment is still opening and then race overflow with open completion. The intended outcome retains the accepted prefix and leaves admission closed after overflow. Therefore Starting plus Overflow is reachable and must be specified.

```rust
// Items queue while the first segment opens (§56.1).
state: RecordingState::Enabled,
accepting: true,
overflowed: false,
gap_start: None,
```

## Raw output can precede a failed index operation

Source: `listener/src/record/file.rs`, lines 344 through 361.

```rust
self.file.write_all(bytes).await?;
self.stream_offset += bytes.len() as u64;
if let Some(sidecar) = &mut self.sidecar {
    // The index line is constructed from the chunk's start offset and time.
    // ...
    sidecar.write_all(line.as_bytes()).await?;
}
```

The excerpt omits index formatting but preserves operation order. A returned error does not establish that no raw payload was written. The current recorder writer methods return success/error rather than an accepted-prefix receipt. Conservative uncertainty therefore fits the existing interface.

## Flush and finalize share the same underlying confirmation

Source: `listener/src/record/file.rs`, lines 364 through 376.

Raw flush flushes the data file and then its sidecar. Finalize delegates to that flush. Both can therefore establish the same successful confirmation boundary for the controller; neither should have a different recovery rule merely because it is reached through rotation or Stop.

## Confirmation is not storage durability

Source: `listener/docs/listener_specification.md`, section 56.1, around line 1289.

> A flush that is due is not put off by a backlog of queued data; it runs before the next queued item is written. A flush hands the data to the operating system. It is not guaranteed to be on the storage medium.

The replacement uses OS confirmation, preserves flush priority, and avoids a hard recovery-time claim when I/O may block.

## Existing state is distributed

Source: `listener/src/record/controller.rs`, Gate near line 245 and Controller near line 491.

The gate owns public state, accepting, overflowed, and gap start. The controller separately owns segment presence, gap reason, closing-gap status, ever-opened status, retry state, first unflushed position, and last fault. A change that merely moves the same independently mutable facts into differently named fields would preserve the structural weakness.

## Report retention is bounded and can lose history

Source: `listener/src/record/controller.rs`, report capacity near line 209 and report insertion near line 340.

```rust
if reports.len() == MAX_PENDING_REPORTS {
    reports.pop_front();
}
reports.push_back(report);
```

The current fixed limit is 256 unread reports. Exact semantic event creation and guaranteed external delivery are different claims. The replacement requires an explicit incomplete-evidence signal when delivery cannot retain all notices.

## Automated and user Begin share a retrying path

Source: `listener/src/runtime/pipeline.rs`, Begin implementation near line 1482, match and Idle call sites near lines 1273 and 1321.

The Begin path returns early for a non-faulted recorder, but retires and recreates a Faulted recorder. A missing destination sets remembered begin-fault state and emits an error. Passing an explicit origin through one decision function permits user retry while suppressing repeated automated attempts.

## Stop and file ownership extend beyond the controller table

Source: `listener/src/runtime/pipeline.rs`, retirement near line 1530 and bounded finish near line 1985; `evidence/core_redesign.md`, atomic recorder admission and finalization section.

Recorder retirement is detached from reception, and outer finalization uses a deadline. The broader design requires outstanding resource ownership to survive abandonment. Step 3 must preserve that integration boundary and distinguish logical finalization from actual resource release.

## Historical finding labels

The original supplied draft maps LT-1 to repeated fault counting, LT-2 to First/Recovery confusion, LT-3 to an incorrect earliest loss boundary, LT-7 to lost overflow-finalize detail, and LR-3 to automated Begin retries. This package retains those mappings. It does not independently recreate the original November review or treat its severity labels as newly measured findings.

The broader historical ledger remains `evidence/core_redesign_evidence.txt` in the workspace. Its review history supports the need to preserve earlier admission, flush, finalization, and shutdown fixes; this package's concrete source observations are pinned to the baseline above.
