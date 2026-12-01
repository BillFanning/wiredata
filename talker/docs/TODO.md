# TODO — Talker

Work the `talker` code does not do yet, and workspace-level work. Decisions go in
[ADR.md](ADR.md) and behaviour in the [specification](talker_specification.md).
Tasks for the `nmea0183` library live in
[`nmea0183/docs/TODO.md`](../../nmea0183/docs/TODO.md), and listener's in
[`listener/docs/TODO.md`](../../listener/docs/TODO.md).

Each item names the symbol, file or section where the work lands, so it can be
found again. Remove an item when it is done: the commit says what changed.

---

## Features


## GUI

- [ ] **Every box that holds a value the program will refuse is marked the
  same way.** Raised in a hand check on 2026-11-30: a UDP Destination holding
  a wrong value was not highlighted, though Start was blocked. Talker marks only
  some boxes with the red border (`red_bordered` in `gui::widgets::validation`,
  seven boxes), each with its own rule, and listener marks none. Every box a
  blocker or a refused Save can name should be marked from the same rule that
  refuses it (the one check, ADR-078 and listener ADR-088), in both apps, so
  what is marked and what is refused cannot disagree.

- [ ] **Choices for a UDP destination.** The Destination box
  (`show_udp_destination`) is free text, prefilled with the first three
  numbers of this computer's LAN address. Asked for 2026-11-30: a dropdown
  beside it offering this computer (`127.0.0.1` and its LAN addresses, from the
  list the multicast interface choice already uses, `LocalAddress`) and the
  destinations used recently. Needs a spec amendment to §4.1 first.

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

## Profiles

- [ ] **A save that races another save can fail on Windows.** The tests that
  save one profile from eight threads at once (talker's
  `concurrent_saves_to_one_path_each_land_whole` in `core::profile`, and
  listener's of the same name in `config`) each failed once on 2026-11-30 when
  the whole suite ran in parallel, and passed every time alone. The failure was
  a `save` returning an error, not a torn file, so the likely cause is the
  rename over the target meeting a sharing violation while another writer or
  reader has it open. Find whether `save` should retry the rename briefly, or
  whether the test promises more than Windows gives. The save helper is copied
  in both apps, so the fix goes in both.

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
