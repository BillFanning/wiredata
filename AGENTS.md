# AGENTS.md

Shared working agreement for every contributor and all ten workspace crates.
Tool-specific files such as `CLAUDE.md` import this file instead of duplicating it.

---

## 1. Authority & precedence

When guidance conflicts, follow this order (earlier wins):

1. An explicit instruction from the user in the current task.
2. The relevant crate's **spec** (`<crate>/docs/*_specification.md` or `*-spec-*.md`).
3. The relevant crate's **ADR** (`<crate>/docs/ADR.md`).
4. This file (cross-cutting working rules).

Specs and ADRs are authoritative. **Do not invent architecture or scope** — implement
from the spec. If the spec is silent or seems wrong, ask or record a decision (below);
do not guess and proceed.

## 2. Where things live

Start with the relevant crate, then read only the spec sections and ADRs needed
for the task, including their referenced constraints. Search headings with
`rg -n '^#{1,3} ' <file>` or use the linked indexes; do not load whole specs,
ADR histories, revision archives or evidence folders by default.

The three documented crates own their `docs/` folders:

| Crate | Spec | Decisions | Tasks | Superseded revision notes |
|-------|------|-----------|-------|---------------------------|
| `talker` | [talker/docs/talker_specification.md](talker/docs/talker_specification.md) | [talker/docs/ADR.md](talker/docs/ADR.md) | [talker/docs/TODO.md](talker/docs/TODO.md) | [talker/docs/REVISIONS.md](talker/docs/REVISIONS.md) |
| `nmea0183` | [nmea0183/docs/nmea0183_specification.md](nmea0183/docs/nmea0183_specification.md) | [nmea0183/docs/ADR.md](nmea0183/docs/ADR.md) | [nmea0183/docs/TODO.md](nmea0183/docs/TODO.md) | — |
| `listener` | [listener/docs/listener_specification.md](listener/docs/listener_specification.md) | [listener/docs/ADR.md](listener/docs/ADR.md) | [listener/docs/TODO.md](listener/docs/TODO.md) | [listener/docs/REVISIONS.md](listener/docs/REVISIONS.md) |

- Linked contents: [Talker](talker/docs/INDEX.md), [Listener](listener/docs/INDEX.md).
  Update the corresponding index when adding or renaming an indexed heading.
- Shared crates have no `docs/` folders; their scope belongs to the app ADRs
  listed in §5. Chrome changes affecting both apps reference talker ADR-016 and
  listener ADR-019.
- Record any non-trivial design choice as a **new ADR entry** in the owning crate's
  `ADR.md` (talker and nmea0183 share one ADR number series; listener has its own).
- Track concrete implementation reminders in the owning crate's `TODO.md`.
- **Deferred / out-of-scope features** are normative in each spec (e.g. listener spec
  Appendix A). Do not implement them without a spec amendment.

### Document versioning

For every versioned document:

- Keep its version only in the header, never in the body or filename. If a filename
  already carries a version, keep it in sync by renaming on each change.
- **Get explicit user approval before changing any version number.**
- Every version change needs a revision note at the top, labelled with a date,
  not a version. Keep only the current note; move the previous one to the crate's
  `REVISIONS.md`, newest first.

### What goes where

A fact belongs in one place:

| Document | States |
|----------|--------|
| Spec | **Current behaviour.** Not how it got there. |
| ADR | The **durable decision** and the boundary it does *not* cross — including a correction, when a decision is later found wrong. |
| TODO | Work **outstanding**. A completed investigation belongs in the ADR it produced. |
| Test | The **case**, and what the assertion does and does not prove. |
| Commit message | The **debugging story**: what the old behaviour was, what failed, which review raised it. |
| Evidence (`evidence/`) | A **review's record as it stood**: the defects it reconstructed and the commits that fixed them. ADRs cite its ids, so it is never edited to match later code. |

Rustdoc describes what exists; deleted code belongs in commits or ADRs.
**Do not name test functions as evidence for current claims.** State the invariant;
the test states the case.

`cargo test -p talker --test docs` checks every `docs/` file, and this one, for
backticked identifiers the source no longer contains. It does not check
`evidence/`, which names code as it was when the record was made. Naming an identifier
*because* it was removed is legitimate history; add it to that test's
`REMOVED_ON_PURPOSE` list with a reason.

## 3. Scope & workflow discipline

- **Test-first** for core logic: write the unit/integration tests before or alongside
  the code, not after.
- Keep changes minimal and on-task; don't refactor unrelated code in passing.
- Before finishing, run the §4 checks that the change reaches — always clippy and fmt
  across the workspace, plus the tests for what you touched.
- Commits: imperative subject, explain *why* in the body; group related changes.
- Never commit secrets; profiles and logs may contain real device data.

### Context and cost management (Codex only)

These are Codex working practices. They impose no requirements on other agents
or contributors.

- Work on one coherent task at a time. Start a fresh thread for unrelated work.
- Follow section 2 for targeted reading. Search for symbols and callers first,
  then read enough surrounding code to verify behavior across crate boundaries.
- Run all required checks. Summarize results with exit status and counts, show
  relevant diagnostics, and consult full logs when needed. Avoid pasting bulk
  output, generated files or device data into the conversation.
- Keep updates concise. On long reviews, checkpoint the baseline, scope covered,
  findings with file references, checks run, open risks and next steps before
  compaction or handoff. Resume from that record and recheck changed files.
- Treat 220,000 active tokens as a compaction target. It is a local preference,
  not a billing guarantee. Never reduce review coverage or skip tests to fit it.

---

## 4. Build and development commands

See [DEVELOPMENT.md](DEVELOPMENT.md) for build, run and check commands. Before
finishing a change, run the affected crates' tests and workspace-wide
`cargo clippy --workspace --all-targets -- -D warnings` and
`cargo fmt --all -- --check`. Scope additional checks to the change: optional
serde builds for `nmea0183`, rustdoc for doc comments, dependency policy for
dependency changes. The command reference is a menu, not a per-commit checklist.

MSRV is **1.99**, raised to current stable with each Rust release (talker ADR-008) —
run `rustup update stable` if the build rejects your toolchain.

---

## 5. Architecture

### Workspace layout

Each crate's scope and its boundary are decided in the ADR named beside it;
read that before changing what a crate owns.

- **`nmea0183/`** — pure, publishable NMEA 0183 library (sentences, checksum,
  proprietary, AIS). Imports no application crate (`anyhow`, `eframe`, `clap`,
  `tokio`). `talker` builds outgoing NMEA with it; `listener` only builds ZDA
  Mark annotations (listener ADR-025) and never decodes (ADR-010).
- **`talker/`** — sends scheduled data over serial and UDP. Library plus thin
  binary (ADR-014): logic in `core/`, `cli/` and `gui/` are thin layers.
- **`listener/`** — receives byte streams from serial and UDP, displays and
  records them verbatim, with no decoding (ADR-010). Same shape as `talker`
  (listener ADR-004).
- **`wiredata-ui/`** — shared GUI chrome, depends only on `egui` (talker
  ADR-016 / listener ADR-019). A piece belongs here only if it is purely
  presentational, identical in both apps, and egui-only. Its `diagnostics`
  module is the sole authority on the shared readout vocabulary: read it
  before adding a telemetry readout to either app.
- **`wiredata-timing/`** — the Windows 1 ms timer guard and throttling opt-out,
  nothing more (talker ADR-038/039).
- **`wiredata-telemetry/`** — duration histogram, recent window and
  `RollingRate`; measurement policy stays in the apps.
- **`wiredata-log/`** — the bounded log-file worker (talker ADR-061). Never
  deletes a file (ADR-069); never depends on the apps or GUI crates.
- **`wiredata-stop/`** — OS stop requests for both CLIs (listener ADR-049).
- **`wiredata-cli/`** — unattended-run health lines and the exit-code rule
  (listener ADR-050); no dependencies, no I/O.
- **`wiredata-soak/`** — soak harness for listener (listener ADR-051); never
  depends on the apps, so a shared fault cannot hide.
- **`assets/icons/`** — the icons and `make_icons.py` that draws them
  (listener ADR-085); change the script, not the output.
- **`fuzz/`** — cargo-fuzz targets in their own workspace, run nightly; a crash
  becomes a regression test in its crate.
- **`evidence/`** — review records kept as they stood (see "What goes where").
  Each folder's README says where to start.

### Cross-crate rules

- **Runtimes differ on purpose** (talker ADR-002, listener ADR-001): talker has
  no async runtime — a thread per channel and `crossbeam-channel`; listener is
  a Tokio hybrid with blocking serial reads on their own threads (listener
  spec §97).
- UI threads never perform I/O and never block. Business logic lives in
  `core/` (or the equivalent), never in `cli/` or `gui/`.
- Prefer passing config by value through channels over a `Mutex`.
- **Times are local unless they say UTC** (talker ADR-067). Anything written to
  a file, a log or the wire carries its zone. Durations use the monotonic
  clock. A zone's sign follows the format that owns the field.
- **Errors:** `nmea0183` uses `thiserror` (`NmeaError`); the apps use `anyhow`
  with `.context()` and never panic in production paths.
- **Talker profiles** are TOML, schema `CURRENT_VERSION` in `core::profile`;
  every field `#[serde(default)]`; a different version, an unknown key or a
  missing `version` is refused, with no migration (ADR-057, ADR-062). Profile
  enums are `#[non_exhaustive]`.
- Message formats, NMEA conventions and logging are in the talker and
  nmea0183 specs; read them there rather than here.

---

## 6. Testing conventions

- Unit tests: `#[cfg(test)]` block at the bottom of the file under test.
- Integration tests: `<crate>/tests/` (e.g. `talker/tests/`, `nmea0183/tests/`).
- All `core` (and equivalent internal) modules need unit tests covering normal, edge,
  and error cases.
- `nmea0183` tests cover every sentence type: parsing, construction, and checksum.
- For `listener`, write extraction and queue/backpressure tests before adding transports
  (spec §147).
