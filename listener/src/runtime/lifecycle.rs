//! What a Channel's lifecycle owns beyond its state (core redesign step 4):
//! the bound on work that may block, the claims that keep a Channel or a
//! port from being opened twice, operation identities and the stop deadline.
//!
//! A blocked OS call cannot be cancelled. So a Stop can end the *wait* at
//! its deadline, but the call goes on until it returns, and whatever it
//! holds stays held. So what bounds that work follows the work, not the
//! caller that asked for it:
//!
//! - an admitted open reserves a [`Run`]: a fixed number of units from the
//!   [`WorkPool`], its [`Claim`] on the Channel instance and port, and one
//!   [`Lane`] per part of the run that may block. Each lane runs one call at
//!   a time, so the run's blocking work never exceeds its units, and every
//!   call, thread and close holds the run until it ends;
//! - one [`Deadline`] per Stop, which every wait inside that Stop shares.
//!
//! The pool outlives the Channels, so removing one cannot drop what its
//! stuck work still holds.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::{watch, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use crate::core::lock_recover;

/// The units of potentially blocked work the process allows at once: what
/// admitted runs reserve. An open is refused when its run would not fit;
/// nothing else takes units, and a Stop takes none, so it is never refused.
/// The units of a run return only when the last of its work has ended, so
/// work stuck on a device or drive that stopped answering stays counted.
pub const BLOCKED_WORK_LIMIT: usize = 256;

/// The units a serial run reserves: its blocking thread (the open, then the
/// receive loop), the raw and display recorders, and the destination check.
pub const SERIAL_RUN_UNITS: u32 = 4;

/// The units a UDP run reserves: as serial, less the thread, as UDP's
/// receive is async.
pub const UDP_RUN_UNITS: u32 = 3;

/// A never-reused number: Channel instances and operations each draw from
/// their own sequence, for the life of the process.
fn next(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, Ordering::Relaxed) + 1
}

static INSTANCES: AtomicU64 = AtomicU64::new(0);
static OPERATIONS: AtomicU64 = AtomicU64::new(0);

/// A fresh Channel instance number, minted when a Channel is registered. A
/// Channel removed and added again from the same settings gets a new one,
/// so late work of the old one cannot match it.
pub fn new_instance() -> u64 {
    next(&INSTANCES)
}

/// A fresh operation id, allocated when a start or stop is admitted.
pub fn new_operation() -> u64 {
    next(&OPERATIONS)
}

/// A physical resource an open may hold. Two collide by the rule in `conflicts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resource {
    /// A serial port, by name as the OS compares it.
    SerialPort(String),
    /// A UDP bind endpoint with a fixed port. An ephemeral port (0) names no
    /// endpoint until the OS picks one, so it is not a resource.
    UdpEndpoint {
        address: String,
        port: u16,
        shared: bool,
    },
}

impl Resource {
    pub fn serial(port: &str) -> Self {
        // Windows compares port names without regard to case.
        if cfg!(windows) {
            Self::SerialPort(port.to_ascii_uppercase())
        } else {
            Self::SerialPort(port.to_owned())
        }
    }

    /// The endpoint a UDP bind would hold, or `None` for an ephemeral port.
    pub fn udp(address: &str, port: u16, shared: bool) -> Option<Self> {
        (port != 0).then(|| Self::UdpEndpoint {
            address: address.to_ascii_lowercase(),
            port,
            shared,
        })
    }

    /// Whether two opens holding these at once would collide. Two UDP binds
    /// collide on the same port when their addresses overlap (equal, or
    /// either is a wildcard) unless both share the port (§75), the rule the
    /// OS bind applies.
    fn conflicts(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::SerialPort(a), Self::SerialPort(b)) => a == b,
            (
                Self::UdpEndpoint {
                    address: a,
                    port: ap,
                    shared: ash,
                },
                Self::UdpEndpoint {
                    address: b,
                    port: bp,
                    shared: bsh,
                },
            ) => {
                let wildcard = |address: &str| address == "0.0.0.0" || address == "::";
                let overlapping = a == b || wildcard(a) || wildcard(b);
                overlapping && ap == bp && !(*ash && *bsh)
            }
            _ => false,
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::SerialPort(port) => format!("serial port {port}"),
            Self::UdpEndpoint { address, port, .. } => format!("the address {address}:{port}"),
        }
    }
}

/// One open's hold on its Channel instance and resource. Every clone holds
/// it; it ends when the last is dropped.
#[derive(Clone)]
pub struct Claim(Arc<ClaimInner>);

struct ClaimInner {
    /// The run this claim belongs to, never reused.
    run: u64,
    instance: u64,
    resource: Option<Resource>,
    /// Never sent on: dropping it with the last holder is the release.
    _released: watch::Sender<()>,
    released: watch::Receiver<()>,
}

impl Claim {
    /// A receiver that sees the claim released.
    pub fn watch(&self) -> ClaimWatch {
        ClaimWatch(self.0.released.clone())
    }
}

/// The release watch of a claim not yet made: an automatic reconnect holds
/// it from when it begins until its run is admitted, which moves it into the
/// run's [`Claim`], or refused, which drops it. So a [`ClaimWatch`] taken
/// from it is released only once the reconnect is refused or its run's work
/// has all ended.
pub struct PendingClaim {
    tx: watch::Sender<()>,
    rx: watch::Receiver<()>,
}

impl PendingClaim {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(());
        Self { tx, rx }
    }

    /// A receiver that sees the claim, or this, released.
    pub fn watch(&self) -> ClaimWatch {
        ClaimWatch(self.rx.clone())
    }
}

impl Default for PendingClaim {
    fn default() -> Self {
        Self::new()
    }
}

/// Watches a [`Claim`] without holding it.
#[derive(Clone)]
pub struct ClaimWatch(watch::Receiver<()>);

impl ClaimWatch {
    /// Wait until every holder of the claim has dropped it.
    pub async fn released(mut self) {
        // The sender is never sent on, so this returns only once it is gone.
        while self.0.changed().await.is_ok() {}
    }
}

struct PoolInner {
    limit: usize,
    /// The units runs reserve (see [`RunReservation`]); `limit` of them.
    units: Arc<Semaphore>,
    claims: Mutex<Vec<Weak<ClaimInner>>>,
}

/// Why an open was refused before anything was spawned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Too few units are free: `outstanding` are held by runs whose work
    /// has not all ended.
    Exhausted { outstanding: usize },
    /// A run of this Channel, or another Channel's run on the same resource,
    /// still holds its claim.
    Claimed(Holder),
}

/// What holds the claim an open was refused by, as the operator reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holder {
    /// This Channel's previous run, whose work has not all ended.
    ThisChannel,
    /// Another Channel's run, on the resource described.
    Other(String),
}

impl std::fmt::Display for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ThisChannel => f.write_str(
                "Could not start: this channel's previous run had not finished closing. \
                 Try again in a moment.",
            ),
            Self::Other(resource) => {
                write!(f, "Could not start: another channel was using {resource}.")
            }
        }
    }
}

/// The process's bound on blocked work, and its live claims.
#[derive(Clone)]
pub struct WorkPool(Arc<PoolInner>);

impl WorkPool {
    /// The process's one pool. Every `Listener` shares it, so blocked work
    /// stays bounded however many coordinators a process makes.
    pub fn process() -> Self {
        static POOL: std::sync::OnceLock<WorkPool> = std::sync::OnceLock::new();
        POOL.get_or_init(|| Self::with_limit(BLOCKED_WORK_LIMIT))
            .clone()
    }

    /// A pool of its own (tests use these, so one test's counts are not
    /// another's).
    pub fn with_limit(limit: usize) -> Self {
        Self(Arc::new(PoolInner {
            limit,
            units: Arc::new(Semaphore::new(limit)),
            claims: Mutex::new(Vec::new()),
        }))
    }

    /// Admit a run: refuse it while its Channel instance or resource is
    /// still claimed, or fewer than `units` are free; otherwise reserve all
    /// of them at once and claim both. Never waits, and nothing else takes
    /// units from the pool, so nothing can hold some while waiting for more.
    pub fn admit_run(
        &self,
        instance: u64,
        resource: Option<Resource>,
        units: u32,
    ) -> Result<Run, Refusal> {
        self.admit(instance, resource, units, None, PendingClaim::new())
    }

    /// [`admit_run`](Self::admit_run) for an automatic reconnect, called
    /// once it has drained the faulted run `prior`, so that run's units are
    /// back unless its work is stuck. It does not count `prior`'s claim
    /// against itself. The run's claim releases `pending`'s watch, which
    /// whoever waits for the reconnect has watched since it began.
    pub fn admit_run_after(
        &self,
        prior: Option<u64>,
        pending: PendingClaim,
        instance: u64,
        resource: Option<Resource>,
        units: u32,
    ) -> Result<Run, Refusal> {
        self.admit(instance, resource, units, prior, pending)
    }

    fn admit(
        &self,
        instance: u64,
        resource: Option<Resource>,
        units: u32,
        prior: Option<u64>,
        pending: PendingClaim,
    ) -> Result<Run, Refusal> {
        let mut claims = lock_recover(&self.0.claims);
        Self::check_claims(&mut claims, instance, resource.as_ref(), prior)?;
        let reserved = Arc::clone(&self.0.units)
            .try_acquire_many_owned(units)
            .map_err(|_| Refusal::Exhausted {
                outstanding: self.units_taken(),
            })?;
        let claim = Self::push_claim(&mut claims, instance, resource, pending);
        Ok(Run(
            Arc::new(RunReservation {
                _units: reserved,
                claim,
                lanes: Default::default(),
            }),
            Arc::default(),
        ))
    }

    /// The units runs hold now, whether or not anything still waits on them.
    pub fn units_taken(&self) -> usize {
        self.0.limit - self.0.units.available_permits()
    }

    fn check_claims(
        claims: &mut Vec<Weak<ClaimInner>>,
        instance: u64,
        resource: Option<&Resource>,
        prior: Option<u64>,
    ) -> Result<(), Refusal> {
        claims.retain(|claim| claim.strong_count() > 0);
        let others = claims
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|held| Some(held.run) != prior);
        let conflict = others.into_iter().find(|held| {
            held.instance == instance
                || matches!((&held.resource, resource), (Some(a), Some(b)) if a.conflicts(b))
        });
        if let Some(held) = conflict {
            let holder = match &held.resource {
                Some(resource) if held.instance != instance => Holder::Other(resource.describe()),
                _ => Holder::ThisChannel,
            };
            return Err(Refusal::Claimed(holder));
        }
        Ok(())
    }

    fn push_claim(
        claims: &mut Vec<Weak<ClaimInner>>,
        instance: u64,
        resource: Option<Resource>,
        pending: PendingClaim,
    ) -> Claim {
        let claim = Arc::new(ClaimInner {
            run: new_operation(),
            instance,
            resource,
            _released: pending.tx,
            released: pending.rx,
        });
        claims.push(Arc::downgrade(&claim));
        Claim(claim)
    }
}

/// One part of a run that may block, which runs one call at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    /// The serial open, then the receive loop that follows it.
    Thread,
    /// Every file call of the raw recorder, in every generation of the run.
    Raw,
    /// Every file call of the display recorder, likewise.
    Display,
    /// The destination check (§56.2), for both recorders.
    Check,
}

impl Lane {
    fn index(self) -> usize {
        match self {
            Self::Thread => 0,
            Self::Raw => 1,
            Self::Display => 2,
            Self::Check => 3,
        }
    }
}

/// Closing a handle: dropping it, which may block on a device or drive.
pub type Close = Box<dyn FnOnce() + Send>;

/// One lane: whether a call holds it, and the closes waiting for it.
#[derive(Default)]
struct LaneSlot {
    state: Mutex<LaneState>,
    /// Woken whenever the lane is let go, for whoever waits for it.
    freed: Notify,
}

#[derive(Default)]
struct LaneState {
    held: bool,
    /// Handles dropped while the lane was busy, closed by its holder before
    /// it lets go. Never non-empty while the lane is free.
    closes: Vec<Close>,
}

/// What one admitted open reserved: its units, its claim and its lanes.
/// Everything the run sets going that may block holds it, so the units and
/// the claim return only when the last of that work has ended.
pub struct RunReservation {
    _units: OwnedSemaphorePermit,
    claim: Claim,
    lanes: [LaneSlot; 4],
}

/// What a Channel's recordings have used since the user's Start: the folders
/// they trust, by marker, and the newest file of each. An automatic reconnect
/// hands it to the run that replaces the faulted one, so the recording goes
/// on instead of beginning again (ADR-121).
#[derive(Default)]
pub(crate) struct RecordingMemory {
    folders: Mutex<HashMap<PathBuf, uuid::Uuid>>,
    /// Keyed by the recording's lock path.
    newest: Mutex<HashMap<PathBuf, PathBuf>>,
}

/// A shared hold on a [`RunReservation`]. Cheap to clone.
#[derive(Clone)]
pub struct Run(Arc<RunReservation>, Arc<RecordingMemory>);

impl Run {
    /// This run, going on with the recordings `memory` describes.
    pub(crate) fn with_recordings(self, memory: Arc<RecordingMemory>) -> Self {
        Self(self.0, memory)
    }

    pub(crate) fn destination_id(&self, folder: &Path) -> Option<uuid::Uuid> {
        lock_recover(&self.1.folders).get(folder).copied()
    }

    pub(crate) fn pin_destination(&self, folder: &Path, id: uuid::Uuid) -> bool {
        *lock_recover(&self.1.folders)
            .entry(folder.to_owned())
            .or_insert(id)
            == id
    }

    /// The newest file of the recording locked by `key`, if one has opened
    /// since the user's Start. Overwrite and Refuse apply only until then.
    pub(crate) fn last_segment(&self, key: &Path) -> Option<PathBuf> {
        lock_recover(&self.1.newest).get(key).cloned()
    }

    pub(crate) fn note_recording_start(&self, key: PathBuf, segment: PathBuf) {
        lock_recover(&self.1.newest).insert(key, segment);
    }

    fn slot(&self, lane: Lane) -> &LaneSlot {
        &self.0.lanes[lane.index()]
    }

    /// Wait for `lane`, then hold it and the run until the permit drops.
    pub async fn lane(&self, lane: Lane) -> LanePermit {
        let slot = self.slot(lane);
        loop {
            let freed = slot.freed.notified();
            tokio::pin!(freed);
            // Registered before looking, so a release in between still wakes it.
            freed.as_mut().enable();
            if let Some(permit) = self.try_lane(lane) {
                return permit;
            }
            freed.await;
        }
    }

    /// `lane`, if nothing holds it now.
    pub fn try_lane(&self, lane: Lane) -> Option<LanePermit> {
        let mut state = lock_recover(&self.slot(lane).state);
        if state.held {
            return None;
        }
        state.held = true;
        Some(self.permit(lane))
    }

    fn permit(&self, lane: Lane) -> LanePermit {
        LanePermit {
            held: true,
            lane,
            run: self.clone(),
        }
    }

    /// Close a handle as work on `lane`, never on the caller's thread: by
    /// whoever holds the lane, before it lets go, or, if the lane is free, on
    /// a closer thread that takes it. Needs no runtime, so a handle dropped
    /// while one shuts down, or outside one, closes the same way.
    pub fn close_on(&self, lane: Lane, close: Close) {
        let mut state = lock_recover(&self.slot(lane).state);
        state.closes.push(close);
        if state.held {
            return;
        }
        state.held = true;
        drop(state);
        hand_to_closer(self.permit(lane));
    }

    /// The run's identity, never reused.
    pub fn id(&self) -> u64 {
        self.0.claim.0.run
    }

    /// A receiver that sees the run's claim released.
    pub fn claim_watch(&self) -> ClaimWatch {
        self.0.claim.watch()
    }
}

/// Close what waits on `permit`'s lane on a thread of its own, which holds
/// the lane, and so the run, until it is done. If no thread can be started,
/// the closes run here: the one place a close may land on the caller.
fn hand_to_closer(permit: LanePermit) {
    let cell = Arc::new(Mutex::new(Some(permit)));
    let theirs = Arc::clone(&cell);
    let spawned = std::thread::Builder::new()
        .name("listener-close".to_owned())
        .spawn(move || {
            if let Some(permit) = lock_recover(&theirs).take() {
                permit.finish();
            }
        });
    if let Err(error) = spawned {
        tracing::error!(
            "could not start a thread to close a file or port, so it closes here: {error}"
        );
        if let Some(permit) = lock_recover(&cell).take() {
            permit.finish();
        }
    }
}

/// One call's hold on a lane of a run, and through it on the run. Moved into
/// the blocking closure or thread, so it drops when that work ends.
pub struct LanePermit {
    held: bool,
    lane: Lane,
    run: Run,
}

impl LanePermit {
    /// The run this lane belongs to.
    pub fn run(&self) -> &Run {
        &self.run
    }

    /// Close what waits on the lane, here, then let it go. For a thread that
    /// may block: the end of a blocking call, or a closer.
    pub fn finish(mut self) {
        while let Some(closes) = self.release_or_take() {
            closes.into_iter().for_each(|close| close());
        }
    }

    /// Let the lane go if nothing waits to close; otherwise take what does,
    /// keeping the lane.
    fn release_or_take(&mut self) -> Option<Vec<Close>> {
        if !self.held {
            return None;
        }
        let slot = self.run.slot(self.lane);
        let mut state = lock_recover(&slot.state);
        if state.closes.is_empty() {
            state.held = false;
            self.held = false;
            drop(state);
            slot.freed.notify_waiters();
            None
        } else {
            Some(std::mem::take(&mut state.closes))
        }
    }
}

impl Drop for LanePermit {
    /// Lets the lane go. Closes waiting for it go to a closer thread, as
    /// this may be an async thread that must not block.
    fn drop(&mut self) {
        if let Some(closes) = self.release_or_take() {
            // Put them back for the closer, which takes over the lane.
            lock_recover(&self.run.slot(self.lane).state)
                .closes
                .splice(0..0, closes);
            self.held = false;
            hand_to_closer(self.run.permit(self.lane));
        }
    }
}

/// One Stop's deadline. Every wait inside the Stop uses what is left of it,
/// never a fresh full grace.
#[derive(Clone, Copy, Debug)]
pub struct Deadline(Instant);

impl Deadline {
    pub fn after(grace: Duration) -> Self {
        Self(Instant::now() + grace)
    }

    pub fn remaining(self) -> Duration {
        self.0.saturating_duration_since(Instant::now())
    }

    pub fn passed(self) -> bool {
        Instant::now() >= self.0
    }

    /// Whichever of the two comes first.
    pub fn earlier(self, other: Self) -> Self {
        Self(self.0.min(other.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_pending_watch_lasts_through_admission_and_the_runs_work() {
        let pool = WorkPool::with_limit(3);
        let pending = PendingClaim::new();
        let watch = pending.watch();
        assert!(
            tokio::time::timeout(Duration::ZERO, watch.clone().released())
                .await
                .is_err()
        );
        let run = pool.admit_run_after(None, pending, 1, None, 3).unwrap();
        let lane = run.try_lane(Lane::Raw).unwrap();
        drop(run);
        assert!(
            tokio::time::timeout(Duration::ZERO, watch.clone().released())
                .await
                .is_err()
        );
        drop(lane);
        watch.released().await;
        assert_eq!(pool.units_taken(), 0);
    }

    #[tokio::test]
    async fn a_refused_admission_releases_the_pending_watch() {
        let pool = WorkPool::with_limit(3);
        let _old = pool.admit_run(1, None, 3).unwrap();
        let pending = PendingClaim::new();
        let watch = pending.watch();
        assert!(matches!(
            pool.admit_run_after(None, pending, 2, None, 3),
            Err(Refusal::Exhausted { .. })
        ));
        watch.released().await;
    }

    #[test]
    fn a_reconnect_fits_beside_a_retained_old_run_when_units_are_free() {
        let pool = WorkPool::with_limit(6);
        let old = pool.admit_run(1, None, 3).unwrap();
        let replacement = pool
            .admit_run_after(Some(old.id()), PendingClaim::new(), 1, None, 3)
            .unwrap();
        assert_eq!(pool.units_taken(), 6);
        drop((old, replacement));
    }

    #[test]
    fn a_refusal_names_its_holder_in_a_sentence() {
        let pool = WorkPool::with_limit(16);
        let _run = pool.admit_run(1, Resource::udp("0.0.0.0", 5005, false), 3);
        let Err(Refusal::Claimed(other)) =
            pool.admit_run(2, Resource::udp("0.0.0.0", 5005, false), 3)
        else {
            panic!("another channel's address is refused");
        };
        assert_eq!(
            other.to_string(),
            "Could not start: another channel was using the address 0.0.0.0:5005."
        );
        assert_eq!(
            Holder::ThisChannel.to_string(),
            "Could not start: this channel's previous run had not finished closing. \
             Try again in a moment."
        );
    }

    #[tokio::test]
    async fn an_open_is_refused_while_its_channel_or_port_is_claimed() {
        let pool = WorkPool::with_limit(16);
        let port = || Some(Resource::serial("COM3"));
        let run = pool.admit_run(1, port(), 4).unwrap();
        assert!(matches!(
            pool.admit_run(1, None, 4),
            Err(Refusal::Claimed(Holder::ThisChannel))
        ));
        assert!(matches!(
            pool.admit_run(2, port(), 4),
            Err(Refusal::Claimed(Holder::Other(what))) if what.contains("COM3")
        ));
        // A different channel on a different port is free.
        let other = pool
            .admit_run(3, Some(Resource::serial("COM4")), 4)
            .unwrap();
        drop(other);
        let watch = run.claim_watch();
        drop(run);
        watch.released().await;
        assert!(pool.admit_run(2, port(), 4).is_ok());
    }

    #[test]
    fn udp_endpoints_conflict_as_the_os_bind_would() {
        let udp = |address: &str, port, shared| Resource::udp(address, port, shared).unwrap();
        let held = udp("0.0.0.0", 10110, false);
        assert!(
            held.conflicts(&udp("127.0.0.1", 10110, false)),
            "a wildcard overlaps"
        );
        assert!(
            held.conflicts(&udp("0.0.0.0", 10110, true)),
            "only one shares"
        );
        assert!(
            !held.conflicts(&udp("0.0.0.0", 10111, false)),
            "another port"
        );
        let shared = udp("0.0.0.0", 10110, true);
        assert!(
            !shared.conflicts(&udp("127.0.0.1", 10110, true)),
            "both share"
        );
        assert!(!udp("10.0.0.1", 10110, false).conflicts(&udp("10.0.0.2", 10110, false)));
        assert!(
            Resource::udp("0.0.0.0", 0, false).is_none(),
            "an ephemeral port is free"
        );
        assert!(!held.conflicts(&Resource::serial("COM3")));
    }

    /// From A: aborting whatever waits on a blocking open does not release
    /// its units or claim; the blocking worker does, when it returns.
    #[tokio::test(flavor = "multi_thread")]
    async fn aborting_the_waiter_keeps_a_blocking_worker_and_claim_until_exit() {
        let pool = WorkPool::with_limit(4);
        let port = || Some(Resource::serial("LATCHED_TEST"));
        let run = pool.admit_run(1, port(), 4).unwrap();
        let watch = run.claim_watch();
        let worker = run.lane(Lane::Thread).await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let outer = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                worker.finish();
            })
            .await
        });
        entered_rx.await.unwrap();
        outer.abort();
        assert!(outer.await.is_err());
        drop(run);
        assert_eq!(pool.units_taken(), 4, "the blocking worker still counts");
        assert!(matches!(
            pool.admit_run(2, port(), 4),
            Err(Refusal::Claimed(_))
        ));

        release_tx.send(()).unwrap();
        watch.released().await;
        assert_eq!(pool.units_taken(), 0);
        assert!(pool.admit_run(2, port(), 4).is_ok());
    }

    #[test]
    fn the_process_pool_is_one_pool() {
        let (a, b) = (WorkPool::process(), WorkPool::process());
        assert!(Arc::ptr_eq(&a.0, &b.0));
    }

    /// A close records the thread it ran on, then waits for `release`.
    fn closing(
        on: std::sync::mpsc::Sender<std::thread::ThreadId>,
        release: Option<std::sync::mpsc::Receiver<()>>,
    ) -> Close {
        Box::new(move || {
            let _ = on.send(std::thread::current().id());
            if let Some(release) = release {
                let _ = release.recv_timeout(Duration::from_secs(30));
            }
        })
    }

    /// A handle dropped while its lane is free closes on a thread of its
    /// own, which holds the run until the close returns. No runtime is
    /// running here: the close needs none.
    #[test]
    fn a_close_on_a_free_lane_runs_on_a_closer_holding_the_run() {
        let pool = WorkPool::with_limit(3);
        let run = pool.admit_run(1, None, 3).unwrap();
        let (on_tx, on) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        run.close_on(Lane::Raw, closing(on_tx, Some(held)));
        drop(run);
        let closer = on.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(closer, std::thread::current().id(), "closed on the caller");
        assert_eq!(pool.units_taken(), 3, "a close in progress holds the run");
        release.send(()).unwrap();
        let start = std::time::Instant::now();
        while pool.units_taken() != 0 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "the units returned"
            );
            std::thread::yield_now();
        }
    }

    /// A handle dropped while a call holds its lane closes on that call's
    /// thread, after the call and before the lane is let go; the next call
    /// waits for it.
    #[test]
    fn a_close_on_a_busy_lane_runs_when_its_holder_finishes() {
        let pool = WorkPool::with_limit(3);
        let run = pool.admit_run(1, None, 3).unwrap();
        let holder = run.try_lane(Lane::Raw).unwrap();
        let (on_tx, on) = std::sync::mpsc::channel();
        run.close_on(Lane::Raw, closing(on_tx, None));
        assert!(on.try_recv().is_err(), "the close waits for the lane");
        assert!(run.try_lane(Lane::Raw).is_none());
        holder.finish();
        assert_eq!(on.try_recv().unwrap(), std::thread::current().id());
        assert!(run.try_lane(Lane::Raw).is_some(), "the lane is free again");
    }

    /// A permit dropped where it may not block, with closes waiting, hands
    /// them to a closer instead of closing inline; the lane stays held
    /// until they are done.
    #[test]
    fn a_dropped_permit_hands_its_closes_to_a_closer() {
        let pool = WorkPool::with_limit(3);
        let run = pool.admit_run(1, None, 3).unwrap();
        let holder = run.try_lane(Lane::Display).unwrap();
        let (on_tx, on) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        run.close_on(Lane::Display, closing(on_tx, Some(held)));
        drop(holder);
        let closer = on.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(closer, std::thread::current().id());
        assert!(run.try_lane(Lane::Display).is_none(), "the closer holds it");
        release.send(()).unwrap();
        let start = std::time::Instant::now();
        while run.try_lane(Lane::Display).is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "the lane came free"
            );
            std::thread::yield_now();
        }
    }

    /// Codex 0249Z: a runtime shut down while a close waits for its lane
    /// loses nothing. The call holding the lane outlives the runtime, and
    /// closes what waited when it returns, holding the run until then.
    #[test]
    fn a_close_waiting_through_runtime_shutdown_still_runs_counted() {
        let pool = WorkPool::with_limit(3);
        let run = pool.admit_run(1, None, 3).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (leave, stay) = std::sync::mpsc::channel::<()>();
        let held = run.clone();
        runtime.spawn(async move {
            let permit = held.lane(Lane::Raw).await;
            tokio::task::spawn_blocking(move || {
                let _ = entered_tx.send(());
                let _ = stay.recv_timeout(Duration::from_secs(30));
                permit.finish();
            });
        });
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let (on_tx, on) = std::sync::mpsc::channel();
        run.close_on(Lane::Raw, closing(on_tx, None));
        runtime.shutdown_timeout(Duration::from_millis(10));
        drop(run);
        assert!(on.try_recv().is_err(), "the close still waits for the lane");
        assert_eq!(pool.units_taken(), 3);
        leave.send(()).unwrap();
        on.recv_timeout(Duration::from_secs(5))
            .expect("the close ran");
        let start = std::time::Instant::now();
        while pool.units_taken() != 0 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "the units returned"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_run_takes_all_its_units_at_once_or_none() {
        let pool = WorkPool::with_limit(7);
        let a = pool.admit_run(1, None, 3).unwrap();
        let b = pool.admit_run(2, None, 3).unwrap();
        assert_eq!(pool.units_taken(), 6);
        assert_eq!(
            pool.admit_run(3, None, 3).err(),
            Some(Refusal::Exhausted { outstanding: 6 })
        );
        assert_eq!(pool.units_taken(), 6, "a refused run takes nothing");
        assert!(
            pool.admit_run(3, None, 1).is_ok(),
            "one unit was still free"
        );
        drop((a, b));
    }

    #[test]
    fn a_run_returns_its_units_only_when_its_last_holder_lets_go() {
        let pool = WorkPool::with_limit(4);
        let run = pool.admit_run(1, None, 4).unwrap();
        let thread = run.try_lane(Lane::Thread).unwrap();
        drop(run);
        assert_eq!(pool.units_taken(), 4, "the lane still holds the run");
        drop(thread);
        assert_eq!(pool.units_taken(), 0);
    }

    #[tokio::test]
    async fn a_run_holds_its_claim_until_its_last_holder_lets_go() {
        let pool = WorkPool::with_limit(8);
        let port = || Some(Resource::serial("COM9"));
        let run = pool.admit_run(1, port(), 4).unwrap();
        let watch = run.claim_watch();
        let receiving = run.try_lane(Lane::Thread).unwrap();
        drop(run);
        assert!(matches!(
            pool.admit_run(2, port(), 4),
            Err(Refusal::Claimed(Holder::Other(what))) if what.contains("COM9")
        ));
        drop(receiving);
        watch.released().await;
        assert!(pool.admit_run(2, port(), 4).is_ok());
    }

    #[tokio::test]
    async fn a_lane_admits_one_holder_at_a_time() {
        let pool = WorkPool::with_limit(4);
        let run = pool.admit_run(1, None, 4).unwrap();
        let first = run.lane(Lane::Raw).await;
        assert!(run.try_lane(Lane::Raw).is_none());
        let waiting = tokio::time::timeout(Duration::from_millis(50), run.lane(Lane::Raw));
        assert!(waiting.await.is_err(), "a second holder waits");
        assert!(
            run.try_lane(Lane::Display).is_some(),
            "other lanes are free"
        );
        drop(first);
        assert!(run.try_lane(Lane::Raw).is_some());
    }

    #[test]
    fn lanes_of_different_runs_are_separate() {
        let pool = WorkPool::with_limit(8);
        let a = pool.admit_run(1, None, 4).unwrap();
        let b = pool.admit_run(2, None, 4).unwrap();
        let _held = a.try_lane(Lane::Check).unwrap();
        assert!(b.try_lane(Lane::Check).is_some());
    }

    #[test]
    fn the_limit_fits_sixty_four_serial_runs() {
        let pool = WorkPool::with_limit(BLOCKED_WORK_LIMIT);
        let runs: Vec<_> = (0..64)
            .map(|n| pool.admit_run(n, None, SERIAL_RUN_UNITS).unwrap())
            .collect();
        assert!(pool.admit_run(64, None, SERIAL_RUN_UNITS).is_err());
        drop(runs);
    }

    mod model {
        use super::*;
        use proptest::prelude::*;

        /// What the model can do to runs and their retained work.
        #[derive(Clone, Debug)]
        enum Act {
            Admit(u32),
            /// Start a piece of work holding the `n`th live run (wrapping).
            Work(usize),
            /// The coordinator lets go of the `n`th run (a Stop, a removal).
            Forget(usize),
            /// The `n`th piece of retained work ends.
            Finish(usize),
        }

        fn act() -> impl Strategy<Value = Act> {
            prop_oneof![
                (1u32..=4).prop_map(Act::Admit),
                any::<usize>().prop_map(Act::Work),
                any::<usize>().prop_map(Act::Forget),
                any::<usize>().prop_map(Act::Finish),
            ]
        }

        proptest! {
            /// Units taken are exactly those of runs some holder still has,
            /// whether the coordinator or retained work; they never pass
            /// the limit, and a run is refused exactly when it would.
            #[test]
            fn units_follow_the_work_that_holds_them(acts in prop::collection::vec(act(), 0..80)) {
                const LIMIT: usize = 10;
                let pool = WorkPool::with_limit(LIMIT);
                let mut runs: Vec<(Run, u32)> = Vec::new();
                let mut work: Vec<(Run, u32)> = Vec::new();
                let mut next = 0;
                for act in acts {
                    match act {
                        Act::Admit(units) => {
                            let held = live(&runs, &work);
                            next += 1;
                            match pool.admit_run(next, None, units) {
                                Ok(run) => {
                                    prop_assert!(held + units as usize <= LIMIT);
                                    runs.push((run, units));
                                }
                                Err(_) => prop_assert!(held + units as usize > LIMIT),
                            }
                        }
                        Act::Work(n) if !runs.is_empty() => {
                            let (run, units) = &runs[n % runs.len()];
                            work.push((run.clone(), *units));
                        }
                        Act::Forget(n) if !runs.is_empty() => {
                            runs.remove(n % runs.len());
                        }
                        Act::Finish(n) if !work.is_empty() => {
                            work.remove(n % work.len());
                        }
                        _ => {}
                    }
                    prop_assert_eq!(pool.units_taken(), live(&runs, &work));
                    prop_assert!(pool.units_taken() <= LIMIT);
                }
            }
        }

        /// The units of every distinct run still held by anyone.
        fn live(runs: &[(Run, u32)], work: &[(Run, u32)]) -> usize {
            let mut seen: Vec<*const RunReservation> = Vec::new();
            let mut total = 0;
            for (run, units) in runs.iter().chain(work) {
                let at = Arc::as_ptr(&run.0);
                if !seen.contains(&at) {
                    seen.push(at);
                    total += *units as usize;
                }
            }
            total
        }
    }

    #[test]
    fn identities_are_never_reused() {
        let a = new_instance();
        let b = new_instance();
        assert_ne!(a, b);
        assert_ne!(new_operation(), new_operation());
    }

    #[tokio::test(start_paused = true)]
    async fn a_deadline_is_shared_not_restarted() {
        let deadline = Deadline::after(Duration::from_secs(3));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(deadline.remaining(), Duration::from_secs(1));
        assert!(!deadline.passed());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(deadline.remaining(), Duration::ZERO);
        assert!(deadline.passed());
    }
}
