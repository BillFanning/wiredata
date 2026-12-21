//! Result slots: what bounds the results the window has not read yet (core
//! redesign step 4).
//!
//! Every ordinary command takes a [`Slot`] when it is sent; with none free it
//! is refused, as a full queue refuses it. The driver wraps the slot in an
//! `Outcome`, and everything the command sets going — its steps, workspace
//! changes, profile work, opens and drains — holds a clone. The last clone
//! letting go is the command's terminal completion, however it ended.
//!
//! A command's results go out on the reliable lane as they happen, so their
//! order is the order things happened in. Its slot goes last: if the command
//! sent anything, a marker carrying the slot follows its last result, and the
//! slot is free again only once the window has read past it. A command that
//! sent nothing frees its slot at once. So at most as many commands as there
//! are slots have results unread, and each command's results are bounded by
//! what it is: a rename sends at most two, a Start two, a StartAll three per
//! member, a profile load or resume about two per Channel plus four. Slots
//! bound commands, not bytes: a profile load's share grows with the number
//! of Channels in the profile, which no limit caps, so this is no claim of
//! fixed memory.
//!
//! Work that no command owns — a Stop, which is never refused and so takes no
//! slot, or a Linemon request dispatched after it waited — has only an error
//! to report. Those go to `Unowned`, which keeps the newest error for each
//! Channel and one for Linemon, so they are bounded by the Channels.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore};

use super::bridge::{LinemonUpdate, UiUpdate};
use crate::core::sync::lock_recover;
use crate::core::ChannelId;

/// One command's claim on the results the window may leave unread.
#[derive(Debug)]
pub struct Slot {
    /// Held, never read: dropping it frees the slot.
    _permit: OwnedSemaphorePermit,
}

/// The slots one window's commands share.
#[derive(Clone, Debug)]
pub(super) struct SlotPool(Arc<Semaphore>);

impl SlotPool {
    pub(super) fn new(slots: usize) -> Self {
        Self(Arc::new(Semaphore::new(slots)))
    }

    /// A slot if one is free, without waiting.
    pub(super) fn try_take(&self) -> Option<Slot> {
        Arc::clone(&self.0)
            .try_acquire_owned()
            .ok()
            .map(|_permit| Slot { _permit })
    }

    /// A slot, waiting for one to come free.
    pub(super) async fn take(&self) -> Slot {
        // The pool is never closed, so acquiring cannot fail.
        Slot {
            _permit: Arc::clone(&self.0)
                .acquire_owned()
                .await
                .expect("the slot pool is never closed"),
        }
    }

    #[cfg(test)]
    pub(super) fn free(&self) -> usize {
        self.0.available_permits()
    }
}

/// What the reliable lane carries.
pub(super) enum Reliable {
    /// A result for the window.
    Update(UiUpdate),
    /// A command's last result has gone before this; reading past it frees
    /// the command's slot.
    Done(Slot),
}

/// A command's ownership of everything it set going. Cheap to clone; the
/// last clone dropping is the command's terminal completion.
#[derive(Clone)]
pub(super) struct Outcome(Arc<Owned>);

struct Owned {
    slot: Option<Slot>,
    sent: AtomicBool,
    lane: mpsc::UnboundedSender<Reliable>,
}

impl Outcome {
    /// An outcome for a command holding `slot`. `None` only for commands
    /// tests hand the driver directly.
    pub(super) fn new(slot: Option<Slot>, lane: mpsc::UnboundedSender<Reliable>) -> Self {
        Self(Arc::new(Owned {
            slot,
            sent: AtomicBool::new(false),
            lane,
        }))
    }

    /// Send one of the command's results now. Returns whether the window is
    /// still there to read it.
    pub(super) fn send(&self, update: UiUpdate) -> bool {
        self.0.sent.store(true, Ordering::Relaxed);
        self.0.lane.send(Reliable::Update(update)).is_ok()
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        let Some(slot) = self.slot.take() else {
            return;
        };
        // Nothing sent, nothing unread: the slot is free now. Otherwise it
        // follows the last result, and is free once the window reads it.
        if *self.sent.get_mut() {
            let _ = self.lane.send(Reliable::Done(slot));
        }
    }
}

/// The newest error of work no command owns, for each Channel and for
/// Linemon. A newer error replaces an unread older one.
#[derive(Default)]
pub(super) struct Unowned {
    errors: Mutex<UnownedErrors>,
    arrived: Notify,
}

#[derive(Default)]
struct UnownedErrors {
    channels: HashMap<ChannelId, String>,
    linemon: Option<(uuid::Uuid, String)>,
}

impl Unowned {
    /// Keep `update` if it is an error no command owns; otherwise hand it
    /// back.
    pub(super) fn keep(&self, update: UiUpdate) -> Result<(), UiUpdate> {
        {
            let mut errors = lock_recover(&self.errors);
            match update {
                UiUpdate::ChannelError(id, why) => {
                    errors.channels.insert(id, why);
                }
                UiUpdate::Linemon(id, LinemonUpdate::Error(why)) => {
                    errors.linemon = Some((id, why))
                }
                other => return Err(other),
            }
        }
        self.arrived.notify_one();
        Ok(())
    }

    /// Forget a removed Channel's unread error.
    pub(super) fn forget(&self, id: ChannelId) {
        lock_recover(&self.errors).channels.remove(&id);
    }

    /// One unread error, if any.
    pub(super) fn take(&self) -> Option<UiUpdate> {
        let mut errors = lock_recover(&self.errors);
        if let Some((id, why)) = errors.linemon.take() {
            return Some(UiUpdate::Linemon(id, LinemonUpdate::Error(why)));
        }
        let id = *errors.channels.keys().next()?;
        let why = errors.channels.remove(&id)?;
        Some(UiUpdate::ChannelError(id, why))
    }

    /// Wait until an error may have been kept.
    pub(super) async fn arrived(&self) {
        self.arrived.notified().await;
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        let errors = lock_recover(&self.errors);
        errors.channels.len() + usize::from(errors.linemon.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lane() -> (
        mpsc::UnboundedSender<Reliable>,
        mpsc::UnboundedReceiver<Reliable>,
    ) {
        mpsc::unbounded_channel()
    }

    #[test]
    fn a_full_pool_gives_no_slot_until_one_is_let_go() {
        let pool = SlotPool::new(1);
        let slot = pool.try_take().unwrap();
        assert!(pool.try_take().is_none());
        drop(slot);
        assert!(pool.try_take().is_some());
    }

    #[test]
    fn an_outcome_that_sent_nothing_frees_its_slot_with_no_message() {
        let pool = SlotPool::new(1);
        let (tx, mut rx) = lane();
        let outcome = Outcome::new(pool.try_take(), tx);
        let clone = outcome.clone();
        drop(outcome);
        assert_eq!(pool.free(), 0, "a clone still owns the command");
        drop(clone);
        assert_eq!(pool.free(), 1);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_sent_result_holds_the_slot_until_the_marker_after_it_is_read() {
        let pool = SlotPool::new(1);
        let (tx, mut rx) = lane();
        let outcome = Outcome::new(pool.try_take(), tx);
        let id = ChannelId::new();
        outcome.send(UiUpdate::ChannelRemoved(id));
        let clone = outcome.clone();
        drop(outcome);
        drop(clone);
        assert_eq!(pool.free(), 0, "the result is unread");
        assert!(matches!(
            rx.try_recv(),
            Ok(Reliable::Update(UiUpdate::ChannelRemoved(_)))
        ));
        assert_eq!(pool.free(), 0, "the marker is unread");
        let Ok(Reliable::Done(slot)) = rx.try_recv() else {
            panic!("the marker follows the last result");
        };
        drop(slot);
        assert_eq!(pool.free(), 1);
    }

    #[test]
    fn unowned_errors_keep_the_newest_for_each_channel() {
        let unowned = Unowned::default();
        let (a, b) = (ChannelId::new(), ChannelId::new());
        for n in 0..100 {
            unowned
                .keep(UiUpdate::ChannelError(a, format!("a {n}")))
                .unwrap();
        }
        unowned.keep(UiUpdate::ChannelError(b, "b".into())).unwrap();
        unowned
            .keep(UiUpdate::Linemon(
                uuid::Uuid::nil(),
                LinemonUpdate::Error("l".into()),
            ))
            .unwrap();
        assert_eq!(unowned.len(), 3);
        let mut taken = Vec::new();
        while let Some(update) = unowned.take() {
            taken.push(match update {
                UiUpdate::ChannelError(_, why) => why,
                UiUpdate::Linemon(_, LinemonUpdate::Error(why)) => why,
                _ => unreachable!(),
            });
        }
        taken.sort();
        assert_eq!(taken, ["a 99", "b", "l"]);
    }

    #[test]
    fn a_removed_channel_error_is_forgotten() {
        let unowned = Unowned::default();
        let id = ChannelId::new();
        unowned
            .keep(UiUpdate::ChannelError(id, "x".into()))
            .unwrap();
        unowned.forget(id);
        assert!(unowned.take().is_none());
    }

    #[test]
    fn only_errors_are_kept_unowned() {
        let unowned = Unowned::default();
        assert!(unowned
            .keep(UiUpdate::ChannelRemoved(ChannelId::new()))
            .is_err());
        assert_eq!(unowned.len(), 0);
    }
}
