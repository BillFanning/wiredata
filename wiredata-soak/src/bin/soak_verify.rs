//! Check listener's recordings of a soak run against what `soak-gen` sent
//! (listener ADR-051).
//!
//! ```text
//! soak-verify --manifest gen.txt --recordings DIR --logs LOGDIR ch00=0 ch01=1 ...
//! ```
//!
//! Each `CHANNEL=STREAM` names a listener Channel and the generator stream it
//! received. Its `.raw` files are those in `--recordings` named `CHANNEL.raw`
//! or `CHANNEL_<digit>….raw`. Only explicit run-scoped evidence can excuse gaps. Exits 0 when every Channel passes, 1 when any fails, 2 on a usage
//! or read error.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use wiredata_soak::{verify, LoggedGaps, Segment};

/// How many findings to list for a failing Channel before summarizing.
const LISTED: usize = 20;

struct Args {
    manifest: PathBuf,
    recordings: PathBuf,
    logs: PathBuf,
    recovery: Option<PathBuf>,
    channels: Vec<(String, u16)>,
}

const USAGE: &str =
    "usage: soak-verify --manifest FILE --recordings DIR --logs DIR [--recovery FILE] CHANNEL=STREAM...";

fn parse() -> Result<Args, String> {
    let (mut manifest, mut recordings, mut logs) = (None, None, None);
    let mut recovery = None;
    let mut channels = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--manifest" => manifest = Some(PathBuf::from(value()?)),
            "--recordings" => recordings = Some(PathBuf::from(value()?)),
            "--recovery" => recovery = Some(PathBuf::from(value()?)),
            "--logs" => logs = Some(PathBuf::from(value()?)),
            pair => {
                let (name, stream) = pair
                    .split_once('=')
                    .ok_or(format!("expected CHANNEL=STREAM, not {pair}"))?;
                let stream = stream.parse().map_err(|e| format!("{pair}: stream: {e}"))?;
                channels.push((name.to_owned(), stream));
            }
        }
    }
    if channels.is_empty() {
        return Err("name at least one CHANNEL=STREAM".to_owned());
    }
    Ok(Args {
        manifest: manifest.ok_or("--manifest is required")?,
        recordings: recordings.ok_or("--recordings is required")?,
        logs: logs.ok_or("--logs is required")?,
        recovery,
        channels,
    })
}

/// The last sequence number sent on each stream, from the manifest.
#[derive(Default)]
struct Manifest {
    run: Option<u128>,
    streams: HashMap<u16, (u64, u64)>,
}
fn read_manifest(path: &Path) -> Result<Manifest, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut manifest = Manifest::default();
    for line in text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
    {
        let words: Vec<_> = line.split_whitespace().collect();
        match words.as_slice() {
            ["run", id, "complete"] if manifest.run.is_none() => {
                manifest.run = Some(id.parse().map_err(|_| "invalid run id")?)
            }
            ["stream", s, "port", _, "first", lo, "last", hi]
            | ["stream", s, "first", lo, "last", hi] => {
                let stream = s.parse().map_err(|_| "invalid stream")?;
                let first = lo.parse().map_err(|_| "invalid first")?;
                let last = hi.parse().map_err(|_| "invalid last")?;
                if first > last
                    || last == u64::MAX
                    || manifest.streams.insert(stream, (first, last)).is_some()
                {
                    return Err(format!("invalid or duplicated interval: {line}"));
                }
            }
            _ => return Err(format!("invalid or incomplete manifest: {line}")),
        }
    }
    Ok(manifest)
}

// Independent outage records, never inferred from holes in the recording.
fn recovery(
    text: &str,
    run: Option<u128>,
    channel: &str,
    stream: u16,
) -> Result<LoggedGaps, String> {
    let id = run.ok_or("recovery requires a run-tagged manifest")?;
    let mut gaps = LoggedGaps::default();
    for line in text.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let [r, c, s, lo, hi, file, _reason] = fields.as_slice() else {
            return Err("expected run channel stream first last next-file-or-dash reason".into());
        };
        if r.parse().ok() != Some(id) || *c != channel || s.parse().ok() != Some(stream) {
            return Err("wrong recovery run, channel or stream".into());
        }
        gaps.intervals.push((
            lo.parse().map_err(|_| "invalid start")?,
            hi.parse().map_err(|_| "invalid end")?,
            file.to_string(),
        ));
    }
    if gaps.intervals.is_empty() {
        return Err("empty recovery evidence".into());
    }
    Ok(gaps)
}

/// Whether `file` is one of `channel`'s recordings: `CHANNEL.raw`, or
/// `CHANNEL_` then a period or segment number, which starts with a digit.
fn belongs_to(file: &str, channel: &str) -> bool {
    let Some(stem) = file.strip_suffix(".raw") else {
        return false;
    };
    stem == channel
        || stem
            .strip_prefix(channel)
            .and_then(|rest| rest.strip_prefix('_'))
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

fn read_logs(dir: &Path) -> Result<String, String> {
    let mut text = String::new();
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("listener.log")
        {
            let bytes = std::fs::read(entry.path()).map_err(|e| e.to_string())?;
            text.push_str(&String::from_utf8_lossy(&bytes));
            text.push('\n');
        }
    }
    Ok(text)
}

fn run(args: &Args) -> Result<bool, String> {
    let manifest = read_manifest(&args.manifest)?;
    let logs = read_logs(&args.logs)?;
    let files: Vec<PathBuf> = std::fs::read_dir(&args.recordings)
        .map_err(|e| format!("{}: {e}", args.recordings.display()))?
        .map(|entry| entry.map(|e| e.path()).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    if args.recovery.is_some() && args.channels.len() != 1 {
        return Err("recovery requires exactly one channel".into());
    }

    let mut all_passed = true;
    for (channel, stream) in &args.channels {
        let &(first, last) = manifest
            .streams
            .get(stream)
            .ok_or(format!("the manifest has no stream {stream}"))?;
        let mut segments = Vec::new();
        for path in &files {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if belongs_to(&name, channel) {
                let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
                if let Some(run) = manifest.run {
                    if bytes
                        .as_chunks::<{ wiredata_soak::RECORD_LEN }>()
                        .0
                        .iter()
                        .any(|b| b[14..30] != run.to_le_bytes())
                    {
                        return Err(format!("record from another run in {name}"));
                    }
                }
                segments.push(Segment::read(name.into_owned(), &bytes));
            }
        }
        let files = segments.len();
        let mut gaps = LoggedGaps::read(channel, &logs);
        if let Some(path) = &args.recovery {
            let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
            gaps.intervals = recovery(&text, manifest.run, channel, *stream)?.intervals;
        }
        let verdict = verify(*stream, first, last, segments, &gaps);
        if verdict.passed() {
            println!(
                "{channel}: PASS: {} records in {files} files, {} excused by {} explicit intervals",
                verdict.records,
                verdict.excused,
                gaps.intervals.len()
            );
        } else {
            all_passed = false;
            println!(
                "{channel}: FAIL: {} findings, {} records in {files} files",
                verdict.findings.len(),
                verdict.records
            );
            for finding in verdict.findings.iter().take(LISTED) {
                println!("  {finding}");
            }
            if verdict.findings.len() > LISTED {
                println!("  … and {} more", verdict.findings.len() - LISTED);
            }
        }
    }
    Ok(all_passed)
}

fn check_run(path: &Path, status: i32, count: usize, log: &str) -> Result<(), String> {
    if status != 0
        || count == 0
        || count > 65536
        || !log.lines().any(|s| s.trim() == "summary:")
        || log.contains("incomplete_recording_evidence=true")
    {
        return Err("generator failed or Listener summary missing or incomplete".into());
    }
    let summaries: std::collections::HashSet<_> = log
        .lines()
        .skip_while(|line| line.trim() != "summary:")
        .filter_map(|line| line.trim_start().strip_prefix('[')?.split_once("] "))
        .filter_map(|(name, detail)| (!detail.trim().is_empty()).then_some(name))
        .collect();
    if !(0..count).all(|n| summaries.contains(format!("soak{n:02}").as_str())) {
        return Err("missing Listener channel summary".into());
    }
    let m = read_manifest(path)?;
    if m.run.is_none()
        || m.streams.len() != count
        || !(0..count).all(|n| matches!(m.streams.get(&(n as u16)), Some((0, _))))
    {
        return Err("missing run identity or incomplete generated streams".into());
    }
    Ok(())
}

fn main() -> ExitCode {
    let argv: Vec<_> = std::env::args().skip(1).collect();
    if let [flag, path, status, count, log] = argv.as_slice() {
        if flag == "--check-run" {
            let result = std::fs::read_to_string(log)
                .map_err(|e| e.to_string())
                .and_then(|text| {
                    check_run(
                        Path::new(path),
                        status.parse().unwrap_or(-1),
                        count.parse().unwrap_or(0),
                        &text,
                    )
                });
            if let Err(e) = result {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
            return ExitCode::SUCCESS;
        }
    }
    let args = match parse() {
        Ok(args) => args,
        Err(why) => {
            eprintln!("{why}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(why) => {
            eprintln!("{why}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p1_runner_requires_complete_current_evidence() {
        let path = std::env::temp_dir().join(format!("wiredata-manifest-{}", std::process::id()));
        std::fs::write(&path, "run 42 complete\nstream 0 first 0 last 9\n").unwrap();
        for (status, count, log, ok) in [
            (0, 1, "summary:\n  [soak00] ran throughout", true),
            (0, 1, "summary:", false),
            (0, 1, "summary:\n  [soak01] ran throughout", false),
            (
                0,
                1,
                "summary:\n  [soak00] incomplete_recording_evidence=true",
                false,
            ),
            (1, 1, "summary:\n  [soak00] ran throughout", false),
            (0, 2, "summary:", false),
            (0, 1, "summary: incomplete_recording_evidence=true", false),
            (0, 1, "", false),
        ] {
            assert_eq!(check_run(&path, status, count, log).is_ok(), ok);
        }
        for bad in [
            "stream 0 first 0 last 9",
            "run 42 partial\nstream 0 first 0 last 9",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(check_run(&path, 0, 1, "summary:\n  [soak00] ran throughout").is_err());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn p0_recovery_requires_current_identity() {
        let row = "42 GPS 3 10 19 GPS_2.raw unplug";
        assert!(recovery(row, Some(42), "GPS", 3).is_ok());
        assert!(recovery(row, Some(41), "GPS", 3).is_err());
        assert!(recovery(row, None, "GPS", 3).is_err());
        assert!(recovery(row, Some(42), "AIS", 3).is_err());
        assert!(recovery(row, Some(42), "GPS", 4).is_err());
    }

    #[test]
    fn a_channel_s_files_are_told_apart_from_a_longer_name_s() {
        assert!(belongs_to("ch01.raw", "ch01"));
        assert!(belongs_to("ch01_2026-10-01_08.raw", "ch01"));
        assert!(belongs_to("ch01_2026-10-01_08_2.raw", "ch01"));
        assert!(!belongs_to("ch01_B_2026-10-01.raw", "ch01"));
        assert!(!belongs_to("ch010_2026-10-01.raw", "ch01"));
        assert!(!belongs_to("ch01_2026-10-01_08.disp", "ch01"));
        assert!(!belongs_to("ch01_2026-10-01_08.raw.idx", "ch01"));
    }
}
