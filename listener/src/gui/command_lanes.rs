//! The window's two command lanes to the driver (core redesign step 4).
//!
//! Most commands ride a bounded queue, and a full queue refuses one with no
//! side effect. A Stop, Stop all or Shutdown must never be refused, so those
//! ride a lane that is a record rather than a queue: the newest Stop for each
//! Channel, the newest Stop all, and whether Shutdown was asked. Asking again
//! replaces what is recorded, so the lane is bounded by the number of Channels
//! however often the user clicks, and the driver serves it first.
//!
//! Every command is numbered by a [`Seq`] when it is sent. A Stop cancels the
//! Starts sent before it, and only those: a Start sent after it is eligible to
//! run, though it can still be refused or fail.
//!
//! An ordinary command also takes a result [`Slot`] when it is sent (see
//! [`result_slots`](super::result_slots)); with none free it is refused as a
//! full queue refuses it. A Stop, Stop all or Shutdown takes none.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::{self, error::SendError, error::TrySendError};
use tokio::sync::Notify;

use super::bridge::UiCommand;
use super::result_slots::{Slot, SlotPool};
use crate::core::sync::lock_recover;
use crate::core::ChannelId;

/// When a command was sent, relative to every other command from the same
/// window: strictly increasing, minted at send time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Seq(u64);

impl Seq {
    /// A number above every one a sender mints: a command at it is never
    /// overtaken (tests drive the driver directly with it).
    #[cfg(test)]
    pub(super) fn after_all() -> Self {
        Self(u64::MAX)
    }
}

/// The Stops recorded since the driver last took them.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stops {
    /// The newest Stop for each Channel.
    pub channels: HashMap<ChannelId, Seq>,
    /// The newest Stop all.
    pub all: Option<Seq>,
    /// Shutdown was asked.
    pub shutdown: bool,
}

impl Stops {
    fn is_empty(&self) -> bool {
        self.channels.is_empty() && self.all.is_none() && !self.shutdown
    }
}

struct Shared {
    next: AtomicU64,
    stops: Mutex<Stops>,
    arrived: Notify,
}

impl Shared {
    fn mint(&self) -> Seq {
        Seq(self.next.fetch_add(1, Ordering::Relaxed) + 1)
    }
}

/// The window's end. Cheap to clone; every clone numbers from one sequence.
#[derive(Clone)]
pub struct CommandSender {
    normal: mpsc::Sender<(Seq, UiCommand, Slot)>,
    slots: SlotPool,
    shared: Arc<Shared>,
}

/// One thing for the driver to do, in the order it should do it.
#[derive(Debug)]
pub enum Received {
    Stops(Stops),
    /// An ordinary command, with the result slot it took when it was sent.
    Command(Seq, UiCommand, Slot),
}

/// The driver's end.
pub struct CommandReceiver {
    normal: mpsc::Receiver<(Seq, UiCommand, Slot)>,
    shared: Arc<Shared>,
    /// An ordinary command taken from the queue when Stops recorded meanwhile
    /// had to go first; it is next.
    held: Option<(Seq, UiCommand, Slot)>,
}

/// Make the two lanes; `normal` bounds the queue of ordinary commands, and
/// as many result slots are shared by the commands sent on it.
pub fn command_lanes(normal: usize) -> (CommandSender, CommandReceiver) {
    let (tx, rx) = mpsc::channel(normal);
    let slots = SlotPool::new(normal);
    let shared = Arc::new(Shared {
        next: AtomicU64::new(0),
        stops: Mutex::new(Stops::default()),
        arrived: Notify::new(),
    });
    (
        CommandSender {
            normal: tx,
            slots,
            shared: Arc::clone(&shared),
        },
        CommandReceiver {
            normal: rx,
            shared,
            held: None,
        },
    )
}

impl CommandSender {
    /// Send without waiting. A Stop, Stop all or Shutdown is refused only
    /// when the driver has gone; anything else also when its queue is full
    /// or no result slot is free, and then nothing about it happened.
    pub fn try_send(&self, command: UiCommand) -> Result<Seq, TrySendError<UiCommand>> {
        if self.normal.is_closed() {
            return Err(TrySendError::Closed(command));
        }
        let seq = self.shared.mint();
        match command {
            // Two senders can record out of the order they numbered in, so
            // keep the newer number, never the last written.
            UiCommand::Stop(id) => self.record(|stops| {
                let newest = stops.channels.entry(id).or_insert(seq);
                *newest = (*newest).max(seq);
            }),
            UiCommand::StopAll => self.record(|stops| stops.all = stops.all.max(Some(seq))),
            UiCommand::Shutdown => self.record(|stops| stops.shutdown = true),
            command => {
                let Some(slot) = self.slots.try_take() else {
                    return Err(TrySendError::Full(command));
                };
                self.normal
                    .try_send((seq, command, slot))
                    .map_err(|refused| match refused {
                        TrySendError::Full((_, command, _)) => TrySendError::Full(command),
                        TrySendError::Closed((_, command, _)) => TrySendError::Closed(command),
                    })?;
            }
        }
        Ok(seq)
    }

    /// Send, waiting for a result slot and room in the ordinary queue.
    pub async fn send(&self, command: UiCommand) -> Result<Seq, SendError<UiCommand>> {
        match command {
            UiCommand::Stop(_) | UiCommand::StopAll | UiCommand::Shutdown => self
                .try_send(command)
                .map_err(|refused| SendError(refused.into_inner())),
            command => {
                let slot = self.slots.take().await;
                let seq = self.shared.mint();
                self.normal
                    .send((seq, command, slot))
                    .await
                    .map_err(|SendError((_, command, _))| SendError(command))?;
                Ok(seq)
            }
        }
    }

    /// [`send`](Self::send) from a thread that is not async, except that an
    /// ordinary command is refused when no result slot is free: a slot
    /// cannot be waited for here. Only Shutdown is sent this way.
    pub fn blocking_send(&self, command: UiCommand) -> Result<Seq, SendError<UiCommand>> {
        match command {
            UiCommand::Stop(_) | UiCommand::StopAll | UiCommand::Shutdown => self
                .try_send(command)
                .map_err(|refused| SendError(refused.into_inner())),
            command => {
                let Some(slot) = self.slots.try_take() else {
                    return Err(SendError(command));
                };
                let seq = self.shared.mint();
                self.normal
                    .blocking_send((seq, command, slot))
                    .map_err(|SendError((_, command, _))| SendError(command))?;
                Ok(seq)
            }
        }
    }

    /// How many result slots are free (tests only).
    #[cfg(test)]
    pub(super) fn free_slots(&self) -> usize {
        self.slots.free()
    }

    fn record(&self, change: impl FnOnce(&mut Stops)) {
        change(&mut lock_recover(&self.shared.stops));
        // A permit is kept if the driver is not waiting yet, so none is lost.
        self.shared.arrived.notify_one();
    }
}

impl CommandReceiver {
    /// The next thing to do: any recorded Stops first, then the oldest
    /// ordinary command. `None` once every sender has gone and nothing is
    /// left.
    pub async fn recv(&mut self) -> Option<Received> {
        loop {
            if let Some(stops) = self.take_stops() {
                return Some(Received::Stops(stops));
            }
            if let Some((seq, command, slot)) = self.held.take() {
                return Some(Received::Command(seq, command, slot));
            }
            tokio::select! {
                biased;
                () = self.shared.arrived.notified() => {}
                command = self.normal.recv() => {
                    // A Stop recorded while this command waited still goes first.
                    if let Some(stops) = self.take_stops() {
                        self.held = command;
                        return Some(Received::Stops(stops));
                    }
                    return command.map(|(seq, command, slot)| Received::Command(seq, command, slot));
                }
            }
        }
    }

    fn take_stops(&self) -> Option<Stops> {
        let mut stops = lock_recover(&self.shared.stops);
        (!stops.is_empty()).then(|| std::mem::take(&mut *stops))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stops(received: Option<Received>) -> Stops {
        match received {
            Some(Received::Stops(stops)) => stops,
            other => panic!("expected Stops, got {other:?}"),
        }
    }

    fn command(received: Option<Received>) -> (Seq, UiCommand) {
        match received {
            Some(Received::Command(seq, command, _)) => (seq, command),
            other => panic!("expected a command, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_stop_is_taken_while_the_ordinary_queue_is_full() {
        let (tx, mut rx) = command_lanes(1);
        let id = ChannelId::new();
        tx.try_send(UiCommand::Start(id)).unwrap();
        assert!(matches!(
            tx.try_send(UiCommand::Start(id)),
            Err(TrySendError::Full(UiCommand::Start(_)))
        ));
        let stop = tx.try_send(UiCommand::Stop(id)).unwrap();
        tx.try_send(UiCommand::StopAll).unwrap();
        tx.try_send(UiCommand::Shutdown).unwrap();

        let got = stops(rx.recv().await);
        assert_eq!(got.channels.get(&id), Some(&stop));
        assert!(got.all.is_some_and(|all| all > stop));
        assert!(got.shutdown);
        assert!(matches!(command(rx.recv().await), (_, UiCommand::Start(_))));
    }

    #[tokio::test]
    async fn repeated_stops_keep_only_the_newest_for_each_channel() {
        let (tx, mut rx) = command_lanes(1);
        let (a, b) = (ChannelId::new(), ChannelId::new());
        for _ in 0..1000 {
            tx.try_send(UiCommand::Stop(a)).unwrap();
        }
        let newest = tx.try_send(UiCommand::Stop(a)).unwrap();
        tx.try_send(UiCommand::Stop(b)).unwrap();
        let got = stops(rx.recv().await);
        assert_eq!(got.channels.len(), 2);
        assert_eq!(got.channels[&a], newest);
    }

    #[tokio::test]
    async fn stops_go_before_commands_queued_earlier_and_keep_their_numbers() {
        let (tx, mut rx) = command_lanes(8);
        let id = ChannelId::new();
        let start = tx.try_send(UiCommand::Start(id)).unwrap();
        let stop = tx.try_send(UiCommand::Stop(id)).unwrap();
        let later = tx.try_send(UiCommand::Start(id)).unwrap();
        assert!(start < stop && stop < later);

        assert_eq!(stops(rx.recv().await).channels[&id], stop);
        assert_eq!(command(rx.recv().await).0, start);
        assert_eq!(command(rx.recv().await).0, later);
    }

    #[tokio::test]
    async fn a_stop_recorded_while_a_command_was_taken_still_goes_first() {
        let (tx, mut rx) = command_lanes(8);
        let id = ChannelId::new();
        let start = tx.try_send(UiCommand::Start(id)).unwrap();
        // Record a Stop without waking the receiver, as if it landed between
        // the receiver's check and its take from the queue.
        let seq = tx.shared.mint();
        lock_recover(&tx.shared.stops).channels.insert(id, seq);
        assert_eq!(stops(rx.recv().await).channels[&id], seq);
        assert_eq!(command(rx.recv().await).0, start);
    }

    #[tokio::test]
    async fn an_older_stop_recorded_late_does_not_replace_a_newer_one() {
        let (tx, mut rx) = command_lanes(2);
        let id = ChannelId::new();
        // Number two Stops, then record them newest first, as two senders
        // racing could.
        let older = tx.shared.mint();
        let newer = tx.try_send(UiCommand::Stop(id)).unwrap();
        tx.record(|stops| {
            let newest = stops.channels.entry(id).or_insert(older);
            *newest = (*newest).max(older);
        });
        assert!(older < newer);
        assert_eq!(stops(rx.recv().await).channels[&id], newer);
    }

    #[tokio::test]
    async fn a_command_holds_its_slot_after_it_leaves_the_queue() {
        let (tx, mut rx) = command_lanes(1);
        tx.try_send(UiCommand::Select(None)).unwrap();
        let Some(Received::Command(_, _, slot)) = rx.recv().await else {
            panic!("expected the command");
        };
        // The queue is empty, but the command's results may still be unread.
        assert!(matches!(
            tx.try_send(UiCommand::Select(None)),
            Err(TrySendError::Full(_))
        ));
        assert!(
            tx.try_send(UiCommand::StopAll).is_ok(),
            "a Stop needs no slot"
        );
        drop(slot);
        assert!(tx.try_send(UiCommand::Select(None)).is_ok());
    }

    #[tokio::test]
    async fn the_receiver_ends_once_every_sender_has_gone() {
        let (tx, mut rx) = command_lanes(2);
        tx.try_send(UiCommand::StopAll).unwrap();
        drop(tx);
        assert!(stops(rx.recv().await).all.is_some());
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn nothing_is_accepted_once_the_driver_has_gone() {
        let (tx, rx) = command_lanes(2);
        drop(rx);
        assert!(matches!(
            tx.try_send(UiCommand::StopAll),
            Err(TrySendError::Closed(UiCommand::StopAll))
        ));
    }
}
