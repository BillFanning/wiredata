//! One aggregate result for a bounded batch of admitted commands.
//!
//! Members own only result obligations, never channel operations or workers.
//! Dropping a member settles that input as cancelled. Dropping the receiver
//! releases its result slot without cancelling any member's physical work.

use std::sync::{Arc, Mutex};

use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

use crate::core::lock_recover;

/// An input's terminal result, in the original batch order.
#[derive(Debug, PartialEq, Eq)]
pub enum MemberOutcome<T> {
    Completed(T),
    Cancelled,
}

/// Admission failed before allocating member obligations or dispatching work.
#[derive(Debug, PartialEq, Eq)]
pub enum BatchRefusal {
    TooLarge { requested: usize, maximum: usize },
    NoResultSlot,
}

/// An unread aggregate retains exactly one result slot.
#[derive(Debug)]
pub struct BatchResult<T> {
    outcomes: Vec<MemberOutcome<T>>,
    _slot: OwnedSemaphorePermit,
}

impl<T> BatchResult<T> {
    pub fn outcomes(&self) -> &[MemberOutcome<T>] {
        &self.outcomes
    }
}

/// The caller's observation right and single result-slot lease.
pub struct BatchReceiver<T> {
    receiver: oneshot::Receiver<Vec<MemberOutcome<T>>>,
    slot: OwnedSemaphorePermit,
}

impl<T> BatchReceiver<T> {
    /// Await all terminal outcomes. Cancelling this wait releases the result
    /// slot, but does not cancel operations represented by the members.
    pub async fn receive(self) -> Result<BatchResult<T>, oneshot::error::RecvError> {
        let outcomes = self.receiver.await?;
        Ok(BatchResult {
            outcomes,
            _slot: self.slot,
        })
    }
}

type Delivery<T> = Box<dyn FnOnce(Vec<MemberOutcome<T>>) + Send>;

struct Aggregate<T> {
    outcomes: Vec<Option<MemberOutcome<T>>>,
    remaining: usize,
    sender: Option<Delivery<T>>,
}

/// One input's non-cloneable settlement right. Its index, rather than a channel
/// id, distinguishes repeated inputs referring to the same channel.
pub struct BatchMember<T> {
    aggregate: Arc<Mutex<Aggregate<T>>>,
    index: usize,
    settled: bool,
}

impl<T> BatchMember<T> {
    /// Consume the obligation, making a second completion unrepresentable.
    pub fn complete(mut self, value: T) {
        self.settle(MemberOutcome::Completed(value));
    }

    fn settle(&mut self, outcome: MemberOutcome<T>) {
        if self.settled {
            return;
        }
        self.settled = true;
        let delivery = {
            let mut aggregate = lock_recover(&self.aggregate);
            aggregate.outcomes[self.index] = Some(outcome);
            aggregate.remaining -= 1;
            if aggregate.remaining == 0 {
                let outcomes = std::mem::take(&mut aggregate.outcomes)
                    .into_iter()
                    .flatten()
                    .collect();
                aggregate.sender.take().map(|sender| (sender, outcomes))
            } else {
                None
            }
        };
        // A dropped receiver can cause arbitrary T destructors to run here.
        // Neither delivery nor destruction happens under the aggregate lock.
        if let Some((sender, outcomes)) = delivery {
            sender(outcomes);
        }
    }
}

impl<T> Drop for BatchMember<T> {
    fn drop(&mut self) {
        self.settle(MemberOutcome::Cancelled);
    }
}

/// Reserve one result slot before creating any member or starting any work.
/// The admission owner supplies the shared normal-command result pool and the
/// batch-size bound; this mechanism creates no separate capacity policy.
pub fn admit<T: Send + 'static>(
    slots: &Arc<Semaphore>,
    members: usize,
    maximum: usize,
) -> Result<(BatchReceiver<T>, Vec<BatchMember<T>>), BatchRefusal> {
    if members > maximum {
        return Err(BatchRefusal::TooLarge {
            requested: members,
            maximum,
        });
    }
    let slot = Arc::clone(slots)
        .try_acquire_owned()
        .map_err(|_| BatchRefusal::NoResultSlot)?;
    let (sender, receiver) = oneshot::channel();
    let receiver = BatchReceiver { receiver, slot };
    let members = collect(members, move |outcomes| {
        let _ = sender.send(outcomes);
    });
    Ok((receiver, members))
}

/// Collect members using capacity already reserved by the command owner.
/// The delivery closure must retain that ownership through publication.
pub fn collect<T: Send + 'static>(
    count: usize,
    deliver: impl FnOnce(Vec<MemberOutcome<T>>) + Send + 'static,
) -> Vec<BatchMember<T>> {
    if count == 0 {
        deliver(Vec::new());
        return Vec::new();
    }
    let aggregate = Arc::new(Mutex::new(Aggregate {
        outcomes: (0..count).map(|_| None).collect(),
        remaining: count,
        sender: Some(Box::new(deliver)),
    }));
    (0..count)
        .map(|index| BatchMember {
            aggregate: Arc::clone(&aggregate),
            index,
            settled: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[tokio::test]
    async fn one_slot_covers_all_members_and_the_unread_result() {
        let slots = Arc::new(Semaphore::new(1));
        let (receiver, members) = admit(&slots, 32, 32).unwrap();
        assert_eq!(slots.available_permits(), 0);
        for (index, member) in members.into_iter().enumerate() {
            member.complete(index);
        }
        assert_eq!(slots.available_permits(), 0);
        let result = receiver.receive().await.unwrap();
        assert_eq!(result.outcomes().len(), 32);
        assert_eq!(slots.available_permits(), 0);
        drop(result);
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn dropped_members_cancel_only_their_own_input() {
        let slots = Arc::new(Semaphore::new(1));
        let (receiver, mut members) = admit(&slots, 3, 3).unwrap();
        members.pop().unwrap().complete("last");
        drop(members.pop());
        members.pop().unwrap().complete("first");
        let result = receiver.receive().await.unwrap();
        assert_eq!(
            result.outcomes(),
            &[
                MemberOutcome::Completed("first"),
                MemberOutcome::Cancelled,
                MemberOutcome::Completed("last"),
            ]
        );
    }

    #[test]
    fn dropping_observation_releases_capacity_without_settling_members() {
        let slots = Arc::new(Semaphore::new(1));
        let (receiver, mut members) = admit(&slots, 1, 1).unwrap();
        drop(receiver);
        assert_eq!(slots.available_permits(), 1);
        assert!(!members[0].settled);
        members.pop().unwrap().complete(42);
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn dropping_a_pending_receive_releases_the_slot() {
        let slots = Arc::new(Semaphore::new(1));
        let (receiver, members) = admit::<()>(&slots, 1, 1).unwrap();
        let task = tokio::spawn(receiver.receive());
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(slots.available_permits(), 1);
        drop(members);
    }

    #[tokio::test]
    async fn an_empty_batch_returns_one_empty_result() {
        let slots = Arc::new(Semaphore::new(1));
        let (receiver, members) = admit::<()>(&slots, 0, 4).unwrap();
        assert!(members.is_empty());
        let result = receiver.receive().await.unwrap();
        assert!(result.outcomes().is_empty());
        assert_eq!(slots.available_permits(), 0);
        drop(result);
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn unfinished_members_prevent_early_publication() {
        let slots = Arc::new(Semaphore::new(1));
        let (mut receiver, mut members) = admit(&slots, 2, 2).unwrap();
        members.pop().unwrap().complete(7);
        assert!(matches!(
            receiver.receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(members);
        assert_eq!(
            receiver.receiver.try_recv().unwrap(),
            vec![MemberOutcome::Cancelled, MemberOutcome::Completed(7)]
        );
        assert!(matches!(
            receiver.receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    #[tokio::test]
    async fn concurrent_members_deliver_one_ordered_result() {
        let slots = Arc::new(Semaphore::new(1));
        let (receiver, members) = admit(&slots, 8, 8).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = members
            .into_iter()
            .enumerate()
            .map(|(index, member)| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    member.complete(index);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let result = receiver.receive().await.unwrap();
        let expected: Vec<_> = (0..8).map(MemberOutcome::Completed).collect();
        assert_eq!(result.outcomes(), expected);
    }

    #[test]
    fn refusal_has_no_capacity_side_effect() {
        let slots = Arc::new(Semaphore::new(1));
        assert!(matches!(
            admit::<()>(&slots, 3, 2),
            Err(BatchRefusal::TooLarge { .. })
        ));
        assert_eq!(slots.available_permits(), 1);
        let (receiver, members) = admit::<()>(&slots, 1, 1).unwrap();
        assert!(matches!(
            admit::<()>(&slots, 1, 1),
            Err(BatchRefusal::NoResultSlot)
        ));
        drop((receiver, members));
        assert_eq!(slots.available_permits(), 1);
    }

    proptest! {
        #[test]
        fn arbitrary_completion_order_preserves_input_order(
            actions in prop::collection::vec((any::<u32>(), any::<bool>()), 0..64)
        ) {
            let slots = Arc::new(Semaphore::new(1));
            let (mut receiver, members) = admit(&slots, actions.len(), 64).unwrap();
            let expected: Vec<_> = actions.iter().enumerate().map(|(index, (_, cancel))| {
                if *cancel { MemberOutcome::Cancelled } else { MemberOutcome::Completed(index) }
            }).collect();
            let mut order: Vec<_> = members.into_iter().enumerate().collect();
            order.sort_by_key(|(index, _)| actions[*index].0);
            for (index, member) in order {
                if actions[index].1 { drop(member); } else { member.complete(index); }
            }
            prop_assert_eq!(receiver.receiver.try_recv().unwrap(), expected);
            prop_assert_eq!(slots.available_permits(), 0);
            drop(receiver);
            prop_assert_eq!(slots.available_permits(), 1);
        }
    }
}
