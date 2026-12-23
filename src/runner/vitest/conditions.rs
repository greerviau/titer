//! Which selected tests `it.skipIf`, `it.runIf`, and the `skip` and `todo` options skip. vitest
//! runs a test that is selected by line whatever its condition says, so titer asks vitest
//! before the run and leaves them out.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use super::{cache_flags, split_selector, test_id, unique};
use crate::lang::Lang;
use crate::lang::ts::conditional_test_lines;
use crate::runner::{RunRequest, Runner, Status, TestOutcome};

/// Reports the mode of each test in a file, and cancels the run before any test starts.
const REPORTER: &str = include_str!("conditions.mjs");

/// What [`REPORTER`] writes.
#[derive(Default, Deserialize)]
struct Modes {
    /// The vitest projects that include the file.
    projects: BTreeSet<String>,
    /// The projects that loaded it before the run was cancelled.
    collected: BTreeSet<String>,
    /// The repo's command or vitest config already filters tests by name.
    filtered: bool,
    tests: Vec<CollectedTest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CollectedTest {
    line: Option<u32>,
    suite: Vec<String>,
    name: String,
    full_name: String,
    skipped: bool,
}

/// What the conditions of the selected tests leave out of a run.
#[derive(Default)]
pub(super) struct Skipped {
    /// Selectors that the run leaves out.
    pub selectors: HashSet<String>,
    /// The outcomes of the tests at those selectors.
    pub outcomes: Vec<TestOutcome>,
    /// The names of the cases that are skipped beside others at the same line.
    cases: BTreeSet<String>,
}

impl Skipped {
    pub fn among(
        runner: &Runner,
        req: &RunRequest,
        selectors: &[String],
    ) -> anyhow::Result<Skipped> {
        let mut lines: BTreeMap<String, HashSet<u32>> = BTreeMap::new();
        for (file, line) in selectors.iter().filter_map(|s| split_selector(s)) {
            lines.entry(file).or_default().insert(line);
        }
        let mut skipped = Skipped::default();
        let started = Instant::now();
        for (file, mut lines) in lines {
            let source = std::fs::read_to_string(runner.cwd_in(req.worktree).join(&file));
            let (Some(lang), Ok(source)) = (Lang::of(&file), source) else {
                continue;
            };
            let conditional = conditional_test_lines(lang, &source);
            lines.retain(|line| conditional.contains(line));
            if lines.is_empty() {
                continue;
            }
            let modes = modes(runner, req, &file, started)?;
            let all_known = modes.collected.is_superset(&modes.projects);
            for line in lines {
                let cases: Vec<_> = modes
                    .tests
                    .iter()
                    .filter(|t| t.line == Some(line))
                    .collect();
                let some_skipped = cases.iter().any(|t| t.skipped);
                if all_known && !some_skipped {
                    continue;
                }
                // The filter that leaves out single cases would replace the repo's own.
                if all_known && !modes.filtered && !cases.iter().all(|t| t.skipped) {
                    let names = cases.iter().filter(|t| t.skipped);
                    skipped.cases.extend(names.map(|t| t.full_name.clone()));
                } else if !cases.is_empty() {
                    skipped.selectors.insert(test_id(&file, line));
                    skipped
                        .outcomes
                        .extend(cases.iter().map(|t| outcome(t, &file)));
                }
            }
        }
        Ok(skipped)
    }

    /// The argument that keeps skipped cases from running beside others at the same line.
    pub fn name_filter(&self) -> Option<String> {
        let names: Vec<String> = self.cases.iter().map(|name| regex::escape(name)).collect();
        (!names.is_empty()).then(|| format!("--testNamePattern=^(?!(?:{})$)", names.join("|")))
    }
}

/// The modes of the tests in `file`. Empty when vitest cannot load it, and the run then
/// reports why.
fn modes(runner: &Runner, req: &RunRequest, file: &str, started: Instant) -> anyhow::Result<Modes> {
    let mut modes = collect(runner, req, file, None, started.elapsed())?;
    // Cancelling the run can come before vitest loads the file for its other projects.
    for project in modes.projects.clone() {
        if !modes.collected.contains(&project) {
            let more = collect(runner, req, file, Some(&project), started.elapsed())?;
            modes.collected.extend(more.collected);
            modes.filtered |= more.filtered;
            modes.tests.extend(more.tests);
        }
    }
    Ok(modes)
}

fn collect(
    runner: &Runner,
    req: &RunRequest,
    file: &str,
    project: Option<&str>,
    spent: Duration,
) -> anyhow::Result<Modes> {
    std::fs::create_dir_all(req.scratch)?;
    let modes = req.scratch.join(format!("vitest-modes-{}.json", unique()));
    let reporter = modes.with_extension("mjs");
    let path = Value::from(runner.cwd_in(req.worktree).join(file).display().to_string());
    let output = Value::from(modes.display().to_string());
    let only = Value::from(project);
    let constants = format!("const FILE = {path}, MODES = {output}, PROJECT = {only};");
    std::fs::write(&reporter, format!("{constants}\n{REPORTER}"))?;
    let mut args = vec![
        format!("--reporter={}", reporter.display()),
        "--includeTaskLocation".to_string(),
        "--passWithNoTests".to_string(),
        "--coverage.enabled=false".to_string(),
    ];
    args.extend(cache_flags(runner, req.worktree));
    args.push(file.to_string());
    let out = runner.exec(runner.command(req.worktree, &args), req, spent);
    let report = std::fs::read_to_string(&modes).unwrap_or_default();
    let _ = std::fs::remove_file(&reporter);
    let _ = std::fs::remove_file(&modes);
    out?;
    Ok(serde_json::from_str(&report).unwrap_or_default())
}

fn outcome(test: &CollectedTest, file: &str) -> TestOutcome {
    TestOutcome {
        id: None,
        file: format!("./{file}"),
        suite: test.suite.clone(),
        name: test.name.clone(),
        line: test.line,
        status: Status::Skipped,
    }
}
