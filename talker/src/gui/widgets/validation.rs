//! Field validation and the red-border chrome for invalid values.

use crate::core::message::{ChecksumAlgorithm, CodePage};

// ── Validation / chrome helpers ───────────────────────────────────────────────

/// The red-border chrome is shared with Listener (talker ADR-016).
pub(in crate::gui) use wiredata_ui::field::red_bordered;

/// True when the user "committed" the contents of a TextEdit by pressing
/// Enter on the way out — the pattern we use to apply interface-field
/// changes to the running talker thread.
pub(in crate::gui) fn enter_committed(r: &egui::Response, ui: &egui::Ui) -> bool {
    r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
}

/// True when `s` is a non-empty string that fails to parse as `T`.
/// Used to drive the red-border / start-blocker validation: empty means
/// "user hasn't typed anything here yet" (not an error to surface),
/// whereas non-empty + parse fail means the user typed something wrong.
pub(in crate::gui) fn invalid_parse<T>(s: &str) -> bool
where
    T: std::str::FromStr,
{
    !s.is_empty() && s.parse::<T>().is_err()
}

/// "Broken value" check for an IPv4-address text field, tolerant of
/// partial typing.
///
/// Empty and not-yet-complete inputs are considered OK so the field
/// doesn't flash red while the user is mid-type. Only flags red once
/// the string is unambiguously garbage:
///
///  - any character that isn't a digit or `.`
///  - more than four dot-separated parts
///  - exactly four parts with none empty, but the whole string still
///    fails to parse as [`Ipv4Addr`] (e.g. `192.168.1.999`)
///
/// In particular the LAN-prefix default `192.168.1.` (4 parts, last
/// empty) is considered "still being typed" — no red.
pub(super) fn invalid_ipv4(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.chars().any(|c| !c.is_ascii_digit() && c != '.') {
        return true;
    }
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() > 4 {
        return true;
    }
    parts.len() == 4
        && parts.iter().all(|p| !p.is_empty())
        && s.parse::<std::net::Ipv4Addr>().is_err()
}

/// A destination port the core accepts: a number from 1 to 65535. Port 0
/// parses but every send to it fails (TD-5). The field's red border and the
/// summary's `?` use this; the Start blocker says it in the core's words.
pub(in crate::gui) fn usable_port(s: &str) -> bool {
    s.parse::<u16>().is_ok_and(|port| port != 0)
}

/// A complete IPv4 address outside the multicast range, which a multicast
/// group cannot be (TD-5). Text still being typed is not one.
pub(in crate::gui) fn not_a_multicast_group(s: &str) -> bool {
    s.parse::<std::net::Ipv4Addr>()
        .is_ok_and(|group| !group.is_multicast())
}

/// [`invalid_ipv4`], except that text with a colon is read as IPv6 being
/// typed: red only for a character no IPv6 address has. A unicast
/// destination takes either (TI-6).
pub(super) fn invalid_ip_address(s: &str) -> bool {
    if s.contains(':') {
        s.chars()
            .any(|c| !c.is_ascii_hexdigit() && c != ':' && c != '.')
    } else {
        invalid_ipv4(s)
    }
}

pub(in crate::gui) fn hex_valid(s: &str) -> bool {
    let stripped: String = s
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    !stripped.is_empty()
        && stripped.len().is_multiple_of(2)
        && stripped.chars().all(|c| c.is_ascii_hexdigit())
}

pub(in crate::gui) fn code_page_label(code_page: CodePage) -> &'static str {
    match code_page {
        CodePage::Iso8859_1 => "ISO-8859-1",
        CodePage::Windows1252 => "Windows-1252",
        CodePage::Cp437 => "CP437",
        CodePage::MacRoman => "Mac OS Roman",
    }
}

pub(in crate::gui) fn checksum_label(algorithm: ChecksumAlgorithm) -> &'static str {
    match algorithm {
        ChecksumAlgorithm::Xor => "XOR",
        ChecksumAlgorithm::Crc8 => "CRC-8",
        ChecksumAlgorithm::Crc16Kermit => "CRC-16/KERMIT",
        ChecksumAlgorithm::Crc16Modbus => "CRC-16/MODBUS",
        ChecksumAlgorithm::Crc32 => "CRC-32",
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn port_zero_and_unicast_groups_are_refused_where_the_core_refuses_them() {
        assert!(usable_port("1") && usable_port("65535"));
        assert!(!usable_port("0") && !usable_port("65536") && !usable_port(""));
        assert!(not_a_multicast_group("192.168.1.5"));
        assert!(!not_a_multicast_group("239.0.0.1"));
        assert!(!not_a_multicast_group("192.168."), "still being typed");
    }

    // ── invalid_ip_address ────────────────────────────────────────────────────

    #[test]
    fn an_ipv6_address_being_typed_is_not_invalid() {
        for s in ["fe80:", "fe80::1", "::1", "2001:db8::", "::ffff:192.0.2.1"] {
            assert!(!invalid_ip_address(s), "{s:?} is IPv6 being typed");
        }
        for s in ["fe80::g", "fe80::1 ", "[::1]"] {
            assert!(
                invalid_ip_address(s),
                "{s:?} has a character IPv6 never has"
            );
        }
        assert!(
            invalid_ip_address("192.168.1.300"),
            "IPv4 is checked as before"
        );
    }

    // ── invalid_ipv4 ──────────────────────────────────────────────────────────

    #[test]
    fn ipv4_empty_is_not_invalid() {
        assert!(!invalid_ipv4(""));
    }

    #[test]
    fn ipv4_partial_typing_is_not_invalid() {
        // The user is mid-typing; don't flash red yet.
        for s in [
            "1",
            "19",
            "192",
            "192.",
            "192.168",
            "192.168.1",
            "192.168.1.",
        ] {
            assert!(!invalid_ipv4(s), "{s:?} should be treated as partial");
        }
    }

    #[test]
    fn ipv4_complete_valid_is_not_invalid() {
        for s in ["0.0.0.0", "192.168.1.5", "255.255.255.255"] {
            assert!(!invalid_ipv4(s), "{s:?} parses as Ipv4Addr");
        }
    }

    #[test]
    fn ipv4_garbage_chars_are_invalid() {
        for s in ["abc", "192.168.1.a", "192-168-1-5", "192.168.1.5 "] {
            assert!(invalid_ipv4(s), "{s:?} contains non-IPv4 characters");
        }
    }

    #[test]
    fn ipv4_too_many_parts_or_out_of_range_is_invalid() {
        for s in ["192.168.1.5.6", "192.168.1.300", "1..2.3.4"] {
            assert!(invalid_ipv4(s), "{s:?} can never be a valid Ipv4Addr");
        }
    }
}
