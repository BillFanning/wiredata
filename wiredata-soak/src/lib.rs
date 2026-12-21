//! Soak harness for listener (listener ADR-051): a generator of
//! sequence-numbered UDP datagrams, and an offline verifier of what listener
//! recorded.
//!
//! The harness belongs to neither application. It shares no code with them,
//! so a fault in listener cannot hide in a shared reader: the verifier reads
//! `.raw` files and the event log as an operator would.
//!
//! **What the verifier holds listener to** (listener §56.1, §59):
//!
//! - A segment is contiguous: its records run one sequence number after
//!   another, with nothing missing, repeated or out of order.
//! - Strict mode requires exact manifest coverage. Recovery mode requires
//!   explicit, run-bound evidence for each missing interval at a file boundary.
//! - Across the run, no sequence number appears twice and none goes backwards.

use std::fmt;

/// Every datagram is this long, so a segment is a whole number of records.
pub const RECORD_LEN: usize = 64;

/// The first bytes of every record.
pub const MAGIC: [u8; 4] = *b"WDSK";

/// One generated datagram: which stream it belongs to and its place in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    pub stream: u16,
    pub seq: u64,
}

impl Record {
    /// The 64 wire bytes: magic, stream, sequence number, a filler that
    /// depends on both, and a checksum over the rest. The filler makes a
    /// record whose bytes were altered fail its checksum rather than pass as
    /// another.
    pub fn encode(self) -> [u8; RECORD_LEN] {
        self.encode_run(None)
    }

    /// A generated run stamps its identity into the checked payload.
    pub fn encode_run(self, run: Option<u128>) -> [u8; RECORD_LEN] {
        let mut bytes = [0u8; RECORD_LEN];
        bytes[0..4].copy_from_slice(&MAGIC);
        bytes[4..6].copy_from_slice(&self.stream.to_le_bytes());
        bytes[6..14].copy_from_slice(&self.seq.to_le_bytes());
        for (i, byte) in bytes[14..60].iter_mut().enumerate() {
            *byte = (self.seq as u8)
                .wrapping_add(self.stream as u8)
                .wrapping_add(i as u8);
        }
        if let Some(id) = run {
            bytes[14..30].copy_from_slice(&id.to_le_bytes());
        }
        let sum = fnv1a(&bytes[..60]);
        bytes[60..64].copy_from_slice(&sum.to_le_bytes());
        bytes
    }

    /// Read one record back, or say why these bytes are not one.
    pub fn decode(bytes: &[u8; RECORD_LEN]) -> Result<Self, &'static str> {
        if bytes[0..4] != MAGIC {
            return Err("no record marker");
        }
        let sum = u32::from_le_bytes(bytes[60..64].try_into().unwrap());
        if fnv1a(&bytes[..60]) != sum {
            return Err("checksum mismatch");
        }
        Ok(Self {
            stream: u16::from_le_bytes(bytes[4..6].try_into().unwrap()),
            seq: u64::from_le_bytes(bytes[6..14].try_into().unwrap()),
        })
    }
}

/// FNV-1a, 32 bits: enough to tell a damaged record from an intact one.
fn fnv1a(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5, |hash, &byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

/// One recorded file, as the verifier read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    /// The file's name, as the event log names it.
    pub name: String,
    pub records: Vec<Record>,
    /// Bytes that are not a whole, intact record: a torn end or damage.
    pub damaged: Vec<String>,
}

impl Segment {
    /// Read a segment's bytes into records.
    pub fn read(name: impl Into<String>, bytes: &[u8]) -> Self {
        let mut records = Vec::with_capacity(bytes.len() / RECORD_LEN);
        let mut damaged = Vec::new();
        let (chunks, tail) = bytes.as_chunks::<RECORD_LEN>();
        let tail = tail.len();
        for (i, chunk) in chunks.iter().enumerate() {
            match Record::decode(chunk) {
                Ok(record) => records.push(record),
                Err(why) => damaged.push(format!("bytes {}: {why}", i * RECORD_LEN)),
            }
        }
        if tail > 0 {
            damaged.push(format!(
                "{tail} trailing bytes are not a whole {RECORD_LEN}-byte record"
            ));
        }
        Self {
            name: name.into(),
            records,
            damaged,
        }
    }

    fn first(&self) -> Option<u64> {
        self.records.first().map(|r| r.seq)
    }
}

/// Reviewed intervals and evidence quality for one raw recording.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoggedGaps {
    /// Explicitly reviewed inclusive bounds and the next segment, or "-" for a stop.
    pub intervals: Vec<(u64, u64, String)>,
    /// The recorder or final summary declares missing continuity evidence.
    pub incomplete_evidence: bool,
}

impl LoggedGaps {
    /// Reject incomplete evidence. Free-text log messages cannot authorize a gap.
    pub fn read(channel: &str, log: &str) -> Self {
        let mut gaps = Self::default();
        for line in log.lines() {
            if (line.contains(&format!("recording on channel {channel}:"))
                && line.contains("incomplete recording evidence"))
                || line.contains("incomplete_recording_evidence=true")
            {
                gaps.incomplete_evidence = true;
            }
        }
        gaps
    }
}

/// One finding against the rules in this crate's documentation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finding {
    /// Missing notices prevent a continuity verdict.
    IncompleteEvidence,
    /// Sequence numbers no segment holds and no approved interval explains.
    Missing { from: u64, to: u64, at: String },
    /// A sequence number recorded more than once.
    Duplicate { seq: u64, at: String },
    /// A sequence number lower than one recorded before it.
    Reordered { seq: u64, after: u64, at: String },
    /// A record from another stream.
    WrongStream { stream: u16, at: String },
    /// Bytes that are not an intact record.
    Damaged { at: String, what: String },
    /// Nothing was recorded at all.
    Empty,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompleteEvidence => f.write_str("incomplete recording evidence"),
            Self::Missing { from, to, at } if from == to => {
                write!(f, "missing {from}, {at}")
            }
            Self::Missing { from, to, at } => write!(f, "missing {from}–{to}, {at}"),
            Self::Duplicate { seq, at } => write!(f, "duplicate {seq} in {at}"),
            Self::Reordered { seq, after, at } => write!(f, "{seq} after {after} in {at}"),
            Self::WrongStream { stream, at } => write!(f, "a record of stream {stream} in {at}"),
            Self::Damaged { at, what } => write!(f, "{at}: {what}"),
            Self::Empty => f.write_str("nothing was recorded"),
        }
    }
}

/// The verdict on one channel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    pub records: u64,
    /// Sequence numbers not recorded covered by exact recovery evidence.
    pub excused: u64,
    /// Total including examples omitted from the bounded diagnostic list.
    pub finding_count: u64,
    pub findings: Vec<Finding>,
}

impl Verdict {
    fn note(&mut self, f: Finding) {
        self.finding_count += 1;
        if self.findings.len() < 20 {
            self.findings.push(f);
        }
    }
    pub fn passed(&self) -> bool {
        self.findings.is_empty()
    }
}

/// Check one channel's segments against what the generator sent on `stream`,
/// numbers `first..=last`, allowing only explicitly supplied interval evidence. Segments may
/// come in any order; they are taken in the order of their first record.
pub fn verify(
    stream: u16,
    first: u64,
    last: u64,
    mut segments: Vec<Segment>,
    gaps: &LoggedGaps,
) -> Verdict {
    segments.sort_by_key(Segment::first);
    let input = segments.into_iter().map(|s| {
        let damaged = s.damaged.into_iter().map(|e| Ok(Err(e)));
        Ok((
            s.name,
            damaged.chain(s.records.into_iter().map(|r| Ok(Ok(r)))),
        ))
    });
    verify_ordered(stream, first, last, input, gaps).unwrap_or_else(|_| {
        let mut v = Verdict::default();
        v.note(Finding::IncompleteEvidence);
        v
    })
}

type Block = Result<Result<Record, String>, String>;

// Each pass owns one file at a time. Find the first intact record even
// if the initial block was damaged. Check identity again on the full pass.
fn blocks(
    path: &std::path::Path,
    run: Option<u128>,
) -> Result<impl Iterator<Item = Block>, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
    let mut offset = 0u64;
    Ok(std::iter::from_fn(move || {
        let mut data = [0; RECORD_LEN];
        let mut used = 0;
        while used < RECORD_LEN {
            match reader.read(&mut data[used..]) {
                Ok(0) if used == 0 => return None,
                Ok(0) => {
                    return Some(Ok(Err(format!(
                        "{used} trailing bytes are not a whole {RECORD_LEN}-byte record"
                    ))))
                }
                Ok(n) => used += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Some(Err(e.to_string())),
            }
        }
        if run.is_some_and(|id| data[14..30] != id.to_le_bytes()) {
            return Some(Err(format!("record from another run at byte {offset}")));
        }
        let result = Record::decode(&data).map_err(|why| format!("bytes {offset}: {why}"));
        offset += RECORD_LEN as u64;
        Some(Ok(result))
    }))
}

/// Verify offline files with bounded record buffers and one sort key per file.
pub fn verify_files(
    stream: u16,
    first: u64,
    last: u64,
    paths: &[std::path::PathBuf],
    run: Option<u128>,
    gaps: &LoggedGaps,
) -> Result<Verdict, String> {
    let mut sorted = Vec::new();
    for path in paths {
        let mut key = None;
        for block in blocks(path, run)? {
            if let Ok(r) = block? {
                key = Some(r.seq);
                break;
            }
        }
        sorted.push((key, path));
    }
    sorted.sort_by_key(|s| s.0);
    let files = sorted.into_iter().map(|(_, path)| {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        Ok((name, blocks(path, run)?))
    });
    verify_ordered(stream, first, last, files, gaps)
}

fn verify_ordered<I>(
    stream: u16,
    first: u64,
    last: u64,
    segments: impl Iterator<Item = Result<(String, I), String>>,
    gaps: &LoggedGaps,
) -> Result<Verdict, String>
where
    I: Iterator<Item = Block>,
{
    let mut verdict = Verdict::default();
    if first > last || last == u64::MAX {
        verdict.note(Finding::Damaged {
            at: "manifest".into(),
            what: "invalid sequence interval".into(),
        });
        return Ok(verdict);
    }
    let mut allowed = gaps.intervals.iter().peekable();
    if gaps.incomplete_evidence {
        verdict.note(Finding::IncompleteEvidence);
    }
    // `next` is the sequence number the recording should hold next; every
    // number below it was either recorded, excused, or is in `missing`.
    let mut next = first;
    let mut missing: Vec<(u64, u64, String)> = Vec::new();
    for segment in segments {
        let (name, records) = segment?;
        let mut first_record = true;
        for block in records {
            let record = match block? {
                Ok(record) => record,
                Err(what) => {
                    verdict.note(Finding::Damaged {
                        at: name.clone(),
                        what,
                    });
                    continue;
                }
            };
            let at_start = std::mem::take(&mut first_record);
            verdict.records += 1;
            if record.stream != stream {
                verdict.note(Finding::WrongStream {
                    stream: record.stream,
                    at: name.clone(),
                });
                continue;
            }
            let seq = record.seq;
            if seq < first || seq > last {
                verdict.note(Finding::Damaged {
                    at: name.clone(),
                    what: format!("sequence {seq} outside manifest"),
                });
                continue;
            }
            if seq < next {
                // A number thought missing that arrives after a later one was
                // out of order, not lost; any other was already recorded.
                let hole = missing
                    .iter()
                    .position(|(from, to, _)| (*from..=*to).contains(&seq));
                match hole {
                    Some(i) => {
                        let (from, to, at) = missing.remove(i);
                        if seq < to {
                            missing.insert(i, (seq + 1, to, at.clone()));
                        }
                        if from < seq {
                            missing.insert(i, (from, seq - 1, at));
                        }
                        if missing.len() > 65536 {
                            return Err("too many unresolved sequence gaps to certify".into());
                        }
                        verdict.note(Finding::Reordered {
                            seq,
                            after: next - 1,
                            at: name.clone(),
                        });
                    }
                    None => verdict.note(Finding::Duplicate {
                        seq,
                        at: name.clone(),
                    }),
                }
                continue;
            }
            if seq > next {
                // An interval must end exactly where the named segment starts.
                if at_start
                    && allowed
                        .next_if(|(lo, hi, file)| *lo == next && *hi == seq - 1 && *file == name)
                        .is_some()
                {
                    verdict.excused += seq - next;
                } else {
                    let at = if at_start {
                        format!("before {}", name)
                    } else {
                        format!("inside {}", name)
                    };
                    missing.push((next, seq - 1, at));
                    if missing.len() > 65536 {
                        return Err("too many unresolved sequence gaps to certify".into());
                    }
                }
            }
            next = seq + 1;
        }
    }
    if verdict.records == 0 {
        verdict.note(Finding::Empty);
        return Ok(verdict);
    }
    for (from, to, at) in missing {
        verdict.note(Finding::Missing { from, to, at });
    }
    if next <= last {
        if allowed
            .next_if(|(lo, hi, file)| *lo == next && *hi == last && file == "-")
            .is_some()
        {
            verdict.excused += last + 1 - next;
        } else {
            verdict.note(Finding::Missing {
                from: next,
                to: last,
                at: "after the last file".to_owned(),
            });
        }
    }
    if allowed.next().is_some() {
        verdict.note(Finding::IncompleteEvidence);
    }
    Ok(verdict)
}

#[cfg(test)]
mod tests {
    #[test]
    fn streaming_files_match_the_small_oracle_and_bound_reports() {
        let dir = std::env::temp_dir().join(format!("wiredata-verify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.raw");
        let b = dir.join("b.raw");
        let bytes = |seqs: &[u64]| {
            seqs.iter()
                .flat_map(|&seq| Record { stream: 3, seq }.encode_run(Some(17)))
                .collect::<Vec<_>>()
        };
        for seqs in [
            vec![0, 1, 2],
            vec![0, 2, 1],
            vec![0, 1, 1],
            vec![0, 1],
            vec![0, 2],
            vec![0, 1, 7],
        ] {
            let one = bytes(&seqs);
            let two = bytes(&[3, 4]);
            std::fs::write(&a, &one).unwrap();
            std::fs::write(&b, &two).unwrap();
            for gaps in [
                LoggedGaps::default(),
                LoggedGaps {
                    intervals: vec![(2, 2, "b.raw".into())],
                    ..Default::default()
                },
            ] {
                let expected = verify(
                    3,
                    0,
                    4,
                    vec![Segment::read("a.raw", &one), Segment::read("b.raw", &two)],
                    &gaps,
                );
                let streamed =
                    verify_files(3, 0, 4, &[b.clone(), a.clone()], Some(17), &gaps).unwrap();
                assert_eq!(streamed, expected);
            }
        }
        let check = |run, stream| {
            verify_files(
                stream,
                0,
                4,
                std::slice::from_ref(&a),
                run,
                &LoggedGaps::default(),
            )
        };
        assert!(check(Some(18), 3).is_err());
        assert!(!check(Some(17), 2).unwrap().passed());
        let mut broken = bytes(&[0, 1, 2, 3, 4]);
        broken[40] ^= 1;
        broken.push(0);
        std::fs::write(&a, broken).unwrap();
        assert_eq!(check(Some(17), 3).unwrap().finding_count, 3);
        std::fs::write(&a, bytes(&vec![0; 100_000])).unwrap();
        let result = check(Some(17), 3).unwrap();
        assert_eq!(result.finding_count, 100_000);
        assert!(result.findings.len() <= 20);
        std::fs::remove_file(a).unwrap();
        std::fs::remove_file(b).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn incomplete_recording_evidence_prevents_certification() {
        for log in [
            "Raw recording on channel GPS: incomplete recording evidence; 17 notices lost",
            "incomplete_recording_evidence=true",
        ] {
            let gaps = super::LoggedGaps::read("GPS", log);
            assert!(gaps.incomplete_evidence);
            let verdict = super::verify(1, 0, 0, Vec::new(), &gaps);
            assert!(!verdict.passed());
            assert!(verdict
                .findings
                .contains(&super::Finding::IncompleteEvidence));
        }
    }

    use super::*;

    fn segment(name: &str, seqs: impl IntoIterator<Item = u64>) -> Segment {
        let bytes: Vec<u8> = seqs
            .into_iter()
            .flat_map(|seq| Record { stream: 3, seq }.encode())
            .collect();
        Segment::read(name, &bytes)
    }

    #[test]
    fn a_record_reads_back_and_damage_is_caught() {
        let record = Record {
            stream: 7,
            seq: 1_234_567_890,
        };
        let mut bytes = record.encode();
        assert_eq!(Record::decode(&bytes), Ok(record));
        bytes[30] ^= 0x01;
        assert_eq!(Record::decode(&bytes), Err("checksum mismatch"));
        bytes[0] = b'X';
        assert_eq!(Record::decode(&bytes), Err("no record marker"));
    }

    #[test]
    fn a_torn_end_is_damage() {
        let mut bytes = Record { stream: 3, seq: 0 }.encode().to_vec();
        bytes.extend_from_slice(&[1, 2, 3]);
        let read = Segment::read("GPS_2026-10-01_08.raw", &bytes);
        assert_eq!(read.records.len(), 1);
        assert_eq!(
            read.damaged,
            ["3 trailing bytes are not a whole 64-byte record"]
        );
    }

    #[test]
    fn a_whole_run_across_rotations_passes() {
        let verdict = verify(
            3,
            0,
            299,
            vec![
                segment("b.raw", 100..200),
                segment("a.raw", 0..100),
                segment("c.raw", 200..300),
            ],
            &LoggedGaps::default(),
        );
        assert!(verdict.passed(), "{:?}", verdict.findings);
        assert_eq!((verdict.records, verdict.excused), (300, 0));
    }

    #[test]
    fn a_jump_between_files_requires_exact_evidence() {
        let segments = || vec![segment("a.raw", 0..100), segment("a_2.raw", 150..300)];
        let unexplained = verify(3, 0, 299, segments(), &LoggedGaps::default());
        assert_eq!(
            unexplained.findings,
            [Finding::Missing {
                from: 100,
                to: 149,
                at: "before a_2.raw".to_owned()
            }]
        );

        let log = "2026-10-01T08:00:00 WARN Raw recording on channel GPS resumed in a new \
                   file → C:\\rec\\a_2.raw channel=GPS";
        let gaps = LoggedGaps::read("GPS", log);
        assert!(!verify(3, 0, 299, segments(), &gaps).passed());
        let mut gaps = gaps;
        gaps.intervals.push((100, 148, "a_2.raw".into()));
        assert!(!verify(3, 0, 299, segments(), &gaps).passed());
        gaps.intervals[0].1 = 149;
        let explained = verify(3, 0, 299, segments(), &gaps);
        assert!(explained.passed(), "{:?}", explained.findings);
        assert_eq!(explained.excused, 50);
    }

    #[test]
    fn a_hole_inside_a_file_fails_even_with_gaps_logged() {
        let mut gaps = LoggedGaps::default();
        gaps.intervals.push((3, 4, "a.raw".into()));
        let verdict = verify(
            3,
            0,
            9,
            vec![segment("a.raw", [0, 1, 2, 5, 6, 7, 8, 9])],
            &gaps,
        );
        assert_eq!(
            verdict.findings,
            [
                Finding::Missing {
                    from: 3,
                    to: 4,
                    at: "inside a.raw".to_owned()
                },
                Finding::IncompleteEvidence
            ]
        );
    }

    #[test]
    fn duplicates_and_reordering_are_found() {
        // 2 arrives after 3: out of order, and so not missing. 4 arrives twice.
        let verdict = verify(
            3,
            0,
            5,
            vec![segment("a.raw", [0, 1, 3, 2, 4, 4, 5])],
            &LoggedGaps::default(),
        );
        assert_eq!(
            verdict.findings,
            [
                Finding::Reordered {
                    seq: 2,
                    after: 3,
                    at: "a.raw".to_owned()
                },
                Finding::Duplicate {
                    seq: 4,
                    at: "a.raw".to_owned()
                },
            ]
        );

        // A late arrival in the middle of a hole leaves the rest of it missing.
        let verdict = verify(
            3,
            0,
            9,
            vec![segment("a.raw", [0, 5, 2, 6, 7, 8, 9])],
            &LoggedGaps::default(),
        );
        assert_eq!(
            verdict.findings,
            [
                Finding::Reordered {
                    seq: 2,
                    after: 5,
                    at: "a.raw".to_owned()
                },
                Finding::Missing {
                    from: 1,
                    to: 1,
                    at: "inside a.raw".to_owned()
                },
                Finding::Missing {
                    from: 3,
                    to: 4,
                    at: "inside a.raw".to_owned()
                },
            ]
        );
    }

    #[test]
    fn the_ends_of_the_run_are_checked_against_what_was_sent() {
        // The tail is missing and no gap was open at the stop.
        let verdict = verify(
            3,
            0,
            99,
            vec![segment("a.raw", 0..90)],
            &LoggedGaps::default(),
        );
        assert_eq!(
            verdict.findings,
            [Finding::Missing {
                from: 90,
                to: 99,
                at: "after the last file".to_owned()
            }]
        );
        // Free text cannot excuse a tail. Only explicit bounds may.
        let log = "Raw recording on channel GPS stopped during a gap: received bytes …";
        let verdict = verify(
            3,
            0,
            99,
            vec![segment("a.raw", 0..90)],
            &LoggedGaps::read("GPS", log),
        );
        assert!(!verdict.passed());
        let mut evidence = LoggedGaps::default();
        evidence.intervals.push((90, 99, "-".into()));
        let verdict = verify(3, 0, 99, vec![segment("a.raw", 0..90)], &evidence);
        assert!(verdict.passed());
        assert_eq!(verdict.excused, 10);
        // Another channel's lines do not count.
        assert_eq!(LoggedGaps::read("AIS", log), LoggedGaps::default());
    }

    #[test]
    fn a_record_from_another_stream_is_found() {
        let mut bytes = Record { stream: 3, seq: 0 }.encode().to_vec();
        bytes.extend_from_slice(&Record { stream: 4, seq: 1 }.encode());
        let verdict = verify(
            3,
            0,
            0,
            vec![Segment::read("a.raw", &bytes)],
            &LoggedGaps::default(),
        );
        assert_eq!(
            verdict.findings,
            [Finding::WrongStream {
                stream: 4,
                at: "a.raw".to_owned()
            }]
        );
    }

    #[test]
    fn nothing_recorded_fails() {
        let verdict = verify(3, 0, 9, Vec::new(), &LoggedGaps::default());
        assert_eq!(verdict.findings, [Finding::Empty]);
    }

    #[test]
    fn p0_strict_rejects_old_gap_and_excess() {
        let past = LoggedGaps::read(
            "GPS",
            "2025-01-01 Raw recording on channel GPS stopped during a gap: old run",
        );
        assert!(!verify(3, 0, 99, vec![segment("GPS.raw", [0])], &past).passed());
    }

    #[test]
    fn p0_manifest_is_an_exact_interval() {
        assert!(!verify(
            3,
            0,
            0,
            vec![segment("GPS.raw", [0, 1])],
            &LoggedGaps::default()
        )
        .passed());
        assert!(!verify(
            3,
            1,
            0,
            vec![segment("GPS.raw", [1])],
            &LoggedGaps::default()
        )
        .passed());
    }
}
