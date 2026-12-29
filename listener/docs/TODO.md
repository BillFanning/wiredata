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

## Recording

- [ ] **Write recordings to disk every few seconds (Appendix A).** A drive that
  is pulled, or a power cut, loses whatever the system has not yet written. On
  the Pi that was 59 s of a recording, and the logged gap did not include it.
  Ask the system to write the data periodically, off the reception path, and
  measure it on a slow drive. Needs a spec amendment: durability against power
  loss is deferred there.
- [ ] **Do not warn about free disk space before the folder exists (§56.2).**
  The first recording into a new folder logs "could not check free disk space",
  and about 5 s later that it can be checked again. Nothing is lost, but the
  warning is false. The first `check_recording_disks` appears to run before the
  recording has created its folder; confirm that before changing it.
- [ ] **Suggest a file name when choosing where to record (§59).** Windows adds
  `.raw` or `.disp` to a name typed without one; the Linux file picker does not,
  so the recording is saved without an extension. Fill in a name such as
  `UDP_Channel1.raw` when the picker opens (`Ask::Destination` in
  `gui/dialogs.rs`), on every system.

## Serial

- [ ] **Let RTS/CTS pause the sender on Windows (§14.2).** There `serialport` sets
  `fRtsControl` to enabled, so RTS stays high and a fast sender is never asked to
  wait. Linux drops RTS when the receive buffer fills. Look for a way to set the
  handshake mode, check it on real hardware, and update the "RTS high, set by flow
  control" wording and `docs/listener.md` with it. Talker and Linemon use the same
  setting.

## UDP modes

- [ ] **Say in Linemon whether the port is shared (§15).** Ticking **Request
  shared port** writes a new line in the display, such as `— UDP port 18180,
  broadcast —`, that looks the same as the one before it. Add the sharing state
  to that line (`marker_text_with`). The system may not grant a request, so show
  what `SharedPortStatus` reports, not only that sharing was asked for. Linemon
  does not receive that status yet.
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

- [ ] **Retry a returning device sooner (§9.1, ADR-072).** The wait doubles from
  1 s to 30 s (`RETRY_MAX`), so an adapter plugged back in after 22 s waited 12 s
  more. Choose a shorter longest wait, and decide whether a recording's reopen
  (§56) keeps the same pace and whether Talker's `OPEN_RETRY_MAX` changes too.
- [ ] **A give-up limit, only if asked for (ADR-072).** Reconnecting never
  stops by itself now. If someone needs a Channel to give up, add one key to
  `ReconnectPolicy` and one field to the editor.

## Unattended use

- [ ] **Finish the files when Task Scheduler ends the task (§3.1).** Its **End**
  command sends `WM_CLOSE` to the program's windows, then kills it about a
  second later, whatever the task's `AllowHardTerminate` says (tried on Windows
  11, 2026-12-28). The hidden window in `wiredata-stop` ignores `WM_CLOSE`; treat
  it as a stop request, for both programs. A normal stop should fit in that
  second, but a slow disk may not. Then correct the **Stop** note in
  `deploy/README.md`. Stopping cleanly however long it takes would need a real
  Windows service.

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
