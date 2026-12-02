use wiredata_soak::{verify, LoggedGaps, Record, Segment};

#[test]
fn summary_only_incomplete_evidence_cannot_certify_a_run() {
    let data = Record { stream:3, seq:0 }.encode();
    let gaps = LoggedGaps::read("comparison", "incomplete_recording_evidence=true\n");
    let verdict = verify(3,0,0,vec![Segment::read("a.raw", &data)],&gaps);
    assert!(!verdict.passed(), "surviving data is valid, but the summary explicitly says continuity evidence is incomplete");
}
