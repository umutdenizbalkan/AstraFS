// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Three matched policies. Emit producer rows for each multi-client run.
use super::{CLIENTS, Load, Policy, Sample, Trial, measure, quantiles};
use std::{io, path::Path};

const N: usize = 1024;
const HEADER: &str = "trial,load,policy,scope,requests,syncs,blocked,max_other,slip_p50_ns,slip_p99_ns,admit_p50_ns,admit_p99_ns,wait_p50_ns,wait_p99_ns,ack_p50_ns,ack_p99_ns,drain_p50_ns,drain_p99_ns,due_drain_p99_ns,ack_p999_ns,drain_p999_ns,elapsed_ns,cpu_ns,commits,flushes,g1,g2,g3,g4";

const FAIR_HEADER: &str = "max_bypass,admit_max_ns,slip_max_ns,drain_max_ns";
fn order(index: usize, fair: bool) -> [Policy; 3] {
    let mut policies = if fair {
        [Policy::Single, Policy::Ready, Policy::Fair]
    } else {
        [Policy::Single, Policy::Fixed, Policy::Ready]
    };
    policies.rotate_left(index % 3);
    if index % 6 >= 3 {
        policies.reverse();
    }
    policies
}

fn row(
    trial: u32,
    load: Load,
    policy: Policy,
    lane: Option<usize>,
    run: &Trial,
    fair: bool,
) -> String {
    let samples: Vec<&Sample> = run
        .samples
        .iter()
        .filter(|s| lane.is_none_or(|id| id == s.lane))
        .collect();
    let scope = lane.map_or_else(|| "all".to_owned(), |id| id.to_string());
    let mut fields = vec![
        trial.to_string(),
        load.label().to_owned(),
        match policy {
            Policy::Single => "single",
            Policy::Fixed => "fixed",
            Policy::Ready if fair => "perf4",
            Policy::Ready => "ready",
            Policy::Fair => "conc3",
        }
        .to_owned(),
        scope,
        samples.len().to_string(),
        samples.iter().filter(|s| s.sync).count().to_string(),
        samples.iter().filter(|s| s.waited).count().to_string(),
        samples
            .iter()
            .map(|s| s.other_admissions)
            .max()
            .unwrap()
            .to_string(),
    ];
    let mut tails = Vec::new();
    for i in 0..5 {
        let mut values: Vec<_> = samples.iter().map(|s| s.ns[i]).collect();
        let [p50, p99, p999] = quantiles(&mut values);
        fields.extend([p50.to_string(), p99.to_string()]);
        if i >= 3 {
            tails.push(p999);
        }
    }
    // Offer-to-drain omits the scheduling slip caused by earlier backpressure.
    let mut total: Vec<_> = samples.iter().map(|s| s.ns[0] + s.ns[4]).collect();
    fields.push(quantiles(&mut total)[1].to_string());
    if lane.is_none() {
        fields.extend(
            tails
                .into_iter()
                .chain([run.elapsed, run.cpu, run.counts.commit, run.counts.flushes])
                .chain(run.sizes)
                .map(|v| v.to_string()),
        );
    } else {
        // Trial-wide counters and p99.9 have no per-producer interpretation.
        assert_eq!(samples.len(), N / CLIENTS);
        fields.resize(HEADER.split(',').count(), String::new());
    }
    if fair {
        fields.push(samples.iter().map(|s| s.bypass).max().unwrap().to_string());
        for i in [1, 0, 4] {
            fields.push(samples.iter().map(|s| s.ns[i]).max().unwrap().to_string());
        }
    }
    fields.join(",")
}

pub(crate) fn run_ready(base: &Path, trial: u32) -> io::Result<()> {
    compare(base, trial, false)
}

pub(crate) fn run_fair(base: &Path, trial: u32) -> io::Result<()> {
    compare(base, trial, true)
}

fn compare(base: &Path, trial: u32, fair: bool) -> io::Result<()> {
    let index = (trial - 1) as usize;
    let mut loads = [
        Load::Idle,
        Load::Spaced,
        Load::Burst,
        Load::Pressure,
        Load::Mixed,
    ];
    let start = index % loads.len();
    loads.rotate_left(start);
    let mut rows = Vec::new();
    for load in loads {
        for policy in order(index, fair) {
            let run = measure(base, trial, load, policy, N)?;
            rows.push(row(trial, load, policy, None, &run, fair));
            if load.clients() > 1 {
                for id in 0..CLIENTS {
                    rows.push(row(trial, load, policy, Some(id), &run, fair));
                }
            }
        }
    }
    if fair {
        println!("{HEADER},{FAIR_HEADER}");
    } else {
        println!("{HEADER}");
    }
    for row in rows {
        println!("{row}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balanced_orders_and_explicit_syncs() {
        for i in 0..6 {
            for j in 0..i {
                for fair in [false, true] {
                    assert_ne!(order(i, fair), order(j, fair));
                }
            }
        }
        for lane in 0..CLIENTS {
            assert_eq!(
                (lane..N)
                    .step_by(CLIENTS)
                    .filter(|&i| Load::Mixed.sync(i))
                    .count(),
                32
            );
            assert_eq!(Load::Burst.due(lane), Load::Spaced.due(0));
        }
        assert_eq!(Load::Burst.due(CLIENTS), Load::Spaced.due(CLIENTS));
    }
}
