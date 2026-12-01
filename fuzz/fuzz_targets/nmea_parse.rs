//! nmea0183's parsers take any text without panicking (ADR-058), and AIS
//! armoring gives back the bytes it was given.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = nmea0183::parse(text);
        let _ = nmea0183::NmeaSentence::parse(text);
        let _ = nmea0183::AisSentence::parse(text);
        let _ = nmea0183::ProprietarySentence::parse(text);
    }
    let (payload, fill) = nmea0183::ais::armor(data);
    assert_eq!(
        nmea0183::ais::unarmor(&payload, fill).expect("armored text unarmors"),
        data
    );
});
