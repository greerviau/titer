//! Merging partial reports, each from `titer check --runner`, into one report and its gate.
//!
//! The merge orders every list by what its items hold, not by which report they came from,
//! and a check that stops in one runner stops them all, so merging the partials of every
//! runner gives the report of one full check. A full check is itself the merge of one
//! partial per runner, and `check --runner` with several runners combines one partial per
//! runner without deciding the gate.

use anyhow::bail;

use crate::exit;
use crate::gate;
use crate::mutate::operators::budget_order;
use crate::report::{Gate, GateStatus, HeadStatus, Partial, Report, Stop, Tier, Timing};

/// Combines partial reports of one snapshot and evaluates the gate once. Refuses reports
/// that are not partial, that differ in base, head tree, tiers, or gate rules, or that
/// cover the same runner twice.
pub fn merge(partials: Vec<Report>) -> anyhow::Result<Report> {
    let mut merged = combine(partials)?;
    let partial = merged
        .partial
        .take()
        .expect("combine returns a partial report");
    match partial.stopped {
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
            merged.warnings.truncate(partial.warnings_before_head);
            merged.warnings.sort();
            merged.gate = gate::head_stopped(&partial.head_errors, &merged.tests).ok_or_else(|| {
                anyhow::anyhow!(
                    "a report to merge stopped at head but has no test or runner that fails there"
                )
            })?;
        }
        Some(Stop::Mutate) => {
            merged.mutants.clear();
            merged.crap.clear();
            merged.warnings.truncate(partial.warnings_before_head);
            merged.warnings.sort();
        }
        None => {
            merged.warnings.sort();
            if !merged.tiers.contains(&Tier::Prove) {
                merged.tests.clear();
            }
            merged.gate = Gate::pass();
            match gate::canaries_unloaded(partial.canaries, &partial.unloaded) {
                Some(error) => merged.gate = error,
                None => gate::evaluate(&mut merged, &partial.gate, partial.touches_source),
            }
        }
    }
    Ok(merged)
}

/// Combines partial reports of one snapshot into one partial report that covers all their
/// runners, and leaves the gate to `merge`. Refuses what `merge` refuses.
pub fn combine(partials: Vec<Report>) -> anyhow::Result<Report> {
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

    let stopped = parts.iter().filter_map(|p| p.stopped).min();
    let mut combined = Report::new();
    combined.base_ref = first.base_ref.clone();
    combined.base_sha = first.base_sha.clone();
    combined.head_tree = first.head_tree.clone();
    combined.tiers = first.tiers.clone();
    let mut errors = Vec::new();
    // Warnings from before the head run come first, so a later merge that stops keeps them.
    let mut early = Vec::new();
    let mut late = Vec::new();
    let mut summary = Partial {
        runners: Vec::new(),
        touches_source: false,
        gate: parts[0].gate.clone(),
        stopped,
        warnings_before_head: 0,
        head_errors: Vec::new(),
        canaries: 0,
        unloaded: Vec::new(),
    };
    for (report, partial) in partials.iter().zip(&parts) {
        if partial.stopped == stopped && report.gate.status == GateStatus::Error {
            union(&mut errors, &report.gate.reasons);
        }
        let split = partial.warnings_before_head.min(report.warnings.len());
        union(&mut early, &report.warnings[..split]);
        union(&mut late, &report.warnings[split..]);
        summary.runners.extend(partial.runners.iter().cloned());
        summary.touches_source |= partial.touches_source;
        summary
            .head_errors
            .extend(partial.head_errors.iter().cloned());
        summary.canaries += partial.canaries;
        summary.unloaded.extend(partial.unloaded.iter().cloned());
        union(&mut combined.not_analyzed, &report.not_analyzed);
        union(&mut combined.findings, &report.findings);
        union(&mut combined.crap, &report.crap);
        combined.tests.extend(report.tests.iter().cloned());
        combined.mutants.extend(report.mutants.iter().cloned());
        combined.timing = add(&combined.timing, &report.timing);
    }
    early.sort();
    late.sort();
    summary.warnings_before_head = early.len();
    combined.warnings = early;
    union(&mut combined.warnings, &late);
    combined.not_analyzed.sort();
    combined.findings.sort_by(|a, b| a.file.cmp(&b.file));
    combined.crap.sort_by(|a, b| a.file.cmp(&b.file));
    combined.tests.sort_by(|a, b| a.file.cmp(&b.file));
    combined.mutants = budget_order(combined.mutants, |m| (m.file.clone(), m.line));
    summary.head_errors.sort();
    summary.unloaded.sort();
    errors.sort();
    combined.gate = if errors.is_empty() {
        let mut gate = Gate::pass();
        gate.reasons = vec![
            "a partial report: titer merge combines it with the other runners' reports and decides the gate"
                .to_string(),
        ];
        gate
    } else {
        Gate {
            status: GateStatus::Error,
            exit_code: exit::ERROR,
            reasons: errors,
        }
    };
    combined.partial = Some(summary);
    Ok(combined)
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
