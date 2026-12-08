//! vitest: select by `file:line`, parse `--reporter=json` with NO_COLOR set and ANSI codes
//! stripped anyway.
//!
//! vitest reports every test in a selected file. Tests outside the selection come back as
//! "skipped", and tests that `--bail` cut off come back as "pending", so only selected lines
//! count. vitest also runs an `it.skip` that is selected by line, so test detection marks
//! static skips on the [`TestCase`](super::TestCase).

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use super::{
    Failure, FailureKind, FileError, RunRequest, Runner, Selection, Status, TestOutcome, TestRun,
    Warm, cwd_relative, output_tail, same_file,
};
use crate::deadline::Limit;
use crate::process::{self, Reply, RunOutput};

/// `path:line`, with `path` relative to the runner's cwd.
pub fn test_id(rel: &str, line: u32) -> String {
    format!("{rel}:{line}")
}

pub fn run(runner: &Runner, req: &RunRequest) -> anyhow::Result<TestRun> {
    run_since(runner, req, Instant::now())
}

/// Runs the selection with the repo's coverage provider measuring the `include` files,
/// relative to the runner's cwd, which writes istanbul JSON to `coverage-final.json` in
/// `reports`. It always runs in its own processes, since the warm vitest runs without
/// coverage.
pub fn run_with_coverage(
    runner: &Runner,
    req: &RunRequest,
    reports: &std::path::Path,
    include: &[String],
) -> anyhow::Result<TestRun> {
    let mut coverage = vec![
        "--coverage.enabled=true".to_string(),
        "--coverage.reporter=json".to_string(),
        format!("--coverage.reportsDirectory={}", reports.display()),
    ];
    coverage.extend(include.iter().map(|f| format!("--coverage.include={f}")));
    run_with(runner, req, Instant::now(), |report, selectors, spent| {
        exec_process(runner, req, report, selectors, spent, &coverage)
    })
}

/// The coverage flags of a run that does not measure coverage.
fn no_coverage() -> Vec<String> {
    vec!["--coverage.enabled=false".to_string()]
}

/// Runs the request in its own processes, with the time since `started` already spent.
fn run_since(runner: &Runner, req: &RunRequest, started: Instant) -> anyhow::Result<TestRun> {
    let coverage = no_coverage();
    run_with(runner, req, started, |report, selectors, spent| {
        exec_process(runner, req, report, selectors, spent, &coverage)
    })
}

/// One `vitest run` process for one attempt of the request.
fn exec_process(
    runner: &Runner,
    req: &RunRequest,
    report: &Path,
    selectors: &[String],
    spent: Duration,
    coverage: &[String],
) -> anyhow::Result<RunOutput> {
    // A fallback after waiting on a warm vitest can find its own timeout already spent.
    if req.timeout.is_some_and(|t| spent >= t) {
        let limit = Limit {
            timeout: Some(Duration::ZERO),
            at_deadline: false,
        };
        return Ok(timed_out(limit, Instant::now()));
    }
    let mut args = run_flags(runner, req.worktree, req.fail_fast, coverage);
    args.push(format!("--outputFile={}", report.display()));
    args.extend(selectors.iter().cloned());
    let cmd = runner.command(req.worktree, &args);
    runner.exec(cmd, req, spent)
}

/// The flags of every run: the JSON report with test locations, the run's coverage flags,
/// and no failure for a selection without tests.
fn run_flags(
    runner: &Runner,
    worktree: &Path,
    fail_fast: bool,
    coverage: &[String],
) -> Vec<String> {
    let mut args = vec![
        "--reporter=json".to_string(),
        "--includeTaskLocation".to_string(),
        "--passWithNoTests".to_string(),
    ];
    args.extend(coverage.iter().cloned());
    if fail_fast {
        args.push("--bail=1".to_string());
    }
    // vitest's result cache and module cache live in node_modules, which is linked from
    // the user's checkout and shared by every worker.
    args.extend(cache_flags(runner, worktree));
    args
}

/// The warm and fresh paths share this retry loop and report parsing, so a test gets the
/// same result whichever path runs it.
fn run_with(
    runner: &Runner,
    req: &RunRequest,
    started: Instant,
    mut exec: impl FnMut(&Path, &[String], Duration) -> anyhow::Result<RunOutput>,
) -> anyhow::Result<TestRun> {
    let mut selectors: Vec<String> = match req.selection {
        Selection::Tests(cases) => cases.iter().map(|c| c.id.clone()).collect(),
        Selection::Files(files) => files
            .iter()
            .map(|f| cwd_relative(f, &runner.config.cwd))
            .collect(),
        Selection::Suite => Vec::new(),
    };
    selectors.dedup();
    let selected_lines: Option<Vec<(String, u32)>> = match req.selection {
        Selection::Tests(_) => Some(selectors.iter().filter_map(|s| split_selector(s)).collect()),
        _ => None,
    };
    let mut attempt = 0;
    // Parsing between attempts counts against the timeout too.
    loop {
        attempt += 1;
        let report = req.scratch.join(format!("vitest-{}.json", unique()));
        let out = exec(&report, &selectors, started.elapsed())?;
        let spent = started.elapsed();
        let json = std::fs::read_to_string(&report).unwrap_or_default();
        let _ = std::fs::remove_file(&report);
        let text = strip_ansi(&format!("{}\n{}", out.stdout, out.stderr));

        // A selected line with no test, or a missing file, fails the whole run or file.
        // Drop those selectors and run the rest again.
        let cwd = runner.cwd_in(req.worktree);
        let mut roots = vec![cwd.clone()];
        roots.extend(cwd.canonicalize().ok());
        let parsed = parse(&json, selected_lines.as_deref(), &roots);
        let mut bad: Vec<String> = parsed.bad_lines.clone();
        for caps in MISSING_FILE.captures_iter(&text) {
            let missing = &caps[1];
            bad.extend(
                selectors
                    .iter()
                    .filter(|s| {
                        s.as_str() == missing
                            || split_selector(s).is_some_and(|(file, _)| file == missing)
                    })
                    .cloned(),
            );
        }
        bad.retain(|b| selectors.contains(b));
        // A run killed at its timeout has no time left for a retry.
        if !out.timed_out && !bad.is_empty() && attempt <= selectors.len() {
            selectors.retain(|s| !bad.contains(s));
            if !selectors.is_empty() {
                continue;
            }
            return Ok(empty_run(&out, spent));
        }
        let runner_error =
            (json.trim().is_empty() && !out.timed_out && !out.success()).then(|| output_tail(&out));
        let mut file_errors = parsed.file_errors;
        // vitest also fails a run for errors outside any test, such as an unhandled
        // rejection, and then reports every test as passed. The run still failed, so the
        // selected files share the failure.
        let failed_test = parsed
            .outcomes
            .iter()
            .any(|o| matches!(o.status, Status::Failed(_)));
        if !json.trim().is_empty()
            && !out.timed_out
            && out.exit_code == Some(1)
            && !failed_test
            && file_errors.is_empty()
        {
            let failure = Failure {
                kind: FailureKind::Exception,
                exception_type: None,
                message: "vitest failed the run after its tests passed, for example on an unhandled error".to_string(),
            };
            let files: Vec<String> = match req.selection {
                Selection::Tests(_) => selected_lines
                    .iter()
                    .flatten()
                    .map(|(f, _)| f.clone())
                    .collect(),
                Selection::Files(_) => selectors.clone(),
                Selection::Suite => vec![String::new()],
            };
            for file in files {
                file_errors.push(FileError {
                    file: format!("./{file}"),
                    failure: failure.clone(),
                });
            }
            file_errors.dedup();
        }
        return Ok(TestRun {
            outcomes: parsed.outcomes,
            file_errors,
            timed_out: out.timed_out,
            past_deadline: out.past_deadline,
            duration: spent,
            max_rss_bytes: out.max_rss_bytes,
            runner_error,
            compile_errors: Vec::new(),
            incomplete: false,
        });
    }
}

/// Starts `warm`'s vitest without waiting for it, so that its startup overlaps other work.
pub fn prestart(runner: &Runner, warm: &mut Warm, worktree: &Path, scratch: &Path) {
    if warm.server.is_none() && !warm.cold {
        warm.server = Server::spawn(runner, worktree, scratch);
        warm.cold = warm.server.is_none();
    }
}

/// Runs the request in `warm`'s vitest to skip vitest's startup, and in a process of its own
/// whenever the warm vitest cannot match one. The request's timeout covers both.
pub fn run_warm(
    runner: &Runner,
    warm: &mut Warm,
    req: &RunRequest,
    edited: &str,
) -> anyhow::Result<TestRun> {
    let started = Instant::now();
    let path = req.worktree.join(edited);
    let real = path.canonicalize().ok();
    for p in std::iter::once(path).chain(real) {
        if !warm.edited.contains(&p) {
            warm.edited.push(p);
        }
    }
    prestart(runner, warm, req.worktree, req.scratch);
    if let Some(server) = warm.server.as_mut() {
        let limit = req.deadline.limit(req.timeout);
        match server.wait_ready(limit) {
            Readiness::Ready => {}
            Readiness::PastDeadline => {
                return Ok(empty_run(&timed_out(limit, started), started.elapsed()));
            }
            Readiness::Unsupported => {
                warm.server = None;
                warm.cold = true;
            }
        }
    }
    if warm.cold {
        return run_since(runner, req, started);
    }
    // vitest loads its config only at startup, so a config that imports an edited file
    // needs a new process for every run.
    let loads_edited = warm
        .server
        .as_ref()
        .is_some_and(|server| warm.edited.iter().any(|e| server.config_deps.contains(e)));
    if loads_edited {
        warm.server = None;
        warm.cold = true;
        return run_since(runner, req, started);
    }
    run_with(runner, req, started, |report, selectors, spent| {
        let limit = req
            .deadline
            .limit(req.timeout.map(|t| t.saturating_sub(spent)));
        if limit.at_deadline && limit.timeout.is_some_and(|t| t.is_zero()) {
            return Ok(timed_out(limit, Instant::now()));
        }
        let Some(server) = warm.server.as_mut() else {
            return exec_process(runner, req, report, selectors, spent, &no_coverage());
        };
        match server.run(report, selectors, &warm.edited, limit) {
            Some(out) => {
                if out.timed_out {
                    warm.server = None;
                }
                Ok(out)
            }
            None => {
                warm.server = None;
                exec_process(
                    runner,
                    req,
                    report,
                    selectors,
                    started.elapsed(),
                    &no_coverage(),
                )
            }
        }
    })
}

/// The output of a run that `limit` stopped.
fn timed_out(limit: Limit, started: Instant) -> RunOutput {
    RunOutput {
        exit_code: None,
        signal: None,
        timed_out: true,
        past_deadline: limit.at_deadline,
        duration: started.elapsed(),
        max_rss_bytes: 0,
        stdout: String::new(),
        stderr: String::new(),
    }
}

/// The script that keeps vitest up between runs. It drives vitest through its own node API
/// with the arguments of the repo's command.
const SERVER_SCRIPT: &str = include_str!("vitest_server.mjs");

/// A vitest that stays up in one worktree and runs one selection per request.
pub struct Server {
    process: process::Server,
    /// Starts each reply line, so that output the tests print cannot pass for one.
    tag: String,
    /// The config files and the files they import, as absolute paths.
    config_deps: Vec<PathBuf>,
    ready: bool,
}

enum Readiness {
    Ready,
    /// The command, the vitest version, or the config does not allow runs in place, or
    /// vitest did not start within the run's own timeout.
    Unsupported,
    PastDeadline,
}

impl Server {
    /// Starts the server process. None when the command cannot run a warm vitest.
    fn spawn(runner: &Runner, worktree: &Path, scratch: &Path) -> Option<Server> {
        let (entry, argv) = server_argv(&runner.config.command)?;
        let package = vitest_package(runner, worktree, entry)?;
        std::fs::create_dir_all(scratch).ok()?;
        let script = scratch.join("titer-vitest-server.mjs");
        std::fs::write(&script, SERVER_SCRIPT).ok()?;
        let tag = format!("@titer-{}-{}@", std::process::id(), unique());
        let mut cmd = runner.program(worktree, &["node".to_string()]);
        cmd.arg(&script)
            .arg(&tag)
            .arg(&package)
            .args(argv)
            .args(run_flags(runner, worktree, true, &no_coverage()));
        let process = process::Server::start(cmd, scratch).ok()?;
        Some(Server {
            process,
            tag,
            config_deps: Vec::new(),
            ready: false,
        })
    }

    fn wait_ready(&mut self, limit: Limit) -> Readiness {
        let waited = Instant::now();
        while !self.ready {
            let left = limit.timeout.map(|t| t.saturating_sub(waited.elapsed()));
            match self.process.recv(left) {
                Reply::Line(line) => match self.reply(&line) {
                    Some(reply) if reply["ready"] == true => {
                        self.config_deps = reply["deps"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|d| d.as_str().map(PathBuf::from))
                            .collect();
                        self.ready = true;
                    }
                    Some(_) => return Readiness::Unsupported,
                    None => {}
                },
                Reply::TimedOut if limit.at_deadline => return Readiness::PastDeadline,
                Reply::TimedOut | Reply::Closed => return Readiness::Unsupported,
            }
        }
        Readiness::Ready
    }

    fn reply(&self, line: &str) -> Option<serde_json::Value> {
        serde_json::from_str(line.strip_prefix(&self.tag)?).ok()
    }

    /// Runs `selectors` after reloading `edited`, and writes the JSON report to `report`.
    /// None when the server exited before it answered.
    fn run(
        &mut self,
        report: &Path,
        selectors: &[String],
        edited: &[PathBuf],
        limit: Limit,
    ) -> Option<RunOutput> {
        let started = Instant::now();
        let request = serde_json::json!({
            "filters": selectors,
            "output": report,
            "invalidate": edited,
        });
        self.process.send(&request.to_string()).ok()?;
        let mut stdout = String::new();
        loop {
            let left = limit.timeout.map(|t| t.saturating_sub(started.elapsed()));
            match self.process.recv(left) {
                Reply::Line(line) => match self.reply(&line) {
                    Some(reply) => {
                        stdout.push_str(reply["log"].as_str().unwrap_or_default());
                        return Some(RunOutput {
                            exit_code: reply["exit"].as_i64().map(|c| c as i32),
                            signal: None,
                            timed_out: false,
                            past_deadline: false,
                            duration: started.elapsed(),
                            max_rss_bytes: 0,
                            stdout,
                            stderr: String::new(),
                        });
                    }
                    None => {
                        stdout.push_str(&line);
                        stdout.push('\n');
                    }
                },
                Reply::TimedOut => return Some(timed_out(limit, started)),
                Reply::Closed => return None,
            }
        }
    }
}

/// The command's vitest entry, which is the program itself or `node`'s script, and the
/// server's vitest arguments, for a command that runs `run`. None for any other command,
/// such as a package script or a wrapper like `env` or `npx`, whose own effect on the run
/// the server could not reproduce.
fn server_argv(command: &[String]) -> Option<(Entry<'_>, Vec<String>)> {
    let (entry, rest) = match command {
        [node, script, rest @ ..] if node == "node" => (Entry::Script(script), rest),
        [program, rest @ ..] => (Entry::Program(program), rest),
        [] => return None,
    };
    if rest.first().map(String::as_str) != Some("run") {
        return None;
    }
    let argv = std::iter::once("vitest".to_string())
        .chain(rest.iter().cloned())
        .collect();
    Some((entry, argv))
}

#[derive(Debug, PartialEq, Eq)]
enum Entry<'a> {
    /// The command's program, found like [`Runner::command`] finds it.
    Program(&'a str),
    /// The script that `node` runs, relative to the runner's cwd.
    Script(&'a str),
}

/// The vitest package dir whose entry script `entry` is, following symlinks such as
/// `node_modules/.bin/vitest`. None for anything else, such as a wrapper script that is
/// itself named `vitest`, so that its own setup still runs.
fn vitest_package(runner: &Runner, worktree: &Path, entry: Entry) -> Option<PathBuf> {
    let cwd = runner.cwd_in(worktree);
    let path = match entry {
        Entry::Script(script) => cwd.join(script),
        Entry::Program(program) if program.contains('/') => cwd.join(program),
        Entry::Program(program) => {
            let path = runner
                .config
                .env
                .get("PATH")
                .cloned()
                .or_else(|| std::env::var("PATH").ok())?;
            std::env::split_paths(&path)
                .map(|dir| cwd.join(dir).join(program))
                .find(|p| p.is_file())?
        }
    };
    let real = path.canonicalize().ok()?;
    if real.file_name()? != "vitest.mjs" {
        return None;
    }
    let package = real.parent()?;
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(package.join("package.json")).ok()?).ok()?;
    (manifest["name"] == "vitest").then(|| package.to_path_buf())
}

/// Flags that keep vitest's on-disk caches out of the `node_modules` that the worktree links
/// from the user's checkout and shares with every worker. The result cache goes off, and the
/// module cache moves into the worktree, so each worker keeps its own. Older versions reject
/// flags they do not know, so the runner's `--help` decides which flags apply.
fn cache_flags(runner: &Runner, worktree: &Path) -> Vec<String> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static KNOWN: LazyLock<Mutex<HashMap<String, (bool, bool)>>> = LazyLock::new(Default::default);
    let key = runner.config.command.join(" ");
    let cached = KNOWN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied();
    let (results_cache, module_cache_path) = cached.unwrap_or_else(|| {
        let help = crate::process::output(runner.command(worktree, &["--help".to_string()]))
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let known = (
            help.contains("--cache "),
            help.contains("--fsModuleCachePath "),
        );
        KNOWN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, known);
        known
    });
    let mut flags = Vec::new();
    if results_cache {
        flags.push("--cache=false".to_string());
    }
    if module_cache_path {
        let dir = worktree.join(".titer-cache/vitest");
        flags.push(format!("--fsModuleCachePath={}", dir.display()));
    }
    flags
}

fn empty_run(out: &RunOutput, spent: Duration) -> TestRun {
    TestRun {
        outcomes: Vec::new(),
        file_errors: Vec::new(),
        timed_out: out.timed_out,
        past_deadline: out.past_deadline,
        duration: spent,
        max_rss_bytes: out.max_rss_bytes,
        runner_error: None,
        compile_errors: Vec::new(),
        incomplete: false,
    }
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn split_selector(selector: &str) -> Option<(String, u32)> {
    let (file, line) = selector.rsplit_once(':')?;
    Some((file.to_string(), line.parse().ok()?))
}

static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").unwrap());
static MISSING_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Couldn't find file (\S+?)\.? Note").unwrap());
static NO_TEST_AT_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"No test found in (\S+) in lines? (\d+(?:, \d+)*)").unwrap());
static ERROR_TYPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z_$][\w$]*(?:Error|Exception))(?::|$)").unwrap());

pub fn strip_ansi(text: &str) -> String {
    ANSI.replace_all(text, "").into_owned()
}

#[derive(Debug, Default)]
struct Parsed {
    outcomes: Vec<TestOutcome>,
    file_errors: Vec<FileError>,
    /// `file:line` selectors that vitest reported as having no test.
    bad_lines: Vec<String>,
}

/// `path` relative to the runner cwd and marked exact (`./`), when it lies under one of
/// `roots`; otherwise unchanged.
fn relative_to(path: &str, roots: &[std::path::PathBuf]) -> String {
    roots
        .iter()
        .find_map(|root| {
            std::path::Path::new(path)
                .strip_prefix(root)
                .ok()
                .map(|rel| format!("./{}", rel.display()))
        })
        .unwrap_or_else(|| path.to_string())
}

fn parse(json: &str, selected: Option<&[(String, u32)]>, roots: &[std::path::PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    let Ok(root) = serde_json::from_str::<Value>(json) else {
        return parsed;
    };
    let empty = Vec::new();
    for file in root["testResults"].as_array().unwrap_or(&empty) {
        let path = relative_to(file["name"].as_str().unwrap_or_default(), roots);
        let message = strip_ansi(file["message"].as_str().unwrap_or_default());
        let assertions = file["assertionResults"].as_array().unwrap_or(&empty);
        let line_errors: Vec<_> = NO_TEST_AT_LINE.captures_iter(&message).collect();
        if !line_errors.is_empty() {
            for caps in line_errors {
                for line in caps[2].split(", ") {
                    parsed.bad_lines.push(format!("{}:{line}", &caps[1]));
                }
            }
            continue;
        }
        let ran_any = assertions
            .iter()
            .any(|a| matches!(a["status"].as_str(), Some("passed" | "failed")));
        if file["status"] == "failed" && !message.trim().is_empty() {
            // A load error, or a hook such as afterAll that threw after the tests ran.
            parsed.file_errors.push(FileError {
                file: path.clone(),
                failure: failure_from(&message),
            });
            if !ran_any {
                continue;
            }
        }
        for a in assertions {
            let line = a["location"]["line"].as_u64().map(|l| l as u32);
            if let Some(selected) = selected {
                let picked = line.is_some_and(|l| {
                    selected
                        .iter()
                        .any(|(f, sl)| *sl == l && same_file(&path, f))
                });
                if !picked {
                    continue;
                }
            }
            let status = match a["status"].as_str() {
                Some("passed") => Status::Passed,
                Some("failed") => {
                    let first = a["failureMessages"]
                        .as_array()
                        .and_then(|m| m.first())
                        .and_then(Value::as_str)
                        .unwrap_or("failed");
                    Status::Failed(failure_from(&strip_ansi(first)))
                }
                Some("skipped" | "todo" | "disabled") => Status::Skipped,
                // "pending": cut off by --bail before it ran.
                _ => continue,
            };
            parsed.outcomes.push(TestOutcome {
                id: None,
                file: path.clone(),
                suite: a["ancestorTitles"]
                    .as_array()
                    .unwrap_or(&empty)
                    .iter()
                    .filter_map(|t| t.as_str().map(str::to_string))
                    .collect(),
                name: a["title"].as_str().unwrap_or_default().to_string(),
                line,
                status,
            });
        }
    }
    parsed
}

/// Assertion failures from vitest's `expect`, chai, and Testing Library queries. A query
/// that finds no element is the test's own check failing, not the code under test raising.
fn is_assertion(error_type: &str) -> bool {
    matches!(
        error_type,
        "AssertionError" | "JestAssertionError" | "TestingLibraryElementError"
    )
}

/// Matchers that throw a plain `Error`, such as jest-dom's `toBeDisabled`, and Testing
/// Library queries that find no element or too many.
static ASSERTION_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\w+: )?(?:expect\(|Unable to find (?:an? )?(?:element|label|role|accessible element)|Found multiple elements)")
        .unwrap()
});

fn failure_from(message: &str) -> Failure {
    let first = message.lines().next().unwrap_or_default().trim();
    let exception_type = ERROR_TYPE.captures(first).map(|c| c[1].to_string());
    let kind = match exception_type.as_deref() {
        Some(t) if is_assertion(t) => FailureKind::Assertion,
        Some("Error") | None if ASSERTION_TEXT.is_match(first) => FailureKind::Assertion,
        _ => FailureKind::Exception,
    };
    let detail: Vec<&str> = message
        .lines()
        .take_while(|l| !l.trim_start().starts_with("at "))
        .take(6)
        .collect();
    let mut text = detail.join("\n").trim().to_string();
    if let Some(t) = &exception_type {
        if let Some(rest) = text.strip_prefix(t.as_str()) {
            text = rest.trim_start_matches(':').trim_start().to_string();
        }
    }
    Failure {
        kind,
        exception_type,
        message: text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_failure_messages() {
        let f = failure_from(
            "AssertionError: expected 3 to be 4 // Object.is equality\n    at /w/a.test.ts:10:25",
        );
        assert_eq!(f.kind, FailureKind::Assertion);
        assert_eq!(f.exception_type.as_deref(), Some("AssertionError"));
        assert_eq!(f.message, "expected 3 to be 4 // Object.is equality");
        let f = failure_from(
            "Error: expect(element).toBeDisabled()\n\nReceived element is not disabled:",
        );
        assert_eq!(f.kind, FailureKind::Assertion);
        let f = failure_from("Error: Unable to find a label with the text of: /^R/");
        assert_eq!(f.kind, FailureKind::Assertion);
        let f = failure_from("TypeError: no x\n    at get (/w/math.ts:5:26)");
        assert_eq!(f.kind, FailureKind::Exception);
        assert_eq!(f.exception_type.as_deref(), Some("TypeError"));
        let f = failure_from("Cannot find module './nothere' imported from /w/b.test.ts");
        assert_eq!(f.kind, FailureKind::Exception);
        assert_eq!(f.exception_type, None);
        assert!(f.message.starts_with("Cannot find module"));
    }

    #[test]
    fn the_server_takes_the_arguments_after_vitest_run() {
        let argv = |c: &[&str]| {
            let c: Vec<String> = c.iter().map(|s| s.to_string()).collect();
            server_argv(&c).map(|(entry, argv)| (format!("{entry:?}"), argv))
        };
        assert_eq!(
            argv(&["node_modules/.bin/vitest", "run", "--config", "v.ts"]),
            Some((
                "Program(\"node_modules/.bin/vitest\")".into(),
                vec![
                    "vitest".into(),
                    "run".into(),
                    "--config".into(),
                    "v.ts".into()
                ]
            ))
        );
        assert_eq!(
            argv(&["node", "node_modules/vitest/vitest.mjs", "run"]),
            Some((
                "Script(\"node_modules/vitest/vitest.mjs\")".into(),
                vec!["vitest".into(), "run".into()]
            ))
        );
        assert_eq!(argv(&["vitest", "watch"]), None);
        assert_eq!(argv(&["vitest"]), None);
        assert_eq!(argv(&["node", "--expose-gc", "vitest.mjs", "run"]), None);
    }

    #[test]
    fn strips_ansi_codes() {
        assert_eq!(
            strip_ansi("\x1b[31mAssertionError\x1b[39m: x"),
            "AssertionError: x"
        );
    }
}
