//! Human-facing renderings of a report for CI: a Markdown summary for a job summary or a pull
//! request comment, and GitHub workflow commands that annotate lines in the diff.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::Context as _;

use crate::report::{
    Finding, FindingKind, GateStatus, HeadStatus, Mutant, MutantOutcome, Report, TestResult, Tier,
    Verdict,
};

/// The marker that identifies titer's pull request comment, so the Action updates one comment.
pub const COMMENT_MARKER: &str = "<!-- titer-report -->";

/// Items listed before the rest move into a collapsed section.
const SHOWN: usize = 10;

/// The longest note or gate error line the top of the summary shows.
const NOTE_CHARS: usize = 500;

/// The longest base failure the changed tests table shows.
const FAILURE_CHARS: usize = 200;

/// Follows "this code" for a survivor whose mutated code is unchanged from base.
const UNCHANGED: &str =
    "is also in the base lines the change replaces, so it may predate the change";

/// The files `check` writes besides its report.
#[derive(Debug, Clone, Default)]
pub struct Outputs {
    /// The Markdown summary.
    pub markdown: Option<PathBuf>,
    /// Passed to [`markdown`].
    pub link_base: Option<String>,
    /// Passed to [`markdown`].
    pub commit: Option<String>,
    /// The GitHub workflow commands from [`annotations`].
    pub annotations: Option<PathBuf>,
}

impl Outputs {
    pub fn write(&self, report: &Report) -> anyhow::Result<()> {
        if let Some(path) = &self.markdown {
            let text = markdown(report, self.link_base.as_deref(), self.commit.as_deref());
            std::fs::write(path, text)
                .with_context(|| format!("cannot write {}", path.display()))?;
        }
        if let Some(path) = &self.annotations {
            std::fs::write(path, annotations(report))
                .with_context(|| format!("cannot write {}", path.display()))?;
        }
        Ok(())
    }
}

/// A Markdown summary. With `link_base`, such as
/// `https://github.com/owner/repo/blob/<sha>`, file locations link to that commit. With
/// `commit`, the heading names the commit checked, and a hidden marker records it so the
/// Action can tell one commit's comment from another's.
pub fn markdown(report: &Report, link_base: Option<&str>, commit: Option<&str>) -> String {
    let link = |file: &str, line: u32| location(file, line, link_base);
    let mut out = String::new();
    let _ = writeln!(out, "{COMMENT_MARKER}");
    // A SHA-1 or SHA-256 object name, so a bad value cannot fill the top of the summary.
    let commit = commit
        .filter(|c| (1..=64).contains(&c.len()) && c.chars().all(|ch| ch.is_ascii_hexdigit()));
    if let Some(sha) = commit {
        let _ = writeln!(out, "<!-- titer-commit: {sha} -->");
    }
    let (title, sentence) = headline(report);
    match commit {
        Some(sha) => {
            let short = &sha[..sha.len().min(7)];
            let _ = writeln!(out, "### titer: {title} for `{short}`\n\n{sentence}\n");
        }
        None => {
            let _ = writeln!(out, "### titer: {title}\n\n{sentence}\n");
        }
    }

    // Everything above the footer has a bounded size, and the lists, tables, and error
    // details below it do not, so a comment cut to fit still has the notes and the footer.
    let errors = report.gate.status == GateStatus::Error;
    if errors {
        for reason in report.gate.reasons.iter().take(SHOWN) {
            let _ = writeln!(out, "> {}", first_line(reason));
        }
        if report.gate.reasons.len() > SHOWN {
            let more = report.gate.reasons.len() - SHOWN;
            let _ = writeln!(out, "> {more} more errors are listed below.");
        }
        out.push('\n');
    }
    for line in tally(report) {
        let _ = writeln!(out, "- {line}");
    }
    for w in report.warnings.iter().take(SHOWN) {
        let _ = writeln!(out, "\n> Note: {}", first_line(w));
    }
    let base = report
        .base_sha
        .as_deref()
        .map(|s| &s[..s.len().min(7)])
        .unwrap_or("?");
    let _ = writeln!(
        out,
        "\n<sub>titer {} against `{base}` in {:.0} s. A test that fails on base detects a difference from base, not necessarily the intended one. A caught mutant is an edit to a changed line that makes a changed test fail.</sub>",
        report.titer_version,
        report.timing.total_ms as f64 / 1000.0
    );
    // Notes past the first ten, and notes cut short above, in full.
    let more: Vec<&String> = report
        .warnings
        .iter()
        .enumerate()
        .filter(|(i, w)| *i >= SHOWN || is_cut(w))
        .map(|(_, w)| w)
        .collect();
    if !more.is_empty() {
        let _ = writeln!(
            out,
            "\n<details><summary>More notes ({})</summary>",
            more.len()
        );
        for w in more {
            let _ = writeln!(out, "\n> Note: {}", one_line(w));
        }
        out.push_str("\n</details>\n");
    }
    if errors {
        for (i, reason) in report.gate.reasons.iter().enumerate() {
            let rest = reason.split_once('\n').map(|(_, rest)| rest);
            if i < SHOWN && rest.is_none() && !is_cut(reason) {
                continue;
            }
            let _ = writeln!(out, "\n{}", one_line(reason));
            if let Some(rest) = rest {
                let _ = writeln!(out, "\n{}", code_block(rest));
            }
        }
    }

    let red: Vec<_> = report
        .tests
        .iter()
        .filter(|t| t.head == HeadStatus::Red)
        .collect();
    if !red.is_empty() {
        let _ = writeln!(
            out,
            "\n**Fails on head.** Fix these tests first; nothing else ran.\n"
        );
        for t in red {
            let detail = t.message.as_deref().map(one_line).unwrap_or_default();
            let _ = writeln!(
                out,
                "- {} {} {}",
                link(&t.file, t.line),
                escape(&t.name),
                escape(&detail)
            );
        }
    }

    let survivors: Vec<&Mutant> = report
        .mutants
        .iter()
        .filter(|m| m.outcome == MutantOutcome::Survived)
        .collect();
    let unexecuted: Vec<&Mutant> = report
        .mutants
        .iter()
        .filter(|m| m.outcome == MutantOutcome::NotExecuted)
        .collect();
    if !survivors.is_empty() {
        let _ = writeln!(
            out,
            "\n**Survivors.** These edits to changed lines pass every changed test. Each may be a missing test, or noise such as an equivalent edit or code the change only moved.\n"
        );
        list(&mut out, &survivors, |m| {
            let note = if m.unchanged_from_base {
                format!(" (this code {UNCHANGED})")
            } else {
                String::new()
            };
            format!(
                "{}: {} to {}{note}",
                link(&m.file, m.line),
                code(&m.original),
                code(&m.replacement)
            )
        });
    }
    if !unexecuted.is_empty() {
        let lines: Vec<(&str, u32)> = unexecuted
            .iter()
            .map(|m| (m.file.as_str(), m.line))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let _ = writeln!(
            out,
            "\n**Not executed.** No passing changed test runs these changed lines.\n"
        );
        list(&mut out, &lines, |(file, line)| link(file, *line));
    }
    if !report.findings.is_empty() {
        let _ = writeln!(
            out,
            "\n**Weakened tests.** Explain each one in the PR, or revert it.\n"
        );
        let findings: Vec<&Finding> = report.findings.iter().collect();
        list(&mut out, &findings, |f| {
            let test = f
                .test
                .as_deref()
                .map(|t| format!(" {}", code(t)))
                .unwrap_or_default();
            // A deleted test's line is in base, so it gets no link to head.
            let place = if f.kind == FindingKind::TestDeleted {
                format!("{} (in base)", escape(&format!("{}:{}", f.file, f.line)))
            } else {
                link(&f.file, f.line)
            };
            format!(
                "{place} {}{test}: {}",
                kind_name(f.kind),
                escape(&f.message)
            )
        });
    }

    if !report.tests.is_empty() {
        let _ = writeln!(
            out,
            "\n<details><summary>Changed tests ({})</summary>\n",
            report.tests.len()
        );
        let _ = writeln!(
            out,
            "| Result on base | Test | Where | Failure on base |\n|---|---|---|---|"
        );
        // Unproven tests first: a cut drops the proven rows, which need the least attention.
        let mut tests: Vec<&TestResult> = report.tests.iter().collect();
        tests.sort_by_key(|t| t.verdict.is_some_and(Verdict::is_proof));
        for t in &tests {
            let verdict = match (t.head, t.verdict) {
                (HeadStatus::Red, _) => "fails on head".to_string(),
                (_, Some(v)) => verdict_name(v).to_string(),
                (_, None) => "-".to_string(),
            };
            let failure = match (t.head, &t.message) {
                (HeadStatus::Green, Some(m)) => cell(&code_span(&brief(m, FAILURE_CHARS))),
                _ => "-".to_string(),
            };
            let _ = writeln!(
                out,
                "| {verdict} | {} | {} | {failure} |",
                escape(&t.name),
                link(&t.file, t.line)
            );
        }
        let cut: Vec<_> = tests
            .iter()
            .filter(|t| t.head == HeadStatus::Green)
            .filter_map(|t| t.message.as_deref().map(|m| (t, m)))
            .filter(|(_, m)| one_row(m).chars().count() > FAILURE_CHARS)
            .collect();
        if !cut.is_empty() {
            out.push_str("\n<details><summary>Full base failures</summary>\n\n");
            for (t, m) in cut {
                let _ = writeln!(out, "{}:\n\n{}\n", escape(&t.name), code_block(m));
            }
            out.push_str("</details>\n");
        }
        out.push_str("\n</details>\n");
    }
    if !report.mutants.is_empty() {
        let _ = writeln!(
            out,
            "\n<details><summary>All mutants ({})</summary>\n",
            report.mutants.len()
        );
        let _ = writeln!(out, "| Outcome | Where | Edit |\n|---|---|---|");
        // A row for each mutant the budget left out says nothing a count per file does not.
        let mut not_run: BTreeMap<&str, usize> = BTreeMap::new();
        for m in &report.mutants {
            if m.outcome == MutantOutcome::NotRun {
                *not_run.entry(&m.file).or_default() += 1;
                continue;
            }
            let _ = writeln!(
                out,
                "| {} | {} | {} to {} |",
                outcome_name(m.outcome),
                link(&m.file, m.line),
                cell(&code(&m.original)),
                cell(&code(&m.replacement))
            );
        }
        for (file, n) in not_run {
            let _ = writeln!(
                out,
                "| {} | {} | {n} mutant{} |",
                outcome_name(MutantOutcome::NotRun),
                file_link(file, link_base),
                plural(n)
            );
        }
        out.push_str("\n</details>\n");
    }
    let flagged: Vec<_> = report.crap.iter().filter(|c| c.flagged).collect();
    if !flagged.is_empty() {
        let _ = writeln!(
            out,
            "\n<details><summary>Complex, poorly covered functions ({})</summary>\n",
            flagged.len()
        );
        let _ = writeln!(out, "| CRAP | Function | Where |\n|---|---|---|");
        for c in flagged {
            let _ = writeln!(
                out,
                "| {:.1} | {} | {} |",
                c.score.unwrap_or_default(),
                cell(&code(&c.function)),
                link(&c.file, c.line)
            );
        }
        out.push_str("\n</details>\n");
    }
    out
}

fn headline(report: &Report) -> (&'static str, String) {
    let proven = report
        .tests
        .iter()
        .filter(|t| t.verdict.is_some_and(Verdict::is_proof))
        .count();
    let killed = detected(report);
    let reasons = |skip_unproven: bool| -> Vec<String> {
        report
            .gate
            .reasons
            .iter()
            .filter(|r| !(skip_unproven && r.starts_with("unproven")))
            .map(|r| one_line(r))
            .collect()
    };
    match report.gate.status {
        GateStatus::Error => (
            "could not run",
            "titer could not finish the check.".to_string(),
        ),
        GateStatus::Fail
            if report
                .gate
                .reasons
                .iter()
                .any(|r| r.starts_with("unproven")) =>
        {
            let mut sentence = format!(
                "{}. The tests may not cover this change.",
                no_evidence(report)
            );
            let others = reasons(true);
            if !others.is_empty() {
                sentence.push_str(&format!(" The gate also failed on: {}.", others.join("; ")));
            }
            ("failed", sentence)
        }
        GateStatus::Fail => (
            "failed",
            format!("The gate failed on: {}.", reasons(false).join("; ")),
        ),
        GateStatus::Pass if proven > 0 => (
            "passed",
            format!(
                "{proven} changed test{} fail{} on base and pass{} on head. Check under Changed tests that each base failure is the behavior the change targets.",
                plural(proven),
                if proven == 1 { "s" } else { "" },
                if proven == 1 { "es" } else { "" }
            ),
        ),
        GateStatus::Pass if killed > 0 => {
            let caught = format!(
                "the tests titer ran catch {killed} edit{} to the changed lines.",
                plural(killed)
            );
            let sentence = if report.tiers.contains(&Tier::Prove) {
                format!("No changed test fails on base, but {caught}")
            } else {
                capitalized(&caught)
            };
            ("passed", sentence)
        }
        GateStatus::Pass
            if !report.tiers.contains(&Tier::Prove) && !report.tiers.contains(&Tier::Mutate) =>
        {
            let tiers: Vec<&str> = Tier::ALL
                .iter()
                .filter(|t| report.tiers.contains(t))
                .map(|t| t.name())
                .collect();
            (
                "passed",
                format!(
                    "Only {} ran, so this check says nothing about whether the tests cover the change.",
                    tiers.join(" and ")
                ),
            )
        }
        GateStatus::Pass => (
            "passed",
            format!(
                "{}, so this check says nothing about whether the tests cover the change.",
                no_evidence(report)
            ),
        ),
    }
}

/// What the prove and mutate tiers that ran observed when neither found evidence, as the
/// start of a sentence.
fn no_evidence(report: &Report) -> String {
    let mut parts = Vec::new();
    if report.tiers.contains(&Tier::Prove) {
        parts.push("no changed test fails on base");
    }
    if !report.tiers.contains(&Tier::Mutate) {
        parts.push("the mutate tier did not run");
    } else if report.mutants.is_empty() {
        parts.push("titer made no mutants of the changed lines");
    } else {
        parts.push("no test titer ran catches an edit to the changed lines");
    }
    capitalized(&parts.join(", and "))
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn tally(report: &Report) -> Vec<String> {
    let mut out = Vec::new();
    let ran = |t| report.tiers.contains(&t);
    if ran(Tier::Prove) && !report.tests.is_empty() {
        let mut counts: BTreeMap<(u8, &str), usize> = BTreeMap::new();
        for t in &report.tests {
            *counts.entry(tally_bucket(t)).or_default() += 1;
        }
        let proof = counts.remove(&(0, "fail on base")).unwrap_or(0);
        let mut parts = vec![format!("{proof} of {} fail on base", report.tests.len())];
        parts.extend(counts.iter().map(|((_, label), n)| format!("{n} {label}")));
        out.push(format!("Changed tests: {}.", parts.join(", ")));
    }
    if ran(Tier::Mutate) && !report.mutants.is_empty() {
        let n = |o: MutantOutcome| report.mutants.iter().filter(|m| m.outcome == o).count();
        let mut parts = vec![format!(
            "{} of {} caught",
            detected(report),
            report.mutants.len()
        )];
        for (o, label) in [
            (MutantOutcome::Survived, "survived"),
            (MutantOutcome::NotExecuted, "on lines no test runs"),
            (MutantOutcome::CaughtByOther, "caught only by older tests"),
            (MutantOutcome::NotRun, "past the time budget"),
            (MutantOutcome::NoResult, "with no result"),
        ] {
            if n(o) > 0 {
                parts.push(format!("{} {label}", n(o)));
            }
        }
        out.push(format!("Mutants: {}.", parts.join(", ")));
    }
    if ran(Tier::Scan) && !report.findings.is_empty() {
        out.push(format!("Weakened tests: {}.", report.findings.len()));
    }
    out
}

/// Where a changed test counts on the "Changed tests" line, and the order of its label. The
/// match has no catch-all, so every test lands in one bucket and the counts add up.
fn tally_bucket(test: &TestResult) -> (u8, &'static str) {
    match (test.verdict, test.head) {
        (Some(Verdict::Assertion | Verdict::Exception), _) => (0, "fail on base"),
        (Some(Verdict::PassesOnBase), _) => (1, "pass on base"),
        (Some(Verdict::MissingSymbol), _) => (2, "need code only head has"),
        (Some(Verdict::Skipped), _) => (3, "skipped"),
        (Some(Verdict::NoResult), _) => (4, "did not run"),
        (Some(Verdict::Timeout), _) => (5, "timed out on base"),
        (None, HeadStatus::Red) => (6, "failed on head"),
        (None, HeadStatus::Green | HeadStatus::Skipped | HeadStatus::NoResult) => {
            (7, "without a verdict")
        }
    }
}

fn detected(report: &Report) -> usize {
    report
        .mutants
        .iter()
        .filter(|m| matches!(m.outcome, MutantOutcome::Killed | MutantOutcome::TimedOut))
        .count()
}

fn list<T>(out: &mut String, items: &[T], line: impl Fn(&T) -> String) {
    for item in items.iter().take(SHOWN) {
        let _ = writeln!(out, "- {}", line(item));
    }
    if items.len() > SHOWN {
        let _ = writeln!(
            out,
            "\n<details><summary>{} more</summary>\n",
            items.len() - SHOWN
        );
        for item in &items[SHOWN..] {
            let _ = writeln!(out, "- {}", line(item));
        }
        out.push_str("\n</details>\n");
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn verdict_name(v: Verdict) -> &'static str {
    match v {
        Verdict::Assertion => "fails (assertion)",
        Verdict::Exception => "fails (exception)",
        Verdict::MissingSymbol => "needs code only head has",
        Verdict::PassesOnBase => "passes",
        Verdict::Skipped => "skipped",
        Verdict::NoResult => "did not run",
        Verdict::Timeout => "timed out",
    }
}

fn outcome_name(o: MutantOutcome) -> &'static str {
    match o {
        MutantOutcome::Killed => "caught",
        MutantOutcome::TimedOut => "caught (timeout)",
        MutantOutcome::Survived => "survived",
        MutantOutcome::NotExecuted => "not executed",
        MutantOutcome::CaughtByOther => "caught by older tests",
        MutantOutcome::NoResult => "no result",
        MutantOutcome::NotRun => "not run",
    }
}

fn kind_name(kind: crate::report::FindingKind) -> &'static str {
    use crate::report::FindingKind::*;
    match kind {
        TestDeleted => "test deleted",
        AssertionRemoved => "assertion removed",
        SkipAdded => "skip added",
        MatcherLoosened => "matcher loosened",
        SnapshotChanged => "snapshot changed",
    }
}

/// The first line, as Markdown-safe text.
fn one_line(text: &str) -> String {
    escape(text.lines().next().unwrap_or_default().trim())
}

/// [`one_line`], cut to [`NOTE_CHARS`].
fn first_line(text: &str) -> String {
    escape(&brief(text.lines().next().unwrap_or_default(), NOTE_CHARS))
}

/// Whether [`first_line`] cuts this text's first line short.
fn is_cut(text: &str) -> bool {
    one_row(text.lines().next().unwrap_or_default())
        .chars()
        .count()
        > NOTE_CHARS
}

/// Text with Markdown's inline syntax and table pipes escaped, on one line.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '#' => {
                out.push('\\');
                out.push(c);
            }
            '\n' | '\r' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// The first line of source, at most 60 characters.
fn plain(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() > 60 {
        format!("{}...", line.chars().take(57).collect::<String>())
    } else {
        line.to_string()
    }
}

/// All of `text` on one line, at most `max` characters. Lines are trimmed and joined with a
/// space; spacing inside a line is kept, since it can be the difference a test reports.
fn brief(text: &str, max: usize) -> String {
    let line = one_row(text);
    if line.chars().count() > max {
        format!("{}...", line.chars().take(max - 3).collect::<String>())
    } else {
        line
    }
}

/// An inline code span that shows the source exactly: its fence is longer than any run of
/// backticks inside it.
fn code(text: &str) -> String {
    code_span(&plain(text))
}

fn one_row(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A fenced code block that shows `text` exactly.
fn code_block(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}\n{text}\n{fence}")
}

fn code_span(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

/// A Markdown fragment made safe for a table cell, where `|` ends the cell even in code.
fn cell(markdown: &str) -> String {
    markdown.replace('|', "\\|")
}

/// A location, linked to `link_base` when there is one. The label is escaped text and the
/// URL is percent-encoded, so spaces and other characters in paths survive.
fn location(file: &str, line: u32, link_base: Option<&str>) -> String {
    let label = escape(&format!("{file}:{line}"));
    match link_base {
        Some(base) => format!("[{label}]({}#L{line})", file_url(base, file)),
        None => label,
    }
}

fn file_link(file: &str, link_base: Option<&str>) -> String {
    match link_base {
        Some(base) => format!("[{}]({})", escape(file), file_url(base, file)),
        None => escape(file),
    }
}

fn file_url(base: &str, file: &str) -> String {
    let path: Vec<String> = file.split('/').map(percent_encode).collect();
    format!("{}/{}", base.trim_end_matches('/'), path.join("/"))
}

fn percent_encode(segment: &str) -> String {
    let mut out = String::new();
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// GitHub workflow commands that annotate the diff: errors for tests that fail on head,
/// warnings for survivors and weakened tests, notices for lines no test runs. GitHub shows at
/// most 10 of each level per step, so each level is capped at 10, most important first.
pub fn annotations(report: &Report) -> String {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut notices = Vec::new();
    for t in report.tests.iter().filter(|t| t.head == HeadStatus::Red) {
        let detail = t
            .message
            .as_deref()
            .map(|m| m.lines().next().unwrap_or_default())
            .unwrap_or("fails");
        errors.push(command(
            "error",
            &t.file,
            t.line,
            "titer: test fails on head",
            &format!("{} fails on head: {detail}", t.name),
        ));
    }
    for m in report
        .mutants
        .iter()
        .filter(|m| m.outcome == MutantOutcome::Survived)
    {
        warnings.push(command(
            "warning",
            &m.file,
            m.line,
            "titer: survivor",
            &format!(
                "Changing \"{}\" to \"{}\" here fails no changed test. Add a test if the behavior matters; leave it if the edit is equivalent.{}",
                plain(&m.original),
                plain(&m.replacement),
                if m.unchanged_from_base {
                    format!(" This code {UNCHANGED}.")
                } else {
                    String::new()
                }
            ),
        ));
    }
    // A deleted test's line is in base and cannot be annotated on the head diff.
    for f in report
        .findings
        .iter()
        .filter(|f| f.kind != FindingKind::TestDeleted)
    {
        warnings.push(command(
            "warning",
            &f.file,
            f.line,
            &format!("titer: {}", kind_name(f.kind)),
            &f.message,
        ));
    }
    let mut seen = Vec::new();
    for m in report
        .mutants
        .iter()
        .filter(|m| m.outcome == MutantOutcome::NotExecuted)
    {
        if seen.contains(&(&m.file, m.line)) {
            continue;
        }
        seen.push((&m.file, m.line));
        notices.push(command(
            "notice",
            &m.file,
            m.line,
            "titer: not executed",
            "No passing changed test runs this changed line.",
        ));
    }
    let mut out = String::new();
    for mut level in [errors, warnings, notices] {
        // Tests that share one inherited method share its findings' lines and messages.
        let mut seen = std::collections::HashSet::new();
        level.retain(|line| seen.insert(line.clone()));
        for line in level.into_iter().take(SHOWN) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

fn command(level: &str, file: &str, line: u32, title: &str, message: &str) -> String {
    let prop = |s: &str| {
        s.replace('%', "%25")
            .replace('\r', "%0D")
            .replace('\n', "%0A")
            .replace(':', "%3A")
            .replace(',', "%2C")
    };
    let data = message
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A");
    format!(
        "::{level} file={},line={line},title={}::{data}",
        prop(file),
        prop(title)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{MutantSource, Operator};

    fn report() -> Report {
        let mut r = Report::new();
        r.tiers = Tier::ALL.to_vec();
        r.base_sha = Some("0123456789abcdef".into());
        r.tests = vec![TestResult {
            id: "t".into(),
            runner: "api".into(),
            file: "tests/test_app.py".into(),
            line: 4,
            name: "test_high".into(),
            head: HeadStatus::Green,
            verdict: Some(Verdict::Assertion),
            exception_type: Some("AssertionError".into()),
            message: Some("3 != 5".into()),
        }];
        let mutant = |line, outcome| Mutant {
            id: "m".into(),
            runner: "api".into(),
            file: "app.py".into(),
            line,
            end_line: line,
            operator: Operator::SwapComparison,
            source: MutantSource::Generated,
            original: ">".into(),
            replacement: ">=".into(),
            outcome,
            killed_by: None,
            duration_ms: None,
            unchanged_from_base: false,
        };
        r.mutants = vec![
            mutant(9, MutantOutcome::NotExecuted),
            mutant(2, MutantOutcome::Killed),
            mutant(2, MutantOutcome::Survived),
            mutant(9, MutantOutcome::NotExecuted),
        ];
        r.findings = vec![Finding {
            kind: FindingKind::SkipAdded,
            file: "tests/test_app.py".into(),
            line: 10,
            test: Some("test_low".into()),
            message: "adds skip".into(),
        }];
        r
    }

    #[test]
    fn markdown_leads_with_the_verdict_and_links_locations() {
        let text = markdown(&report(), Some("https://github.com/o/r/blob/abc"), None);
        assert!(text.starts_with(COMMENT_MARKER), "{text}");
        assert!(text.contains("### titer: passed\n\n1 changed test fails on base and passes on head. Check under Changed tests that each base failure is the behavior the change targets."), "{text}");
        assert!(
            text.contains("- Changed tests: 1 of 1 fail on base."),
            "{text}"
        );
        assert!(
            text.contains("- Mutants: 1 of 4 caught, 1 survived, 2 on lines no test runs."),
            "{text}"
        );
        assert!(
            text.contains("- [app.py:2](https://github.com/o/r/blob/abc/app.py#L2): `>` to `>=`"),
            "{text}"
        );
        assert_eq!(text.matches("- [app.py:9]").count(), 1, "{text}");
        assert!(text.contains("skip added `test_low`: adds skip"), "{text}");
        assert!(text.contains("against `0123456`"), "{text}");
    }

    #[test]
    fn notes_and_the_footer_come_before_anything_a_comment_cut_can_drop() {
        let mut r = report();
        r.warnings = vec!["the base run timed out".into()];
        let text = markdown(&r, None, None);
        let at = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("no {needle:?} in {text}"))
        };
        let footer = at("<sub>titer ");
        assert!(at("> Note: the base run timed out") < footer, "{text}");
        for later in [
            "**Survivors.**",
            "**Not executed.**",
            "**Weakened tests.**",
            "<details><summary>Changed tests",
            "<details><summary>All mutants",
        ] {
            assert!(footer < at(later), "{later:?} before the footer in {text}");
        }
    }

    #[test]
    fn a_long_gate_error_and_many_notes_leave_the_footer_near_the_top() {
        let mut r = report();
        r.gate.status = GateStatus::Error;
        r.gate.reasons = (0..900).map(|i| format!("error {i}")).collect();
        r.gate.reasons[0] = format!("the runner failed\n{}", "traceback line\n".repeat(5000));
        let long_error = format!("canary {}", "y".repeat(5000));
        r.gate.reasons[1] = long_error.clone();
        r.warnings = (0..25).map(|i| format!("note {i}")).collect();
        let long_note = format!("long {}", "x".repeat(5000));
        r.warnings[0] = long_note.clone();
        let text = markdown(&r, None, None);
        let at = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("no {needle:?} in {text}"))
        };
        let footer = at("<sub>titer ");
        assert!(footer < 10_000, "footer at {footer}");
        assert!(at("> the runner failed") < footer, "{text}");
        assert!(footer < at("traceback line"), "{text}");
        assert!(at("> error 9\n") < footer, "{text}");
        assert!(at("> 890 more errors are listed below.") < footer, "{text}");
        assert!(footer < at("\nerror 899\n"), "{text}");
        assert!(at("> Note: note 9") < footer, "{text}");
        assert!(
            footer < at("<details><summary>More notes (16)</summary>"),
            "{text}"
        );
        assert!(footer < at("> Note: note 24"), "{text}");
        // A line cut at the top is whole below the footer.
        assert!(at("> Note: long xxx") < footer, "{text}");
        assert!(footer < at(&format!("> Note: {long_note}\n")), "{text}");
        assert!(at("> canary yyy") < footer, "{text}");
        assert!(footer < at(&format!("\n{long_error}\n")), "{text}");
    }

    #[test]
    fn a_commit_that_is_not_a_sha_is_left_out() {
        let text = markdown(&report(), None, Some(&"0".repeat(60_000)));
        assert!(!text.contains("titer-commit"), "{text}");
        assert!(text.contains("### titer: passed\n"), "{text}");
    }

    #[test]
    fn the_headline_names_each_tier_that_ran_once() {
        let mut r = report();
        r.tests.clear();
        r.mutants.clear();
        r.tiers = vec![Tier::Scan; 7000];
        let text = markdown(&r, None, None);
        assert!(
            text.contains("Only scan ran, so this check says nothing"),
            "{text}"
        );
    }

    #[test]
    fn mutants_past_the_budget_are_one_row_per_file() {
        let mut r = report();
        let mutant = r.mutants[0].clone();
        let not_run = |file: &str, line| Mutant {
            file: file.into(),
            line,
            outcome: MutantOutcome::NotRun,
            ..mutant.clone()
        };
        r.mutants.extend([
            not_run("app.py", 3),
            not_run("lib.py", 1),
            not_run("app.py", 7),
        ]);
        let text = markdown(&r, Some("https://github.com/o/r/blob/abc"), None);
        assert!(
            text.contains("<details><summary>All mutants (7)</summary>"),
            "{text}"
        );
        assert!(
            text.contains(
                "| not run | [app.py](https://github.com/o/r/blob/abc/app.py) | 2 mutants |"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "| not run | [lib.py](https://github.com/o/r/blob/abc/lib.py) | 1 mutant |"
            ),
            "{text}"
        );
        assert_eq!(text.matches("| not run |").count(), 2, "{text}");
    }

    #[test]
    fn unproven_tests_come_before_proven_ones() {
        let mut r = report();
        let first = r.tests[0].clone();
        r.tests.push(TestResult {
            name: "test_guard".into(),
            verdict: Some(Verdict::PassesOnBase),
            message: None,
            ..first
        });
        let text = markdown(&r, None, None);
        let at = |needle: &str| text.find(needle).unwrap();
        assert!(
            at("| passes | test\\_guard |") < at("| fails (assertion) | test\\_high |"),
            "{text}"
        );
    }

    #[test]
    fn the_changed_test_counts_add_up_with_timeouts_and_head_failures() {
        let mut r = report();
        let first = r.tests[0].clone();
        let test = |head, verdict| TestResult {
            head,
            verdict,
            ..first.clone()
        };
        r.tests.extend([
            test(HeadStatus::Green, Some(Verdict::Timeout)),
            test(HeadStatus::Green, Some(Verdict::Timeout)),
            test(HeadStatus::Red, None),
        ]);
        let text = markdown(&r, None, None);
        assert!(
            text.contains(
                "- Changed tests: 1 of 4 fail on base, 2 timed out on base, 1 failed on head."
            ),
            "{text}"
        );
    }

    #[test]
    fn annotations_mark_survivors_findings_and_unexecuted_lines() {
        let text = annotations(&report());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(
            lines[0].starts_with(
                "::warning file=app.py,line=2,title=titer%3A survivor::Changing \">\" to \">=\" here"
            ),
            "{text}"
        );
        assert!(
            lines[1].starts_with(
                "::warning file=tests/test_app.py,line=10,title=titer%3A skip added::adds skip"
            ),
            "{text}"
        );
        assert!(
            lines[2].starts_with("::notice file=app.py,line=9,"),
            "{text}"
        );
    }

    #[test]
    fn identical_annotations_appear_once() {
        let mut r = report();
        // Two classes that inherit one test method get the same finding twice.
        let finding = r.findings[0].clone();
        r.findings.push(finding);
        assert_eq!(annotations(&r), annotations(&report()));
    }

    #[test]
    fn an_unproven_change_says_so_plainly() {
        let mut r = report();
        r.tests[0].verdict = Some(Verdict::PassesOnBase);
        r.gate = crate::report::Gate::fail(vec!["unproven change: ...".into()]);
        let text = markdown(&r, None, None);
        assert!(
            text.contains("### titer: failed\n\nNo changed test fails on base"),
            "{text}"
        );
        assert!(text.contains("app.py:2"), "{text}");
    }

    #[test]
    fn the_heading_and_a_hidden_marker_name_the_commit() {
        let text = markdown(&report(), None, Some("4b986aa0123456789"));
        assert!(text.starts_with("<!-- titer-report -->\n<!-- titer-commit: 4b986aa0123456789 -->\n### titer: passed for `4b986aa`\n"), "{text}");
        let unsafe_commit = markdown(&report(), None, Some("--> <b>"));
        assert!(
            !unsafe_commit.contains("titer-commit") && !unsafe_commit.contains("<b>"),
            "{unsafe_commit}"
        );
    }

    #[test]
    fn odd_paths_and_source_render_exactly() {
        let mut r = report();
        r.mutants[2].file = "sub dir/a|b`.ts".into();
        r.mutants[2].original = "a || `x`".into();
        let text = markdown(&r, Some("https://h/blob/s"), None);
        assert!(
            text.contains("- [sub dir/a\\|b\\`.ts:2](https://h/blob/s/sub%20dir/a%7Cb%60.ts#L2): `` a || `x` `` to `>=`"),
            "{text}"
        );
        assert!(text.contains("| survived | [sub dir/a\\|b\\`.ts:2](https://h/blob/s/sub%20dir/a%7Cb%60.ts#L2) | `` a \\|\\| `x` `` to `>=` |"), "{text}");
    }

    #[test]
    fn deleted_tests_point_at_base_and_get_no_annotation() {
        let mut r = report();
        r.findings[0].kind = FindingKind::TestDeleted;
        let text = markdown(&r, Some("https://h/blob/s"), None);
        assert!(
            text.contains("- tests/test\\_app.py:10 (in base) test deleted"),
            "{text}"
        );
        assert!(!annotations(&r).contains("test deleted"));
    }

    #[test]
    fn verdicts_name_every_gate_failure_and_partial_runs() {
        let mut r = report();
        r.gate = crate::report::Gate::fail(vec![
            "unproven change: x".into(),
            "1 scan finding(s) (gate.fail_on_scan)".into(),
        ]);
        assert!(
            markdown(&r, None, None)
                .contains("The gate also failed on: 1 scan finding(s) (gate.fail\\_on\\_scan).")
        );
        let mut scan_only = Report::new();
        scan_only.tiers = vec![Tier::Scan];
        assert!(markdown(&scan_only, None, None).contains(
            "Only scan ran, so this check says nothing about whether the tests cover the change."
        ));
    }

    #[test]
    fn the_changed_tests_table_shows_each_base_failure() {
        let mut r = report();
        r.tests[0].message =
            Some("expect(element).toHaveAttribute(\"lang\", \"ja\")\nExpected:\n  lang=\"ja\"\nReceived:\n  lang=\"es\"".into());
        let mut guard = r.tests[0].clone();
        guard.name = "test_guard".into();
        guard.verdict = Some(Verdict::PassesOnBase);
        guard.message = None;
        r.tests.push(guard);
        let text = markdown(&r, None, None);
        assert!(
            text.contains("| Result on base | Test | Where | Failure on base |"),
            "{text}"
        );
        assert!(
            text.contains("| fails (assertion) | test\\_high | tests/test\\_app.py:4 | `expect(element).toHaveAttribute(\"lang\", \"ja\") Expected: lang=\"ja\" Received: lang=\"es\"` |"),
            "{text}"
        );
        assert!(
            text.contains("| passes | test\\_guard | tests/test\\_app.py:4 | - |"),
            "{text}"
        );
    }

    #[test]
    fn long_base_failures_are_cut_short() {
        let mut r = report();
        r.tests[0].message = Some("x".repeat(500));
        let text = markdown(&r, None, None);
        let row = text.lines().find(|l| l.contains("test\\_high")).unwrap();
        assert!(row.contains(&format!("`{}...`", "x".repeat(197))), "{row}");
    }

    #[test]
    fn survivors_on_code_that_is_also_in_base_say_so() {
        let mut r = report();
        r.mutants[2].unchanged_from_base = true;
        let text = markdown(&r, None, None);
        assert!(
            text.contains("- app.py:2: `>` to `>=` (this code is also in the base lines the change replaces, so it may predate the change)"),
            "{text}"
        );
        assert!(
            annotations(&r).contains("This code is also in the base lines the change replaces, so it may predate the change."),
            "{}",
            annotations(&r)
        );
        r.mutants[2].unchanged_from_base = false;
        assert!(!markdown(&r, None, None).contains("may predate"));
    }

    #[test]
    fn a_pass_from_mutants_alone_says_what_it_rests_on() {
        let mut r = report();
        r.tests[0].verdict = Some(Verdict::PassesOnBase);
        let text = markdown(&r, None, None);
        assert!(
            text.contains("### titer: passed\n\nNo changed test fails on base, but the tests titer ran catch 1 edit to the changed lines."),
            "{text}"
        );
    }

    #[test]
    fn headlines_claim_only_what_the_tiers_that_ran_observed() {
        let mut r = report();
        r.tests[0].verdict = Some(Verdict::PassesOnBase);
        r.gate = crate::report::Gate::fail(vec!["unproven change: x".into()]);
        r.tiers = vec![Tier::Prove];
        r.mutants.clear();
        assert!(
            markdown(&r, None, None).contains("### titer: failed\n\nNo changed test fails on base, and the mutate tier did not run. The tests may not cover this change."),
            "{}",
            markdown(&r, None, None)
        );
        r.tiers = vec![Tier::Mutate];
        r.mutants = report().mutants;
        r.mutants.retain(|m| m.outcome != MutantOutcome::Killed);
        assert!(
            markdown(&r, None, None).contains("### titer: failed\n\nNo test titer ran catches an edit to the changed lines. The tests may not cover this change."),
            "{}",
            markdown(&r, None, None)
        );
        r.gate = crate::report::Gate::pass();
        r.tiers = vec![Tier::Prove, Tier::Mutate];
        r.mutants.clear();
        assert!(
            markdown(&r, None, None).contains("### titer: passed\n\nNo changed test fails on base, and titer made no mutants of the changed lines, so this check says nothing about whether the tests cover the change."),
            "{}",
            markdown(&r, None, None)
        );
        r.tiers = vec![Tier::Mutate];
        r.mutants = report().mutants;
        assert!(
            markdown(&r, None, None).contains(
                "### titer: passed\n\nThe tests titer ran catch 1 edit to the changed lines."
            ),
            "{}",
            markdown(&r, None, None)
        );
    }

    #[test]
    fn base_failures_keep_their_spacing_and_long_ones_appear_in_full() {
        let mut r = report();
        r.tests[0].message = Some("ValueError: expected a b, got a  b\n    more".into());
        let text = markdown(&r, None, None);
        assert!(
            text.contains("| `ValueError: expected a b, got a  b more` |"),
            "{text}"
        );
        assert!(!text.contains("Full base failures"), "{text}");

        let long = format!("{} wrong currency", "x".repeat(300));
        r.tests[0].message = Some(long.clone());
        let text = markdown(&r, None, None);
        assert!(
            text.contains(&format!("<details><summary>Full base failures</summary>\n\ntest\\_high:\n\n```\n{long}\n```\n")),
            "{text}"
        );
    }
}
