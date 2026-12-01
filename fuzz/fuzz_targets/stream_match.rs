//! Match rules fire at the same stream offsets however the stream is split
//! into reads (spec section 50.2), unless a read reached the firing limit,
//! where what fires depends on reads by design (ADR-065).
#![no_main]

use libfuzzer_sys::fuzz_target;
use listener::config::{MatchCondition, MatchRule};
use listener::runtime::MatchRuleSet;

/// Every firing as (rule name, offset), sorted, and whether the limit cut
/// any read off.
fn occurrences(rules: &[MatchRule], reads: &[&[u8]]) -> (Vec<(String, Option<u64>)>, bool) {
    let mut set = MatchRuleSet::compile(rules);
    let mut offset = 0;
    let mut out = Vec::new();
    for read in reads {
        for fired in set.evaluate_stream(read, offset) {
            out.push((fired.name.to_string(), fired.match_offset));
        }
        offset += read.len() as u64;
    }
    out.sort_unstable();
    (out, set.limit_hits() > 0)
}

fuzz_target!(|data: &[u8]| {
    // Up to four rules, each a kind byte, a length byte and its bytes; then
    // the cut count, the cuts and the stream.
    let mut rest = data;
    let mut rules = Vec::new();
    let [count, tail @ ..] = rest else {
        return;
    };
    rest = tail;
    for i in 0..usize::from(*count % 4) + 1 {
        let [kind, len, tail @ ..] = rest else {
            return;
        };
        let len = (usize::from(*len % 4) + 1).min(tail.len());
        if len == 0 {
            return;
        }
        let (bytes, tail) = tail.split_at(len);
        rest = tail;
        let condition = if kind % 2 == 0 {
            MatchCondition::BytePattern {
                pattern: bytes.to_vec(),
            }
        } else {
            MatchCondition::AnyByte {
                bytes: bytes.to_vec(),
            }
        };
        rules.push(MatchRule {
            name: format!("r{i}"),
            condition,
            actions: Vec::new(),
            enabled: true,
        });
    }
    let [cut_count, tail @ ..] = rest else {
        return;
    };
    let cut_count = usize::from(*cut_count % 8).min(tail.len());
    let (cuts, stream) = tail.split_at(cut_count);
    let mut cuts: Vec<usize> = cuts
        .iter()
        .map(|c| usize::from(*c).min(stream.len()))
        .collect();
    cuts.sort_unstable();
    let mut reads = Vec::new();
    let mut start = 0;
    for cut in cuts {
        reads.push(&stream[start..cut]);
        start = cut;
    }
    reads.push(&stream[start..]);

    let (whole, whole_cut) = occurrences(&rules, &[stream]);
    let (split, split_cut) = occurrences(&rules, &reads);
    if !whole_cut && !split_cut {
        assert_eq!(split, whole);
    }
});
