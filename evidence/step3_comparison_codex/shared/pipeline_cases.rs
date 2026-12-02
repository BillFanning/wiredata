use super::*;
    struct LateFinalize(Option<tokio::sync::oneshot::Receiver<()>>);

    #[async_trait::async_trait]
    impl crate::record::RawRecorder for LateFinalize {
        async fn write_chunk(
            &mut self,
            _chunk: &ReceivedData,
        ) -> Result<(), crate::core::RecordError> {
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), crate::core::RecordError> {
            Ok(())
        }
        async fn finalize(&mut self) -> Result<(), crate::core::RecordError> {
            if let Some(release) = self.0.take() {
                let _ = release.await;
            }
            Err(crate::core::RecordError::Io(std::io::Error::other(
                "the drive went away",
            )))
        }
    }

    /// A20, the part step 3 keeps: a stop that outlives its time limit is
    /// never reported as a clean finalize.
    #[tokio::test(start_paused = true)]
    async fn a20_a_stop_that_times_out_is_not_reported_clean() {
        let cid = ChannelId::new();
        let (_never, held) = tokio::sync::oneshot::channel();
        let recording = start_raw_recording(LateFinalize(Some(held)), DEFAULT_QUEUE_BUDGET);
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_channel_name("GPS")
            .with_raw_recorder(recording);
        p.ingest(bytes_chunk(cid, b"x"));
        p.finish().await;

        assert!(p.finalization_abandoned());
        assert!(p.diagnostics().errors().any(|e| e
            .message
            .starts_with("finalization incomplete on channel GPS")));
        assert!(
            !p.diagnostics()
                .events()
                .any(|e| e.message == "Raw recording stopped"),
            "a stop that did not finish is not a clean stop"
        );
    }

    /// A21: after a Stop and a Record on the same tap, the new recording
    /// begins while the old one is still finalizing. The old one's late
    /// failure is reported, but it is not the new recording's fault.
    #[tokio::test(start_paused = true)]
    async fn a21_a_late_stop_of_the_previous_recording_does_not_fault_the_new_one() {
        let cid = ChannelId::new();
        let path = temp_path("late-retire");
        let (release, held) = tokio::sync::oneshot::channel();
        let old = start_raw_recording(LateFinalize(Some(held)), DEFAULT_QUEUE_BUDGET);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_channel_name("GPS")
            .with_raw_recorder(old)
            .with_recording_settings(raw_settings(&path))
            .with_event_sender(event_tx);
        let mut started = async |p: &mut ChannelPipeline, what: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                p.poll_recorders();
                if std::iter::from_fn(|| event_rx.try_recv().ok())
                    .any(|e| matches!(e, RuntimeEvent::RecordingStarted(_, RecordingTap::Raw)))
                {
                    return;
                }
                assert!(Instant::now() < deadline, "{what} never started");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };

        started(&mut p, "the old recording").await;
        p.set_recording(false, None).await; // the old one retires, detached
        p.set_recording(true, None).await; // the new one begins after the wait
        started(&mut p, "the new recording").await;

        let _ = release.send(()); // the old one's finalize now fails
        let deadline = Instant::now() + Duration::from_secs(5);
        while !p
            .diagnostics()
            .errors()
            .any(|e| e.message.contains("faulted while stopping"))
        {
            assert!(Instant::now() < deadline, "the old stop was never reported");
            p.reap_retired_recordings();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let late: Vec<RuntimeEvent> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();

        assert!(
            !late
                .iter()
                .any(|e| matches!(e, RuntimeEvent::RecordingFaulted(_, RecordingTap::Raw))),
            "the new recording is not faulted by the old one: {late:?}"
        );
        assert_eq!(p.raw_recording_state(), Some(RecordingState::Enabled));
        p.finish().await;
        let _ = tokio::fs::remove_file(&path).await;
    }

    /// Poll the recorders for `wait`, so any begin a firing started has time
    /// to report.
    async fn poll_for(p: &mut ChannelPipeline, wait: Duration) {
        let until = Instant::now() + wait;
        while Instant::now() < until {
            p.poll_recorders();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn errors_starting(p: &ChannelPipeline, start: &str) -> usize {
        p.diagnostics()
            .errors()
            .filter(|e| e.message.starts_with(start))
            .count()
    }

    fn begin(target: RecordTarget) -> Vec<MatchAction> {
        vec![MatchAction::Record {
            target,
            control: RecordControl::Begin,
        }]
    }

    /// A22 and A23: a byte rule's Begin, firing again and again, does not
    /// retry a recording that could not begin; the user's Record does, and so
    /// does the rule once the user has stopped the recording.
    #[tokio::test]
    async fn a22_a_begin_rule_does_not_retry_a_refused_raw_recording() {
        let cid = ChannelId::new();
        let path = temp_path("rule-refused");
        tokio::fs::write(&path, b"keep").await.unwrap();
        let settings = RawRecordingSettings {
            overwrite: OverwritePolicy::Refuse,
            ..raw_settings(&path)
        };
        let mut p = pipeline(cid, PipelineCapacities::default())
            .with_match_rules(&[byte_rule("begin", b"BEGIN", begin(RecordTarget::Raw))])
            .with_recording_settings(settings);
        let refused = |p: &ChannelPipeline| errors_starting(p, "could not begin Raw recording");

        p.ingest(bytes_chunk(cid, b"BEGIN"));
        p.apply_pending_records().await;
        settle(&mut p, "the refusal", |p| refused(p) == 1).await;
        for _ in 0..3 {
            p.ingest(bytes_chunk(cid, b"BEGIN"));
            p.apply_pending_records().await;
        }
        poll_for(&mut p, Duration::from_millis(300)).await;
        assert_eq!(refused(&p), 1, "the rule does not retry it");
        assert_eq!(
            p.snapshot().matches.len(),
            4,
            "every firing is still counted"
        );

        // A23: the user's Record is a retry.
        p.set_recording(true, None).await;
        settle(&mut p, "the user's retry", |p| refused(p) == 2).await;

        // A23: once the user stops it, the rule may begin it again.
        p.set_recording(false, None).await;
        p.ingest(bytes_chunk(cid, b"BEGIN"));
        p.apply_pending_records().await;
        settle(&mut p, "the rule's begin after a stop", |p| refused(p) == 3).await;
        p.finish().await;
        let _ = tokio::fs::remove_file(&path).await;
    }

    /// A22: an Idle rule's Begin with no destination set reports once, however
    /// often it fires; the user's Record reports again.
    #[tokio::test]
    async fn a22_an_idle_begin_rule_reports_a_missing_destination_once() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[MatchRule {
            name: "quiet".to_string(),
            condition: MatchCondition::Idle { timeout_ms: 500 },
            actions: begin(RecordTarget::Raw),
            enabled: true,
        }]);
        let missing = |p: &ChannelPipeline| errors_starting(p, "can't begin Raw recording");

        for _ in 0..3 {
            p.ingest(bytes_chunk(cid, b"x"));
            p.evaluate_idle_rules(Instant::now() + Duration::from_millis(600));
            p.apply_pending_records().await;
        }
        assert_eq!(p.snapshot().matches.len(), 3, "every firing is counted");
        assert_eq!(missing(&p), 1);

        p.set_recording(true, None).await;
        assert_eq!(missing(&p), 2, "the user's Record reports it again");
    }

    /// A22: the same for a byte rule beginning a Display recording.
    #[tokio::test]
    async fn a22_a_display_begin_rule_reports_a_missing_destination_once() {
        let cid = ChannelId::new();
        let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&[byte_rule(
            "begin",
            b"BEGIN",
            begin(RecordTarget::Display),
        )]);
        let missing = |p: &ChannelPipeline| errors_starting(p, "can't begin Display recording");

        for _ in 0..3 {
            p.ingest(bytes_chunk(cid, b"BEGIN"));
            p.apply_pending_records().await;
        }
        assert_eq!(p.snapshot().matches.len(), 3, "every firing is counted");
        assert_eq!(missing(&p), 1);

        p.set_display_recording(true, None).await;
        assert_eq!(missing(&p), 2, "the user's Record reports it again");
    }

    #[tokio::test]
    async fn a22_a23_automatic_missing_destination_is_suppressed_until_stop_or_user_retry() {
        for idle in [false, true] {
            let cid = ChannelId::new();
            let mut rules = [byte_rule(
                "begin",
                b"B",
                vec![MatchAction::Record {
                    target: RecordTarget::Both,
                    control: RecordControl::Begin,
                }],
            )];
            if idle {
                rules[0].condition = MatchCondition::Idle { timeout_ms: 0 };
            }
            let mut p = pipeline(cid, PipelineCapacities::default()).with_match_rules(&rules);
            for _ in 0..3 {
                p.ingest(bytes_chunk(cid, b"B"));
                if idle {
                    p.evaluate_idle_rules(Instant::now() + Duration::from_secs(1));
                }
                p.apply_pending_records().await;
            }
            assert_eq!(p.diagnostics().errors().count(), 2);
            assert_eq!(p.snapshot().matches.len(), 3);
            p.set_recording(true, None).await;
            p.set_display_recording(true, None).await;
            assert_eq!(p.diagnostics().errors().count(), 4);
            p.stop_recording().await;
            p.stop_display_recording().await;
            p.ingest(bytes_chunk(cid, b"B"));
            if idle {
                p.evaluate_idle_rules(Instant::now() + Duration::from_secs(1));
            }
            p.apply_pending_records().await;
            assert_eq!(p.diagnostics().errors().count(), 6);
        }
    }

    #[tokio::test]
    async fn a22_file_refusal_suppresses_raw_and_display_byte_and_idle_begins() {
        for idle in [false, true] {
            let cid = ChannelId::new();
            let raw_path = temp_path("automatic-refusal-raw");
            let display_path = temp_path("automatic-refusal-display");
            tokio::fs::write(&raw_path, b"keep raw").await.unwrap();
            tokio::fs::write(&display_path, b"keep display")
                .await
                .unwrap();
            let mut rules = [byte_rule(
                "begin",
                b"B",
                vec![MatchAction::Record {
                    target: RecordTarget::Both,
                    control: RecordControl::Begin,
                }],
            )];
            if idle {
                rules[0].condition = MatchCondition::Idle { timeout_ms: 0 };
            }
            let mut raw = raw_settings(&raw_path);
            raw.overwrite = OverwritePolicy::Refuse;
            let mut p = pipeline(cid, PipelineCapacities::default())
                .with_match_rules(&rules)
                .with_recording_settings(raw)
                .with_display_recording_settings(DisplayRecordingSettings {
                    destination: display_path.clone(),
                    channel_name: "guarded".to_owned(),
                    overwrite: OverwritePolicy::Refuse,
                    file_rotation: FileRotationPolicy::None,
                    queue_budget: DEFAULT_QUEUE_BUDGET,
                    size_cap: DEFAULT_SIZE_CAP,
                    extra: DisplayExtra {
                        renderer: DisplayView::default(),
                        mark_gaps: false,
                    },
                });
            for attempt in 0..3 {
                p.ingest(bytes_chunk(cid, b"B"));
                if idle {
                    p.evaluate_idle_rules(Instant::now() + Duration::from_secs(1));
                }
                p.apply_pending_records().await;
                if attempt == 0 {
                    settle(&mut p, "both refused begins", |p| {
                        p.raw_recording_state() == Some(RecordingState::Faulted)
                            && p.display_recording_state() == Some(RecordingState::Faulted)
                    })
                    .await;
                }
            }
            assert_eq!(
                p.diagnostics()
                    .errors()
                    .filter(|d| d.message.contains("could not begin"))
                    .count(),
                2
            );
            assert_eq!(p.snapshot().matches.len(), 3);
            p.set_recording(true, None).await;
            p.set_display_recording(true, None).await;
            settle(&mut p, "both explicit retries refused", |p| {
                p.raw_recording_state() == Some(RecordingState::Faulted)
                    && p.display_recording_state() == Some(RecordingState::Faulted)
            })
            .await;
            assert_eq!(
                p.diagnostics()
                    .errors()
                    .filter(|d| d.message.contains("could not begin"))
                    .count(),
                4
            );
            p.finish().await;
            assert_eq!(tokio::fs::read(&raw_path).await.unwrap(), b"keep raw");
            assert_eq!(
                tokio::fs::read(&display_path).await.unwrap(),
                b"keep display"
            );
            tokio::fs::remove_file(raw_path).await.unwrap();
            tokio::fs::remove_file(display_path).await.unwrap();
        }
    }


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
