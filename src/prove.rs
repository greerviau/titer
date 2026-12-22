//! The prove tier: run the changed tests on head, then on base code with head's test paths
//! overlaid, and classify each changed test.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use crate::config::RunnerKind;
use crate::detect::{Detection, read_head};
use crate::imports::{self, Trees};
use crate::lang::{self, Lang, PythonStyle};
use crate::report::{HeadStatus, TestResult, Verdict};
use crate::runner::{
    CaseResult, CompileError, Failure, FailureKind, RunRequest, Runner, Selection, TestCase,
    TestRun, same_file,
};
use crate::session::Session;
use crate::worktree::Worktree;

/// The changed tests of one runner and their results on head.
#[derive(Debug, Clone)]
pub struct HeadRun {
    pub runner: usize,
    pub cases: Vec<TestCase>,
    pub results: Vec<CaseResult>,
    pub run: TestRun,
    /// Why the runner failed without a result for any test. The failure then says nothing about
    /// one test.
    pub error: Option<String>,
    /// The coverage the run recorded, when the runner has a coverage tool and every changed
    /// test passed under it.
    pub coverage: Option<crate::coverage::Pending>,
}

impl HeadRun {
    pub fn status(&self, i: usize) -> HeadStatus {
        match &self.results[i] {
            CaseResult::Passed => HeadStatus::Green,
            CaseResult::Failed(_) => HeadStatus::Red,
            CaseResult::Skipped => HeadStatus::Skipped,
            CaseResult::NotRun => HeadStatus::NoResult,
        }
    }

    /// The changed tests that pass on head: the selection for base and for mutants.
    pub fn green(&self) -> Vec<TestCase> {
        self.cases
            .iter()
            .enumerate()
            .filter(|(i, _)| self.status(*i) == HeadStatus::Green)
            .map(|(_, c)| c.clone())
            .collect()
    }
}

/// Runs each runner's changed tests on head, recording their coverage of the
/// `(runner, file)` pairs in `coverage`.
pub fn run_head(
    session: &Session,
    runners: &[Runner],
    detection: &Detection,
    head: &Worktree,
    timeout: Duration,
    coverage: &[(usize, String)],
) -> anyhow::Result<Vec<HeadRun>> {
    let mut out = Vec::new();
    for (i, runner) in runners.iter().enumerate() {
        let cases = detection.tests_for(runner.name());
        if cases.is_empty() {
            continue;
        }
        let req = RunRequest {
            worktree: &head.path,
            selection: Selection::Tests(&cases),
            fail_fast: false,
            timeout: Some(timeout),
            deadline: crate::deadline::Deadline::NONE,
            scratch: &session.run_dir.join("logs"),
        };
        let files: Vec<String> = coverage
            .iter()
            .filter(|(r, _)| *r == i)
            .map(|(_, f)| f.clone())
            .collect();
        let dir = session.run_dir.join(&format!("coverage-{i}"));
        let (run, coverage) = crate::coverage::run_head(runner, &req, &dir, &files)?;
        let error = runner.head_error(&run, &head.path);
        let results = cases
            .iter()
            .map(|c| {
                if error.is_some() {
                    return CaseResult::NotRun;
                }
                if run.timed_out {
                    return CaseResult::Failed(Failure {
                        kind: FailureKind::Exception,
                        exception_type: None,
                        message: format!("the head run timed out after {}s", timeout.as_secs()),
                    });
                }
                match run.result_for(c, &runner.config.cwd) {
                    CaseResult::NotRun if run.runner_error.is_some() => {
                        CaseResult::Failed(Failure {
                            kind: FailureKind::Exception,
                            exception_type: None,
                            message: run.runner_error.clone().unwrap_or_default(),
                        })
                    }
                    other => other,
                }
            })
            .collect();
        out.push(HeadRun {
            runner: i,
            cases,
            results,
            run,
            error,
            coverage,
        });
    }
    Ok(out)
}

/// The prove tier proper: one TestResult per changed test.
pub fn prove(
    session: &Session,
    runners: &[Runner],
    detection: &Detection,
    heads: &[HeadRun],
    base: &Worktree,
) -> anyhow::Result<Vec<TestResult>> {
    let head_files = session.git.list_files(&session.head_tree)?;
    let mut base_files = session.git.list_files(&session.base_sha)?;
    for (_, path) in &detection.test_paths {
        base_files.insert(path.clone());
    }
    let read_head = |p: &str| {
        session
            .git
            .read_blob(&session.head_tree, p)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    let read_base = |p: &str| std::fs::read_to_string(base.path.join(p)).ok();

    let mut results = Vec::new();
    for head in heads {
        let runner = &runners[head.runner];
        let aliases = imports::ts_aliases(&runner.config.cwd, &read_head);
        let trees = Trees {
            head: &head_files,
            base: &base_files,
            read_head: &read_head,
            read_base: &read_base,
            aliases: &aliases,
        };
        let mut settled: Vec<Option<(Verdict, String)>> =
            static_verdicts(session, runner, head, &trees)?
                .into_iter()
                .map(|message| message.map(|m| (Verdict::MissingSymbol, m)))
                .collect();
        let mut absent: BTreeMap<&str, Option<String>> = BTreeMap::new();
        for case in &head.cases {
            if !absent.contains_key(case.file.as_str()) {
                let message = absent_on_base(session, detection, &base_files, &case.file)?;
                absent.insert(&case.file, message);
            }
        }
        for (i, case) in head.cases.iter().enumerate() {
            if let Some(message) = &absent[case.file.as_str()] {
                settled[i] = Some((Verdict::MissingSymbol, message.clone()));
            }
        }
        let mut green = head.green();
        green.retain(|c| absent[c.file.as_str()].is_none());
        let base_run = if green.is_empty() {
            None
        } else {
            Some(run_base(
                session,
                runner,
                detection,
                head,
                green,
                base,
                &mut settled,
            )?)
        };
        for (i, case) in head.cases.iter().enumerate() {
            let status = head.status(i);
            let mut result = TestResult {
                id: case.id.clone(),
                runner: runner.name().to_string(),
                file: case.file.clone(),
                line: case.line,
                name: case.display_name(),
                head: status,
                verdict: None,
                exception_type: None,
                message: None,
            };
            match status {
                HeadStatus::Red => {
                    if let CaseResult::Failed(f) = &head.results[i] {
                        result.exception_type = f.exception_type.clone();
                        result.message = Some(f.message.clone());
                    }
                }
                HeadStatus::Skipped => result.verdict = Some(Verdict::Skipped),
                HeadStatus::NoResult => {
                    result.verdict = Some(Verdict::NoResult);
                    result.message = Some("the selection executed no test on head".to_string());
                }
                HeadStatus::Green => {
                    if let Some((verdict, message)) = &settled[i] {
                        result.verdict = Some(*verdict);
                        result.message = (!message.is_empty()).then(|| message.clone());
                    } else if let Some(run) = &base_run {
                        let (verdict, failure) =
                            classify_base(run, &head.run, case, &runner.config.cwd);
                        result.verdict = Some(verdict);
                        if let Some(f) = failure {
                            result.exception_type = f.exception_type;
                            result.message = Some(f.message);
                        }
                    }
                }
            }
            results.push(result);
        }
    }
    Ok(results)
}

/// Runs the head-green changed tests on base. A Rust test that does not compile against
/// base stops its whole target from building, so each round removes the test code that the
/// compile errors fall in, sets aside the tests that need it as missing symbols, and builds
/// again. When a round can remove nothing, each file whose test code still has errors loses
/// all of its test code, and its tests have no result. The run ends with the build error
/// when no test code holds one.
///
/// `settled` gets the verdict and message of each test that the final run does not decide.
fn run_base(
    session: &Session,
    runner: &Runner,
    detection: &Detection,
    head: &HeadRun,
    mut selected: Vec<TestCase>,
    base: &Worktree,
    settled: &mut [Option<(Verdict, String)>],
) -> anyhow::Result<BaseRun> {
    let timeout = head.run.duration * 3 + Duration::from_secs(10);
    let run_tests = |tests: &[TestCase]| {
        runner.run_keeping_finished(&RunRequest {
            worktree: &base.path,
            selection: Selection::Tests(tests),
            fail_fast: false,
            timeout: Some(timeout),
            deadline: crate::deadline::Deadline::NONE,
            scratch: &session.run_dir.join("logs"),
        })
    };
    // The files whose test code base has from head, with what is left of head's text.
    let mut files: Vec<(&str, String)> = Vec::new();
    if runner.config.kind == RunnerKind::Cargo {
        let mut paths: Vec<&str> = detection.rust_sources.iter().map(String::as_str).collect();
        paths.extend(detection.test_paths.iter().map(|(_, p)| p.as_str()));
        paths.retain(|p| Lang::of(p) == Some(Lang::Rust));
        paths.sort();
        paths.dedup();
        for path in paths {
            files.push((path, read_head(session, path)?));
        }
    }
    let mut stubbed = false;
    // Once base has a stub, the tests that passed in a run where no test reached one, and
    // the tests that passed in another run.
    let mut passed: BTreeSet<String> = BTreeSet::new();
    let mut early: BTreeSet<String> = BTreeSet::new();
    // Whether a run with a stub timed out.
    let mut timed_out = false;
    let mut settle = |case: &TestCase, verdict: Verdict, message: &str| {
        if let Some(i) = head.cases.iter().position(|c| c == case) {
            settled[i] = Some((verdict, message.to_string()));
        }
    };
    loop {
        let run = run_tests(&selected)?;
        if run.compile_errors.is_empty() {
            let cwd = &runner.config.cwd;
            if !stubbed {
                return explain_failures(run, &selected, &head.run, cwd, run_tests);
            }
            // A test that reached a stub stopped there, and can leave a state behind that
            // makes another test fail, or pass when it expects a panic. So the others run
            // again without it, until no test reaches one.
            let result = |case: &TestCase| finished(&run, case, &head.run, cwd);
            let reached = selected
                .iter()
                .any(|c| matches!(result(c), CaseResult::Failed(f) if is_stub(&f)));
            let mut failed = false;
            selected.retain(|case| {
                match result(case) {
                    // Without the poison, each test of a shared fixture would take a run.
                    CaseResult::Failed(f) if is_stub(&f) || (reached && is_poison(&f)) => {
                        settle(case, Verdict::MissingSymbol, &f.message);
                        return false;
                    }
                    CaseResult::NotRun if run.timed_out => {
                        if !passed.contains(&case.id) {
                            settle(case, Verdict::Timeout, TIMED_OUT);
                        }
                        return false;
                    }
                    CaseResult::Passed if reached => {
                        early.insert(case.id.clone());
                    }
                    CaseResult::Passed => {
                        settle(case, Verdict::PassesOnBase, "");
                        passed.insert(case.id.clone());
                    }
                    // The stub or the tests set aside can be why the results differ.
                    CaseResult::Failed(f) if !reached && early.contains(&case.id) => {
                        let message = format!(
                            "the test passed on base beside a broken helper, and failed without it: {}",
                            f.message
                        );
                        settle(case, Verdict::NoResult, &message);
                        return false;
                    }
                    CaseResult::Failed(_) | CaseResult::NotRun => failed = true,
                    CaseResult::Skipped => {}
                }
                true
            });
            // A run that timed out does not say why a test failed, and one more run without the
            // tests that did not finish can.
            let again = match run.timed_out {
                true => (reached || failed) && !std::mem::replace(&mut timed_out, true),
                false => reached,
            };
            if !again || selected.is_empty() {
                if run.timed_out {
                    for case in selected.iter().filter(|c| !passed.contains(&c.id)) {
                        settle(case, Verdict::Timeout, TIMED_OUT);
                    }
                }
                return Ok(BaseRun { run, rerun: None });
            }
            continue;
        }
        let mut removed = false;
        let mut stuck: Vec<(&str, &CompileError)> = Vec::new();
        for i in 0..files.len() {
            let (file, text) = &files[i];
            let rust_source = detection.rust_sources.iter().any(|f| f == file);
            let compiled = std::fs::read_to_string(base.path.join(*file)).unwrap_or_default();
            let errors = errors_in_test_code(&run.compile_errors, file, &compiled, rust_source);
            let Some(first) = errors.first() else {
                continue;
            };
            let Some((blame, without)) =
                removal(session, &files, file, &errors, &compiled, rust_source)?
            else {
                return Ok(BaseRun { run, rerun: None });
            };
            for test in &blame.tests {
                selected.retain(|c| {
                    let set_aside = test.is(c, file);
                    if set_aside {
                        settle(c, Verdict::MissingSymbol, &test.message);
                    }
                    !set_aside
                });
            }
            if without == *text {
                stuck.push((*file, *first));
                continue;
            }
            stubbed |= !blame.functions.is_empty();
            write_base_copy(session, detection, base, file, &without)?;
            files[i].1 = without;
            removed = true;
        }
        if !removed {
            for (file, error) in &stuck {
                let message = format!(
                    "the build failed:\n{}:{}: {}",
                    error.file, error.line, error.message
                );
                selected.retain(|c| {
                    if c.file == *file {
                        settle(c, Verdict::NoResult, &message);
                    }
                    c.file != *file
                });
                // Base's own test code stays out too: another file's test could call an
                // older version of a helper there, and fail for a reason that says nothing
                // about the change.
                let rust_source = detection.rust_sources.iter().any(|f| f == file);
                let source = if rust_source {
                    session.git.read_blob(&session.base_sha, file)?
                } else {
                    None
                };
                let source = String::from_utf8_lossy(&source.unwrap_or_default()).into_owned();
                let without = lang::rust::without_tests(&source);
                let compiled = std::fs::read_to_string(base.path.join(file)).unwrap_or_default();
                if loses_acting_code(&compiled, &without, rust_source)
                    || uncovers_used_name(session, &files, file, (&compiled, &without))?
                {
                    return Ok(BaseRun { run, rerun: None });
                }
                base.write(file, without.as_bytes())?;
            }
            files.retain(|(file, _)| !stuck.iter().any(|(s, _)| s == file));
        }
        if selected.is_empty() || (!removed && stuck.is_empty()) {
            return Ok(BaseRun { run, rerun: None });
        }
    }
}

const TIMED_OUT: &str = "the base run timed out";

fn is_stub(failure: &Failure) -> bool {
    failure.message.starts_with(lang::rust::STUB)
}

/// Whether a test failed on a lock or a `LazyLock` that a panic poisoned.
fn is_poison(failure: &Failure) -> bool {
    failure.message.contains("oison")
}

/// The base run, and a second run that says why tests failed in a run that timed out.
struct BaseRun {
    run: TestRun,
    rerun: Option<TestRun>,
}

impl BaseRun {
    fn result_for(&self, case: &TestCase, head: &TestRun, cwd: &str) -> CaseResult {
        let result = finished(&self.run, case, head, cwd);
        if unexplained(&result)
            && let Some(rerun) = self.rerun.as_ref().filter(|r| !r.setup_failed())
            && let CaseResult::Failed(failure) = rerun.result_for(case, cwd)
        {
            return CaseResult::Failed(failure);
        }
        result
    }
}

/// The result of `case` in `run`. A run that timed out may have cut a parametrized test off
/// between two of its parameters, so there it passes only with as many as on head. For
/// pytest and vitest, `run` already leaves out a test with parameters that did not finish.
fn finished(run: &TestRun, case: &TestCase, head: &TestRun, cwd: &str) -> CaseResult {
    let result = run.result_for(case, cwd);
    let cut_off = run.timed_out
        && !matches!(result, CaseResult::Failed(_))
        && run.outcomes_for(case, cwd).len() < head.outcomes_for(case, cwd).len();
    if cut_off { CaseResult::NotRun } else { result }
}

fn unexplained(result: &CaseResult) -> bool {
    matches!(result, CaseResult::Failed(f) if f.message.is_empty())
}

/// unittest and libtest say why a test failed only after the last one, so a run that timed
/// out never says it. This runs the tests that finished once more, under the same timeout.
/// The ones that passed run too, since a later test can depend on what they leave behind.
fn explain_failures(
    run: TestRun,
    selected: &[TestCase],
    head: &TestRun,
    cwd: &str,
    run_tests: impl Fn(&[TestCase]) -> anyhow::Result<TestRun>,
) -> anyhow::Result<BaseRun> {
    let results = selected.iter().map(|c| (c, finished(&run, c, head, cwd)));
    let (tests, results): (Vec<TestCase>, Vec<CaseResult>) = results
        .filter(|(_, result)| !matches!(result, CaseResult::NotRun))
        .map(|(case, result)| (case.clone(), result))
        .unzip();
    let rerun = if run.timed_out && results.iter().any(unexplained) {
        Some(run_tests(&tests)?)
    } else {
        None
    };
    Ok(BaseRun { run, rerun })
}

/// The errors that fall in test code of `file`, whose base copy is `compiled`. Removing
/// tests cannot fix any other error, such as one in base's own source code.
fn errors_in_test_code<'a>(
    errors: &'a [CompileError],
    file: &str,
    compiled: &str,
    rust_source: bool,
) -> Vec<&'a CompileError> {
    let spans = rust_source.then(|| lang::rust::test_spans(compiled));
    errors
        .iter()
        .filter(|e| same_file(&e.file, file))
        .filter(|e| match &spans {
            Some(spans) => spans.iter().any(|(s, end)| (*s..=*end).contains(&e.line)),
            None => true,
        })
        .collect()
}

/// What `errors` blame in `file`, and what is left of its text in `files` without that. A
/// broken function stays, with a panic as its body. None when a remaining test
/// could fail on base only because titer removed that code.
fn removal(
    session: &Session,
    files: &[(&str, String)],
    file: &str,
    errors: &[&CompileError],
    compiled: &str,
    rust_source: bool,
) -> anyhow::Result<Option<(Blame, String)>> {
    let text = files
        .iter()
        .find(|(f, _)| *f == file)
        .map_or("", |(_, text)| text);
    let blame = blame(errors, compiled, rust_source);
    let Some(stubbed) = lang::rust::with_stubs(text, &blame.functions, !rust_source) else {
        return Ok(None);
    };
    let without = blame.remove_from(&stubbed, rust_source);
    if loses_acting_code(&stubbed, &without, rust_source)
        || uncovers_used_name(session, files, file, (&stubbed, &without))?
    {
        return Ok(None);
    }
    Ok(Some((blame, without)))
}

/// Whether `after` lacks test code of `before` that acts on code which never names it.
fn loses_acting_code(before: &str, after: &str, rust_source: bool) -> bool {
    let mut left = lang::rust::acting_on_others(after, !rust_source);
    lang::rust::acting_on_others(before, !rust_source)
        .iter()
        .any(|piece| match left.iter().position(|l| l == piece) {
            Some(i) => {
                left.swap_remove(i);
                false
            }
            None => true,
        })
}

/// Whether the second text of `file` lacks an item of the first that hid something else of
/// its name from code that is left, in this file or another.
fn uncovers_used_name(
    session: &Session,
    files: &[(&str, String)],
    file: &str,
    (before, after): (&str, &str),
) -> anyhow::Result<bool> {
    let crate_root = Path::new(file)
        .parent()
        .is_some_and(|dir| dir.ends_with("tests") && !dir.iter().any(|part| part == "src"));
    let uses = |text: &str, pattern: &str| {
        Regex::new(&format!("(?m){pattern}")).is_ok_and(|re| re.is_match(text))
    };
    for item in lang::rust::removed_hiding(before, after, crate_root) {
        let pattern = &item.used_elsewhere;
        let can_use = |path: &str| match &item.only_in {
            None => true,
            Some(modules) => path
                .split('/')
                .any(|part| modules.contains(part.trim_end_matches(".rs"))),
        };
        let mut others = files.iter().filter(|(f, _)| *f != file && can_use(f));
        if uses(after, &item.used_here) || others.any(|(_, text)| uses(text, pattern)) {
            return Ok(true);
        }
        let mut paths: Vec<String> = match &item.only_in {
            None => vec!["*.rs".to_string()],
            Some(modules) => modules
                .iter()
                .flat_map(|m| {
                    [
                        format!(":(glob)**/{m}.rs"),
                        format!(":(glob)**/{m}/**/*.rs"),
                    ]
                })
                .collect(),
        };
        if paths.is_empty() {
            continue;
        }
        paths.push(format!(":(exclude){file}"));
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        if session.git.grep_any(&session.base_sha, pattern, &paths)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What one file's compile errors blame on base.
#[derive(Default)]
struct Blame {
    tests: Vec<BlamedTest>,
    /// Unresolved import paths outside every test.
    imports: Vec<String>,
    /// Functions outside every test, such as helpers.
    functions: Vec<lang::rust::BrokenFunction>,
    /// The text of other test data that does not compile, such as a table.
    data: Vec<String>,
}

/// A test that needs what base lacks, with its first error.
struct BlamedTest {
    suite: Vec<String>,
    name: String,
    message: String,
}

impl BlamedTest {
    fn is(&self, case: &TestCase, file: &str) -> bool {
        case.file == file && case.name == self.name && case.suite == self.suite
    }
}

impl Blame {
    /// `text` without the blamed tests, imports, and data.
    fn remove_from(&self, text: &str, rust_source: bool) -> String {
        let without = remove_tests(text, &self.tests);
        let imports: Vec<&str> = self.imports.iter().map(String::as_str).collect();
        let without = lang::rust::remove_imports(&without, &imports);
        lang::refs::without_declarations(Lang::Rust, &without, &self.data, rust_source)
    }
}

/// An error inside a test blames that test. An error in test data outside every test, such
/// as a table row or a helper that uses what only head has, blames the data, the data that
/// reads it, and the tests that read either. Any other error outside every test, such as in
/// a `use`, blames the tests that name what it reports missing. An import that no test names
/// stays: it can be a trait, and without it a method call could resolve to another method.
fn blame(errors: &[&CompileError], compiled: &str, rust_source: bool) -> Blame {
    let defs = lang::find_tests(Lang::Rust, compiled, PythonStyle::Pytest);
    let holds = |d: &lang::TestDef, e: &CompileError| (d.line..=d.end_line).contains(&e.line);
    let mut messages: BTreeMap<usize, String> = BTreeMap::new();
    let mut blame = Blame::default();
    let mut add = |tests: &mut dyn Iterator<Item = usize>, error: &CompileError| {
        for i in tests {
            messages.entry(i).or_insert_with(|| error.message.clone());
        }
    };
    let (inside, outside): (Vec<&CompileError>, Vec<&CompileError>) = errors
        .iter()
        .partition(|e| defs.iter().any(|d| holds(d, e)));
    for e in inside {
        add(&mut (0..defs.len()).filter(|i| holds(&defs[*i], e)), e);
    }
    for e in &outside {
        let function = lang::rust::function_at(compiled, e.line, &e.message);
        let removed = function.is_none();
        let (readers, texts) = lang::refs::readers_of_data_at(
            Lang::Rust,
            compiled,
            &defs,
            e.line,
            rust_source,
            removed,
        );
        add(&mut readers.into_iter(), e);
        match function {
            Some(function) => blame.functions.push(function),
            None => blame.data.extend(texts),
        }
    }
    for e in &outside {
        // An unresolved import names a path; the test uses it by the name or alias the file
        // imports it as.
        let import = unresolved_import(&e.message);
        let names = match &import {
            Some(path) => lang::rust::local_names(compiled, path),
            None => missing_name(&e.message).into_iter().collect(),
        };
        let mut users = (0..defs.len())
            .filter(|i| {
                let text = &compiled[defs[*i].start_byte..defs[*i].end_byte];
                names.iter().any(|name| mentions(text, name))
            })
            .peekable();
        if users.peek().is_some() {
            blame.imports.extend(import);
        }
        add(&mut users, e);
    }
    blame.tests = messages
        .into_iter()
        .map(|(i, message)| BlamedTest {
            suite: defs[i].suite.clone(),
            name: defs[i].name.clone(),
            message,
        })
        .collect();
    blame
}

static BACKTICKED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`]+)`").unwrap());

/// The name a compile error reports missing: the last path segment of its first quoted
/// name, `mul` for "unresolved import `demo::mul`".
fn missing_name(message: &str) -> Option<String> {
    let quoted = BACKTICKED.captures(message)?.get(1)?.as_str();
    let last = quoted.rsplit("::").next().unwrap_or(quoted);
    let name: String = last
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty()).then_some(name)
}

/// The path an `unresolved import` error names, such as `demo::new_api`.
fn unresolved_import(message: &str) -> Option<String> {
    if !message.contains("unresolved import") {
        return None;
    }
    let quoted = BACKTICKED.captures(message)?.get(1)?.as_str();
    Some(quoted.trim_start_matches("::").to_string())
}

fn mentions(text: &str, name: &str) -> bool {
    Regex::new(&format!(r"\b{}\b", regex::escape(name))).is_ok_and(|re| re.is_match(text))
}

/// `source` without `tests`.
fn remove_tests(source: &str, tests: &[BlamedTest]) -> String {
    let mut spans: Vec<(usize, usize)> = lang::find_tests(Lang::Rust, source, PythonStyle::Pytest)
        .into_iter()
        .filter(|d| tests.iter().any(|t| t.name == d.name && t.suite == d.suite))
        .map(|d| (d.start_byte, d.end_byte))
        .collect();
    spans.sort();
    let mut out = source.to_string();
    for (start, end) in spans.into_iter().rev() {
        out.replace_range(start..end, "");
    }
    out
}

/// Writes head's tests for `file` into the base worktree: the whole file for a test path,
/// or base's source with head's test items spliced in for a Rust source file.
fn write_base_copy(
    session: &Session,
    detection: &Detection,
    base: &Worktree,
    file: &str,
    head_text: &str,
) -> anyhow::Result<()> {
    // A file that is test code throughout, such as one under `#![cfg(test)]`, goes over
    // whole, helpers and all.
    if !detection.rust_sources.iter().any(|f| f == file) || lang::rust::is_test_only(head_text) {
        return base.write(file, head_text.as_bytes());
    }
    let Some(original) = session.git.read_blob(&session.base_sha, file)? else {
        return Ok(());
    };
    let original = String::from_utf8_lossy(&original);
    let spliced =
        lang::rust::splice_tests(&original, head_text).unwrap_or_else(|| original.to_string());
    base.write(file, spliced.as_bytes())
}

/// Why a changed test in `file` cannot run on base: the file is a Rust source file that
/// base lacks, so there is no file to splice the test into.
fn absent_on_base(
    session: &Session,
    detection: &Detection,
    base_files: &HashSet<String>,
    file: &str,
) -> anyhow::Result<Option<String>> {
    if !detection.rust_sources.iter().any(|f| f == file)
        || base_files.contains(file)
        || lang::rust::is_test_only(&read_head(session, file)?)
    {
        return Ok(None);
    }
    Ok(Some(format!("{file} does not exist on base")))
}

/// Splices head's test items into base's copy of each changed Rust source file. Base's
/// source code stays, so the tests run against it.
pub fn splice_rust_sources(
    session: &Session,
    detection: &Detection,
    base: &Worktree,
) -> anyhow::Result<()> {
    for file in &detection.rust_sources {
        let head_text = read_head(session, file)?;
        write_base_copy(session, detection, base, file, &head_text)?;
    }
    Ok(())
}

/// The static import check's message for each changed test, when it imports a name that
/// only head has.
fn static_verdicts(
    session: &Session,
    runner: &Runner,
    head: &HeadRun,
    trees: &Trees,
) -> anyhow::Result<Vec<Option<String>>> {
    let mut out = vec![None; head.cases.len()];
    let mut files: Vec<&str> = head.cases.iter().map(|c| c.file.as_str()).collect();
    files.dedup();
    for file in files {
        let Some(lang) = Lang::of(file) else { continue };
        let source = read_head(session, file)?;
        let missing = imports::missing_imports(&runner.config, file, &source, trees);
        if missing.is_empty() {
            continue;
        }
        let style = crate::detect::python_style(runner.config.kind);
        let spans: Vec<(u32, u32)> = lang::find_tests(lang, &source, style)
            .iter()
            .map(|t| (t.line, t.end_line))
            .collect();
        for (i, case) in head.cases.iter().enumerate() {
            if case.file != file {
                continue;
            }
            let span = spans
                .iter()
                .copied()
                .find(|(s, e)| (*s..=*e).contains(&case.line))
                .unwrap_or((case.line, case.end_line));
            if let Some(m) = imports::affecting(lang, &source, &missing, span, &spans) {
                out[i] = Some(m.message.clone());
            }
        }
    }
    Ok(out)
}

fn classify_base(
    base: &BaseRun,
    head: &TestRun,
    case: &TestCase,
    cwd: &str,
) -> (Verdict, Option<Failure>) {
    let run = &base.run;
    let result = base.result_for(case, head, cwd);
    if run.setup_failed() && result != CaseResult::Skipped {
        return classify_setup(run);
    }
    match result {
        CaseResult::Passed => (Verdict::PassesOnBase, None),
        CaseResult::Skipped => (Verdict::Skipped, None),
        CaseResult::NotRun if run.timed_out => (
            Verdict::Timeout,
            Some(Failure {
                kind: FailureKind::Exception,
                exception_type: None,
                message: TIMED_OUT.to_string(),
            }),
        ),
        CaseResult::NotRun => (
            Verdict::NoResult,
            Some(Failure {
                kind: FailureKind::Exception,
                exception_type: None,
                message: run
                    .runner_error
                    .clone()
                    .unwrap_or_else(|| "the selection executed no test on base".to_string()),
            }),
        ),
        // The reason can be a name that only head has, which is not proof.
        CaseResult::Failed(f)
            if run.timed_out && f.kind == FailureKind::Exception && f.message.is_empty() =>
        {
            let message =
                "the test failed on base, but the base run timed out before the runner said why";
            (
                Verdict::Timeout,
                Some(Failure {
                    message: message.to_string(),
                    ..f
                }),
            )
        }
        CaseResult::Failed(f) => (classify_failure(&f), Some(f)),
    }
}

/// The verdict for every test of a base run whose setup failed. No test ran, so the failure
/// proves nothing.
fn classify_setup(run: &TestRun) -> (Verdict, Option<Failure>) {
    /// How vitest names an import that the module does not export.
    static MISSING_EXPORT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"__vite_ssr_import_\d+__\.[\w$]+\)? is not a (function|constructor)").unwrap()
    });
    let failure = run.file_errors.first().map(|e| e.failure.clone());
    match failure {
        Some(f)
            if classify_failure(&f) == Verdict::MissingSymbol
                || MISSING_EXPORT.is_match(&f.message) =>
        {
            (Verdict::MissingSymbol, Some(f))
        }
        Some(f) => {
            let message = format!("no test ran on base: {}", f.message);
            (Verdict::NoResult, Some(Failure { message, ..f }))
        }
        None => (Verdict::NoResult, None),
    }
}

/// pytest's messages start with the exception type.
static MISSING_MESSAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)
        ^(AttributeError:\s)?module\s'[^']+'\shas\sno\sattribute
        | unexpected\skeyword\sargument
        | Cannot\sfind\smodule
        | Failed\sto\s(resolve|load)\s(import|url)
        | does\snot\sprovide\san\sexport\snamed
        | is\snot\sexported\sby
        | Cannot\sfind\spackage",
    )
    .unwrap()
});

/// Classifies a base failure. A name or module that only head has is a missing symbol, not
/// proof; any other exception counts as the code under test failing.
pub fn classify_failure(failure: &Failure) -> Verdict {
    let short = failure
        .exception_type
        .as_deref()
        .map(|t| t.rsplit('.').next().unwrap_or(t));
    let missing = matches!(short, Some("ImportError" | "ModuleNotFoundError"))
        || (matches!(
            short,
            Some("AttributeError" | "TypeError" | "SyntaxError" | "Error") | None
        ) && MISSING_MESSAGE.is_match(&failure.message));
    if missing {
        Verdict::MissingSymbol
    } else if failure.kind == FailureKind::Assertion {
        Verdict::Assertion
    } else {
        Verdict::Exception
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{Status, TestOutcome};

    fn failure(kind: FailureKind, ty: Option<&str>, message: &str) -> Failure {
        Failure {
            kind,
            exception_type: ty.map(str::to_string),
            message: message.to_string(),
        }
    }

    #[test]
    fn a_failure_that_a_stopped_run_does_not_explain_is_not_proof() {
        let case = TestCase {
            runner: "py".to_string(),
            file: "test_app.py".to_string(),
            line: 1,
            end_line: 2,
            suite: Vec::new(),
            name: "test_new".to_string(),
            id: "test_app.test_new".to_string(),
            skip: false,
        };
        let run = |message: &str| TestRun {
            outcomes: vec![TestOutcome {
                id: Some(case.id.clone()),
                file: String::new(),
                suite: Vec::new(),
                name: case.name.clone(),
                line: None,
                status: Status::Failed(failure(FailureKind::Exception, None, message)),
            }],
            file_errors: Vec::new(),
            timed_out: true,
            past_deadline: false,
            duration: Duration::ZERO,
            max_rss_bytes: 0,
            runner_error: None,
            compile_errors: Vec::new(),
            incomplete: false,
        };
        let verdict = |rerun: Option<TestRun>| {
            let base = BaseRun {
                run: run(""),
                rerun,
            };
            classify_base(&base, &run(""), &case, ".").0
        };

        assert_eq!(verdict(None), Verdict::Timeout);
        assert_eq!(verdict(Some(run(""))), Verdict::Timeout);
        assert_eq!(verdict(Some(run("boom"))), Verdict::Exception);
    }

    #[test]
    fn classifies_base_failures() {
        use FailureKind::*;
        let cases = [
            (
                failure(Assertion, Some("AssertionError"), "1 != 2"),
                Verdict::Assertion,
            ),
            (
                failure(Exception, Some("KeyError"), "'exclude'"),
                Verdict::Exception,
            ),
            (
                failure(
                    Exception,
                    Some("pytz.exceptions.UnknownTimeZoneError"),
                    "'X'",
                ),
                Verdict::Exception,
            ),
            (
                failure(Exception, Some("ImportError"), "cannot import name 'x'"),
                Verdict::MissingSymbol,
            ),
            (
                failure(
                    Exception,
                    Some("ModuleNotFoundError"),
                    "No module named 'x'",
                ),
                Verdict::MissingSymbol,
            ),
            (
                failure(
                    Exception,
                    Some("AttributeError"),
                    "module 'app.core' has no attribute 'x'",
                ),
                Verdict::MissingSymbol,
            ),
            (
                failure(
                    Exception,
                    Some("AttributeError"),
                    "AttributeError: module 'app.core' has no attribute 'x'",
                ),
                Verdict::MissingSymbol,
            ),
            (
                failure(
                    Exception,
                    Some("AttributeError"),
                    "AttributeError: 'NoneType' object has no attribute 'x'",
                ),
                Verdict::Exception,
            ),
            (
                failure(
                    Exception,
                    Some("AttributeError"),
                    "'NoneType' object has no attribute 'x'",
                ),
                Verdict::Exception,
            ),
            (
                failure(
                    Exception,
                    Some("TypeError"),
                    "f() got an unexpected keyword argument 'tz'",
                ),
                Verdict::MissingSymbol,
            ),
            (
                failure(Exception, Some("TypeError"), "unsupported operand"),
                Verdict::Exception,
            ),
            (
                failure(
                    Exception,
                    None,
                    "Cannot find module './storedBoolean' imported from x",
                ),
                Verdict::MissingSymbol,
            ),
            (
                failure(
                    Exception,
                    Some("Error"),
                    "Failed to resolve import \"./x\" from \"a.ts\"",
                ),
                Verdict::MissingSymbol,
            ),
            (
                failure(
                    Exception,
                    Some("SyntaxError"),
                    "The requested module './a' does not provide an export named 'b'",
                ),
                Verdict::MissingSymbol,
            ),
            (
                failure(
                    Exception,
                    Some("TypeError"),
                    "Cannot read properties of undefined",
                ),
                Verdict::Exception,
            ),
        ];
        for (f, expected) in cases {
            assert_eq!(classify_failure(&f), expected, "{f:?}");
        }
    }
}
