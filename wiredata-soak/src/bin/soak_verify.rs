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

use wiredata_soak::{verify_files, LoggedGaps};

/// How many findings to list for a failing Channel before summarizing.
const LISTED: u64 = 20;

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
    let text = metadata_text(path)?;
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

// Read evidence one bounded line at a time. Refuse excessive inputs
// rather than certifying a truncated summary or an incomplete log.
fn evidence(path: &Path, summary: bool) -> Result<String, String> {
    use std::io::{BufRead, BufReader, Read};
    let mut reader = BufReader::new(std::fs::File::open(path).map_err(|e| e.to_string())?);
    let mut text = String::new();
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let len = reader
            .by_ref()
            .take(1024 * 1024 + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(|e| e.to_string())?;
        if len == 0 {
            break;
        }
        if len > 1024 * 1024 {
            return Err("oversized evidence line".into());
        }
        if summary && std::str::from_utf8(&bytes).is_err() {
            return Err("invalid UTF-8 in Listener summary".into());
        }
        let line = String::from_utf8_lossy(&bytes);
        if line.contains("incomplete_recording_evidence=true")
            || (!summary && line.contains("incomplete recording evidence"))
            || (summary
                && (line.trim() == "summary:"
                    || (!text.is_empty() && line.trim_start().starts_with('['))))
        {
            text.push_str(&line);
            if text.len() > 16 * 1024 * 1024 {
                return Err("excessive summary evidence".into());
            }
        }
    }
    Ok(text)
}

fn read_logs(
    dir: &Path,
    channels: &[(String, u16)],
) -> Result<std::collections::HashSet<String>, String> {
    let mut incomplete = std::collections::HashSet::new();
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("listener.log")
        {
            let text = evidence(&entry.path(), false)?;
            for (channel, _) in channels {
                if LoggedGaps::read(channel, &text).incomplete_evidence {
                    incomplete.insert(channel.clone());
                }
            }
        }
    }
    Ok(incomplete)
}

fn metadata_text(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(16 * 1024 * 1024 + 1)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    if text.len() > 16 * 1024 * 1024 {
        return Err("excessive manifest or recovery evidence".into());
    }
    Ok(text)
}

fn run(args: &Args) -> Result<bool, String> {
    let manifest = read_manifest(&args.manifest)?;
    let logs = read_logs(&args.logs, &args.channels)?;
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
                segments.push(path.clone());
            }
        }
        let files = segments.len();
        let mut gaps = LoggedGaps {
            incomplete_evidence: logs.contains(channel),
            ..Default::default()
        };
        if let Some(path) = &args.recovery {
            let text = metadata_text(path)?;
            gaps.intervals = recovery(&text, manifest.run, channel, *stream)?.intervals;
        }
        let verdict = verify_files(*stream, first, last, &segments, manifest.run, &gaps)?;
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
                verdict.finding_count, verdict.records
            );
            for finding in verdict.findings.iter() {
                println!("  {finding}");
            }
            if verdict.finding_count > LISTED {
                println!("  … and {} more", verdict.finding_count - LISTED);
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
            let result = evidence(Path::new(log), true).and_then(|text| {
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
    fn bounded_log_scan_keeps_failures_and_rejects_oversized_or_invalid_summaries() {
        let path = std::env::temp_dir().join(format!("wd-summary-{}", std::process::id()));
        std::fs::write(
            &path,
            b"noise\nsummary:\n [soak00] ok\nincomplete_recording_evidence=true\n",
        )
        .unwrap();
        let text = evidence(&path, true).unwrap();
        assert!(text.contains("incomplete_recording_evidence=true") && !text.contains("noise"));
        std::fs::write(&path, vec![b'x'; 1024 * 1024 + 1]).unwrap();
        assert!(evidence(&path, true).is_err());
        std::fs::write(&path, b"summary:\n [soak00] \xff\n").unwrap();
        assert!(evidence(&path, true).is_err());
        std::fs::remove_file(path).unwrap();
    }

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
