
#[test]
fn x04_incomplete_evidence_survives_into_the_exported_summary() {
    let cid = ChannelId::new();
    let mut p = pipeline(cid, PipelineCapacities::default()).with_channel_name("comparison");
    p.note_recorder_report(RecordingTap::Raw, missing_report(3));
    let snapshot = p.snapshot();
    let now = std::time::SystemTime::now();
    let summary = crate::runtime::run_summary::ListenerRunSummary::completed(
        crate::runtime::run_summary::RunId::mint(), cid,
        "comparison".into(), "udp".into(), now, now, Duration::ZERO,
        crate::runtime::run_summary::RunEndReason::StopRequested, Some(&snapshot), true,
    );
    assert!(summary.to_report_text().contains("incomplete_recording_evidence=true"), "lost evidence must survive without relying on the event log: {}", summary.to_report_text());
}

#[test]
fn a30_new_report_details_reach_the_real_event_log_once() {
    let text = crate::diagnostics::test_support::capture(|| {
        let mut p = pipeline(ChannelId::new(), PipelineCapacities::default()).with_channel_name("comparison");
        p.note_recorder_report(RecordingTap::Raw, detail_report("shared close failure detail".into()));
        p.note_recorder_report(RecordingTap::Raw, RecorderReport::GapEndedByRefusal {
            reason: crate::core::GapReason::DestinationMissing,
            start: Some(StreamPos { offset:50, at:std::time::SystemTime::now() }),
        });
        p.note_recorder_report(RecordingTap::Display, missing_report(3));
    });
    assert_eq!(text.matches("shared close failure detail").count(),1,"{text}");
    assert_eq!(text.lines().filter(|line| line.contains("comparison") && line.contains("50")).count(),1,"{text}");
    assert_eq!(text.lines().filter(|line| line.contains("comparison") && line.contains("incomplete") && line.contains('3')).count(),1,"{text}");
}
