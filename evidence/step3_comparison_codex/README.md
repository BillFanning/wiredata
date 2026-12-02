# Reproduce the Step 3 comparison

Read `report.md` first. Candidate A is `07d5fa2d9a424554c850198447a7ea528d805064`; candidate B is `f70df17767c29cbdf7c9a5c29d554c8ec31f49ea`. B's acceptance groundwork is `3def680e4781bf9bc4f63a83ac8b80e386d0b205`. The common base is `616d1d621484eb88fe7a876b47dc50ee2edf2533`.

`approved-baseline/` contains the design, execution contract, acceptance cases and overriding amendments extracted unchanged from the common base. These establish the agreed requirements; they are not new conclusions of this comparison.

Requirements: the wiredata repository with those objects available, Python 3, PowerShell 7, and the repository's Rust toolchain (these runs used Rust/Cargo 1.99.0, x86_64-pc-windows-msvc). Run commands from the repository unless stated otherwise. Use new worktrees; do not reuse a checkout being edited by another contributor.

```powershell
git worktree add --detach target/worktrees/step3-audit-20261201-a 07d5fa2
git worktree add --detach target/worktrees/step3-audit-20261201-b f70df17
python -X utf8 <package>/setup.py <absolute-repository-path>
```

The setup script verifies commit identities and rejects unrelated tracked edits. It extracts the native fixtures from the pinned Git objects, applies the visible observation/contract normalizations, installs shared tests and examples, and adds a three-line test-only include to each pipeline module. It does not patch production behavior. `shared/extra_parallel.rs`, `shared/extra_pipeline.rs`, `shared/generated.rs`, and `shared/evidence_verifier.rs` contain the new probes. The other shared files show the generated adapters and suites.

In **each** worktree run the following. Give each candidate its own target directory; do not share a Cargo output directory with another active checkout. The expected B failures are listed in the report; a nonzero test exit is part of the result, not an installation problem.

```powershell
$env:CARGO_TARGET_DIR = '<absolute-private-target-directory-for-this-candidate>'
cargo fmt --all
cargo test -j 2 -p listener --lib --test semantic_codex --test semantic_parallel --no-fail-fast
cargo test -j 2 -p wiredata-soak --lib --test comparison_evidence --no-fail-fast
cargo test -j 2 -p listener --lib comparison_pipeline
cargo test -j 2 -p listener --test profile --test runtime_loopback --test soak --test spec_limits --test version_resource --no-fail-fast
cargo test -j 2 -p talker --test docs
cargo clippy -j 2 --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

The native long soak remains ignored by the ordinary integration command. The supplied short external soak is a separate run. Literal `comparison_codex` and `comparison_parallel` suites are included for audit; use the `semantic_*` suites for the contract verdict because the literal suites assert some implementation-specific presentations.

Loom on A:

```powershell
cargo test -j 2 -p listener --features loom --lib loom_
```

Loom on B, preferably with a separate target directory:

```powershell
$env:RUSTFLAGS = '--cfg listener_loom'
cargo test -j 2 -p listener --lib --release loom_gate
Remove-Item Env:RUSTFLAGS
```

For file-I/O measurements, build `cargo build -j 2 --release -p listener --bin listener --example comparison_measure` in each worktree, then run the two `comparison_measure.exe` binaries sequentially in alternating order. The program creates uniquely named synthetic files under its working directory's `target`, then removes only its own files. The supplied measurements use three runs per candidate. Disable competing builds if repeating for precise timing.

For the short external soak, build each listener binary and the soak tools (`cargo build -j 2 --release -p wiredata-soak --bins`). Place each listener in its own binary folder with the **same** generator and the **A** verifier. The supplied `run-soak.ps1` is A's pinned script with unique channel prefixes and hidden background generator startup. `send-ctrl-c.ps1` is its pinned companion. Run sequentially with fresh output directories and available local ports:

```powershell
pwsh -NoProfile -File <package>/run-soak.ps1 -Channels 4 -Rate 1000 -Seconds 60 -Record Both -NamePrefix step3audita -Port 29440 -Bin <A-bin-folder> -Out <fresh-A-output>
pwsh -NoProfile -File <package>/run-soak.ps1 -Channels 4 -Rate 1000 -Seconds 60 -Record Both -NamePrefix step3auditb -Port 29450 -Bin <B-bin-folder> -Out <fresh-B-output>
```

The script starts its own listener/generator, requests a graceful stop from that listener's PID, and bounds its wait. It checks Raw sequences and nonempty Display files. This does not validate every Display rendering rule or long-duration memory growth. Listener writes its ordinary application log in the user-local listener log folder. The distribution includes only selected test summaries/measurements, not recordings, executable binaries, or unrelated application logs.

`SHA256SUMS.txt` covers the distributed files. The ZIP's separate `.sha256` covers the archive itself. No production changes, merge, push, or spec version bump is included.
