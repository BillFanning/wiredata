//! Public API and named-field wire compatibility for consumers of the crate.
use nmea0183::AisSentence;

#[test]
fn formatter_is_owned_and_keeps_the_talker() {
    let formatter: String = {
        let mut sentence = AisSentence::new(false, "A", &[0x10]);
        sentence.talker = "AB".into();
        sentence.formatter()
    };
    assert_eq!(formatter, "ABVDM");
}

#[cfg(feature = "serde")]
#[test]
fn older_named_fields_default_to_ai_and_keep_explicit_talkers() {
    let old = r#"{"own_vessel":true,"fragment_count":1,"fragment_number":1,
        "sequence_id":null,"channel":"B","payload":"000","fill_bits":0}"#;
    let mut sentence: AisSentence = serde_json::from_str(old).unwrap();
    assert_eq!(sentence.formatter(), "AIVDO");
    sentence.talker = "SA".into();
    let encoded = serde_json::to_string(&sentence).unwrap();
    let decoded: AisSentence = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, sentence);
    assert_eq!(decoded.formatter(), "SAVDO");
}
