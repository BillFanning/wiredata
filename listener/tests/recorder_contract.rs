#![allow(clippy::disallowed_methods)] // a test spawns tasks freely

#[path = "support/recording_script.rs"]
mod script;

use listener::core::{GapReason, RecordingState};
use listener::record::{
    start_recording, OpenError, OpenKind, RecorderReport, Recording, StreamPos, Timings,
};
use listener::runtime::lifecycle::WorkPool;
use script::{fault, fixture, Item, Operation, WriteResult};
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedReceiver;

struct RetryFirst<S> {
    inner: S,
    failed: bool,
}
#[async_trait::async_trait]
impl<I: listener::record::RecordItem, S: listener::record::SegmentSource<I>>
    listener::record::SegmentSource<I> for RetryFirst<S>
{
    fn period_of(&self, at: std::time::SystemTime) -> Option<String> {
        self.inner.period_of(at)
    }
    fn size_cap(&self) -> Option<u64> {
        self.inner.size_cap()
    }
    async fn open(
        &mut self,
        request: listener::record::OpenRequest,
    ) -> Result<Box<dyn listener::record::RecorderWriter<I>>, OpenError> {
        if !self.failed {
            self.failed = true;
            return Err(OpenError::Retry {
                reason: GapReason::DestinationMissing,
                error: fault(),
            });
        }
        self.inner.open(request).await
    }
}

#[tokio::test]
async fn a04_first_retry_prepares_a_real_destination_without_a_marker() {
    use listener::core::{ChannelId, ChunkTime};
    use listener::record::{
        FileRotationPolicy, OverwritePolicy, RawSegments, SegmentPlan, DESTINATION_MARKER,
    };
    use listener::transport::ReceivedData;
    use std::sync::Arc;
    for rotation in [FileRotationPolicy::None, FileRotationPolicy::Hourly] {
        let root = std::env::temp_dir().join(format!("step3-first-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&root).await.unwrap();
        let destination = if rotation == FileRotationPolicy::None {
            root.join("capture.raw")
        } else {
            root.join("rotated")
        };
        let folder = if rotation == FileRotationPolicy::None {
            root.clone()
        } else {
            destination.clone()
        };
        assert!(!folder.join(DESTINATION_MARKER).exists());
        let source = RetryFirst {
            failed: false,
            inner: RawSegments::new(
                SegmentPlan {
                    destination,
                    channel: "fixture".to_owned(),
                    ext: "raw".to_owned(),
                    rotation,
                    overwrite: OverwritePolicy::Overwrite,
                    size_cap: None,
                },
                true,
                &WorkPool::with_limit(4)
                    .admit_run(1, None, 4)
                    .expect("a fresh pool has room"),
            ),
        };
        let mut recording = start_recording(
            source,
            1024,
            Timings {
                retry: listener::retry::Backoff {
                    first: Duration::from_millis(1),
                    max: Duration::from_millis(1),
                },
                ..timings()
            },
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while recording.current_file().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(folder.join(DESTINATION_MARKER).is_file());
        let path = recording.current_file().unwrap();
        let now = ChunkTime::now();
        recording.try_record(
            Arc::new(ReceivedData {
                channel_id: ChannelId::new(),
                payload: b"payload".to_vec(),
                received_at: now,
            }),
            StreamPos {
                offset: 10,
                at: now.wall_clock,
            },
        );
        let end = recording.finalize().await;
        assert!(end.fault.is_none());
        assert_eq!(end.accounts.confirmed, 7);
        assert!(end.reports.iter().any(
            |r| matches!(r, RecorderReport::GapClosed { start: None, end, .. } if end.offset == 10)
        ));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"payload");
        // Delete only the test's own immediate files and empty directories.
        let mut files = tokio::fs::read_dir(&folder).await.unwrap();
        while let Some(file) = files.next_entry().await.unwrap() {
            tokio::fs::remove_file(file.path()).await.unwrap();
        }
        if folder != root {
            tokio::fs::remove_dir(&folder).await.unwrap();
        }
        tokio::fs::remove_dir(root).await.unwrap();
    }
}

fn pos(offset: u64) -> StreamPos {
    StreamPos {
        offset,
        at: UNIX_EPOCH,
    }
}
fn timings() -> Timings {
    Timings {
        flush: Duration::from_secs(3600),
        ..Timings::default()
    }
}

async fn next(rx: &mut UnboundedReceiver<Operation>) -> Operation {
    tokio::time::timeout(Duration::from_secs(120), rx.recv())
        .await
        .unwrap()
        .unwrap()
}
async fn open(
    rx: &mut UnboundedReceiver<Operation>,
    kind: OpenKind,
    result: Result<(), OpenError>,
) {
    let Operation::Open(request, reply) = next(rx).await else {
        panic!("expected Open")
    };
    assert_eq!(request.kind, kind);
    reply.send(result).unwrap();
    tokio::task::yield_now().await;
}
async fn close(rx: &mut UnboundedReceiver<Operation>, success: bool) {
    let Operation::Close(reply) = next(rx).await else {
        panic!("expected Close")
    };
    reply
        .send(if success { Ok(()) } else { Err(fault()) })
        .unwrap();
    tokio::task::yield_now().await;
}
async fn write(rx: &mut UnboundedReceiver<Operation>, expected: &[u8], result: WriteResult) {
    let Operation::Write(bytes, reply) = next(rx).await else {
        panic!("expected Write")
    };
    assert_eq!(bytes, expected);
    assert!(reply.send(result).is_ok());
    tokio::task::yield_now().await;
}
async fn recovering(recording: &mut Recording<Item>, rx: &mut UnboundedReceiver<Operation>) {
    recording.try_record(Item(vec![1]), pos(0));
    open(
        rx,
        OpenKind::First,
        Err(OpenError::Retry {
            reason: GapReason::OpenFailed,
            error: fault(),
        }),
    )
    .await;
    open(rx, OpenKind::First, Ok(())).await;
    assert_eq!(recording.state(), RecordingState::Enabled);
}
fn opened(reports: &[RecorderReport]) -> usize {
    reports
        .iter()
        .filter(|r| matches!(r, RecorderReport::GapOpened { .. }))
        .count()
}

#[tokio::test(start_paused = true)]
async fn a01_open_pending_overflow_keeps_the_accepted_prefix() {
    let (source, mut rx) = fixture();
    let disk = source.disk.clone();
    let mut recording = start_recording(source, 65, timings());
    let Operation::Open(request, reply) = next(&mut rx).await else {
        panic!()
    };
    assert_eq!(request.kind, OpenKind::First);
    recording.try_record(Item(vec![1]), pos(0));
    recording.try_record(Item(vec![2]), pos(1));
    assert_eq!(recording.gap_episodes(), 1);
    let ending = tokio::spawn(recording.finalize());
    tokio::task::yield_now().await;
    reply.send(Ok(())).unwrap();
    write(&mut rx, &[1], WriteResult::Success).await;
    close(&mut rx, true).await;
    let end = ending.await.unwrap();
    assert!(end.fault.is_none());
    assert_eq!(*disk.lock().unwrap(), vec![1]);
    assert_eq!(end.accounts.offered, 2);
    assert_eq!(end.accounts.confirmed, 1);
    assert_eq!(end.accounts.discarded, 1);
    assert_eq!(opened(&end.reports), 1);
}

#[tokio::test(start_paused = true)]
async fn a03_first_open_outage_is_one_episode_and_keeps_first_semantics() {
    let (source, mut rx) = fixture();
    let recording = start_recording(source, 1024, timings());
    let start = tokio::time::Instant::now();
    for _ in 0..10 {
        open(
            &mut rx,
            OpenKind::First,
            Err(OpenError::Retry {
                reason: GapReason::OpenFailed,
                error: fault(),
            }),
        )
        .await;
    }
    assert!(start.elapsed() >= Duration::from_secs(120));
    assert_eq!(recording.gap_episodes(), 1);
    assert!(!recording.is_unstable());
    let end = recording.finalize().await;
    assert_eq!(opened(&end.reports), 1);
}

#[tokio::test(start_paused = true)]
async fn a05_retry_then_terminal_refusal_ends_the_episode() {
    let (source, mut rx) = fixture();
    let recording = start_recording(source, 1024, timings());
    open(
        &mut rx,
        OpenKind::First,
        Err(OpenError::Retry {
            reason: GapReason::OpenFailed,
            error: fault(),
        }),
    )
    .await;
    open(&mut rx, OpenKind::First, Err(OpenError::Terminal(fault()))).await;
    assert_eq!(recording.state(), RecordingState::Faulted);
    let end = recording.finalize().await;
    assert_eq!(opened(&end.reports), 1);
    assert_eq!(
        end.reports
            .iter()
            .filter(|r| matches!(r, RecorderReport::GapEndedByRefusal { .. }))
            .count(),
        1
    );
    assert!(!end
        .reports
        .iter()
        .any(|r| matches!(r, RecorderReport::GapEndedByStop { .. })));
}

#[tokio::test(start_paused = true)]
async fn a08_a10_candidate_and_tail_split_only_after_confirmation() {
    let (source, mut rx) = fixture();
    let mut recording = start_recording(source, 65, timings());
    recovering(&mut recording, &mut rx).await;
    recording.try_record(Item(vec![2]), pos(100));
    // The candidate is still queued when overflow commits.
    recording.try_record(Item(vec![3]), pos(300));
    let Operation::Mark(mark, reply) = next(&mut rx).await else {
        panic!("expected marker")
    };
    assert_eq!((mark.start.offset, mark.end.offset), (0, 100));
    reply.send(Ok(())).unwrap();
    write(&mut rx, &[2], WriteResult::Success).await;
    let Operation::Flush(reply) = next(&mut rx).await else {
        panic!("candidate must confirm before another payload")
    };
    assert_eq!(recording.gap_episodes(), 1);
    assert_eq!(recording.accounts().buffered, 1);
    assert!(!recording
        .take_reports()
        .iter()
        .any(|r| matches!(r, RecorderReport::GapClosed { .. })));
    let ending = tokio::spawn(recording.finalize());
    tokio::task::yield_now().await;
    reply.send(Ok(())).unwrap();
    close(&mut rx, true).await;
    let end = ending.await.unwrap();
    assert_eq!(end.gap_episodes, 2);
    assert!(end
        .reports
        .iter()
        .any(|r| matches!(r, RecorderReport::GapClosed { end, .. } if end.offset == 100)));
    assert!(end.reports.iter().any(|r| matches!(r, RecorderReport::GapEndedByStop { start: Some(start), .. } if start.offset == 300)));
}

#[tokio::test(start_paused = true)]
async fn a09_candidate_failure_merges_tail_and_cleanup_does_not_confirm() {
    let (source, mut rx) = fixture();
    let mut recording = start_recording(source, 65, timings());
    recovering(&mut recording, &mut rx).await;
    recording.try_record(Item(vec![2]), pos(100));
    let Operation::Mark(_, reply) = next(&mut rx).await else {
        panic!()
    };
    reply.send(Ok(())).unwrap();
    let Operation::Write(_, reply) = next(&mut rx).await else {
        panic!()
    };
    recording.try_record(Item(vec![3]), pos(300));
    let ending = tokio::spawn(recording.finalize());
    tokio::task::yield_now().await;
    assert!(reply.send(WriteResult::Partial(1)).is_ok());
    close(&mut rx, true).await;
    let end = ending.await.unwrap();
    assert_eq!(end.gap_episodes, 1);
    assert_eq!(end.accounts.uncertain, 1);
    assert_eq!(end.accounts.confirmed, 0);
    assert!(end.fault.is_some());
    assert!(!end
        .reports
        .iter()
        .any(|r| matches!(r, RecorderReport::GapClosed { .. })));
}

#[tokio::test(start_paused = true)]
async fn a14_a15_partial_payload_and_index_failure_are_whole_item_uncertainty() {
    for outcome in [WriteResult::Partial(40), WriteResult::IndexFailure] {
        let (source, mut rx) = fixture();
        let disk = source.disk.clone();
        let mut recording = start_recording(source, 1024, timings());
        open(&mut rx, OpenKind::First, Ok(())).await;
        recording.try_record(Item(vec![7; 100]), pos(0));
        let ending = tokio::spawn(recording.finalize());
        tokio::task::yield_now().await;
        write(&mut rx, &[7; 100], outcome).await;
        close(&mut rx, true).await;
        let end = ending.await.unwrap();
        assert!([40, 100].contains(&disk.lock().unwrap().len()));
        assert_eq!(end.accounts.uncertain, 100);
        assert_eq!(end.accounts.discarded, 0);
        assert_eq!(end.accounts.confirmed, 0);
        assert!(end.fault.is_some());
    }
}

#[tokio::test(start_paused = true)]
async fn a16_marker_failure_never_attempts_the_payload() {
    let (source, mut rx) = fixture();
    let disk = source.disk.clone();
    let mut recording = start_recording(source, 1024, timings());
    recovering(&mut recording, &mut rx).await;
    recording.try_record(Item(vec![2; 100]), pos(100));
    let Operation::Mark(_, reply) = next(&mut rx).await else {
        panic!()
    };
    let ending = tokio::spawn(recording.finalize());
    tokio::task::yield_now().await;
    reply.send(Err(fault())).unwrap();
    close(&mut rx, true).await;
    let end = ending.await.unwrap();
    assert!(disk.lock().unwrap().is_empty());
    assert_eq!(end.accounts.discarded, 101);
    assert_eq!(end.accounts.uncertain, 0);
    assert!(end.fault.is_some());
}

#[tokio::test(start_paused = true)]
async fn a26_failed_confirmations_keep_one_episode_and_do_not_reset_backoff() {
    let (source, mut rx) = fixture();
    let mut recording = start_recording(source, 1024, timings());
    recovering(&mut recording, &mut rx).await;
    for (offset, delay) in [(100, 2), (200, 4), (300, 8)] {
        recording.try_record(Item(vec![2]), pos(offset));
        let Operation::Mark(_, reply) = next(&mut rx).await else {
            panic!()
        };
        reply.send(Ok(())).unwrap();
        write(&mut rx, &[2], WriteResult::Success).await;
        let Operation::Flush(reply) = next(&mut rx).await else {
            panic!()
        };
        reply.send(Err(fault())).unwrap();
        close(&mut rx, true).await;
        let failed = tokio::time::Instant::now();
        open(&mut rx, OpenKind::Recovery, Ok(())).await;
        assert_eq!(failed.elapsed(), Duration::from_secs(delay));
    }
    assert_eq!(recording.gap_episodes(), 1);
    assert!(!recording.is_unstable());
    let ending = tokio::spawn(recording.finalize());
    tokio::task::yield_now().await;
    close(&mut rx, true).await;
    let end = ending.await.unwrap();
    assert_eq!(end.accounts.uncertain, 3);
    assert_eq!(end.accounts.confirmed, 0);
}

#[tokio::test(start_paused = true)]
async fn a06_a07_overflow_close_failure_widens_to_older_unconfirmed_bytes() {
    let (source, mut rx) = fixture();
    let mut recording = start_recording(source, 65, timings());
    open(&mut rx, OpenKind::First, Ok(())).await;
    recording.try_record(Item(vec![1]), pos(200));
    let Operation::Write(_, reply) = next(&mut rx).await else {
        panic!()
    };
    recording.try_record(Item(vec![2]), pos(300));
    assert!(reply.send(WriteResult::Success).is_ok());
    close(&mut rx, false).await;
    let end = recording.finalize().await;
    assert_eq!(end.accounts.uncertain, 1);
    assert_eq!(end.accounts.discarded, 1);
    assert_eq!(end.gap_episodes, 1);
    assert_eq!(end.reports.iter().filter(|r| matches!(r, RecorderReport::GapDetail { detail, .. } if detail.contains("finalize failed"))).count(), 1);
    assert!(end.reports.iter().any(|r| matches!(r,
        RecorderReport::GapEndedByStop { reason: GapReason::QueueOverflow, start: Some(start) } if start.offset == 200)));
}

#[tokio::test(start_paused = true)]
async fn a10_candidate_flush_precedes_the_second_payload_and_marks_once() {
    let (source, mut rx) = fixture();
    let mut recording = start_recording(source, 1024, timings());
    recovering(&mut recording, &mut rx).await;
    recording.try_record(Item(vec![2]), pos(100));
    recording.try_record(Item(vec![3]), pos(101));
    let Operation::Mark(_, reply) = next(&mut rx).await else {
        panic!()
    };
    reply.send(Ok(())).unwrap();
    write(&mut rx, &[2], WriteResult::Success).await;
    let Operation::Flush(reply) = next(&mut rx).await else {
        panic!("flush before second payload")
    };
    reply.send(Ok(())).unwrap();
    write(&mut rx, &[3], WriteResult::Success).await;
    let ending = tokio::spawn(recording.finalize());
    close(&mut rx, true).await;
    assert_eq!(ending.await.unwrap().accounts.confirmed, 2);
}

#[tokio::test(start_paused = true)]
async fn a11_rotation_finalization_confirms_the_candidate() {
    let (mut source, mut rx) = fixture();
    source.cap = Some(1);
    let mut recording = start_recording(source, 1024, timings());
    recovering(&mut recording, &mut rx).await;
    recording.try_record(Item(vec![2]), pos(100));
    recording.try_record(Item(vec![3]), pos(101));
    let Operation::Mark(_, reply) = next(&mut rx).await else {
        panic!()
    };
    reply.send(Ok(())).unwrap();
    write(&mut rx, &[2], WriteResult::Success).await;
    close(&mut rx, true).await;
    assert!(recording
        .take_reports()
        .iter()
        .any(|r| matches!(r, RecorderReport::GapClosed { end, .. } if end.offset == 100)));
    open(&mut rx, OpenKind::SizeCap, Ok(())).await;
    write(&mut rx, &[3], WriteResult::Success).await;
    let ending = tokio::spawn(recording.finalize());
    close(&mut rx, true).await;
    let end = ending.await.unwrap();
    assert_eq!(end.accounts.confirmed, 2);
    assert!(!end
        .reports
        .iter()
        .any(|r| matches!(r, RecorderReport::GapEndedByStop { .. })));
}

#[tokio::test(start_paused = true)]
async fn a12_stop_finalization_settles_the_candidate_success_or_uncertainty() {
    for success in [true, false] {
        let (source, mut rx) = fixture();
        let mut recording = start_recording(source, 1024, timings());
        recovering(&mut recording, &mut rx).await;
        recording.try_record(Item(vec![2]), pos(100));
        let Operation::Mark(_, reply) = next(&mut rx).await else {
            panic!()
        };
        reply.send(Ok(())).unwrap();
        let Operation::Write(_, reply) = next(&mut rx).await else {
            panic!()
        };
        let ending = tokio::spawn(recording.finalize());
        tokio::task::yield_now().await;
        assert!(reply.send(WriteResult::Success).is_ok());
        close(&mut rx, success).await;
        let end = ending.await.unwrap();
        assert_eq!(end.fault.is_none(), success);
        assert_eq!(end.accounts.confirmed, u128::from(success));
        assert_eq!(end.accounts.uncertain, u128::from(!success));
        assert_eq!(
            end.reports
                .iter()
                .any(|r| matches!(r, RecorderReport::GapClosed { end, .. } if end.offset == 100)),
            success
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a13_confirmation_of_old_backlog_cannot_close_a_later_gap() {
    let (source, mut rx) = fixture();
    let mut recording = start_recording(
        source,
        65,
        Timings {
            flush: Duration::from_secs(1),
            ..timings()
        },
    );
    open(&mut rx, OpenKind::First, Ok(())).await;
    recording.try_record(Item(vec![1]), pos(0));
    let Operation::Write(_, reply) = next(&mut rx).await else {
        panic!()
    };
    recording.try_record(Item(vec![2]), pos(1));
    let ending = tokio::spawn(recording.finalize());
    tokio::task::yield_now().await;
    assert!(reply.send(WriteResult::Success).is_ok());
    close(&mut rx, true).await;
    let end = ending.await.unwrap();
    assert_eq!(end.accounts.confirmed, 1);
    assert!(!end
        .reports
        .iter()
        .any(|r| matches!(r, RecorderReport::GapClosed { .. })));
}

#[tokio::test(start_paused = true)]
async fn a19_rotation_open_failure_during_stop_discards_the_unattempted_tail() {
    let (mut source, mut rx) = fixture();
    source.cap = Some(1);
    let mut recording = start_recording(source, 1024, timings());
    open(&mut rx, OpenKind::First, Ok(())).await;
    recording.try_record(Item(vec![1]), pos(0));
    recording.try_record(Item(vec![2]), pos(1));
    recording.try_record(Item(vec![3]), pos(2));
    let ending = tokio::spawn(recording.finalize());
    tokio::task::yield_now().await;
    write(&mut rx, &[1], WriteResult::Success).await;
    close(&mut rx, true).await;
    open(
        &mut rx,
        OpenKind::SizeCap,
        Err(OpenError::Retry {
            reason: GapReason::OpenFailed,
            error: fault(),
        }),
    )
    .await;
    let end = ending.await.unwrap();
    assert!(end.fault.is_some());
    assert_eq!(end.accounts.confirmed, 1);
    assert_eq!(end.accounts.discarded, 2);
    assert_eq!(end.accounts.uncertain, 0);
    assert!(rx.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a28_notice_overflow_keeps_authoritative_counts_and_a_permanent_latch() {
    let (mut source, mut rx) = fixture();
    source.cap = Some(1);
    let mut recording = start_recording(source, 65, timings());
    open(&mut rx, OpenKind::First, Ok(())).await;
    for offset in 0..300 {
        recording.try_record(Item(vec![1]), pos(offset));
        if offset > 0 {
            close(&mut rx, true).await;
            open(&mut rx, OpenKind::SizeCap, Ok(())).await;
        }
        write(&mut rx, &[1], WriteResult::Success).await;
    }
    assert_eq!(recording.gap_episodes(), 0);
    assert!(recording.missing_notices() > 0);
    assert!(recording
        .take_reports()
        .iter()
        .any(|r| matches!(r, RecorderReport::MissingNotices { .. })));
    let ending = tokio::spawn(recording.finalize());
    close(&mut rx, true).await;
    let end = ending.await.unwrap();
    assert!(end.missing_notices > 0);
    assert_eq!(end.accounts.confirmed, 300);
}

#[tokio::test(start_paused = true)]
async fn a25_recovery_never_reopens_an_older_rotation_period() {
    let (source, mut rx) = fixture();
    let period = source.period.clone();
    *period.lock().unwrap() = Some("2026-12-01_20".to_owned());
    let mut recording = start_recording(source, 65, timings());
    let Operation::Open(request, reply) = next(&mut rx).await else {
        panic!("expected first open")
    };
    assert_eq!(request.period.as_deref(), Some("2026-12-01_20"));
    reply.send(Ok(())).unwrap();
    recording.try_record(Item(vec![1]), pos(0));
    write(&mut rx, &[1], WriteResult::Partial(0)).await;
    let Operation::Close(reply) = next(&mut rx).await else {
        panic!("expected cleanup")
    };
    *period.lock().unwrap() = Some("2026-12-01_10".to_owned());
    reply.send(Ok(())).unwrap();
    let Operation::Open(request, reply) = next(&mut rx).await else {
        panic!("expected recovery open")
    };
    assert_eq!(request.kind, OpenKind::Recovery);
    assert_eq!(request.period.as_deref(), Some("2026-12-01_20"));
    reply.send(Ok(())).unwrap();
    let ending = tokio::spawn(recording.finalize());
    close(&mut rx, true).await;
    // The partial write left a byte uncertain and no candidate was confirmed,
    // so the Stop ends that gap and fails (§56.1). The period assertions above
    // are what this case is about.
    assert!(ending.await.unwrap().fault.is_some());
}

#[tokio::test(start_paused = true)]
async fn a28_episode_count_survives_lost_gap_notices() {
    let (source, mut rx) = fixture();
    let mut recording = start_recording(
        source,
        65,
        Timings {
            unstable_after: 1000,
            ..timings()
        },
    );
    open(&mut rx, OpenKind::First, Ok(())).await;
    for offset in 0..100 {
        recording.try_record(Item(vec![1]), pos(offset * 2));
        write(&mut rx, &[1], WriteResult::Partial(0)).await;
        close(&mut rx, true).await;
        open(&mut rx, OpenKind::Recovery, Ok(())).await;
        recording.try_record(Item(vec![2]), pos(offset * 2 + 1));
        let Operation::Mark(_, reply) = next(&mut rx).await else {
            panic!("expected marker")
        };
        reply.send(Ok(())).unwrap();
        write(&mut rx, &[2], WriteResult::Success).await;
        let Operation::Flush(reply) = next(&mut rx).await else {
            panic!("expected confirmation")
        };
        reply.send(Ok(())).unwrap();
        tokio::task::yield_now().await;
    }
    assert_eq!(recording.gap_episodes(), 100);
    assert!(recording.missing_notices() > 0);
    let ending = tokio::spawn(recording.finalize());
    close(&mut rx, true).await;
    let end = ending.await.unwrap();
    assert!(end.fault.is_none());
    assert_eq!(end.gap_episodes, 100);
    assert!(end.missing_notices > 0);
    assert_eq!(end.accounts.confirmed, 100);
    assert_eq!(end.accounts.uncertain, 100);
}

#[tokio::test(start_paused = true)]
async fn a18_stop_during_flush_or_overflow_close_settles_that_effect() {
    for closing in [false, true] {
        for success in [false, true] {
            let (source, mut rx) = fixture();
            let mut recording = start_recording(
                source,
                65,
                Timings {
                    flush: Duration::from_secs(1),
                    ..timings()
                },
            );
            open(&mut rx, OpenKind::First, Ok(())).await;
            recording.try_record(Item(vec![1]), pos(0));
            write(&mut rx, &[1], WriteResult::Success).await;
            if closing {
                recording.try_record(Item(vec![2; 2]), pos(1));
            } else {
                tokio::time::advance(Duration::from_secs(1)).await;
            }
            let reply = match next(&mut rx).await {
                Operation::Close(reply) if closing => reply,
                Operation::Flush(reply) if !closing => reply,
                _ => panic!("wrong confirmation operation"),
            };
            let ending = tokio::spawn(recording.finalize());
            tokio::task::yield_now().await;
            reply
                .send(if success { Ok(()) } else { Err(fault()) })
                .unwrap();
            if !closing {
                // Successful flush is followed by Stop close; failed flush
                // disposes the writer. Neither cleanup upgrades uncertainty.
                close(&mut rx, true).await;
            }
            let end = ending.await.unwrap();
            assert_eq!(end.fault.is_none(), success);
            assert_eq!(end.accounts.confirmed, u128::from(success));
            assert_eq!(end.accounts.uncertain, u128::from(!success));
            assert!(rx.try_recv().is_err());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a18_stop_waiting_or_opening_never_starts_an_extra_recovery_attempt() {
    // Initial waiting with no accepted work: no empty file just to Stop.
    let (source, mut rx) = fixture();
    let recording = start_recording(source, 1024, timings());
    assert!(recording.finalize().await.fault.is_none());
    assert!(rx.try_recv().is_err());

    // Recovery waiting: Stop cancels the retry deadline.
    let (source, mut rx) = fixture();
    let recording = start_recording(source, 1024, timings());
    open(
        &mut rx,
        OpenKind::First,
        Err(OpenError::Retry {
            reason: GapReason::OpenFailed,
            error: fault(),
        }),
    )
    .await;
    assert!(recording.finalize().await.fault.is_none());
    assert!(rx.try_recv().is_err());

    // An already dispatched retry may finish, but cannot admit another item
    // or schedule a subsequent retry after Stop, whether it succeeds or fails.
    for success in [true, false] {
        let (source, mut rx) = fixture();
        let recording = start_recording(source, 1024, timings());
        open(
            &mut rx,
            OpenKind::First,
            Err(OpenError::Retry {
                reason: GapReason::OpenFailed,
                error: fault(),
            }),
        )
        .await;
        let Operation::Open(_, reply) = next(&mut rx).await else {
            panic!()
        };
        let ending = tokio::spawn(recording.finalize());
        tokio::task::yield_now().await;
        reply
            .send(if success {
                Ok(())
            } else {
                Err(OpenError::Retry {
                    reason: GapReason::OpenFailed,
                    error: fault(),
                })
            })
            .unwrap();
        if success {
            close(&mut rx, true).await;
        }
        let end = ending.await.unwrap();
        assert_eq!(end.fault.is_none(), success);
        assert!(rx.try_recv().is_err());
    }
}
