// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One CSV contract for measurement, validation and paired summaries.
//! Unavailable values are written as NA, never as zero.
use crate::probe::{FIELDS, Probe};
use crate::run::{Case, matrix};
use std::{collections::BTreeMap, ffi::OsString, fmt::Write as _, fs, io};

const KEY: [&str; 13] = [
    "variant", "trial", "seq", "layout", "format", "roots", "active", "path", "backing", "clients",
    "pass", "scope", "root",
];
const MEASURED: [&str; 12] = [
    "reads",
    "bytes",
    "elapsed_ns",
    "cpu_ns",
    "iops",
    "mib_s",
    "cpu_us_read",
    "p50_ns",
    "p99_ns",
    "p999_ns",
    "max_ns",
    "thin",
];
const CASE: [&str; 8] = [
    "image_bytes",
    "prepared_bytes",
    "opened_bytes",
    "after_bytes",
    "extents",
    "physical_runs",
    "catalog_bytes",
    "inodes",
];

pub fn header() -> String {
    let mut h: Vec<&str> = KEY.iter().chain(&MEASURED).chain(&CASE).copied().collect();
    h.extend(FIELDS);
    h.push("kernel_hits");
    h.join(",")
}

/// Image-level facts, summed over roots, plus residency snapshots.
#[derive(Clone, Copy, Debug, Default)]
pub struct Facts {
    pub image_bytes: u64,
    pub prepared: u64,
    pub opened: u64,
    pub after: u64,
    pub extents: u64,
    pub runs: u64,
    pub catalog_bytes: u64,
    pub inodes: u64,
}

pub struct Row {
    pub trial: u32,
    pub seq: usize,
    pub case: Case,
    pub pass: &'static str,
    pub scope: String,
    pub root: String,
    pub reads: u64,
    pub elapsed: u64,
    pub cpu: Option<u64>,
    pub latency: [u64; 4],
    pub facts: Facts,
    pub probe: Option<Probe>,
}

// Nearest rank on raw durations. Report the number of observations above
// each rank so that thin tails are explicit.
pub fn quantiles(times: &mut [u64]) -> [u64; 4] {
    assert!(!times.is_empty());
    times.sort_unstable();
    let rank = |p: usize| times[(times.len() * p).div_ceil(1000) - 1];
    [rank(500), rank(990), rank(999), times[times.len() - 1]]
}

fn beyond(n: u64, per_mille: u64) -> u64 {
    n - (n * per_mille).div_ceil(1000)
}

/// Fewer than ten observations above the rank make a percentile thin.
pub fn thin(n: u64) -> &'static str {
    match (beyond(n, 990) < 10, beyond(n, 999) < 10) {
        (true, _) => "p99+p999",
        (false, true) => "p999",
        _ => "none",
    }
}

fn na(v: Option<u64>) -> String {
    v.map_or("NA".into(), |v| v.to_string())
}

impl Row {
    pub fn csv(&self) -> String {
        let c = self.case;
        let n = self.reads as f64;
        let rate = n * 1e9 / self.elapsed as f64;
        let bytes = self.reads * astrafs_core::BLOCK_SIZE as u64;
        let mut f: Vec<String> = vec![
            crate::VARIANT.into(),
            self.trial.to_string(),
            self.seq.to_string(),
            c.layout.name().into(),
            c.layout.format().into(),
            c.layout.roots().len().to_string(),
            c.active.to_string(),
            c.path().into(),
            c.backing().into(),
            c.clients.to_string(),
            self.pass.into(),
            self.scope.clone(),
            self.root.clone(),
            self.reads.to_string(),
            bytes.to_string(),
            self.elapsed.to_string(),
            na(self.cpu),
            format!("{rate:.3}"),
            format!("{:.3}", rate * 4096.0 / 1048576.0),
            self.cpu
                .map_or("NA".into(), |c| format!("{:.3}", c as f64 / n / 1000.0)),
        ];
        f.extend(self.latency.map(|v| v.to_string()));
        f.push(thin(self.reads).into());
        let x = self.facts;
        f.extend(
            [
                x.image_bytes,
                x.prepared,
                x.opened,
                x.after,
                x.extents,
                x.runs,
                x.catalog_bytes,
                x.inodes,
            ]
            .map(|v| v.to_string()),
        );
        match self.probe {
            Some(p) => {
                f.extend(p.values().map(|v| v.to_string()));
                f.push(if c.fuse {
                    (self.reads - p.jobs).to_string()
                } else {
                    "NA".into()
                });
            }
            None => f.extend((0..=FIELDS.len()).map(|_| "NA".to_string())),
        }
        f.join(",")
    }
}

// ---------------------------------------------------------------------
// Offline validation and paired summaries of collected CSV files.

type Record = BTreeMap<&'static str, String>;

fn columns() -> Vec<&'static str> {
    let mut h: Vec<&'static str> = KEY.iter().chain(&MEASURED).chain(&CASE).copied().collect();
    h.extend(FIELDS);
    h.push("kernel_hits");
    h
}

fn parse(text: &str) -> Result<Vec<Record>, String> {
    let names = columns();
    let mut records = Vec::new();
    let mut header_seen = false;
    for line in text.lines() {
        if line == header() {
            header_seen = true;
            continue;
        }
        let values: Vec<_> = line.split(',').collect();
        if !header_seen || values.len() != names.len() {
            return Err(format!("malformed row: {line}"));
        }
        records.push(
            names
                .iter()
                .copied()
                .zip(values.into_iter().map(String::from))
                .collect(),
        );
    }
    Ok(records)
}

fn num(r: &Record, k: &str) -> Result<u64, String> {
    r[k].parse()
        .map_err(|_| format!("{k} is not a count in {r:?}"))
}

fn case_key(r: &Record) -> String {
    ["layout", "active", "path", "backing", "clients"]
        .map(|k| r[k].as_str())
        .join("/")
}

fn scopes(case: &Case) -> Vec<String> {
    let mut s = vec!["all".to_string()];
    if case.active > 1 {
        s.extend((1..=case.active).map(|r| format!("root{r}")));
    }
    s.extend((0..case.clients).map(|c| format!("c{c}")));
    s
}

fn check_record(r: &Record) -> Result<(), String> {
    let reads = num(r, "reads")?;
    let lat = ["p50_ns", "p99_ns", "p999_ns", "max_ns"]
        .iter()
        .map(|k| num(r, k))
        .collect::<Result<Vec<_>, _>>()?;
    if reads == 0 || num(r, "elapsed_ns")? == 0 || !lat.is_sorted() || r["thin"] != thin(reads) {
        return Err(format!("invalid sample: {r:?}"));
    }
    let (size, prepared, opened, after) = (
        num(r, "image_bytes")?,
        num(r, "prepared_bytes")?,
        num(r, "opened_bytes")?,
        num(r, "after_bytes")?,
    );
    let state_ok = match r["backing"].as_str() {
        "resident" => (prepared, opened, after) == (size, size, size),
        "evicted" => prepared == 0 && opened <= size && after <= size,
        _ => false,
    };
    if !state_ok || num(r, "extents")? != num(r, "physical_runs")? {
        return Err(format!("invalid conditioning or layout: {r:?}"));
    }
    let counters = FIELDS.iter().chain(&["kernel_hits"]);
    let all = r["scope"] == "all";
    match (r["variant"].as_str(), all) {
        ("on", true) => {
            let mut v = [0; 18];
            for (slot, k) in v.iter_mut().zip(FIELDS) {
                *slot = num(r, k)?;
            }
            let fuse = r["path"] == "fuse";
            Probe::from_values(v).validate(fuse, r["pass"] == "first", reads)?;
            if fuse && num(r, "kernel_hits")? + v[0] != reads {
                return Err(format!("kernel hits do not reconcile: {r:?}"));
            }
            num(r, "cpu_ns")?;
        }
        ("on" | "off", _) => {
            // Counters are process-wide. Never attribute them to a client.
            if counters.clone().any(|k| r[*k] != "NA") {
                return Err(format!("unavailable counters must be NA: {r:?}"));
            }
            if all {
                num(r, "cpu_ns")?;
            }
        }
        _ => return Err(format!("unknown variant: {r:?}")),
    }
    Ok(())
}

/// Validate rows, the full case matrix for every trial and variant, and
/// pairing between the two builds.
pub fn check(records: &[Record]) -> Result<String, String> {
    let mut seen: BTreeMap<(String, String, String, String, String), u64> = BTreeMap::new();
    for r in records {
        check_record(r)?;
        let key = (
            r["trial"].clone(),
            case_key(r),
            r["pass"].clone(),
            r["scope"].clone(),
            r["variant"].clone(),
        );
        if seen.insert(key, num(r, "reads")?).is_some() {
            return Err(format!("duplicate row: {r:?}"));
        }
    }
    let trials: std::collections::BTreeSet<_> =
        records.iter().map(|r| r["trial"].clone()).collect();
    let variants: std::collections::BTreeSet<_> =
        records.iter().map(|r| r["variant"].clone()).collect();
    if variants.len() != 2 || trials.is_empty() {
        return Err(format!("need both variants, found {variants:?}"));
    }
    let total = records
        .iter()
        .find(|r| r["scope"] == "all")
        .map(|r| num(r, "reads"))
        .ok_or("no summary rows")??;
    let mut pairs = 0;
    for trial in &trials {
        for case in matrix() {
            let probe = |pass: &str, scope: &str, variant: &str| {
                let key = (
                    trial.clone(),
                    case.key(),
                    pass.to_string(),
                    scope.to_string(),
                    variant.to_string(),
                );
                seen.get(&key).copied()
            };
            for pass in ["first", "repeat"] {
                for scope in scopes(&case) {
                    let want = match scope.as_str() {
                        "all" => total,
                        s if s.starts_with("root") => total / case.active as u64,
                        _ => total / case.clients as u64,
                    };
                    for variant in ["off", "on"] {
                        if probe(pass, &scope, variant) != Some(want) {
                            return Err(format!(
                                "trial {trial} {} {pass} {scope} {variant}: expected {want} reads",
                                case.key()
                            ));
                        }
                    }
                    pairs += 1;
                }
            }
        }
    }
    if seen.len() != 2 * pairs {
        return Err("rows outside the case matrix".into());
    }
    Ok(format!(
        "{} rows, {} trials, {pairs} complete off/on pairs, {total} reads per pass",
        records.len(),
        trials.len()
    ))
}

fn read_all(files: &[OsString]) -> io::Result<Vec<Record>> {
    let mut records = Vec::new();
    for f in files {
        let text = fs::read_to_string(f)?;
        records.extend(parse(&text).map_err(io::Error::other)?);
    }
    Ok(records)
}

pub fn check_files(files: &[OsString]) -> io::Result<()> {
    let records = read_all(files)?;
    println!("{}", check(&records).map_err(io::Error::other)?);
    Ok(())
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

fn spread(v: &[f64]) -> String {
    let lo = v.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    format!("{:.3},{lo:.3},{hi:.3}", median(v.to_vec()))
}

pub const SUMMARY: &str = "layout,active,path,backing,clients,pass,pairs,\
off_iops,on_iops,iops_ratio,iops_ratio_min,iops_ratio_max,\
off_p50_us,off_p50_min_us,off_p50_max_us,on_p50_us,p50_ratio,p50_ratio_min,p50_ratio_max,p50_on_slower,\
off_p99_us,on_p99_us,p99_ratio,p99_ratio_min,p99_ratio_max,off_p999_us,on_p999_us,\
off_cpu_us,on_cpu_us,cpu_ratio,cpu_ratio_min,cpu_ratio_max,\
fuse_minus_api_off_p50_us,jobs,kernel_hits,commands,\
dispatch_us,worker_us,lock_us,map_us,group_us,core_us,backing_us,pread_us,reply_us";

/// Within-pair ratios first, then medians and ranges across trials. Stage
/// times are summed nanoseconds per application read in the counters build.
pub fn summary(records: &[Record]) -> Result<String, String> {
    check(records)?;
    let all: Vec<_> = records.iter().filter(|r| r["scope"] == "all").collect();
    let find = |trial: &str, key: &str, pass: &str, variant: &str| {
        all.iter()
            .find(|r| {
                r["trial"] == trial
                    && case_key(r) == key
                    && r["pass"] == pass
                    && r["variant"] == variant
            })
            .copied()
    };
    let f = |r: &Record, k: &str| r[k].parse::<f64>().unwrap_or(f64::NAN);
    let trials: std::collections::BTreeSet<_> = all.iter().map(|r| r["trial"].clone()).collect();
    let mut out = String::from(SUMMARY);
    for case in matrix() {
        for pass in ["first", "repeat"] {
            let key = case.key();
            let mut cols: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
            let mut slower = 0;
            for t in &trials {
                let (off, on) = (
                    find(t, &key, pass, "off").unwrap(),
                    find(t, &key, pass, "on").unwrap(),
                );
                let n = f(on, "reads");
                let mut push = |k, v| cols.entry(k).or_default().push(v);
                push("off_iops", f(off, "iops"));
                push("on_iops", f(on, "iops"));
                push("iops_ratio", f(on, "iops") / f(off, "iops"));
                push("off_p50", f(off, "p50_ns") / 1e3);
                push("off_p99", f(off, "p99_ns") / 1e3);
                push("off_p999", f(off, "p999_ns") / 1e3);
                push("on_p50", f(on, "p50_ns") / 1e3);
                push("on_p99", f(on, "p99_ns") / 1e3);
                push("on_p999", f(on, "p999_ns") / 1e3);
                push("p50_ratio", f(on, "p50_ns") / f(off, "p50_ns"));
                push("p99_ratio", f(on, "p99_ns") / f(off, "p99_ns"));
                push("off_cpu", f(off, "cpu_us_read"));
                push("on_cpu", f(on, "cpu_us_read"));
                push("cpu_ratio", f(on, "cpu_us_read") / f(off, "cpu_us_read"));
                slower += usize::from(f(on, "p50_ns") > f(off, "p50_ns"));
                if case.fuse {
                    let api = Case {
                        fuse: false,
                        ..case
                    };
                    let direct = find(t, &api.key(), pass, "off").unwrap();
                    push("gap", (f(off, "p50_ns") - f(direct, "p50_ns")) / 1e3);
                    push("jobs", f(on, "jobs"));
                    push("hits", f(on, "kernel_hits"));
                    push("commands", f(on, "commands"));
                }
                for k in [
                    "dispatch_ns",
                    "worker_ns",
                    "lock_ns",
                    "map_ns",
                    "group_ns",
                    "core_ns",
                    "backing_ns",
                    "pread_ns",
                    "reply_ns",
                ] {
                    push(k, f(on, k) / n / 1e3);
                }
            }
            let m = |k: &str| {
                cols.get(k)
                    .map_or("NA".into(), |v| format!("{:.3}", median(v.clone())))
            };
            let s = |k: &str| spread(&cols[k]);
            let stages = [
                "dispatch_ns",
                "worker_ns",
                "lock_ns",
                "map_ns",
                "group_ns",
                "core_ns",
                "backing_ns",
                "pread_ns",
                "reply_ns",
            ];
            let mut fields = vec![
                case.layout.name().to_string(),
                case.active.to_string(),
                case.path().into(),
                case.backing().into(),
                case.clients.to_string(),
                pass.into(),
                trials.len().to_string(),
                m("off_iops"),
                m("on_iops"),
                s("iops_ratio"),
                s("off_p50"),
                m("on_p50"),
                s("p50_ratio"),
                slower.to_string(),
                m("off_p99"),
                m("on_p99"),
                s("p99_ratio"),
                m("off_p999"),
                m("on_p999"),
                m("off_cpu"),
                m("on_cpu"),
                s("cpu_ratio"),
                m("gap"),
                m("jobs"),
                m("hits"),
                m("commands"),
            ];
            fields.extend(stages.map(m));
            let line = fields.join(",");
            debug_assert_eq!(line.split(',').count(), SUMMARY.split(',').count());
            write!(out, "\n{line}").unwrap();
        }
    }
    Ok(out)
}

pub fn summary_files(files: &[OsString]) -> io::Result<()> {
    let records = read_all(files)?;
    println!("{}", summary(&records).map_err(io::Error::other)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // A complete, consistent trial for both builds, built column by column.
    fn synthetic(trial: u32) -> Vec<Record> {
        let mut records = Vec::new();
        for case in matrix() {
            for pass in ["first", "repeat"] {
                for scope in scopes(&case) {
                    for variant in ["off", "on"] {
                        let reads: u64 = match scope.as_str() {
                            "all" => 256,
                            s if s.starts_with("root") => 256 / u64::from(case.active),
                            _ => 256 / case.clients as u64,
                        };
                        let mut r: Record =
                            columns().into_iter().map(|c| (c, "NA".into())).collect();
                        let mut set = |k: &'static str, v: String| {
                            r.insert(k, v);
                        };
                        for (k, v) in [
                            ("variant", variant.to_string()),
                            ("trial", trial.to_string()),
                            ("layout", case.layout.name().into()),
                            ("active", case.active.to_string()),
                            ("path", case.path().into()),
                            ("backing", case.backing().into()),
                            ("clients", case.clients.to_string()),
                            ("pass", pass.into()),
                            ("scope", scope.clone()),
                            ("reads", reads.to_string()),
                            ("elapsed_ns", "1000".into()),
                            ("p50_ns", "1".into()),
                            ("p99_ns", "2".into()),
                            ("p999_ns", "3".into()),
                            ("max_ns", "4".into()),
                            ("thin", thin(reads).into()),
                            ("image_bytes", "100".into()),
                            ("prepared_bytes", if case.hot { "100" } else { "0" }.into()),
                            ("opened_bytes", if case.hot { "100" } else { "10" }.into()),
                            ("after_bytes", if case.hot { "100" } else { "50" }.into()),
                            ("extents", "1".into()),
                            ("physical_runs", "1".into()),
                        ] {
                            set(k, v);
                        }
                        if scope == "all" {
                            set("cpu_ns", "5".into());
                        }
                        if variant == "on" && scope == "all" {
                            let served = !(case.fuse && pass == "repeat");
                            let n = if served { 256 } else { 0 };
                            let jobs = if case.fuse { n } else { 0 };
                            let probe = Probe {
                                jobs,
                                replies: jobs,
                                commands: jobs,
                                blocks: n,
                                mappings: n,
                                preads: n,
                                core_ns: 3 * n,
                                backing_ns: 2 * n,
                                pread_ns: n,
                                ..Default::default()
                            };
                            for (k, v) in FIELDS.iter().zip(probe.values()) {
                                set(k, v.to_string());
                            }
                            if case.fuse {
                                set("kernel_hits", (256 - jobs).to_string());
                            }
                        }
                        records.push(r);
                    }
                }
            }
        }
        records
    }

    #[test]
    fn check_requires_complete_pairs_and_rejects_invalid_rows() {
        let mut good = synthetic(1);
        good.extend(synthetic(2));
        assert_eq!(good.len(), 2 * 2 * 640);
        check(&good).unwrap();
        assert!(summary(&good).unwrap().lines().count() == 1 + 104);
        let row = |f: &dyn Fn(&Record) -> bool| good.iter().position(|r| f(r)).unwrap();
        let fuse_on = row(&|r| {
            r["variant"] == "on"
                && r["scope"] == "all"
                && r["path"] == "fuse"
                && r["pass"] == "first"
        });
        let off_all = row(&|r| r["variant"] == "off" && r["scope"] == "all");
        let client = row(&|r| r["variant"] == "on" && r["scope"] == "c0");
        let hot = row(&|r| r["backing"] == "resident");
        type Edit = (usize, &'static str, &'static str);
        let edits: [Edit; 8] = [
            (fuse_on, "replies", "255"),
            (fuse_on, "kernel_hits", "1"),
            (fuse_on, "writes", "1"),
            (off_all, "jobs", "0"),
            (client, "dispatch_ns", "0"),
            (hot, "opened_bytes", "99"),
            (off_all, "thin", "none"),
            (off_all, "physical_runs", "2"),
        ];
        for (i, k, v) in edits {
            let mut bad = good.clone();
            bad[i].insert(k, v.into());
            assert!(check(&bad).is_err(), "{k}={v} accepted");
        }
        let mut missing = good.clone();
        missing.remove(client);
        assert!(check(&missing).is_err());
        let mut duplicate = good.clone();
        duplicate.push(good[client].clone());
        assert!(check(&duplicate).is_err());
        let only_on: Vec<_> = good
            .iter()
            .filter(|r| r["variant"] == "on")
            .cloned()
            .collect();
        assert!(check(&only_on).is_err());
        let text = format!("{}\n{}", header(), "on,1");
        assert!(parse(&text).is_err());
    }

    #[test]
    fn ranks_and_thin_tails_are_explicit() {
        let mut t: Vec<_> = (1..=1000).rev().collect();
        assert_eq!(quantiles(&mut t), [500, 990, 999, 1000]);
        assert_eq!(quantiles(&mut [5]), [5; 4]);
        assert_eq!(
            (thin(1024), thin(10_000), thin(128)),
            ("p999", "none", "p99+p999")
        );
        assert_eq!(median(vec![3.0, 1.0, 2.0, 10.0]), 2.5);
    }
}
