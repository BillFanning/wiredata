# TODO — Listener

Work the `listener` code does not do yet. Decisions go in [ADR.md](ADR.md) and
behaviour in the [specification](listener_specification.md), whose Appendix A
lists what is deferred on purpose. Workspace-level tasks live in
[`talker/docs/TODO.md`](../../talker/docs/TODO.md).

Each item names the symbol or section where the work lands, so it can be found
again. Remove an item when it is done: the commit says what changed.

---

## Features

- [ ] **Check Windows logoff while a serial port is slow to open, by hand
  (ADR-049, ADR-052).** While the CLI is still opening a slow serial port, a
  Windows logoff should stop it and finalize the recordings already running.
  An automated test covers the code path; this checks the real OS. Optional:
  do it when convenient. A plain sign-out was tried on 2026-12-17, with no
  slow port to hand (FTDI ports open at once): Windows closed the CLI's
  console as soon as sign-out began, and Listener stopped gracefully, a
  minute before the sign-out was cancelled. A cancelled sign-out sends no
  `WM_ENDSESSION`, so the stop most likely came from the console's close; the
  event log did not yet record which request it was, and now does. Still to
  do: a port that is slow to open, and a run with no console window.
- [ ] **Check Daily rotation across midnight on the Pi, by hand (§59).** The
  2026-12-19 overnight run checked Hourly rotation across midnight; Daily was
  not run. The Pi is kept set up for it, with the script from that night.
  Expected: one file per Channel for each day, and the bytes of both add up
  to what was sent.

## Stop requests

- [ ] **Stop gracefully on SIGHUP (ADR-049).** A dropped SSH session sends
  SIGHUP, and a terminal Listener then ends as if killed: no summary, no
  finalized recordings. `wiredata_stop`'s stream (`stream.rs`) forwards only
  `SignalKind::interrupt()` and `SignalKind::terminate()`. Talker already
  stops on SIGHUP. Add a `StopRequest` for it, so the log names it.

## Recording

- [ ] **Trim a torn tail after a failed write.** A live write failure (found
  on the Pi on 2026-12-20 with a file-size limit standing in for a full disk)
  leaves part of the last chunk in the `.raw`, and `.raw.idx` rows past the
  end of the `.raw`. The event log says those bytes "were not recorded", yet
  some are in the file. On the failure path (`failed` and `settle_failure` in
  `record/controller.rs`), cut both files back to the confirmed length with
  `set_len` before the next segment, as `repair_index` in `record/file.rs`
  already does on reopen. If a cut can fail too, the line should say the
  bytes "may be partly in the file".
- [ ] **Rule-driven recording into a single file (§55, a decision to make).**
  Found on 2026-12-19. Each Record rule `Begin` is a new enable, so:
  - *Overwrite* empties the file at every trigger: 20 triggers keep only the
    last span. Choose whether Overwrite applies once per run or at every
    Begin.
  - *Refuse* refuses every Begin after the first, with four console lines
    each, one of which says "faulted while stopping" though it faulted at the
    Begin. At 5 triggers a second that is 20 lines a second, the flood ADR-108
    stopped for Notify.
  - The summary counts each refused Begin twice: once at the Begin and again
    when the rule's Stop finalizes the faulted recording
    (`note_recording_stop_for` in `runtime/pipeline.rs`).

## UDP modes

- [ ] **Simplify the UDP receive modes (§15, ADR-047).** On receive, Broadcast
  and Unicast differ only in the socket's broadcast option and in whether Request
  shared port is offered (`udp_mode_and_sharing`). The broadcast option affects
  sending only, on all three systems, and a socket bound to All interfaces
  receives unicast, broadcast and any group it joined. Proposed: one mode with an
  optional Group. Do it in Linemon and the channel editor together, not Linemon
  alone: they share the widget, and Linemon is where a shared port is most used.
  - **Binding to one address.** On Linux and macOS this misses broadcasts. On
    Windows it is unsettled: a test on 2026-11-19 missed 255.255.255.255, but the
    sender was the same computer. Check first with a directed broadcast (such as
    192.168.1.255) from Talker on this PC, then with a second device if needed.
    The binding hover states the result for each system.
  - **Port sharing.** A unicast datagram reaches only one of the programs sharing
    a port, so the shared-port words say that. A warning when unicast arrives on a
    shared port needs each datagram's destination address (`IP_PKTINFO`,
    `WSARecvMsg`, or `IP_RECVDSTADDR` on macOS); defer it. On Linux, turn
    `IP_MULTICAST_ALL` off so a channel gets only the groups it joined.
  - **Identify the sender.** `receive_datagram` gets each datagram's source
    address from `recv_from` and discards it, so a channel fed by two devices
    can't tell them apart. Keep the address with the datagram and show it.
    Where it shows (the display, the event log, the `.disp` file) is still to
    be decided. The received bytes stay as they arrived.

## Reconnect

- [ ] **A give-up limit, only if asked for (ADR-072).** Reconnecting never
  stops by itself now. If someone needs a Channel to give up, add one key to
  `ReconnectPolicy` and one field to the editor.

The retry questions shared with talker are in
[`talker/docs/TODO.md`](../../talker/docs/TODO.md), under Retry and backoff.

## Soak

- [ ] **Soak runs 1 and 2 (ADR-051).** The procedure and pass criteria are in
  [the soak runbook](../../wiredata-soak/README.md). The Linux runner has not
  been run yet.
- [ ] **High-rate recording, if run 2 needs it.** `RawFileRecorder` and
  `DisplayFileRecorder` gather writes in an 8 KiB buffer. Each write that
  reaches the file goes through Tokio's blocking pool. If run 2 shows recording gaps or
  recorder-queue drops at 16 × 1,000/s, there are two candidates: batching
  writes, or giving each recording its own writer thread. A faster matcher is a
  separate question, settled by ADR-053 and its threshold.
