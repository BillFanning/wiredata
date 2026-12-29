# TODO — Talker

Work the `talker` code does not do yet, and workspace-level work. Decisions go in
[ADR.md](ADR.md) and behaviour in the [specification](talker_specification.md).
Tasks for the `nmea0183` library live in
[`nmea0183/docs/TODO.md`](../../nmea0183/docs/TODO.md), and listener's in
[`listener/docs/TODO.md`](../../listener/docs/TODO.md).

Each item names the symbol, file or section where the work lands, so it can be
found again. Remove an item when it is done: the commit says what changed.

---

## Release checks

- [ ] Check the §3 exit codes when a stop comes while a port is slow to open.
  Needs a port that is slow: the FTDI adapters open at once.

## GUI

- [ ] **Put the actions first in the Profile menu, in both GUIs.** Save, Save
  As…, Load… and New go at the top, with the Recent list below them. Today
  Recent comes first, so the actions move down as it grows. In Talker the menu
  is `show_profile_menu`; in Listener it is in `show_channel_list`, where
  "Resume this profile on launch" needs a place too.
- [ ] **Leave "Channel 1" out when a channel has a name, in both GUIs.** The
  channel list shows `Channel 1 · GPS` (`channel_title` in `wiredata-ui`), though
  Talker's spec (§3.2) gives the number only to a channel without a name. In
  Listener every name is set and unique, so the number adds nothing. In Talker
  two channels can share a name, so keep the number for those. Talker's messages
  about a profile it cannot save, and its `--echo` output, may still need it.
- [ ] **A freeze not yet explained (Windows, FTDI).** On 2026-11-22 talker
  stopped responding while flow control was changed in both talker and Linemon
  during a CTS stall, over a null-modem pair. After it was force-closed, a
  talker.exe stayed in the process list that could not be killed, with one
  thread waiting in the system, which points at a serial call that never
  returned in the driver. About 25 minutes of the same changes, in both
  orders, and an unplug did not freeze it again. The window thread waits on
  other threads only when talker closes, joining every runner (`join_all`); it
  read the port list itself until that moved to a helper thread (`PortList`),
  which may have been the freeze. A check on 2026-11-27 found nothing else on
  the window thread that can wait on a driver: commands reach the runners with
  `try_send`, the port list's lock is not held while the system lists ports, and
  the join at close, the one wait, gives up after 2 s (ADR-076). If it happens
  again, leave the window open and record its thread states before closing it.
- [ ] **Cache the Cadence grouping and its tooltip.** `cadence_groups` allocates
  and `cadence_tooltip` builds about 1 kB of text every repaint, hovered or not.
  The better shape is a `wiredata-ui` change so `signal_row` builds its tooltip
  only on hover. That touches shared chrome, so do it with the next chrome pass.
- [ ] **Do `running` and `warning` earn two colours? (ADR-050)** They look the
  same to a red-green deficiency. Everywhere they appear, a glyph and a word
  already carry the state, so this is about reinforcement one reader does not
  receive. Revisit if a third state ever wants a colour.

## Unattended use

- [ ] **Running Talker as a service.** `deploy/` has examples for Listener only.
  - Add a systemd unit and a Task Scheduler task for Talker beside Listener's.
  - Check that Talker, started by each, retries a missing port, stops cleanly
    when the system asks, and gives the §3 exit codes.
  - Cover Talker in `deploy/README.md`, and link to it from `README.md` and
    `docs/talker.md`.

## Decisions to make

- [ ] **Should ASCII accept a lone `‹` or `›` as itself, as UTF-8 does?**
  Raised in a hand check on 2026-12-15. In UTF-8, a `‹` or `›` that is not part
  of a complete `‹XX›` marker is sent as the character. In ASCII,
  `compile_ascii` refuses it, and §5.2 says malformed marker syntax is an
  error. That holds even for code pages that contain the character
  (Windows-1252 and Mac OS Roman), where it can be sent only as a marker, such
  as `‹8B›`. Accepting it would make the two formats agree, but a half-typed
  marker would then be sent silently. Changing it needs a spec amendment.

## macOS (planned)

- [ ] **App Nap opt-out.** macOS timers are fine-grained, but App Nap throttles the
  timers of hidden or occluded apps, the counterpart of the Windows throttling both
  apps opt out of (`keep_timer_resolution_when_minimized`). Hold an `NSProcessInfo`
  `beginActivityWithOptions(NSActivityLatencyCritical | NSActivityUserInitiated,
  reason)` token while high-rate work runs, through `wiredata-timing`'s
  `ResolutionCounter`, which is platform-neutral already. Needs `objc2` and
  `objc2-foundation` as macOS-only dependencies.
- [ ] **Platform pass.** Check `serialport` enumeration on macOS (ports are
  `/dev/cu.*`; prefer `cu` to `tty`), eframe and winit windowing, and that every
  `windows-sys` use stays behind `cfg(windows)`. Fonts are bundled, so no font work
  is expected.
- [ ] **Unattended use on macOS.** Unattended use is supported on Windows and
  Linux (`deploy/README.md`). macOS builds and tests in CI, but nobody has run it
  unattended. After the platform pass:
  - Add a launchd example beside `deploy/linux` and `deploy/windows`.
  - Check that launchd's stop (SIGTERM) reaches `wiredata-stop` and that
    recordings finish their files.
  - Check what `request_receive_buffer` reads back. Only Linux reports
    double the size, which the code halves.
  - Run a soak. `run-soak.sh` reads memory from `/proc`, which macOS lacks.

## Ideas that need a spec amendment first

- **AIS as a sendable payload.** `nmea0183` builds and parses `!AIVDM`/`!AIVDO` and
  armors the 6-bit payload, but §5.1 lists five message formats and AIS is not one
  of them. Exposing it, as pre-armored bytes or a per-message-type editor, needs an
  amendment (see the ADR-012 context).
- **One-shot manual send.** A troubleshooting workflow wants to fire a payload once
  at a port or endpoint while listener watches the response. Transmit is talker's
  job; an amendment would define how one-shot sends relate to §5.1 and the
  scheduler, and whether it belongs in the CLI, the GUI or both.
