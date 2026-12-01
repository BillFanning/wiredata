//! Any profile text either fails to load or yields channels that the one
//! check (talker ADR-078) answers without panicking: a run, or its problems.
//! This reaches the marker parser and payload compilation through every
//! message format.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    if let Ok(profile) = toml::from_str::<talker::core::profile::Profile>(text) {
        for channel in profile.channels {
            let _ = talker::core::channel::PreparedRun::new(channel);
        }
    }
});
