//! Runner adapters: select tests, run them through the repo's own command, and parse results.

pub mod cargo;
pub mod pytest;
pub mod unittest;
pub mod vitest;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::config::{RunnerConfig, RunnerKind};
use crate::deadline::{Deadline, Limit};
use crate::process::{self, RunOutput};

/// One selectable test, found by test detection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TestCase {
    /// The runner's name from `titer.toml`.
    pub runner: String,
    /// Repo-relative path.
    pub file: String,
    /// 1-based line where the test starts.
    pub line: u32,
    pub end_line: u32,
    /// Enclosing classes or `describe` titles, outermost first.
    pub suite: Vec<String>,
    pub name: String,
    /// The runner-native selector: a pytest node id, a unittest dotted id, `file:line`, or
    /// `file::path::to::test` for cargo.
    pub id: String,
    /// Statically marked skipped, such as `it.skip`. vitest runs such a test when it is
    /// selected by line, so its result is skipped whatever the runner reports.
    pub skip: bool,
}

impl TestCase {
    /// The test name with its suite, joined by " > ".
    pub fn display_name(&self) -> String {
        let mut parts = self.suite.clone();
        parts.push(self.name.clone());
        parts.join(" > ")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The test's own assertion failed.
    Assertion,
    /// Any other exception.
    Exception,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: FailureKind,
    /// The exception class, such as `KeyError` or `TypeError`, when the runner reports it.
    pub exception_type: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Passed,
    Failed(Failure),
    Skipped,
}

/// One executed or skipped test as the runner reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestOutcome {
    /// The runner-native id, when the runner reports one that matches [`TestCase::id`].
    pub id: Option<String>,
    /// The path as the runner reported it (repo-, cwd-, or rootdir-relative, or absolute), or
    /// cwd-relative with a leading `./`.
    pub file: String,
    pub suite: Vec<String>,
    /// The test name without parameters.
    pub name: String,
    /// 1-based line, when the runner reports it.
    pub line: Option<u32>,
    pub status: Status,
}

/// A failure that stopped a whole file from loading, such as an import error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileError {
    /// The path as the runner reported it, or cwd-relative with a leading `./`.
    pub file: String,
    pub failure: Failure,
}

/// A compile error that kept the selected tests from building.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileError {
    /// The path as the compiler reported it, relative to the workspace root or absolute.
    pub file: String,
    pub line: u32,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct TestRun {
    pub outcomes: Vec<TestOutcome>,
    pub file_errors: Vec<FileError>,
    pub timed_out: bool,
    /// The check deadline stopped the run, so it has no result. `timed_out` is also set.
    pub past_deadline: bool,
    pub duration: Duration,
    pub max_rss_bytes: u64,
    /// Set when the runner itself failed, for example on a usage error, and gave no results.
    pub runner_error: Option<String>,
    /// Compile errors that stopped the build. A run with compile errors executed nothing
    /// they affect, so they are never a test failure.
    pub compile_errors: Vec<CompileError>,
    /// Some selected tests could not run: a target did not build, or its test list could
    /// not be read. A pass elsewhere in such a run is not a survivor.
    pub incomplete: bool,
}

impl TestRun {
    /// Tests that ran to a pass or a failure. Skipped tests do not count.
    pub fn executed(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| !matches!(o.status, Status::Skipped))
            .count()
    }

    pub fn first_failure(&self) -> Option<(&TestOutcome, &Failure)> {
        self.outcomes.iter().find_map(|o| match &o.status {
            Status::Failed(f) => Some((o, f)),
            _ => None,
        })
    }

    /// The result for one selected test. Parametrized outcomes aggregate: any failure fails
    /// the test, and it passes only if some instance passed and none failed.
    pub fn result_for(&self, case: &TestCase, cwd: &str) -> CaseResult {
        if case.skip {
            return CaseResult::Skipped;
        }
        let rel = cwd_relative(&case.file, cwd);
        // A reported line (vitest) identifies the test by itself, which also covers `.each`
        // tables whose titles are formatted at run time and tests that share a full name.
        let matched: Vec<&TestOutcome> = self
            .outcomes
            .iter()
            .filter(|o| match (&o.id, o.line) {
                (Some(id), _) => id == &case.id,
                (None, Some(line)) => line == case.line && same_file(&o.file, &rel),
                (None, None) => {
                    o.name == case.name && o.suite == case.suite && same_file(&o.file, &rel)
                }
            })
            .collect();
        if let Some(failure) = matched.iter().find_map(|o| match &o.status {
            Status::Failed(f) => Some(f),
            _ => None,
        }) {
            return CaseResult::Failed(failure.clone());
        }
        if matched.iter().any(|o| o.status == Status::Passed) {
            return CaseResult::Passed;
        }
        if !matched.is_empty() {
            return CaseResult::Skipped;
        }
        if let Some(error) = self.file_errors.iter().find(|e| same_file(&e.file, &rel)) {
            return CaseResult::Failed(error.failure.clone());
        }
        CaseResult::NotRun
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaseResult {
    Passed,
    Failed(Failure),
    Skipped,
    /// The selection did not execute this test.
    NotRun,
}

/// Which tests a run selects.
#[derive(Debug, Clone, Copy)]
pub enum Selection<'a> {
    Tests(&'a [TestCase]),
    /// Whole files, as repo-relative paths.
    Files(&'a [String]),
    /// The runner's whole configured suite.
    Suite,
}

#[derive(Debug, Clone, Copy)]
pub struct RunRequest<'a> {
    /// The worktree root.
    pub worktree: &'a Path,
    pub selection: Selection<'a>,
    /// Stop at the first failure.
    pub fail_fast: bool,
    /// The run's own timeout, shared by every process it starts, retries included.
    pub timeout: Option<Duration>,
    /// The check deadline. No process of the run outlives it.
    pub deadline: Deadline,
    /// Where the run writes its output and report files.
    pub scratch: &'a Path,
}

/// One worktree's long-lived test process for a runner that can rerun in place, so that
/// each run after the first skips the runner's startup. Only vitest has one; every other
/// runner starts a process per run.
#[derive(Default)]
pub struct Warm {
    server: Option<vitest::Server>,
    /// The runner cannot run in place in this worktree, so each run starts its own process.
    cold: bool,
    /// Absolute paths of every file written since the first run. The server reloads them
    /// before each run, since a file restored after a run differs from what it last loaded.
    edited: Vec<PathBuf>,
}

/// A runner from `titer.toml` with its adapter.
#[derive(Debug, Clone)]
pub struct Runner {
    pub config: RunnerConfig,
}

impl Runner {
    pub fn new(config: RunnerConfig) -> Runner {
        Runner { config }
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// The selector id for a test: what the runner's command line accepts.
    pub fn test_id(&self, file: &str, suite: &[String], name: &str, line: u32) -> String {
        let rel = cwd_relative(file, &self.config.cwd);
        match self.config.kind {
            RunnerKind::Pytest => pytest::node_id(&rel, suite, name),
            RunnerKind::Unittest => unittest::test_id(&rel, &self.config.start_dir, suite, name),
            RunnerKind::Vitest => vitest::test_id(&rel, line),
            RunnerKind::Cargo => cargo::test_id(&rel, suite, name),
        }
    }

    /// Runs the selection and parses the results.
    pub fn run(&self, req: &RunRequest) -> anyhow::Result<TestRun> {
        match self.config.kind {
            RunnerKind::Pytest => pytest::run(self, req),
            RunnerKind::Unittest => unittest::run(self, req),
            RunnerKind::Vitest => vitest::run(self, req),
            RunnerKind::Cargo => cargo::run(self, req),
        }
    }

    /// Runs the selection like [`Runner::run`], in `warm`'s long-lived process when the
    /// runner has one, after `edited`, a repo-relative path, was written in the worktree.
    pub fn run_warm(
        &self,
        warm: &mut Warm,
        req: &RunRequest,
        edited: &str,
    ) -> anyhow::Result<TestRun> {
        match self.config.kind {
            RunnerKind::Vitest if self.config.warm && req.fail_fast && !warm.cold => {
                vitest::run_warm(self, warm, req, edited)
            }
            _ => self.run(req),
        }
    }

    /// Starts `warm`'s long-lived process, when the runner has one, without waiting for it.
    pub fn prestart(&self, warm: &mut Warm, worktree: &Path, scratch: &Path) {
        if self.config.kind == RunnerKind::Vitest && self.config.warm {
            vitest::prestart(self, warm, worktree, scratch);
        }
    }

    /// The repo's command, run in the runner's cwd inside the worktree, with `args` appended.
    pub(crate) fn command(&self, worktree: &Path, args: &[String]) -> Command {
        // A relative program with a slash, such as `.venv/bin/python`, is relative to the
        // runner's cwd in the worktree.
        let program = Path::new(&self.config.command[0]);
        let program = if program.is_relative() && program.components().count() > 1 {
            self.cwd_in(worktree).join(program)
        } else {
            program.to_path_buf()
        };
        let mut cmd = self.program(worktree, &program);
        cmd.args(&self.config.command[1..]).args(args);
        cmd
    }

    /// `program` in the runner's cwd inside the worktree, with the environment that every
    /// test process of this runner gets.
    pub(crate) fn program(&self, worktree: &Path, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(self.cwd_in(worktree))
            // Runners must not cache bytecode: a mutant and its original can share a size
            // and an mtime second, and a stale .pyc would run the wrong code.
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("NO_COLOR", "1")
            .env_remove("FORCE_COLOR")
            .envs(&self.config.env);
        cmd
    }

    pub fn cwd_in(&self, worktree: &Path) -> PathBuf {
        if self.config.cwd == "." {
            worktree.to_path_buf()
        } else {
            worktree.join(&self.config.cwd)
        }
    }

    /// Runs one process of the request. `spent` is what its earlier processes took, so a
    /// retry gets only what is left of the run's timeout.
    pub(crate) fn exec(
        &self,
        cmd: Command,
        req: &RunRequest,
        spent: Duration,
    ) -> anyhow::Result<RunOutput> {
        let own = req.timeout.map(|t| t.saturating_sub(spent));
        run_limited(cmd, req.deadline.limit(own), req.scratch)
    }
}

/// Runs `cmd` under `limit`. A timeout that the deadline set is also `past_deadline`, and a
/// process the deadline leaves no time for never starts.
pub(crate) fn run_limited(cmd: Command, limit: Limit, scratch: &Path) -> anyhow::Result<RunOutput> {
    if limit.at_deadline && limit.timeout.is_some_and(|t| t.is_zero()) {
        return Ok(RunOutput {
            exit_code: None,
            signal: None,
            timed_out: true,
            past_deadline: true,
            duration: Duration::ZERO,
            max_rss_bytes: 0,
            stdout: String::new(),
            stderr: String::new(),
        });
    }
    let mut out = process::run(cmd, limit.timeout, scratch)?;
    out.past_deadline = out.timed_out && limit.at_deadline;
    Ok(out)
}

/// `file` relative to the runner's `cwd`. Both are repo-relative.
pub fn cwd_relative(file: &str, cwd: &str) -> String {
    if cwd == "." {
        return file.to_string();
    }
    file.strip_prefix(cwd)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(file)
        .to_string()
}

/// True when two paths name the same file. A reported path that starts with `./` is
/// cwd-relative and must match exactly. Other reported paths may be relative to another
/// root, such as pytest's rootdir, or absolute, so they match by whole-component suffix.
pub fn same_file(reported: &str, expected: &str) -> bool {
    let expected = expected.trim_start_matches("./");
    if let Some(exact) = reported.strip_prefix("./") {
        return exact == expected;
    }
    reported == expected
        || reported.ends_with(&format!("/{expected}"))
        || expected.ends_with(&format!("/{reported}"))
}

/// The tail of a runner's output, for error messages.
pub(crate) fn output_tail(out: &RunOutput) -> String {
    let text = format!("{}\n{}", out.stdout, out.stderr);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(15);
    lines[start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_file_allows_different_roots() {
        assert!(same_file("tests/test_a.py", "tests/test_a.py"));
        assert!(same_file("api/tests/test_a.py", "tests/test_a.py"));
        assert!(same_file("/abs/repo/tests/test_a.py", "tests/test_a.py"));
        assert!(!same_file("tests/test_ab.py", "tests/test_a.py"));
        assert!(!same_file("xtests/test_a.py", "tests/test_a.py"));
        assert!(same_file("./src/a.test.ts", "src/a.test.ts"));
        assert!(!same_file("./src/sub/a.test.ts", "a.test.ts"));
    }

    #[test]
    fn cwd_relative_strips_the_runner_dir() {
        assert_eq!(cwd_relative("api/tests/t.py", "api"), "tests/t.py");
        assert_eq!(cwd_relative("tests/t.py", "."), "tests/t.py");
    }
}
