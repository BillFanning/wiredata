#![allow(dead_code, unused_imports)]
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
 N::GapDetail {detail} => RecorderReport::GapDetail {reason:None,detail},
 N::MissingNotices {total} => RecorderReport::ReportsMissed {count:total},
 N::AccountingFailed => RecorderReport::AccountingFailed,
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
fn accounts(a:native::Accounts) -> ByteAccounts {
 ByteAccounts { offered:a.offered, queued:a.queued, in_flight:a.in_flight, buffered:a.buffered, confirmed:a.confirmed, discarded:a.discarded, uncertain:a.uncertain }
}
pub struct Recording<I:RecordItem>(native::Recording<I>);
impl<I:RecordItem> std::ops::Deref for Recording<I> { type Target=native::Recording<I>; fn deref(&self)->&Self::Target { &self.0 } }
impl<I:RecordItem> std::ops::DerefMut for Recording<I> { fn deref_mut(&mut self)->&mut Self::Target { &mut self.0 } }
pub struct Finalized { pub fault:Option<String>, pub reports:Vec<RecorderReport>, pub accounts:ByteAccounts, pub missed_reports:u64, pub missing_notices:u64, pub gap_episodes:Option<u64> }
impl<I:RecordItem> Recording<I> {
 pub fn accounts(&self)->ByteAccounts { accounts(self.0.accounts()) }
 pub fn take_reports(&self)->Vec<RecorderReport> { self.0.take_reports().into_iter().map(report).collect() }
 pub fn missed_reports(&self)->u64 { self.0.missing_notices() }
 pub fn missing_notices(&self)->u64 { self.missed_reports() }
 // None means this candidate exposes no authoritative lifetime count.
 // Never reconstruct it from lossy reports.
 pub fn gap_episodes(&self)->Option<u64> { Some(self.0.gap_episodes()) }
 pub async fn finalize(self)->Finalized {
  let f=self.0.finalize().await;
  Finalized { fault:f.fault, reports:f.reports.into_iter().map(report).collect(), accounts:accounts(f.accounts), missed_reports:f.missing_notices, missing_notices:f.missing_notices, gap_episodes:Some(f.gap_episodes) }
 }
}
pub fn start_recording<I:RecordItem,S:SegmentSource<I>>(source:S,budget:usize,timings:Timings)->Recording<I> { Recording(native::start_recording(source,budget,timings)) }
