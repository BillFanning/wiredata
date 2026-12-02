from pathlib import Path
import re
import subprocess
import sys
from functools import partialmethod
Path.read_text = partialmethod(Path.read_text, encoding='utf-8')
Path.write_text = partialmethod(Path.write_text, encoding='utf-8')

root = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else Path(__file__).resolve().parents[2]
out = root / 'target/step3-comparison-codex-20261201'
shared = Path(__file__).resolve().parent / 'shared'
shared.mkdir(parents=True, exist_ok=True)
a = root / 'target/worktrees/step3-audit-20261201-a'
b = root / 'target/worktrees/step3-audit-20261201-b'
def pinned(commit, path):
    return subprocess.check_output(['git','show',f'{commit}:{path}'],cwd=root).decode('utf-8')
for work, commit in [(a,'07d5fa2'),(b,'f70df17')]:
    actual=subprocess.check_output(['git','rev-parse','HEAD'],cwd=work).decode().strip()
    assert actual.startswith(commit), (work,actual)
    changed=subprocess.check_output(['git','diff','--name-only'],cwd=work).decode().splitlines()
    assert set(changed) <= {'listener/src/runtime/pipeline.rs'}, ('unexpected tracked edits',work,changed)
    before=(work/'listener/src/runtime/pipeline.rs').read_text()
    without_hook=re.sub(r'    mod comparison_pipeline\s*\{\s*include!\("comparison_pipeline.rs"\);\s*\}\n','',before)
    assert without_hook == pinned(commit,'listener/src/runtime/pipeline.rs'), ('unexpected pipeline changes',work)

adapter = '''#![allow(dead_code, unused_imports)]
use listener::record::controller as native;
pub use listener::record::{OpenError, OpenKind, OpenRequest, RecordItem, SegmentSource, StreamPos, Timings, DEFAULT_QUEUE_BUDGET};
use listener::core::GapReason;
use std::path::PathBuf;
use std::time::Duration;
pub const PER_ITEM_OVERHEAD: usize = 64;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ByteAccounts { pub offered:u128, pub queued:u128, pub in_flight:u128, pub buffered:u128, pub confirmed:u128, pub discarded:u128, pub uncertain:u128 }
#[derive(Clone, Debug, PartialEq)]
pub enum RecorderReport {
 GapDetail { reason: Option<GapReason>, detail:String },
 GapEndedByRefusal { reason:GapReason, start:Option<StreamPos> },
 ReportsMissed { count:u64 }, AccountingFailed,
 SegmentOpened { path:Option<PathBuf>, kind:OpenKind },
 GapOpened { reason:GapReason, detail:String },
 GapClosed { reason:GapReason, start:Option<StreamPos>, end:StreamPos },
 GapEndedByStop { reason:GapReason, start:Option<StreamPos> },
 Unstable { faults:usize, window:Duration, retry:Duration },
 CouldNotBegin { detail:String }, IndexRepaired { path:Option<PathBuf>, detail:String },
}
fn report(r:native::RecorderReport) -> RecorderReport {
 use native::RecorderReport as N;
 match r {
 @DETAIL@
 @MISSING@
 @ACCOUNTING@
 N::GapEndedByRefusal {reason,start} => RecorderReport::GapEndedByRefusal {reason,start},
 N::SegmentOpened {path,kind} => RecorderReport::SegmentOpened {path,kind},
 N::GapOpened {reason,detail} => RecorderReport::GapOpened {reason,detail},
 N::GapClosed {reason,start,end} => RecorderReport::GapClosed {reason,start,end},
 N::GapEndedByStop {reason,start} => RecorderReport::GapEndedByStop {reason,start},
 N::Unstable {faults,window,retry} => RecorderReport::Unstable {faults,window,retry},
 N::CouldNotBegin {detail} => RecorderReport::CouldNotBegin {detail},
 N::IndexRepaired {path,detail} => RecorderReport::IndexRepaired {path,detail},
 }
}
fn accounts(a:native::@ACCOUNTS@) -> ByteAccounts {
 ByteAccounts { offered:a.offered.into(), queued:a.queued.into(), in_flight:a.in_flight.into(), buffered:a.buffered.into(), confirmed:a.confirmed.into(), discarded:a.discarded.into(), uncertain:a.uncertain.into() }
}
pub struct Recording<I:RecordItem>(native::Recording<I>);
impl<I:RecordItem> std::ops::Deref for Recording<I> { type Target=native::Recording<I>; fn deref(&self)->&Self::Target { &self.0 } }
impl<I:RecordItem> std::ops::DerefMut for Recording<I> { fn deref_mut(&mut self)->&mut Self::Target { &mut self.0 } }
pub struct Finalized { pub fault:Option<String>, pub reports:Vec<RecorderReport>, pub accounts:ByteAccounts, pub missed_reports:u64, pub missing_notices:u64, pub gap_episodes:Option<u64> }
impl<I:RecordItem> Recording<I> {
 pub fn accounts(&self)->ByteAccounts { accounts(self.0.accounts()) }
 pub fn take_reports(&self)->Vec<RecorderReport> { self.0.take_reports().into_iter().map(report).collect() }
 pub fn missed_reports(&self)->u64 { self.0.@MISSED@() }
 pub fn missing_notices(&self)->u64 { self.missed_reports() }
 // None means this candidate exposes no authoritative lifetime count.
 // Never reconstruct it from lossy reports.
 pub fn gap_episodes(&self)->Option<u64> { @EPISODES@ }
 pub async fn finalize(self)->Finalized {
  let f=self.0.finalize().await;
  Finalized { fault:f.fault, reports:f.reports.into_iter().map(report).collect(), accounts:accounts(f.accounts), missed_reports:f.@MISSED_FIELD@, missing_notices:f.@MISSED_FIELD@, gap_episodes:@FINAL_EPISODES@ }
 }
}
pub fn start_recording<I:RecordItem,S:SegmentSource<I>>(source:S,budget:usize,timings:Timings)->Recording<I> { Recording(native::start_recording(source,budget,timings)) }
'''

for label, work in [('a',a),('b',b)]:
    values = dict(DETAIL='N::GapDetail {detail} => RecorderReport::GapDetail {reason:None,detail},', MISSING='N::MissingNotices {total} => RecorderReport::ReportsMissed {count:total},', ACCOUNTING='N::AccountingFailed => RecorderReport::AccountingFailed,', ACCOUNTS='Accounts', MISSED='missing_notices', MISSED_FIELD='missing_notices', EPISODES='Some(self.0.gap_episodes())', FINAL_EPISODES='Some(f.gap_episodes)') if label=='a' else dict(DETAIL='N::GapDetail {reason,detail} => RecorderReport::GapDetail {reason:Some(reason),detail},', MISSING='N::ReportsMissed {count} => RecorderReport::ReportsMissed {count},', ACCOUNTING='', ACCOUNTS='ByteAccounts', MISSED='missed_reports', MISSED_FIELD='missed_reports', EPISODES='None', FINAL_EPISODES='None')
    text=adapter
    for key,value in values.items(): text=text.replace('@'+key+'@',value)
    if label == 'a': text=re.sub(r'(a\.\w+)\.into\(\)',r'\1',text)
    (shared / ('adapter_'+label+'.rs')).write_text(text)
    support=work/'listener/tests/comparison_support'
    support.mkdir(parents=True,exist_ok=True)
    (support/'adapter.rs').write_text(text)

text=pinned('f70df17','listener/src/record/acceptance.rs')
text=text.replace('use super::controller::{','#[path = "comparison_support/adapter.rs"]\nmod adapter;\nuse adapter::{')
text=text.replace('use super::{GapMark, RecorderWriter};','use listener::record::{GapMark, RecorderWriter};').replace('use crate::core::','use listener::core::').replace('use crate::transport::','use listener::transport::')
text=text.replace('        offered,\n        confirmed,\n        discarded,\n        uncertain,','        offered: offered.into(),\n        confirmed: confirmed.into(),\n        discarded: discarded.into(),\n        uncertain: uncertain.into(),')
text=text.replace('Detail(QueueOverflow)','Detail(Some(QueueOverflow))')
text=text.replace('Detail(GapReason)', 'Detail(Option<GapReason>)').replace('Vec<(GapReason, String)>','Vec<(Option<GapReason>, String)>').replace('*reason == WriteFailed','*reason == Some(WriteFailed)')
# Fixture-only completion observations for the independent settled-item oracle.
text=text.replace('    at: Instant,\n}', '    at: Instant,\n    outcome: Outcome,\n    completed: bool,\n}')
text=text.replace('                at: Instant::now(),','                at: Instant::now(),\n                outcome: plan.outcome,\n                completed: false,')
text=text.replace('        plan.outcome\n', '        self.script().ops.last_mut().unwrap().completed = true;\n        plan.outcome\n')
(shared/'comparison_parallel.rs').write_text(text)
if (shared/'extra_parallel.rs').exists():
    with (shared/'comparison_parallel.rs').open('a', encoding='utf-8') as file:
        file.write((shared/'extra_parallel.rs').read_text())
if (shared/'generated.rs').exists():
    with (shared/'comparison_parallel.rs').open('a', encoding='utf-8') as file:
        file.write((shared/'generated.rs').read_text())
text=pinned('07d5fa2','listener/tests/recorder_contract.rs').replace('support/recording_script.rs','comparison_support/recording_script.rs')
text=text.replace('use listener::record::{\n    start_recording,','#[path = "comparison_support/adapter.rs"]\nmod adapter;\nuse adapter::{\n    start_recording,')
text=re.sub(r'(assert_eq!\([^;\n]*gap_episodes(?:\(\))?,) (\d+)\);',r'\1 Some(\2));',text)
text=text.replace('RecorderReport::MissingNotices','RecorderReport::ReportsMissed')
text=text.replace('RecorderReport::GapDetail { detail }','RecorderReport::GapDetail { detail, .. }')
(shared/'comparison_codex.rs').write_text(text)
(shared/'recording_script.rs').write_text(pinned('07d5fa2','listener/tests/support/recording_script.rs'))
for work in [a,b]:
    for name in ['comparison_parallel.rs','comparison_codex.rs']:
        (work/'listener/tests'/name).write_text((shared/name).read_text())
    (work/'listener/tests/comparison_support/recording_script.rs').write_text((shared/'recording_script.rs').read_text())

# Literal cross-suites remain above. These contract-level variants remove
# presentation/API assumptions, while retaining every substantive outcome.
semantic=(shared/'comparison_parallel.rs').read_text()
for name in ['a03_a_first_open_failing_for_two_minutes_is_one_gap', 'a04_a_first_open_that_works_late_is_still_a_first_open']:
    start=semantic.index('async fn '+name)
    end=semantic.index('\n#[tokio::test',start)
    semantic=semantic[:start]+semantic[start:end].replace('rig.gaps(),','rig.gaps_without_detail(),')+semantic[end:]
semantic=semantic.replace('.any(|(reason, _)| *reason == Some(WriteFailed))', '.any(|(reason, detail)| *reason == Some(WriteFailed) || detail.contains("write failed"))')
semantic=semantic.replace('[Opened(WriteFailed), Detail(Some(QueueOverflow))]', '[Opened(WriteFailed), Detail(rig.details().last().unwrap().0)]')
semantic=semantic.replace('        reports.first(),\n        Some(&RecorderReport::ReportsMissed { count: missed })', '        reports.contains(&RecorderReport::ReportsMissed { count: missed }),\n        true')
semantic=semantic.replace('assert_eq!(\n        reports.contains(&RecorderReport::ReportsMissed { count: missed }),\n        true\n    );', 'assert!(reports.contains(&RecorderReport::ReportsMissed { count: missed }));')
(shared/'semantic_parallel.rs').write_text(semantic)
semantic=(shared/'comparison_codex.rs').read_text()
semantic=re.sub(r'assert_eq!\(([^;\n]*gap_episodes(?:\(\))?), Some\((\d+)\)\);',r'if let Some(count) = \1 { assert_eq!(count, \2); }',semantic)
semantic=semantic.replace('detail.contains("finalize failed")', '(detail.contains("finalize failed") || detail.contains("could not be finalized"))')
(shared/'semantic_codex.rs').write_text(semantic)
for work in [a,b]:
    for name in ['semantic_parallel.rs','semantic_codex.rs']:
        (work/'listener/tests'/name).write_text((shared/name).read_text())

# These pipeline cases use existing private test helpers, through a child
# module. The only production-file edit installs a cfg(test)-only include.
pipe=pinned('f70df17','listener/src/runtime/pipeline.rs')
cases=pipe[pipe.index('    struct LateFinalize'):pipe.index('    /// A30, as amended:')]
source=pinned('07d5fa2','listener/src/runtime/pipeline.rs')
start=source.index('    #[tokio::test]\n    async fn a22_a23_automatic_missing_destination')
end=source.index('    #[tokio::test]\n    async fn a21_old_retirement',start)
matrix=source[start:end]
matrix=re.sub(r'            assert_eq!\(p\.(raw|display)\.automatic_begins_suppressed, 2\);\n','',matrix)
# Match firing counts are the shared observable; suppression counters are an
# additional Codex-only statistic, not an API required by the contract.
matrix=matrix.replace('            p.set_recording(true, None).await;', '            assert_eq!(p.snapshot().matches.len(), 3);\n            p.set_recording(true, None).await;')
cases+=matrix
(shared/'pipeline_cases.rs').write_text('use super::*;\n'+cases)
if (shared/'extra_pipeline.rs').exists():
    with (shared/'pipeline_cases.rs').open('a', encoding='utf-8') as file:
        file.write((shared/'extra_pipeline.rs').read_text())
for work in [a,b]:
    dest=work/'listener/src/runtime/pipeline.rs'
    original=pinned('07d5fa2' if work == a else 'f70df17', 'listener/src/runtime/pipeline.rs')
    include='    mod comparison_pipeline {\n        include!("comparison_pipeline.rs");\n    }\n'
    if include not in original:
        end=original.rfind('}')
        dest.write_text(original[:end]+include+original[end:])
    (work/'listener/src/runtime/comparison_pipeline.rs').write_text((shared/'pipeline_cases.rs').read_text())
    label = 'a' if work == a else 'b'
    report = 'RecorderReport::MissingNotices { total: count }' if label == 'a' else 'RecorderReport::ReportsMissed { count }'
    with (work/'listener/src/runtime/comparison_pipeline.rs').open('a', encoding='utf-8') as file:
        file.write('\nfn missing_report(count:u64)->RecorderReport { '+report+' }\n')
        detail = 'RecorderReport::GapDetail { detail }' if label == 'a' else 'RecorderReport::GapDetail { reason: crate::core::GapReason::WriteFailed, detail }'
        file.write('\nfn detail_report(detail:String)->RecorderReport { '+detail+' }\n')

bench=pinned('07d5fa2','listener/examples/recorder_measure.rs')
bench=bench.replace('use listener::record::{', '#[path = "../tests/comparison_support/adapter.rs"]\nmod adapter;\nuse adapter::{',1)
# RecorderWriter is a shared public trait, not an adapter concern.
bench=bench.replace('RecordItem, RecorderWriter,', 'RecordItem,')
bench=bench.replace('use listener::core::', 'use listener::record::RecorderWriter;\nuse listener::core::',1)
bench=bench.replace('episodes={}', 'episodes={:?}')
(shared/'comparison_measure.rs').write_text(bench)
for work in [a,b]:
    (work/'listener/examples').mkdir(exist_ok=True)
    (work/'listener/examples/comparison_measure.rs').write_text(bench)
    (work/'wiredata-soak/tests').mkdir(exist_ok=True)
    (work/'wiredata-soak/tests/comparison_evidence.rs').write_text((shared/'evidence_verifier.rs').read_text())
print(out)


