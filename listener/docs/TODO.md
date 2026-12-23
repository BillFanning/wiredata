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

- [ ] **Verify graceful SIGHUP on the Pi (ADR-119).** Close the SSH
  terminal with Raw and Display recording in flight. Verify the event
  log names SIGHUP, recordings drain and indexes finalize. Repeat during
  startup and with another stop request while draining.

## Recording

- [ ] **Pull a real cable during a recording (ADR-121).** On the Pi, unplug a
  USB serial adapter while recording to a single file with Overwrite, plug it
  back in and check that the file holds what came before and after. Repeat with
  the recording on a drive that goes at the same time.
- [ ] **Do not warn about free disk space before the folder exists (§56.2).**
  The first recording into a new folder logs "could not check free disk space",
  and about 5 s later that it can be checked again. Nothing is lost, but the
  warning is false. The first `check_recording_disks` appears to run before the
  recording has created its folder; confirm that before changing it.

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
