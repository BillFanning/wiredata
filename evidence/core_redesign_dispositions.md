# Core redesign: regression dispositions of the ledger

Snapshot of 2026-11-30, at the end of the core redesign's step 0. One row for each
of the 245 counted records in `core_redesign_evidence.txt`:

- **covered**: a test in the named file exercises that defect's case today.
- **step N**: no such test exists; the core redesign step that adds one.
- **obsolete**: the feature was removed; the reason names the removal.

Totals: 193 covered, 42 assigned to a step, 10 obsolete. Drafted by reading each
record's fix commits and the current tests; a sample of covered and obsolete rows
was checked by hand. This is a record as it stood: tests added by later steps are
named in their commit messages, not here.

| Record | Disposition | Test file or reason |
|---|---|---|
| EH01 | covered | nmea0183/src/proprietary.rs |
| EH02 | step 6 |  |
| EH03 | step 6 |  |
| EH04 | step 6 |  |
| EH05 | covered | nmea0183/src/sentence_type.rs |
| EH06 | step 6 |  |
| EH07 | step 6 |  |
| EH08 | step 6 |  |
| EH09 | step 6 |  |
| EH10 | covered | talker/src/core/message/marker.rs |
| EH11 | covered | listener/src/runtime/listener.rs |
| EH12 | obsolete | Recording subsampling (EveryNth) was removed with the ADR-010 stream-only strip (44008ed) |
| EH13 | covered | listener/src/runtime/listener.rs |
| EH14 | covered | listener/src/runtime/pipeline.rs |
| EH15 | covered | listener/src/runtime/pipeline.rs |
| EH16 | covered | listener/src/gui/detail/stream_view.rs |
| EH17 | covered | listener/src/runtime/matchrule.rs |
| EH18 | covered | listener/tests/runtime_loopback.rs |
| EH19 | covered | listener/tests/runtime_loopback.rs |
| EH20 | covered | listener/src/runtime/pipeline.rs |
| EH21 | covered | listener/src/gui/widgets/mod.rs |
| EH22 | step 7 |  |
| EH23 | step 7 |  |
| EH24 | step 4 |  |
| EH25 | step 7 |  |
| EH26 | covered | listener/src/gui/bridge.rs |
| EH27 | covered | listener/src/gui/state.rs |
| EH28 | covered | listener/src/runtime/listener.rs |
| EH29 | covered | listener/src/runtime/pipeline.rs |
| EH30 | covered | listener/src/gui/state.rs |
| EH31 | step 7 |  |
| EH32 | covered | listener/src/record/file.rs |
| EH33 | covered | listener/src/runtime/listener.rs |
| EH34 | covered | listener/src/gui/bridge.rs |
| EH35 | covered | listener/src/gui/state.rs |
| EH36 | step 7 |  |
| EH37 | step 7 |  |
| EH38 | covered | listener/src/runtime/listener.rs |
| EH39 | covered | listener/src/runtime/listener.rs |
| EH40 | covered | listener/src/runtime/matchrule.rs |
| EH41 | covered | listener/src/runtime/pipeline.rs |
| EH42 | covered | listener/src/record/segments.rs |
| EH43 | covered | listener/src/retention/mod.rs |
| EH44 | covered | listener/src/record/mod.rs |
| EH45 | covered | listener/src/transport/serial.rs |
| EH46 | covered | listener/src/gui/state.rs |
| EH47 | step 8 |  |
| EH48 | covered | listener/src/display/render.rs |
| EH49 | covered | listener/src/display/render.rs |
| EH50 | covered | talker/src/core/message/mod.rs |
| EH51 | covered | talker/src/core/message/mod.rs |
| EH52 | covered | talker/src/core/message/mod.rs |
| EH53 | obsolete | Talker TCP client was removed (talker ADR-073, ded5083) |
| EH54 | covered | talker/src/core/profile/mod.rs |
| EH55 | covered | talker/src/core/scheduler/mod.rs |
| EH56 | step 5 |  |
| EH58 | step 9 |  |
| EH59 | step 5 |  |
| EH60 | step 2 |  |
| EH61 | covered | talker/src/gui/draft.rs |
| EH62 | step 9 |  |
| EH63 | step 4 |  |
| EH64 | covered | listener/src/record/mod.rs |
| EH65 | step 4 |  |
| EH66 | covered | listener/src/runtime/listener.rs |
| EH67 | covered | talker/src/core/runner.rs |
| EH68 | step 5 |  |
| EH69 | step 7 |  |
| EH70 | covered | talker/src/core/supervisor.rs |
| EH71 | covered | talker/src/core/supervisor.rs |
| EH72 | covered | listener/src/runtime/listener.rs |
| EH73 | covered | talker/src/gui/mod.rs |
| EH74 | covered | talker/src/core/supervisor.rs |
| EH75 | covered | talker/src/core/supervisor.rs |
| EH76 | step 5 |  |
| EH77 | covered | listener/src/record/mod.rs |
| EH78 | covered | listener/src/runtime/pipeline.rs |
| EH79 | step 10 |  |
| MH01 | covered | talker/src/core/supervisor.rs |
| MH02 | covered | talker/src/core/runner.rs |
| MH03 | covered | listener/src/runtime/channel.rs |
| MH04 | covered | listener/src/gui/state.rs |
| MH05 | covered | listener/src/gui/state.rs |
| MH06 | covered | talker/src/core/supervisor.rs |
| MH08 | covered | listener/src/runtime/channel.rs |
| MH09 | covered | talker/src/core/supervisor.rs |
| MH10 | covered | talker/src/core/supervisor.rs |
| MH11 | step 6 |  |
| MH12 | covered | talker/src/core/supervisor.rs |
| MH13 | covered | talker/src/core/supervisor.rs |
| MH14 | covered | talker/src/core/channel/serial.rs |
| MH15 | step 6 |  |
| MH16 | covered | talker/src/core/run_summary.rs |
| MH17 | covered | talker/src/gui/mod.rs |
| MH18 | covered | talker/src/gui/mod.rs |
| MH19 | covered | talker/src/gui/mod.rs |
| MH20 | covered | talker/src/core/scheduler/mod.rs |
| MH21 | covered | listener/src/gui/state.rs |
| MH22 | covered | listener/src/gui/state.rs |
| MH23 | covered | listener/src/gui/detail/stream_view.rs |
| MH24 | covered | talker/src/core/supervisor.rs |
| MH25 | obsolete | Listener TCP receive code was removed (listener ADR-047, 8372dca); the TCP acceptor no longer exists |
| MH26 | covered | listener/src/runtime/pipeline.rs |
| MH27 | step 3 |  |
| MH28 | covered | nmea0183/src/time.rs |
| MH29 | step 7 |  |
| MH30 | covered | talker/src/core/runner.rs |
| MH31 | covered | talker/src/gui/diagnostics/mod.rs |
| MH32 | covered | listener/src/transport/serial.rs |
| MH33 | covered | listener/src/core/sync.rs |
| MH34 | covered | listener/src/transport/serial.rs |
| MH35 | covered | talker/src/gui/diagnostics/per_message.rs |
| MH36 | covered | talker/src/gui/diagnostics/cadence.rs |
| MH37 | covered | talker/src/gui/diagnostics/missed_routing.rs |
| MH38 | step 6 |  |
| MH39 | step 8 |  |
| MH40 | covered | listener/src/gui/detail/stream_view.rs |
| MH41 | covered | listener/src/record/file.rs |
| MH42 | covered | listener/src/gui/detail/stream_view.rs |
| MH43 | step 7 |  |
| MH44 | covered | listener/src/gui/detail/stream_view.rs |
| MH45 | covered | talker/src/core/telemetry.rs |
| MH46 | step 6 |  |
| MH47 | covered | talker/src/core/runner.rs |
| MH48 | covered | talker/tests/logging.rs |
| MH49 | covered | talker/src/core/supervisor.rs |
| MH50 | covered | talker/src/core/logging/gui_layer.rs |
| MH51 | covered | wiredata-log/src/lib.rs |
| MH52 | step 6 |  |
| MH53 | covered | talker/src/core/runner.rs |
| MH55 | covered | talker/src/core/message/checksum.rs |
| MH56 | covered | nmea0183/src/sentence.rs |
| MH57 | covered | nmea0183/src/sentence.rs |
| MH58 | covered | nmea0183/src/sentence.rs |
| MH59 | covered | nmea0183/src/ais.rs |
| MH60 | covered | listener/src/runtime/matchrule.rs |
| MH61 | covered | listener/src/transport/serial.rs |
| MH62 | covered | listener/src/runtime/listener.rs |
| MH63 | covered | listener/src/config/mod.rs |
| MH64 | covered | talker/src/core/profile/mod.rs |
| MH65 | covered | talker/src/core/channel/udp.rs |
| MH66 | covered | talker/src/core/channel/config.rs |
| MH67 | covered | talker/src/core/supervisor.rs |
| MH68 | covered | listener/src/record/file.rs |
| MH69 | covered | listener/src/runtime/listener.rs |
| MH70 | covered | wiredata-stop/src/lib.rs |
| MH71 | covered | listener/src/runtime/pipeline.rs |
| MH72 | covered | listener/src/runtime/pipeline.rs |
| MH73 | covered | listener/src/cli/mod.rs |
| MH74 | covered | talker/src/core/message/checksum.rs |
| MH75 | covered | wiredata-timing/src/lib.rs |
| LR01 | step 5 |  |
| LR02 | covered | nmea0183/src/proprietary.rs |
| LR03 | covered | listener/src/config/mod.rs |
| LR04 | covered | listener/src/runtime/listener.rs |
| LR05 | covered | wiredata-telemetry/src/rate.rs |
| LR06 | covered | listener/src/record/controller.rs |
| LR07 | covered | talker/src/core/logging/mod.rs |
| LR08 | covered | listener/src/runtime/pipeline.rs |
| LR09 | covered | listener/src/runtime/listener.rs |
| LR10 | covered | listener/src/runtime/pipeline.rs |
| LR11 | obsolete | Listener disk guard (free-space threshold) was removed (bd9760b); only the size and free-space readout remains |
| LR12 | covered | listener/src/gui/bridge.rs |
| LR13 | covered | listener/src/display/encoding.rs |
| LR14 | covered | listener/src/core/timing.rs |
| LR15 | covered | wiredata-log/src/lib.rs |
| LR16 | covered | wiredata-log/src/lib.rs |
| LR17 | covered | listener/src/record/controller.rs |
| LR18 | covered | listener/src/record/controller.rs |
| LR19 | covered | listener/src/runtime/pipeline.rs |
| LR20 | covered | listener/src/runtime/matchrule.rs |
| LR21 | covered | listener/src/display/render.rs |
| LR22 | covered | listener/src/runtime/listener.rs |
| LR23 | covered | listener/src/runtime/listener.rs |
| LR24 | covered | listener/src/runtime/listener.rs |
| LR25 | covered | listener/src/gui/bridge.rs |
| LR26 | covered | listener/src/gui/bridge.rs |
| LR27 | covered | listener/src/config/mod.rs |
| LR28 | covered | talker/src/core/runner.rs |
| LR29 | covered | talker/src/cli/mod.rs |
| LR30 | covered | talker/src/core/runner.rs |
| LR31 | covered | talker/src/core/supervisor.rs |
| LR32 | covered | talker/src/cli/mod.rs |
| LR33 | covered | listener/src/config/limits.rs |
| LR34 | covered | listener/src/config/limits.rs |
| LR35 | covered | listener/src/runtime/matchrule.rs |
| LR36 | covered | listener/src/runtime/pipeline.rs |
| LR37 | covered | listener/src/runtime/listener.rs |
| LR38 | covered | listener/src/runtime/listener.rs |
| LR39 | covered | listener/src/gui/bridge.rs |
| LR40 | covered | listener/src/gui/bridge.rs |
| LR41 | covered | talker/src/core/supervisor.rs |
| LR42 | covered | listener/src/gui/state.rs |
| LR43 | step 7 |  |
| LR44 | covered | listener/src/gui/linemon_window.rs |
| LR45 | covered | listener/src/cli/mod.rs |
| LR46 | covered | listener/src/runtime/listener.rs |
| LR47 | covered | listener/src/runtime/listener.rs |
| LR48 | covered | listener/src/runtime/build.rs |
| LR49 | covered | wiredata-ui/src/serial.rs |
| LR50 | covered | listener/src/gui/linemon_window.rs |
| LR51 | covered | listener/src/gui/bridge.rs |
| LR52 | obsolete | Talker TCP client was removed (talker ADR-073, ded5083); no TCP peer, EOF or reply path remains |
| LO01 | covered | listener/src/runtime/listener.rs |
| LO02 | covered | listener/src/runtime/pipeline.rs |
| LO03 | covered | wiredata-stop/src/stream.rs |
| LO04 | covered | wiredata-stop/src/lib.rs |
| LO05 | obsolete | Listener TCP receive code (the TCP Listener) was removed (listener ADR-047, 8372dca) |
| LO06 | obsolete | Talker TCP client was removed (talker ADR-073, ded5083) |
| LO07 | covered | talker/src/core/channel/mod.rs |
| LO08 | obsolete | Talker TCP client was removed (talker ADR-073, ded5083); there are no peer replies to drain |
| LO09 | covered | talker/src/core/profile/mod.rs; listener/src/config/mod.rs |
| LO10 | covered | talker/src/core/profile/mod.rs; listener/src/config/mod.rs |
| LO11 | covered | listener/src/config/limits.rs |
| LO12 | covered | listener/src/config/mod.rs |
| LO13 | step 4 |  |
| LO14 | step 7 |  |
| LO15 | obsolete | Talker TCP client was removed (talker ADR-073, ded5083); the Windows TCP write timeout path no longer exists |
| LO16 | covered | talker/src/core/message/marker.rs |
| LO17 | covered | listener/src/runtime/channel.rs |
| LO18 | covered | wiredata-cli/src/lib.rs |
| LO19 | covered | talker/src/core/runner.rs |
| LO20 | obsolete | Reconnect attempt limit (max_attempts) was removed; reconnect is on or off at one fixed pace (listener ADR-072, 9821913) |
| LO21 | covered | talker/src/core/supervisor.rs |
| LO22 | covered | listener/src/record/segments.rs |
| LO23 | covered | talker/src/core/supervisor.rs |
| LO24 | covered | talker/src/cli/mod.rs |
| LO25 | covered | listener/src/runtime/pipeline.rs |
| LO26 | covered | listener/src/diagnostics/console.rs |
| LO27 | step 9 |  |
| LO28 | step 7 |  |
| LO29 | covered | listener/src/gui/linemon_window.rs |
| LO30 | covered | listener/src/gui/linemon_window.rs |
| LO31 | covered | listener/src/gui/linemon_window.rs |
| LO33 | covered | listener/src/gui/linemon_window.rs |
| LO34 | covered | listener/src/gui/detail/mod.rs |
| LO35 | covered | talker/src/core/channel/serial.rs |
| LO36 | covered | wiredata-ui/src/serial.rs |
| LO37 | covered | listener/src/record/file_rotation.rs |
| LO38 | covered | listener/src/runtime/listener.rs |
| LO39 | covered | talker/src/gui/widgets/status.rs |
| LO40 | step 6 |  |
| LO41 | covered | listener/src/runtime/pipeline.rs |
| LO42 | covered | listener/src/gui/linemon_window.rs |
| LO43 | covered | listener/src/transport/udp.rs |
