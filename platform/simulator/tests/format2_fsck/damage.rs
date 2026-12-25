// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The table of damaged golden images, in the core.

use crate::{
    cases::{Edit, cases},
    world::check::{check, check_data},
};
use astrafs_core::format2::fsck::{Class, Code, Status};
use std::collections::BTreeSet;

#[test]
fn each_rule_has_its_finding() {
    let mut failed = Vec::new();
    let mut seen = BTreeSet::new();
    for case in cases() {
        let mut edit = Edit::new(case.base);
        let want = (case.edit)(&mut edit);
        let (report, found) = if case.data {
            check_data(&edit.image)
        } else {
            check(&edit.image)
        };
        let all = &found.all;
        seen.extend(all.iter().map(|f| f.code));
        let judged: Vec<_> = all
            .iter()
            .filter(|f| f.code.class() != Class::Note)
            .collect();
        let same = judged.len() == want.len() && want.iter().zip(&judged).all(|(w, f)| w.is(f));
        if !same || report.status() != case.status {
            failed.push(case.name);
            println!(
                "{}: {:?}\nfound {judged:#?}\nwant {want:#?}",
                case.name,
                report.status()
            );
        }
        // A part that was not checked is never fine.
        if found.all.iter().any(|f| f.code == Code::Unchecked) {
            assert!(matches!(
                report.status(),
                Status::Corrupt | Status::Unsupported
            ));
        }
        // What a check finds stands in the counts too, whatever is shown.
        for code in Code::ALL {
            let shown = all.iter().filter(|f| f.code == code).count() as u64;
            assert!(shown <= report.counts.of(code));
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
    // The memory of a check is no property of an image.
    let missing: Vec<_> = Code::ALL
        .into_iter()
        .filter(|c| !seen.contains(c) && *c != Code::Resource)
        .collect();
    assert!(missing.is_empty(), "no case for {missing:?}");
}
