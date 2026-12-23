# Development commands

Read [AGENTS.md](AGENTS.md) for the working agreement and crate boundaries.
This reference is a menu: run the checks that the change reaches, as defined
in the agreement's §4. Run commands from the workspace root.

## Build and run

```powershell
# Include sibling crates and test targets, as CI does.
cargo build --workspace --all-targets
cargo build --release

cargo run -p talker -- --gui
cargo run -p talker -- --profile <name>
cargo run -p listener
```

## Tests and formatting

```powershell
cargo test --workspace

# Choose the affected crate or test.
cargo test -p talker
cargo test -p listener
cargo test -p nmea0183
cargo test -p nmea0183 checksum::tests::xor_basic

# Documentation identifier checks across crate docs and AGENTS.md.
cargo test -p talker --test docs

cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check

# Apply formatting when needed; this modifies source files.
cargo fmt
```

## Checks for specific changes

```powershell
# Doc comments: deny broken links and links to private items, as CI does.
$env:RUSTDOCFLAGS = "-D warnings"
cargo doc --workspace --no-deps

# nmea0183: compile with and without optional serde support.
cargo build -p nmea0183
cargo build -p nmea0183 --features serde

# Dependencies: licenses, advisories, banned and duplicate crates (deny.toml).
cargo deny check
```

## Navigation

- [Talker documentation index](talker/docs/INDEX.md)
- [Listener documentation index](listener/docs/INDEX.md)
- [NMEA 0183 specification](nmea0183/docs/nmea0183_specification.md)
- [Unattended deployment](deploy/README.md)
- [Soak runbook](wiredata-soak/README.md)

Find headings or symbols first, then read the relevant sections and references:

```powershell
rg -n '^#{1,3} ' listener/docs/listener_specification.md
rg -n '^## ADR-072' listener/docs/ADR.md
rg -n 'ReconnectPolicy' listener/src
```
