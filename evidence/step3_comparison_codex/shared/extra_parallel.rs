
// Additional contract probes. Identical source runs on both implementations.
#[tokio::test(start_paused = true)]
async fn x01_raw_capacity_is_charged_not_only_payload_length() {
    let io = Io::new();
    io.on(Kind::Open, 1, Plan::hold());
    let mut rig = Rig::quiet(&io, 128);
    rig.held(Kind::Open).await;
    let mut payload = Vec::with_capacity(4096);
    payload.push(7);
    let item = Arc::new(ReceivedData {
        channel_id: ChannelId::new(), payload,
        received_at: ChunkTime { monotonic: std::time::Instant::now(), wall_clock: at(0), wall_clock_source: ArrivalTimestampSource::PostRead },
    });
    io.name(&item, 0);
    rig.recording.as_mut().unwrap().try_record(item, StreamPos { offset:0, at:at(0) });
    let accounts = rig.recording().accounts();
    assert_eq!(accounts.discarded, 1, "retained 4096-byte allocation cannot fit a 128-byte budget");
    assert_eq!(accounts.queued, 0);
    io.release();
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn x02_empty_recovery_item_does_not_confirm_continuity() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    let mut rig = Rig::quiet(&io, DEFAULT_QUEUE_BUDGET);
    gap_then_reopen(&mut rig).await;
    rig.offer(100, 0);
    rig.until("empty write finishes", |r| r.io.count(Kind::Write) == 2).await;
    rig.stop().await;
    assert!(!rig.reports().iter().any(|r| matches!(r, RecorderReport::GapClosed {..})), "zero payload cannot be the first recovered byte");
    assert_eq!(io.count(Kind::MarkGap), 0, "no gap annotation without a nonempty recovery candidate");
}

struct HugeLength;
impl listener::record::RecordItem for HugeLength {
    fn byte_len(&self) -> usize { usize::MAX - 128 }
}
struct NeverOpen;
#[async_trait::async_trait]
impl SegmentSource<HugeLength> for NeverOpen {
    async fn open(&mut self, _:OpenRequest) -> Result<Box<dyn RecorderWriter<HugeLength>>,OpenError> {
        std::future::pending().await
    }
}
#[tokio::test(start_paused = true)]
async fn x05_account_exhaustion_is_represented_or_explicitly_terminal() {
    // Synthetic logical lengths exercise lifetime-counter exhaustion without
    // allocating exabytes. No writer ever observes this test-only item.
    let mut recording = start_recording(NeverOpen,0,quiet());
    let length = (usize::MAX - 128) as u128;
    recording.try_record(HugeLength,StreamPos {offset:0,at:at(0)});
    recording.try_record(HugeLength,StreamPos {offset:1,at:at(1)});
    let a = recording.accounts();
    assert!(a.offered == 2*length || recording.state() == RecordingState::Faulted, "counter exhaustion must not silently erase an offer while remaining live: {a:?}");
}

#[tokio::test(start_paused = true)]
async fn x03_failed_write_closes_admission_before_cleanup_returns() {
    let io = Io::new();
    io.on(Kind::Write, 1, Plan::fail());
    io.on(Kind::Finalize, 1, Plan::hold());
    let mut rig = Rig::quiet(&io, DEFAULT_QUEUE_BUDGET);
    rig.offer(0, 10);
    rig.held(Kind::Finalize).await;
    rig.offer(10, 10);
    let accounts = rig.recording().accounts();
    assert_eq!(accounts.uncertain, 10, "failed attempt is uncertain even if cleanup hangs");
    assert_eq!(accounts.discarded, 10, "offers during failed-writer cleanup are omitted");
    assert_eq!(accounts.queued, 0);
    io.release();
    rig.stop().await;
}
