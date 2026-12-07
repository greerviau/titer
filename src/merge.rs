//! Merging partial reports, each from `titer check --runner`, into one report and its gate.
//!
//! The merge orders every list by what its items hold, not by which report they came from,
//! and a check that stops in one runner stops them all, so merging the partials of every
//! runner gives the report of one full check. A full check is itself the merge of one
//! partial that covers every runner.

use anyhow::bail;

use crate::exit;
use crate::gate;
use crate::mutate::operators::budget_order;
use crate::report::{Gate, GateStatus, HeadStatus, Partial, Report, Stop, Tier, Timing};

/// Combines partial reports of one snapshot and evaluates the gate once. Refuses reports
/// that are not partial, that differ in base, head tree, tiers, or gate rules, or that
/// cover the same runner twice.
pub fn merge(partials: Vec<Report>) -> anyhow::Result<Report> {
    let Some(first) = partials.first() else {
        bail!("no reports to merge");
    };
    let mut covered: Vec<&str> = Vec::new();
    let mut parts: Vec<&Partial> = Vec::new();
    for report in &partials {
        let Some(partial) = &report.partial else {
            bail!("a report to merge is not a partial report from `titer check --runner`");
        };
        let same = [
            ("base shas", report.base_sha == first.base_sha),
            ("head trees", report.head_tree == first.head_tree),
            ("tiers", report.tiers == first.tiers),
        ];
        if let Some((what, _)) = same.iter().find(|(_, same)| !same) {
            bail!("the reports to merge have different {what}");
        }
        if parts.first().is_some_and(|p| p.gate != partial.gate) {
            bail!("the reports to merge have different [gate] rules");
        }
        for runner in &partial.runners {
            if covered.contains(&runner.as_str()) {
                bail!("runner {runner:?} is in more than one report to merge");
            }
            covered.push(runner);
        }
        parts.push(partial);
    }

    let mut merged = Report::new();
    merged.base_ref = first.base_ref.clone();
    merged.base_sha = first.base_sha.clone();
    merged.head_tree = first.head_tree.clone();
    merged.tiers = first.tiers.clone();
    let stopped = parts.iter().filter_map(|p| p.stopped).min();
    let mut errors = Vec::new();
    let mut canaries = 0;
    let mut unloaded = Vec::new();
    for (report, partial) in partials.iter().zip(&parts) {
        if partial.stopped == stopped && report.gate.status == GateStatus::Error {
            union(&mut errors, &report.gate.reasons);
        }
        let warnings = match stopped {
            Some(_) => &report.warnings[..partial.warnings_before_head.min(report.warnings.len())],
            None => &report.warnings[..],
        };
        union(&mut merged.warnings, warnings);
        canaries += partial.canaries;
        unloaded.extend(partial.unloaded.iter().cloned());
        union(&mut merged.not_analyzed, &report.not_analyzed);
        union(&mut merged.findings, &report.findings);
        union(&mut merged.crap, &report.crap);
        merged.tests.extend(report.tests.iter().cloned());
        merged.mutants.extend(report.mutants.iter().cloned());
        merged.timing = add(&merged.timing, &report.timing);
    }
    merged.warnings.sort();
    merged.not_analyzed.sort();
    merged.findings.sort_by(|a, b| a.file.cmp(&b.file));
    merged.crap.sort_by(|a, b| a.file.cmp(&b.file));
    merged.tests.sort_by(|a, b| a.file.cmp(&b.file));
    merged.mutants = budget_order(merged.mutants, |m| (m.file.clone(), m.line));
    unloaded.sort();
    errors.sort();

    match stopped {
        // Head runs before prove and mutate, so a full check has only head results.
        Some(Stop::Head) => {
            for test in &mut merged.tests {
                test.verdict = None;
                if test.head != HeadStatus::Red {
                    test.exception_type = None;
                    test.message = None;
                }
            }
            merged.mutants.clear();
            merged.crap.clear();
            merged.gate = gate::head_not_green(&merged.tests)
                .expect("a partial stopped at head has a red test");
        }
        Some(Stop::Mutate) => {
            merged.mutants.clear();
            merged.crap.clear();
            merged.gate = Gate {
                status: GateStatus::Error,
                exit_code: exit::ERROR,
                reasons: errors,
            };
        }
        None => {
            if !merged.tiers.contains(&Tier::Prove) {
                merged.tests.clear();
            }
            match gate::canaries_unloaded(canaries, &unloaded) {
                Some(error) => merged.gate = error,
                None => {
                    let touches_source = parts.iter().any(|p| p.touches_source);
                    gate::evaluate(&mut merged, &parts[0].gate, touches_source);
                }
            }
        }
    }
    Ok(merged)
}

/// Adds the items of `from` that `into` does not hold as often. Items that every runner
/// reports alike, such as a changed snapshot or the files titer does not analyze, are in
/// every partial and must appear once.
fn union<T: PartialEq + Clone>(into: &mut Vec<T>, from: &[T]) {
    for (i, item) in from.iter().enumerate() {
        let wanted = from[..=i].iter().filter(|x| *x == item).count();
        if into.iter().filter(|x| *x == item).count() < wanted {
            into.push(item.clone());
        }
    }
}

/// The sum of two partials' durations, as if one check ran them in turn.
fn add(a: &Timing, b: &Timing) -> Timing {
    let sum = |x: Option<u64>, y: Option<u64>| match (x, y) {
        (None, None) => None,
        _ => Some(x.unwrap_or(0) + y.unwrap_or(0)),
    };
    Timing {
        total_ms: a.total_ms + b.total_ms,
        scan_ms: sum(a.scan_ms, b.scan_ms),
        prove_ms: sum(a.prove_ms, b.prove_ms),
        mutate_ms: sum(a.mutate_ms, b.mutate_ms),
        crap_ms: sum(a.crap_ms, b.crap_ms),
        workers: a.workers.max(b.workers),
    }
}
