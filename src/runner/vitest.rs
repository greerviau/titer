//! vitest: select by `file:line`, parse `--reporter=json` with NO_COLOR set and ANSI codes
//! stripped anyway.
//!
//! vitest reports every test in a selected file. Tests outside the selection come back as
//! "skipped", and tests that `--bail` cut off come back as "pending", so only selected lines
//! count. vitest also runs an `it.skip` that is selected by line, so test detection marks
//! static skips on the [`TestCase`](super::TestCase), and [`conditions`] finds the tests that
//! a condition or a `skip` option skips.

mod conditions;

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use conditions::Skipped;

use super::{
    Failure, FailureKind, FileError, RunRequest, Runner, Selection, Status, TAIL_LINES,
    TestOutcome, TestRun, cwd_relative, output_tail, same_file,
};

/// `path:line`, with `path` relative to the runner's cwd.
pub fn test_id(rel: &str, line: u32) -> String {
    format!("{rel}:{line}")
}

pub fn run(runner: &Runner, req: &RunRequest) -> anyhow::Result<TestRun> {
    run_with(runner, req, &["--coverage.enabled=false".to_string()], None)
}

/// Writes each result to a file as its test finishes. It loads into vitest through
/// `--reporter`, beside the JSON reporter.
const REPORTER: &str = include_str!("vitest_reporter.mjs");

/// Runs the selection and keeps the results of the tests that finished when the run reaches
/// its timeout.
pub fn run_keeping_finished(runner: &Runner, req: &RunRequest) -> anyhow::Result<TestRun> {
    let reporter = req
        .scratch
        .join(format!("vitest-reporter-{}.mjs", unique()));
    std::fs::create_dir_all(req.scratch)?;
    let results = reporter.with_extension("jsonl");
    let path = Value::from(results.display().to_string());
    std::fs::write(&reporter, format!("const RESULTS = {path};\n{REPORTER}"))?;
    let args = [
        "--coverage.enabled=false".to_string(),
        format!("--reporter={}", reporter.display()),
    ];
    let run = run_with(runner, req, &args, Some(&results));
    let _ = std::fs::remove_file(&reporter);
    let _ = std::fs::remove_file(&results);
    run
}

/// The lines of [`REPORTER`]'s file as a vitest JSON report. It leaves out a line that was
/// cut off while it was written, and a test that has not failed but has cases that did not
/// finish.
fn streamed_report(lines: &str) -> String {
    let mut unfinished: HashMap<String, (String, String)> = HashMap::new();
    let mut finished: Vec<Value> = Vec::new();
    // The cases of one test share its file and location.
    let place = |entry: &Value| {
        let result = &entry["assertionResults"][0];
        (entry["name"].to_string(), result["location"].to_string())
    };
    for line in lines.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let result = &entry["assertionResults"][0];
        let id = result["id"].to_string();
        if result["status"] == "pending" {
            unfinished.insert(id, place(&entry));
        } else {
            unfinished.remove(&id);
            finished.push(entry);
        }
    }
    let cut_off: HashSet<(String, String)> = unfinished.into_values().collect();
    finished.retain(|entry| {
        let status = &entry["assertionResults"][0]["status"];
        entry["status"] == "failed" || status == "failed" || !cut_off.contains(&place(entry))
    });
    serde_json::json!({ "testResults": finished }).to_string()
}

/// Runs the selection with the repo's coverage provider measuring the `include` files,
/// relative to the runner's cwd, which writes istanbul JSON to `coverage-final.json` in
/// `reports`.
pub fn run_with_coverage(
    runner: &Runner,
    req: &RunRequest,
    reports: &std::path::Path,
    include: &[String],
) -> anyhow::Result<TestRun> {
    let mut args = vec![
        "--coverage.enabled=true".to_string(),
        "--coverage.reporter=json".to_string(),
        format!("--coverage.reportsDirectory={}", reports.display()),
    ];
    args.extend(include.iter().map(|f| format!("--coverage.include={f}")));
    run_with(runner, req, &args, None)
}

/// Runs the selection with `extra` arguments. `streamed` is where [`REPORTER`] writes, when
/// they load it.
fn run_with(
    runner: &Runner,
    req: &RunRequest,
    extra: &[String],
    streamed: Option<&std::path::Path>,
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
    // Asking vitest which tests to skip counts against the timeout too, and so does parsing
    // between attempts.
    let started = Instant::now();
    let skipped = match req.selection {
        Selection::Tests(_) => Skipped::among(runner, req, &selectors)?,
        _ => Skipped::default(),
    };
    selectors.retain(|s| !skipped.selectors.contains(s));
    if selectors.is_empty() && !skipped.selectors.is_empty() {
        return Ok(TestRun {
            outcomes: skipped.outcomes,
            duration: started.elapsed(),
            ..TestRun::default()
        });
    }
    let selected_lines: Option<Vec<(String, u32)>> = match req.selection {
        Selection::Tests(_) => Some(selectors.iter().filter_map(|s| split_selector(s)).collect()),
        _ => None,
    };
    let mut attempt = 0;
    loop {
        attempt += 1;
        let report = req.scratch.join(format!("vitest-{}.json", unique()));
        let mut args = vec![
            "--reporter=json".to_string(),
            format!("--outputFile={}", report.display()),
            "--includeTaskLocation".to_string(),
            "--passWithNoTests".to_string(),
        ];
        args.extend(extra.iter().cloned());
        args.extend(skipped.name_filter());
        if req.fail_fast {
            args.push("--bail=1".to_string());
        }
        // vitest's result cache and module cache live in node_modules, which is linked from
        // the user's checkout and shared by every worker.
        args.extend(cache_flags(runner, req.worktree));
        args.extend(selectors.iter().cloned());
        let cmd = runner.command(req.worktree, &args);
        if let Some(results) = streamed {
            let _ = std::fs::remove_file(results);
        }
        let out = runner.exec(cmd, req, started.elapsed())?;
        let spent = started.elapsed();
        let mut json = std::fs::read_to_string(&report).unwrap_or_default();
        let _ = std::fs::remove_file(&report);
        if let Some(results) = streamed
            && out.timed_out
        {
            json = streamed_report(&std::fs::read_to_string(results).unwrap_or_default());
        }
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
        let mut runner_error =
            (json.trim().is_empty() && !out.timed_out && !out.success()).then(|| error_text(&out));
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
            // Without a test in the report, what failed came first, such as a global setup.
            if !parsed.any_test {
                runner_error = Some(error_text(&out));
            }
            let failure = Failure {
                kind: FailureKind::Exception,
                exception_type: None,
                message: runner_error.clone().unwrap_or_else(|| {
                    "vitest failed the run after its tests passed, for example on an unhandled error".to_string()
                }),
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
            outcomes: skipped
                .outcomes
                .into_iter()
                .chain(parsed.outcomes)
                .collect(),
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

/// Flags that keep vitest's on-disk caches out of the `node_modules` that the worktree links
/// from the user's checkout and shares with every worker. The result cache goes off, and the
/// module cache moves into the worktree, so each worker keeps its own. Older versions reject
/// flags they do not know, so the runner's `--help` decides which flags apply.
fn cache_flags(runner: &Runner, worktree: &std::path::Path) -> Vec<String> {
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

/// What vitest printed about its failure: from its first error on, or else the end of the
/// output. npm's notices and most stack frames, which can crowd the error out, are left out.
/// The first frames in the repo's code stay.
fn error_text(out: &crate::process::RunOutput) -> String {
    const FRAMES: usize = 3;
    let keep = |text: &str| {
        let mut frames = 0;
        strip_ansi(text)
            .lines()
            .filter(|l| {
                let frame = FRAME.is_match(l);
                frames = if frame { frames + 1 } else { 0 };
                !l.trim().is_empty() && !NOISE.is_match(l) && frames <= FRAMES
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let out = crate::process::RunOutput {
        stdout: keep(&out.stdout),
        stderr: keep(&out.stderr),
        ..out.clone()
    };
    let lines: Vec<&str> = out.stderr.lines().collect();
    match lines.iter().position(|l| ERROR_START.is_match(l)) {
        Some(start) => {
            let end = lines.len().min(start + TAIL_LINES);
            lines[start..end].join("\n")
        }
        None => output_tail(&out),
    }
}

fn empty_run(out: &crate::process::RunOutput, spent: Duration) -> TestRun {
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
static FRAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(at|\u{276f}) ").unwrap());
static ERROR_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(failed to load config from |\u{23af}+ .*Error)").unwrap());
static NOISE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(npm notice |JSON report written to |\s*(at|\u{276f}) .*(node_modules/|\(?node:))",
    )
    .unwrap()
});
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
    /// The report has a test, selected or not.
    any_test: bool,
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
        parsed.any_test |= !assertions.is_empty();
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
    fn strips_ansi_codes() {
        assert_eq!(
            strip_ansi("\x1b[31mAssertionError\x1b[39m: x"),
            "AssertionError: x"
        );
    }
}
