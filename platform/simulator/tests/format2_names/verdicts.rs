// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a recovery may find after a request on a failing device. The expected states are
//! made before the first failure, from the state at rest and the rules of the request.
//! Nothing of them comes from the state that is judged.

use crate::world::State;

/// What the caller of the request has been told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Success at once.
    First,
    /// Refused before the first write. The same request later was a success.
    Retry,
    /// Refused before the first write, and the power was gone.
    Refused,
    /// An error after the first write. The transaction may be durable or not.
    Unresolved,
}

/// The states that a request can leave.
pub struct Expected {
    pub old: State,
    /// By the first attempt, with its time.
    pub first: State,
    /// By the retry, with a later one.
    pub retry: State,
}

/// How often each end has come, and how often an unresolved one was durable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub first: usize,
    pub retry: usize,
    pub refused: usize,
    pub lost: usize,
    pub kept: usize,
}

impl Expected {
    /// Whether `found` may be there. A success leaves one state, and a refusal too.
    pub fn allows(&self, end: End, found: &State) -> bool {
        match end {
            End::First => *found == self.first,
            End::Retry => *found == self.retry,
            End::Refused => *found == self.old,
            End::Unresolved => *found == self.old || *found == self.first,
        }
    }

    pub fn judge(&self, end: End, found: &State, tally: &mut Tally, what: &str) {
        assert!(self.allows(end, found), "{what}, {end:?}: {found:?}");
        *match end {
            End::First => &mut tally.first,
            End::Retry => &mut tally.retry,
            End::Refused => &mut tally.refused,
            End::Unresolved if *found == self.old => &mut tally.lost,
            End::Unresolved => &mut tally.kept,
        } += 1;
    }

    /// The verdicts tell these states from each other. `wrong` are states that no end
    /// allows.
    pub fn check(&self, wrong: &[(&str, State)]) {
        assert!(self.old != self.first && self.first != self.retry && self.old != self.retry);
        // An answer that was a success, and then the state of before or of the attempt
        // that was refused.
        assert!(!self.allows(End::First, &self.old) && !self.allows(End::First, &self.retry));
        assert!(!self.allows(End::Retry, &self.old) && !self.allows(End::Retry, &self.first));
        assert!(!self.allows(End::Refused, &self.first));
        assert!(!self.allows(End::Unresolved, &self.retry));
        for (what, state) in wrong {
            for end in [End::First, End::Retry, End::Refused, End::Unresolved] {
                assert!(!self.allows(end, state), "{what}, {end:?}");
            }
        }
    }
}
