// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Exactly one owner of each read reply. Interruption can detach the
//! client, but never the worker's session guard or its backing I/O.
use super::readers;
use fuser::RequestId;
use std::sync::{Arc, Mutex};

// One event loop can be handing off a command while the dispatcher waits
// for a worker. There is no queue behind either rendezvous.
const SLOTS: usize = readers::WORKERS + 2;

struct Entry<R> {
    id: RequestId,
    reply: Option<R>,
}

pub(super) struct Pending<R>(Mutex<[Option<Entry<R>>; SLOTS]>);

impl<R> Default for Pending<R> {
    fn default() -> Self {
        Self(Mutex::new(std::array::from_fn(|_| None)))
    }
}

impl<R> Pending<R> {
    pub(super) fn register(self: &Arc<Self>, id: RequestId, reply: R) -> Result<Ticket<R>, R> {
        let Ok(mut slots) = self.0.lock() else {
            return Err(reply);
        };
        if slots
            .iter()
            .flatten()
            .any(|e| e.id == id && e.reply.is_some())
        {
            return Err(reply);
        }
        let Some(index) = slots.iter().position(Option::is_none) else {
            return Err(reply);
        };
        slots[index] = Some(Entry {
            id,
            reply: Some(reply),
        });
        Ok(Ticket {
            pending: self.clone(),
            index,
        })
    }

    pub(super) fn interrupt(&self, id: RequestId) -> Option<R> {
        self.0
            .lock()
            .ok()?
            .iter_mut()
            .flatten()
            .find(|e| e.id == id && e.reply.is_some())?
            .reply
            .take()
    }
}

// Only this ticket releases the slot, even after an interrupt. A late
// completion cannot take a different reply if the kernel reuses the ID.
pub(super) struct Ticket<R> {
    pending: Arc<Pending<R>>,
    index: usize,
}

impl<R> Ticket<R> {
    pub(super) fn take(&self) -> Option<R> {
        self.pending.0.lock().ok()?[self.index]
            .as_mut()?
            .reply
            .take()
    }
}

impl<R> Drop for Ticket<R> {
    fn drop(&mut self) {
        // Drop an unsent reply (fuser's EIO path) outside the mutex.
        let entry = self.pending.0.lock().unwrap_or_else(|e| e.into_inner())[self.index].take();
        drop(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, thread};

    #[test]
    fn cancelled_slots_stay_bounded_and_late_replies_cannot_follow_reused_ids() {
        let pending = Arc::new(Pending::default());
        let id = RequestId(7);
        let mut held = vec![];
        for i in 0..SLOTS {
            held.push(pending.register(id, i).unwrap());
            assert_eq!(pending.interrupt(id), Some(i));
            assert_eq!(pending.interrupt(id), None);
        }
        assert_eq!(pending.register(id, 99).err(), Some(99));
        held.pop();
        let next = pending.register(id, 100).unwrap();
        assert_eq!(pending.register(id, 101).err(), Some(101));
        for late in held {
            assert_eq!(late.take(), None);
        }
        assert_eq!(next.take(), Some(100));
        assert_eq!(pending.interrupt(id), None);
    }

    #[test]
    fn interrupt_races_completion_with_exactly_one_winner() {
        let pending = Arc::new(Pending::default());
        let start = Barrier::new(2);
        for i in 0..64 {
            let id = RequestId(i);
            let ticket = pending.register(id, i).unwrap();
            thread::scope(|scope| {
                let client = scope.spawn(|| {
                    start.wait();
                    pending.interrupt(id)
                });
                start.wait();
                let normal = ticket.take();
                let cancelled = client.join().unwrap();
                assert_eq!(normal.xor(cancelled), Some(i));
            });
        }
    }
}
