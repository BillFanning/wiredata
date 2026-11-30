//! The limits table in spec §71 states the values `config::limits` enforces.
//!
//! The table is the one place a reader learns the limits, and the constants
//! are what the checks enforce; when one changed without the other, the spec
//! promised a limit the program did not keep. Each row here is the table's
//! text for a limit, built from the constant, so a change to either side
//! without the other fails this test.

use listener::config::limits::{
    FONT_SIZE, IDLE_TIMEOUT_MS, MAX_DIAGNOSTICS_PER_SEVERITY, MAX_MARK_SEPARATOR_BYTES,
    MAX_MATCH_ACTIONS, MAX_MATCH_PATTERN_BYTES, MAX_MATCH_RULES, MAX_RULE_NAME_BYTES,
    MAX_SCROLLBACK_BYTES,
};
use listener::config::schema::MIN_SIZE_CAP;

const MIB: usize = 1024 * 1024;

/// The rows of §71's limits table, as `(setting, limit)`.
fn spec_rows() -> Vec<(String, String)> {
    let spec = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/docs/listener_specification.md"
    ))
    .expect("the listener spec is readable");
    let section = spec
        .split("\n## 71. ")
        .nth(1)
        .and_then(|rest| rest.split("\n## 72. ").next())
        .expect("the spec has a section 71 followed by a section 72");
    section
        .lines()
        .skip_while(|line| !line.starts_with("| Setting | Limit |"))
        .skip(2)
        .take_while(|line| line.starts_with('|'))
        .map(|line| {
            let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
            (cells[0].to_owned(), cells[1].to_owned())
        })
        .collect()
}

/// `n` with a comma between thousands, as the spec writes numbers.
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[test]
fn the_spec_limits_table_states_the_enforced_limits() {
    assert_eq!(*IDLE_TIMEOUT_MS.start(), 100, "the table says 0.1 s");
    assert_eq!(*IDLE_TIMEOUT_MS.end(), 86_400_000, "the table says one day");
    let expected = [
        (
            "Scrollback (`byte_limit`)",
            format!("≤ {} MiB per Channel", MAX_SCROLLBACK_BYTES / MIB),
        ),
        (
            "Diagnostics (each of `event_limit`, `warning_limit`, `error_limit`)",
            format!("≤ {}", grouped(MAX_DIAGNOSTICS_PER_SEVERITY)),
        ),
        (
            "Match pattern",
            format!("≤ {MAX_MATCH_PATTERN_BYTES} bytes"),
        ),
        ("Match rules", format!("≤ {MAX_MATCH_RULES} per Channel")),
        (
            "Actions on one match rule",
            format!("≤ {MAX_MATCH_ACTIONS}"),
        ),
        (
            "Mark `separator`",
            format!("≤ {MAX_MARK_SEPARATOR_BYTES} bytes"),
        ),
        ("Match rule name", format!("≤ {MAX_RULE_NAME_BYTES} bytes")),
        ("`Idle` timeout", "0.1 s to one day".to_owned()),
        (
            "Font size",
            format!("{} to {} points", FONT_SIZE.start(), FONT_SIZE.end()),
        ),
        (
            "Recording `size_cap`",
            format!("≥ {} MiB (§59)", MIN_SIZE_CAP / MIB as u64),
        ),
    ];
    let rows = spec_rows();
    for (setting, limit) in &expected {
        let row = rows
            .iter()
            .find(|(name, _)| name == setting)
            .unwrap_or_else(|| panic!("§71 has no row for {setting}: {rows:?}"));
        assert_eq!(&row.1, limit, "§71's limit for {setting}");
    }
    assert_eq!(
        rows.len(),
        expected.len(),
        "§71 has a row this test does not check: {rows:?}"
    );
}
