# AGENTS.md

Working agreement and codebase guide for the **wiredata** workspace. Applies to all
ten crates (`talker`, `nmea0183`, `listener`, `wiredata-ui`, `wiredata-timing`,
`wiredata-telemetry`, `wiredata-log`, `wiredata-stop`, `wiredata-cli`,
`wiredata-soak`) and to **any** contributor — human or coding agent (Claude Code, Codex, or otherwise). This is the tool-neutral source of truth; tool-specific files
(e.g. `CLAUDE.md`) should import it rather than duplicate it.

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

Each crate owns a `docs/` folder:

| Crate | Spec | Decisions | Tasks | Superseded revision notes |
|-------|------|-----------|-------|---------------------------|
| `talker` | [talker/docs/talker_specification.md](talker/docs/talker_specification.md) | [talker/docs/ADR.md](talker/docs/ADR.md) | [talker/docs/TODO.md](talker/docs/TODO.md) | [talker/docs/REVISIONS.md](talker/docs/REVISIONS.md) |
| `nmea0183` | [nmea0183/docs/nmea0183_specification.md](nmea0183/docs/nmea0183_specification.md) | [nmea0183/docs/ADR.md](nmea0183/docs/ADR.md) | [nmea0183/docs/TODO.md](nmea0183/docs/TODO.md) | — |
| `listener` | [listener/docs/listener_specification.md](listener/docs/listener_specification.md) | [listener/docs/ADR.md](listener/docs/ADR.md) | [listener/docs/TODO.md](listener/docs/TODO.md) | [listener/docs/REVISIONS.md](listener/docs/REVISIONS.md) |

- `wiredata-ui` (the shared GUI-chrome crate) has **no** `docs/` folder: it is internal
  and small by design. Its decisions live in the app ADR series — talker ADR-016 and
  listener ADR-019 — and any chrome change that alters both apps' look should reference
  them.
- `wiredata-timing`, `wiredata-telemetry`, `wiredata-log`, `wiredata-stop`,
  `wiredata-cli` and `wiredata-soak` likewise have **no** `docs/` folders. Their
  narrow scope is governed by the owning app ADRs (talker ADR-038/039/061 and
  listener ADR-030/032/044/049/050/051).
- Record any non-trivial design choice as a **new ADR entry** in the owning crate's
  `ADR.md` (talker and nmea0183 share one ADR number series; listener has its own).
- Track concrete implementation reminders in the owning crate's `TODO.md`.
- **Deferred / out-of-scope features** are normative in each spec (e.g. listener spec
  Appendix A). Do not implement them without a spec amendment.

### Document versioning

These rules apply to every versioned document across the workspace (specs, ADRs,
TODOs, and any other versioned file):

- A document's version number lives **only at the top** of the document (its header) —
  never repeated anywhere else in the body.
- **Don't put version numbers in filenames.** Keep the version in the header only, so a
  bump is a one-line edit with no rename or reference churn. Our specs follow this:
  `talker_specification.md`, `nmea0183_specification.md`, `listener_specification.md`.
  (If a filename ever does carry a version, the filename and the in-document version
  must stay in sync — rename on every change.)
- **Never change a version number without checking with the user first.** Get explicit
  approval before any bump.
- **Every version change ships with a revision note** at the top of the document,
  summarizing what changed. Label it with a **date**, never a version — the version
  is already in the header, and a body that repeats it breaks the rule above.
- **Keep only the current revision note** in the document. When a bump supersedes the
  previous note, move that note to the crate's `REVISIONS.md` (newest first). The
  history is worth keeping and is not worth making every reader cross to reach §1.

### What goes where

A fact belongs in exactly one of these. When a reviewer says the same fix is
explained in seven places, this is the rule that was not applied:

| Document | States |
|----------|--------|
| Spec | **Current behaviour.** Not how it got there. |
| ADR | The **durable decision** and the boundary it does *not* cross — including a correction, when a decision is later found wrong. |
| TODO | Work **outstanding**. A completed investigation belongs in the ADR it produced. |
| Test | The **case**, and what the assertion does and does not prove. |
| Commit message | The **debugging story**: what the old behaviour was, what failed, which review raised it. |
| Evidence (`evidence/`) | A **review's record as it stood**: the defects it reconstructed and the commits that fixed them. ADRs cite its ids, so it is never edited to match later code. |

Rustdoc describes what exists. It is not a memorial for deleted code — that is
what the commit and, where a decision was involved, the ADR are for.

**A document must not name a test function as evidence for a current claim.**
State the invariant; the test states the case. A cited test name is the one part
of a document guaranteed to rot — it breaks on a rename, and the document then
asserts a guarantee that no longer exists.

`cargo test -p talker --test docs` checks every `docs/` file, and this one, for
backticked identifiers the source no longer contains. It does not check
`evidence/`, which names code as it was when the record was made. Naming an identifier
*because* it was removed is legitimate history; add it to that test's
`REMOVED_ON_PURPOSE` list with a reason. The check found four wrong references
on its first run, in documents that had just been reviewed twice — and a fifth
in the paragraph you are reading.

## 3. Scope & workflow discipline

- **Test-first** for core logic: write the unit/integration tests before or alongside
  the code, not after.
- Keep changes minimal and on-task; don't refactor unrelated code in passing.
- Before finishing, run the §4 checks that the change reaches — always clippy and fmt
  across the workspace, plus the tests for what you touched.
- Commits: imperative subject, explain *why* in the body; group related changes.
- Never commit secrets; profiles and logs may contain real device data.

---

## 4. Build and development commands

```powershell
# Build / test the entire workspace (the --workspace/--all-targets forms are
# what CI runs; the bare forms miss test targets and sibling crates)
cargo build --workspace --all-targets
cargo build --release
cargo test --workspace

# Run a crate binary
cargo run -p talker -- --gui
cargo run -p talker -- --profile <name>
cargo run -p listener

# Test a single crate / a specific test
cargo test -p nmea0183
cargo test -p talker
cargo test -p nmea0183 checksum::tests::xor_basic

# Lint and format (run before finishing)
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt
cargo fmt --all -- --check

# Rustdoc — broken links and links to private items (CI denies warnings)
$env:RUSTDOCFLAGS = "-D warnings"; cargo doc --workspace --no-deps

# Verify nmea0183 optional serde feature compiles cleanly
cargo build -p nmea0183
cargo build -p nmea0183 --features serde

# Dependency policy — licenses, advisories, banned/duplicate crates (deny.toml).
# CI runs this as its own job, so a change that passes everything above can
# still fail the push.
cargo deny check
```

This is a menu, not a per-commit checklist: scope the gate to the crates a change
actually touches. A single-crate change needs that crate's tests plus the workspace
clippy and fmt checks; the `nmea0183` serde build only guards what `nmea0183` can
break; the rustdoc check matters when doc comments change; `cargo deny check`
matters when dependencies change.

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
