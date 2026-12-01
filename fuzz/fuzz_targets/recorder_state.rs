#![no_main]
use libfuzzer_sys::fuzz_target;
fuzz_target!(|events: &[u8]| {
    listener::record::controller::model::exercise(events);
});
