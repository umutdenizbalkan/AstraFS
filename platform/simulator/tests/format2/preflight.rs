// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A failure that another user of the device already caused. Recovery looks
//! for it at entry and again right before the fence.

use crate::{
    fixture::Op,
    rig::{Memory, Shared, commit, formatted, mutations, session},
};
use astrafs_core::format2::journal::{
    Step,
    recover::{RecoverError, recover},
    scan::ScanError,
    writer::CommitOrder,
};
use astrafs_simulator::{Edge, Fault, Operation, SimError, Simulator};

#[test]
fn a_shared_failure_stops_recovery_before_the_fence() {
    let (empty, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    let txn = v.apply(&[Op::Create("a")]);
    let ((), live) = session(&empty, &ctx, |w, sim| {
        commit(w, sim, &txn).unwrap();
    });
    for image in [&empty, &live] {
        let attempt = |fails_from, fault: Option<usize>| {
            let mut device = Shared {
                sim: Simulator::reopen(image.clone()),
                fails_from,
            };
            if let Some(at) = fault {
                device.sim.inject_at(at, Fault::Io(Edge::Before)).unwrap();
            }
            let result = recover(&mut device, &ctx, &mut Memory::new(&ctx).storage());
            (result.map(|_| ()), device.sim)
        };
        // The control: the reads of phase 1, then the fence.
        let (result, sim) = attempt(usize::MAX, None);
        result.unwrap();
        let fence = sim.trace().iter().position(|o| *o == Operation::Flush);
        let fence = fence.unwrap();
        for fails_from in 0..=fence {
            let (result, sim) = attempt(fails_from, None);
            assert_eq!(result, Err(RecoverError::ReopenRequired));
            assert_eq!(mutations(sim.trace()), 0);
            // At entry nothing is read. Later the scan completes first.
            let reads = if fails_from == 0 { 0 } else { fence };
            assert_eq!(sim.trace().len(), reads);
            assert!(sim.into_durable() == *image);
        }
        // An operation that fails itself keeps its own error, even though
        // the device then also asks for a reopen.
        for at in 0..fence {
            let (result, sim) = attempt(at + 1, Some(at));
            match result {
                Err(RecoverError::Scan(ScanError::Read { error, .. })) => {
                    assert_eq!(error, SimError::InjectedIo);
                }
                other => panic!("{other:?}"),
            }
            assert_eq!((sim.trace().len(), mutations(sim.trace())), (at + 1, 0));
        }
        let (result, sim) = attempt(fence + 1, Some(fence));
        assert!(matches!(
            result,
            Err(RecoverError::Io {
                step: Step::Fence,
                ..
            })
        ));
        assert_eq!(sim.trace().len(), fence + 1);
    }
}
