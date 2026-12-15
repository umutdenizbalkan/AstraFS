// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A registration orders competing producers at their first mutex acquisition.
//! A blocked producer retains its bytes. Only a small record enters the FIFO.

use super::*;
use std::sync::{Arc, OnceLock};

#[derive(Debug)]
pub(super) struct Waiter {
    arrival: u64,
    deadline: Instant,
    failure: OnceLock<Failure>,
}

pub(super) enum Admission<'q> {
    Immediate(Ticket<'q>),
    Blocked(Waiting<'q>, Write),
}

pub(super) struct Waiting<'q> {
    queue: &'q Queue,
    waiter: Arc<Waiter>,
    first_id: u64,
    registered: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        // Dropping a reservation before waiting also relinquishes its place.
        if self.registered && self.waiter.failure.get().is_none() {
            self.queue.cancel(self.waiter.arrival);
        }
    }
}

impl<'q> Admission<'q> {
    // Hand this to a cancelling thread before consuming the admission.
    // The key is scoped to the owning queue and is never reused.
    pub(super) fn cancellation(&self) -> impl Fn() -> bool + Send + use<'q> {
        let (queue, arrival) = match self {
            Self::Immediate(t) => (t.queue, t.arrival),
            Self::Blocked(w, _) => (w.queue, w.waiter.arrival),
        };
        move || queue.cancel(arrival)
    }

    pub(super) fn wait(self) -> Result<Ticket<'q>> {
        match self {
            Self::Immediate(ticket) => Ok(ticket),
            Self::Blocked(wait, write) => wait.admit(write),
        }
    }
}

impl State {
    fn reject_waiter(&mut self, index: usize, reason: Failure) {
        let waiter = self.waiters.remove(index).unwrap();
        waiter.failure.set(reason).unwrap();
    }

    // Also retire a descheduled producer's expired reservation. A later
    // producer need not wait for that thread to run and remove itself.
    fn expire_waiters(&mut self, now: Instant) -> bool {
        let before = self.waiters.len();
        self.waiters.retain(|w| {
            if w.deadline <= now {
                w.failure.set(Failure::Expired).unwrap();
                false
            } else {
                true
            }
        });
        self.waiters.len() != before
    }

    pub(super) fn reject_waiters(&mut self, reason: Failure) {
        for w in self.waiters.drain(..) {
            w.failure.set(reason).unwrap();
        }
    }
}

impl<'q> Waiting<'q> {
    fn admit(mut self, write: Write) -> Result<Ticket<'q>> {
        let q = self.queue;
        let mut state = q.state.lock().unwrap();
        loop {
            let now = Instant::now();
            if state.expire_waiters(now) {
                q.changed.notify_all();
            }
            if let Some(failure) = self.waiter.failure.get() {
                return Err(*failure);
            }
            let arrival = self.waiter.arrival;
            let eligible = q.policy != Policy::Fair
                || state.waiters.front().is_some_and(|w| w.arrival == arrival);
            if state.pending.len() < CAPACITY && eligible {
                let index = state
                    .waiters
                    .iter()
                    .position(|w| w.arrival == arrival)
                    .unwrap();
                state.waiters.remove(index);
                self.registered = false;
                let ticket = q.admit(
                    &mut state,
                    write,
                    self.waiter.deadline,
                    now,
                    arrival,
                    Some(self.first_id),
                );
                drop(state);
                // More than one slot can be available after a batch seals.
                q.changed.notify_all();
                return ticket;
            }
            let until = if q.policy == Policy::Fair {
                self.waiter.deadline.min(state.waiters[0].deadline)
            } else {
                self.waiter.deadline
            };
            state = q.changed.wait_timeout(state, until - now).unwrap().0;
        }
    }
}

impl Queue {
    pub(super) fn submit(&self, write: Write, deadline: Instant) -> Result<Ticket<'_>> {
        self.begin(write, deadline)?.wait()
    }

    pub(super) fn begin(&self, write: Write, deadline: Instant) -> Result<Admission<'_>> {
        let mut state = self.state.lock().unwrap();
        if let Some(cause) = state.stopped {
            return Err(Failure::NotSubmitted(cause));
        }
        if state.closed {
            return Err(Failure::Closed);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(Failure::Expired);
        }
        if state.expire_waiters(now) {
            self.changed.notify_all();
        }
        let arrival = state.next_arrival;
        state.next_arrival = arrival.checked_add(1).ok_or(Failure::Closed)?;
        // The controls can race for space. CONC3 considers older waiters
        // even when the worker just freed several slots at once.
        if state.pending.len() < CAPACITY
            && (self.policy != Policy::Fair || state.waiters.is_empty())
        {
            let ticket = self.admit(&mut state, write, deadline, now, arrival, None)?;
            drop(state);
            self.changed.notify_all();
            return Ok(Admission::Immediate(ticket));
        }
        let waiter = Arc::new(Waiter {
            arrival,
            deadline,
            failure: OnceLock::new(),
        });
        state.waiters.push_back(waiter.clone());
        let waiting = Waiting {
            queue: self,
            waiter,
            first_id: state.next_id,
            registered: true,
        };
        Ok(Admission::Blocked(waiting, write))
    }

    fn admit(
        &self,
        state: &mut State,
        write: Write,
        deadline: Instant,
        now: Instant,
        arrival: u64,
        first: Option<u64>,
    ) -> Result<Ticket<'_>> {
        let id = state.next_id;
        state.next_id = id.checked_add(1).ok_or(Failure::Closed)?;
        let (ack, rx) = channel();
        let (drained, done) = channel();
        state.pending.push_back(Request {
            write,
            arrival,
            admitted: now,
            deadline,
            ack,
            drained,
        });
        Ok(Ticket {
            queue: self,
            id,
            arrival,
            waited: first.is_some(),
            other_admissions: first.map_or(0, |start| id - start),
            ack: rx,
            drained: done,
        })
    }

    // The same key survives admission. A cancellation racing with promotion
    // either removes the waiter, rejects both replies, or loses to sealing.
    pub(super) fn cancel(&self, arrival: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Some(i) = state.waiters.iter().position(|w| w.arrival == arrival) {
            state.reject_waiter(i, Failure::Cancelled);
            drop(state);
        } else if let Some(i) = state.pending.iter().position(|r| r.arrival == arrival) {
            let removed = state.pending.remove(i).unwrap();
            drop(state);
            removed.reject(Failure::Cancelled);
        } else {
            return false;
        }
        self.changed.notify_all();
        true
    }
}
