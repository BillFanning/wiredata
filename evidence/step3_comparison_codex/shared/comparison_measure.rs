//! Fixed file-I/O workload for Step 3: healthy recording and a failure every
//! 256th payload attempt. Retry waits and instability throttling are disabled
//! here to measure the mechanism, not the production outage policy.
use listener::record::RecorderWriter;
use listener::core::{GapReason, RecordError, RecordingState};
#[path = "../tests/comparison_support/adapter.rs"]
mod adapter;
use adapter::{
    start_recording, OpenError, OpenRequest, RecordItem, SegmentSource, StreamPos,
    Timings,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncWriteExt, BufWriter};

const PAYLOAD: usize = 8192;
const ITEMS: u64 = 8192;
const BATCH: u64 = 64;
const BUFFER: usize = 256 * 1024;
const BUDGET: usize = 1024 * 1024;

struct Item(Vec<u8>);
impl RecordItem for Item {
    fn byte_len(&self) -> usize {
        self.0.len()
    }
}
#[derive(Default)]
struct Counts {
    attempts: AtomicU64,
    written: AtomicU64,
    flushes: AtomicU64,
    opens: AtomicU64,
}
struct Source {
    root: PathBuf,
    counts: Arc<Counts>,
    fail_every: Option<u64>,
}
struct Writer {
    file: BufWriter<tokio::fs::File>,
    counts: Arc<Counts>,
    fail_every: Option<u64>,
    len: u64,
}

#[async_trait::async_trait]
impl SegmentSource<Item> for Source {
    async fn open(&mut self, _: OpenRequest) -> Result<Box<dyn RecorderWriter<Item>>, OpenError> {
        let number = self.counts.opens.fetch_add(1, Ordering::Relaxed);
        let file = tokio::fs::File::create(self.root.join(format!("{number}.raw")))
            .await
            .map_err(|error| OpenError::Retry {
                reason: GapReason::OpenFailed,
                error: error.into(),
            })?;
        Ok(Box::new(Writer {
            file: BufWriter::with_capacity(BUFFER, file),
            counts: self.counts.clone(),
            fail_every: self.fail_every,
            len: 0,
        }))
    }
}
#[async_trait::async_trait]
impl RecorderWriter<Item> for Writer {
    async fn write(&mut self, item: &Item) -> Result<(), RecordError> {
        let attempt = self.counts.attempts.fetch_add(1, Ordering::Relaxed) + 1;
        if self
            .fail_every
            .is_some_and(|every| attempt.is_multiple_of(every))
        {
            return Err(std::io::Error::other("fixed measurement fault").into());
        }
        self.file.write_all(&item.0).await?;
        self.len += item.0.len() as u64;
        self.counts
            .written
            .fetch_add(item.0.len() as u64, Ordering::Relaxed);
        Ok(())
    }
    async fn flush(&mut self) -> Result<(), RecordError> {
        self.counts.flushes.fetch_add(1, Ordering::Relaxed);
        self.file.flush().await?;
        Ok(())
    }
    async fn finalize(&mut self) -> Result<(), RecordError> {
        self.flush().await
    }
    fn bytes_written(&self) -> u64 {
        self.len
    }
}

async fn measure(name: &str, fail_every: Option<u64>) -> anyhow::Result<()> {
    let root =
        PathBuf::from("target").join(format!("recorder-measure-{name}-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await?;
    let counts = Arc::new(Counts::default());
    let timings = Timings {
        retry: listener::retry::Backoff {
            first: Duration::ZERO,
            max: Duration::ZERO,
        },
        unstable_after: usize::MAX,
        ..Timings::default()
    };
    let mut recording = start_recording(
        Source {
            root: root.clone(),
            counts: counts.clone(),
            fail_every,
        },
        BUDGET,
        timings,
    );
    let started = Instant::now();
    for base in (0..ITEMS).step_by(BATCH as usize) {
        for sequence in base..base + BATCH {
            recording.try_record(
                Item(vec![sequence as u8; PAYLOAD]),
                StreamPos {
                    offset: sequence * PAYLOAD as u64,
                    at: SystemTime::now(),
                },
            );
        }
        while recording.queue_depth().0 != 0 || recording.state() != RecordingState::Enabled {
            anyhow::ensure!(
                started.elapsed() < Duration::from_secs(120),
                "measurement stalled"
            );
            tokio::task::yield_now().await;
        }
        // Model a responsive pipeline, so this measures I/O, not notice loss.
        recording.take_reports();
    }
    let peak = recording.queue_depth().1;
    let end = recording.finalize().await;
    let seconds = started.elapsed().as_secs_f64();
    anyhow::ensure!(
        end.fault.is_none(),
        "unexpected Stop failure: {:?}",
        end.fault
    );
    anyhow::ensure!(end.missing_notices == 0, "measurement lost notices");
    anyhow::ensure!(peak <= BUDGET, "retained item budget exceeded");
    anyhow::ensure!(
        end.accounts.offered == ITEMS as u128 * PAYLOAD as u128,
        "offered count mismatch"
    );
    let flushes = counts.flushes.load(Ordering::Relaxed);
    let writes = counts.attempts.load(Ordering::Relaxed);
    anyhow::ensure!(flushes < writes / 4, "unexpected per-item flushing");
    println!("{name}: seconds={seconds:.6} offered_MiB_s={:.2} written_MiB_s={:.2} attempts={writes} flushes={flushes} segments={} episodes={:?} peak_retained_items={peak} writer_buffer={BUFFER} confirmed={} uncertain={} discarded={}",
        end.accounts.offered as f64 / seconds / 1048576.0,
        counts.written.load(Ordering::Relaxed) as f64 / seconds / 1048576.0,
        counts.opens.load(Ordering::Relaxed), end.gap_episodes,
        end.accounts.confirmed, end.accounts.uncertain, end.accounts.discarded);
    // Only remove files created by this run, by exact path; retain no data.
    for number in 0..counts.opens.load(Ordering::Relaxed) {
        tokio::fs::remove_file(root.join(format!("{number}.raw"))).await?;
    }
    tokio::fs::remove_dir(root).await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    measure("healthy", None).await?;
    measure("recovery", Some(256)).await
}
