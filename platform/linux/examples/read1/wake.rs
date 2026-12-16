// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Host calibration for the dispatcher's handoff primitive alone. A parked
//! thread receives a job through a zero-capacity channel and acknowledges
//! on a per-job channel, as in mount/readers.rs. No filesystem is involved.
use crate::rows::quantiles;
use std::{
    io,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const SAMPLES: usize = 2000;

// With a gap the receiver stops spinning and parks, as an idle worker
// does between application reads. Without one it may still be spinning.
fn calibrate(gap: Duration) -> io::Result<[Vec<u64>; 2]> {
    let (send, receive) = mpsc::sync_channel::<(Instant, mpsc::Sender<()>)>(0);
    let worker = thread::spawn(move || {
        let mut wakes = Vec::with_capacity(SAMPLES);
        for (sent, ack) in receive {
            wakes.push(sent.elapsed().as_nanos() as u64);
            let _ = ack.send(());
        }
        wakes
    });
    let mut admitted = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        if !gap.is_zero() {
            thread::sleep(gap);
        }
        let (ack, wait) = mpsc::channel();
        let sent = Instant::now();
        send.send((sent, ack)).map_err(io::Error::other)?;
        wait.recv().map_err(io::Error::other)?;
        admitted.push(sent.elapsed().as_nanos() as u64);
    }
    drop(send);
    let wakes = worker
        .join()
        .map_err(|_| io::Error::other("calibration thread panicked"))?;
    Ok([wakes, admitted])
}

pub fn run(trial: u32) -> io::Result<()> {
    println!("variant,trial,gap_us,kind,n,p50_ns,p99_ns,p999_ns,max_ns");
    for gap in [200, 0] {
        let [mut wakes, mut admitted] = calibrate(Duration::from_micros(gap))?;
        for (kind, times) in [("wake", &mut wakes), ("admission", &mut admitted)] {
            let [p50, p99, p999, max] = quantiles(times);
            println!(
                "{},{trial},{gap},{kind},{},{p50},{p99},{p999},{max}",
                crate::VARIANT,
                times.len()
            );
        }
    }
    Ok(())
}
