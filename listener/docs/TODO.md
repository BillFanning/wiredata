# TODO — Listener

Work the `listener` code does not do yet. Decisions go in [ADR.md](ADR.md) and
behaviour in the [specification](listener_specification.md), whose Appendix A
lists what is deferred on purpose. Workspace-level tasks live in
[`talker/docs/TODO.md`](../../talker/docs/TODO.md).

Each item names the symbol or section where the work lands, so it can be found
again. Remove an item when it is done: the commit says what changed.

---

## Features

- [ ] **A running channel's tab shows the name it is running under.** Asked
  for 2026-12-07: renamed while running, a channel keeps its start name for
  its recordings, log lines and lock until it stops (ADR-089), but its card in
  the channel list shows the new name at once. The card should show the start
  name while it runs (the runtime's `run_name`, which the window does not yet
  receive), and say the new name takes effect at the next start.

- [ ] **Show when the profile has unsaved changes.** Asked for 2026-12-07:
  talker's channel-list header shows the profile's name, "(unsaved profile)"
  before its first save, and ` *` after an unsaved change. Listener tracks no
  dirty flag (see `new_profile` in `gui::channels`, which always confirms for
  that reason), so it needs one, set by every edit Save would write and
  cleared by Save and load. New could then confirm only when something would
  be lost.

- [ ] **Check Windows logoff while a serial port is slow to open, by hand
  (ADR-049, ADR-052).** While the CLI is still opening a slow serial port, a
  Windows logoff should stop it and finalize the recordings already running.
  An automated test covers the code path; this checks the real OS. Optional:
  do it when convenient.
- [ ] **RS-422 and RS-485 (§14.5).** They follow RS-232; nothing is specific to
  them yet beyond the RTS line of §14.3.

## UDP modes

- [ ] **Simplify the UDP receive modes (§15, ADR-047).** On receive, Broadcast
  and Unicast differ only in the socket's broadcast option and in whether Request
  shared port is offered (`udp_mode_and_sharing`). A test on 2026-11-19 found a
  socket in Unicast mode bound to All interfaces receives both kinds of broadcast;
  one bound to a single address missed 255.255.255.255, but the sender was the
  same computer, so check with a second device. Options: merge the two and keep
  Multicast; or one mode with an optional Group. Do it in Linemon and the channel
  editor together, not Linemon alone: they share the widget, and Linemon is where
  a shared port is most used. Port sharing is the catch. A unicast datagram
  reaches only one of the programs sharing a port, so a merged mode either drops
  sharing or needs a warning when unicast arrives on a shared port, which means
  reading each datagram's destination address (`IP_PKTINFO`, `WSARecvMsg`, or
  `IP_RECVDSTADDR` on macOS).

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
