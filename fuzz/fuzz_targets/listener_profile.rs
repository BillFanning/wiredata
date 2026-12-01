//! Any profile text either fails to load or yields channels that the one
//! check (listener ADR-088) answers without panicking.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    if let Ok(profile) = listener::config::Profile::from_toml(text) {
        let _ = profile.check_channels();
    }
});
