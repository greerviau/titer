//! pytest: select by node id, parse `--junitxml`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Instant;

use regex::Regex;
use serde::Deserialize;

use crate::xml;

use super::{
    Failure, FailureKind, FileError, RunRequest, Runner, Selection, Status, TestOutcome, TestRun,
    cwd_relative, output_tail, same_file,
};

/// `path::Class::Nested::test_name`, with `path` relative to the runner's cwd.
pub fn node_id(rel: &str, suite: &[String], name: &str) -> String {
    let mut id = rel.to_string();
    for part in suite.iter().map(String::as_str).chain([name]) {
        id.push_str("::");
        id.push_str(part);
    }
    id
}

/// A plugin that writes each result to a file when its test has finished. It loads into
/// pytest through `-p`.
const STREAM: &str = include_str!("pytest_stream.py");

pub fn run(runner: &Runner, req: &RunRequest) -> anyhow::Result<TestRun> {
    run_with(runner, req, false)
}

/// Runs the selection and keeps the results of the tests that finished when the run reaches
/// its timeout.
pub fn run_keeping_finished(runner: &Runner, req: &RunRequest) -> anyhow::Result<TestRun> {
    run_with(runner, req, true)
}

fn run_with(runner: &Runner, req: &RunRequest, mut stream: bool) -> anyhow::Result<TestRun> {
    let mut selectors: Vec<String> = match req.selection {
        Selection::Tests(cases) => cases.iter().map(|c| c.id.clone()).collect(),
        Selection::Files(files) => files
            .iter()
            .map(|f| cwd_relative(f, &runner.config.cwd))
            .collect(),
        Selection::Suite => Vec::new(),
    };
    selectors.dedup();
    // pytest reports absolute paths under the real path of its working directory.
    let real = |path: PathBuf| path.canonicalize().unwrap_or(path);
    let cwd = real(runner.cwd_in(req.worktree));
    let worktree = real(req.worktree.to_path_buf());
    let mut file_errors: Vec<FileError> = Vec::new();
    let mut attempt = 0;
    // Parsing between attempts counts against the timeout too.
    let started = Instant::now();
    loop {
        attempt += 1;
        let junit = req.scratch.join(format!("junit-{}.xml", unique()));
        let mut args = vec![
            "-p".to_string(),
            "no:cacheprovider".to_string(),
            "-o".to_string(),
            "junit_family=xunit1".to_string(),
            format!("--junitxml={}", junit.display()),
            // The report's paths are relative to rootdir, which pytest prints in its header
            // unless the command or the config makes it quiet.
            "--verbosity=0".to_string(),
            // A prefix from the config would look like a part of the tests' paths.
            "--junit-prefix=".to_string(),
            "--continue-on-collection-errors".to_string(),
        ];
        if req.fail_fast {
            args.push("-x".to_string());
        }
        let plugin = format!("titer_stream_{}", unique());
        let plugin_dir = req.scratch.join(&plugin);
        if stream {
            std::fs::create_dir_all(&plugin_dir)?;
            let was_set = match runner.inherited_python_path() {
                Some(_) => "True",
                None => "False",
            };
            let source = format!("PYTHONPATH_WAS_SET = {was_set}\n{STREAM}");
            std::fs::write(plugin_dir.join(format!("{plugin}.py")), source)?;
            args.extend(["-p".to_string(), plugin.clone()]);
        }
        args.extend(selectors.iter().cloned());
        let mut cmd = runner.command(req.worktree, &args);
        if stream {
            cmd.env("PYTHONPATH", runner.python_path(&plugin_dir));
        }
        let out = runner.exec(cmd, req, started.elapsed())?;
        let spent = started.elapsed();
        let xml = std::fs::read_to_string(&junit).unwrap_or_default();
        let _ = std::fs::remove_file(&junit);
        let streamed =
            std::fs::read_to_string(plugin_dir.join("results.jsonl")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&plugin_dir);
        let (cases, rootdirs) = if out.timed_out && !streamed.is_empty() {
            // The header can be lost when titer stops pytest.
            (parse_stream(&streamed), stream_rootdirs(&streamed))
        } else {
            let headers = ROOTDIR.captures_iter(&out.stdout);
            (
                parse_junit(&xml),
                headers.map(|c| PathBuf::from(&c[1])).collect(),
            )
        };
        let parsed = read_cases(
            cases,
            &selected_files(&selectors),
            &cwd,
            &worktree,
            rootdirs,
        );
        file_errors.extend(parsed.file_errors.iter().cloned());

        // pytest aborts the whole run when a selected node id is missing or its file fails to
        // import. Drop those selectors and run the rest again.
        let text = format!("{}\n{}", out.stdout, out.stderr);
        // The command may ignore PYTHONPATH, as `python -I` does.
        if stream && text.contains(&format!("Error importing plugin \"{plugin}\"")) {
            stream = false;
            attempt -= 1;
            continue;
        }
        let bad = unresolved_selectors(&text, &selectors, &cwd);
        if out.exit_code == Some(4) && !bad.is_empty() && attempt <= selectors.len() {
            selectors.retain(|s| !bad.contains(s));
            if !selectors.is_empty() {
                continue;
            }
        }
        // Exit code 5 is a run that found no tests.
        let skipped_all = parsed.outcomes.iter().all(|o| o.status == Status::Skipped);
        let no_results = match &parsed.internal_error {
            Some(_) => skipped_all,
            None => parsed.outcomes.is_empty(),
        };
        let runner_error = (no_results
            && file_errors.is_empty()
            && !out.timed_out
            && bad.is_empty()
            && !matches!(out.exit_code, Some(0 | 5)))
        .then(|| output_tail(&out));
        // A conftest that fails to load stops pytest before it writes the junit file, and
        // every selected test fails with it.
        if parsed.outcomes.is_empty()
            && file_errors.is_empty()
            && !out.timed_out
            && text.contains("while loading conftest")
        {
            let failure = failure_from("", &text);
            let files: Vec<String> = match req.selection {
                Selection::Tests(cases) => cases
                    .iter()
                    .map(|c| cwd_relative(&c.file, &runner.config.cwd))
                    .collect(),
                Selection::Files(files) => files
                    .iter()
                    .map(|f| cwd_relative(f, &runner.config.cwd))
                    .collect(),
                Selection::Suite => vec!["conftest.py".to_string()],
            };
            for file in files {
                file_errors.push(FileError {
                    file: format!("./{file}"),
                    failure: failure.clone(),
                });
            }
        }
        file_errors.extend(parsed.internal_error.or_else(|| {
            // A hook that fails before the session starts leaves no junit file.
            runner_error.as_ref().and_then(|_| printed_error(&text))
        }));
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

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The internal error that pytest printed in `text`.
fn printed_error(text: &str) -> Option<FileError> {
    let lines = text.lines();
    let traceback: Vec<&str> = lines
        .filter_map(|l| l.strip_prefix("INTERNALERROR> "))
        .collect();
    (!traceback.is_empty()).then(|| internal_error(&traceback.join("\n")))
}

/// An error in pytest itself or in a hook, from its Python traceback, which ends with the
/// exception.
fn internal_error(traceback: &str) -> FileError {
    let error = traceback
        .lines()
        .rfind(|l| TYPED.is_match(l))
        .or_else(|| traceback.lines().rfind(|l| !l.trim().is_empty()))
        .unwrap_or("internal error");
    FileError {
        file: "pytest::internal".to_string(),
        failure: failure_from(error, ""),
    }
}

static UNRESOLVED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^ERROR: (not found:|found no collectors for|file or directory not found:) (.+)$",
    )
    .unwrap()
});

/// Selectors that pytest reported as not found or uncollectable. pytest gives them as they
/// were passed or with an absolute path.
fn unresolved_selectors(text: &str, selectors: &[String], cwd: &Path) -> Vec<String> {
    let split = |s: &str| {
        let (path, test) = s.split_once("::").unwrap_or((s, ""));
        (path.to_string(), test.to_string())
    };
    let files = selected_files(selectors);
    let mut bad = Vec::new();
    for caps in UNRESOLVED.captures_iter(text) {
        // A missing file names only its first selector, but every selector in it is bad.
        let whole_file = caps[1].starts_with("file or directory");
        let (path, test) = split(caps[2].trim_end());
        let inside = path.strip_prefix(&format!("{}/", cwd.display()));
        let inside = inside.unwrap_or(&path);
        // The command can run pytest under another path, such as a container's.
        let mut ends = files.iter().filter(|f| same_file(&path, f));
        let file = match (
            files.iter().find(|f| *f == inside),
            ends.next(),
            ends.next(),
        ) {
            (Some(file), _, _) | (None, Some(file), None) => file,
            _ => continue,
        };
        for selector in selectors {
            let (selected, name) = split(selector);
            if selected == *file && (whole_file || name == test) && !bad.contains(selector) {
                bad.push(selector.clone());
            }
        }
    }
    bad
}

/// The files of `selectors`, without repeats.
fn selected_files(selectors: &[String]) -> Vec<String> {
    let mut files: Vec<String> = selectors
        .iter()
        .map(|s| {
            s.split_once("::")
                .map_or(s.as_str(), |(file, _)| file)
                .to_string()
        })
        .collect();
    files.sort();
    files.dedup();
    files
}

static ROOTDIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^rootdir: (.+?)(?:, (?:configfile|inifile|testpaths): .*)?\r?$").unwrap()
});

/// The rootdir of the run that reported `cases`. Pytest can run more than once in one command,
/// or inside a test, and only the right rootdir is sure to have every file of the report.
fn rootdir_of(cases: &[Case], mut rootdirs: Vec<PathBuf>) -> Option<PathBuf> {
    rootdirs.sort();
    rootdirs.dedup();
    if rootdirs.len() > 1 {
        rootdirs.retain(|root| cases.iter().all(|c| root.join(&c.file).exists()));
    }
    (rootdirs.len() == 1).then(|| rootdirs.remove(0))
}

/// The selected files of a run, and the paths that pytest gives them in its report.
struct Files {
    /// Each file relative to the runner's cwd, and its path relative to pytest's rootdir.
    files: Vec<(String, String)>,
    /// False when pytest did not say what its rootdir is, or ran under another path, such as a
    /// container's.
    rooted: bool,
}

impl Files {
    fn new(
        selected: &[String],
        cwd: &Path,
        worktree: &Path,
        rootdir: Option<&Path>,
        cases: &[Case],
    ) -> Self {
        let root = rootdir.unwrap_or(cwd);
        let files = selected
            .iter()
            .map(|file| (file.clone(), relative(&cwd.join(file), root)));
        let mut files = Files {
            files: files.collect(),
            rooted: true,
        };
        // The command can add files of its own, so a report that has none of the selected ones
        // can still be about this worktree.
        let ours = |case: &Case| {
            let file = root.join(&case.file).canonicalize();
            file.is_ok_and(|f| f.is_file() && f.starts_with(worktree))
        };
        files.rooted =
            rootdir.is_some() && cases.iter().any(|c| files.defining(c).is_some() || ours(c));
        files
    }

    /// The file that defines the test of `case`.
    fn defining(&self, case: &Case) -> Option<&str> {
        let mut fits = self.files.iter().filter(|(file, path)| {
            if self.rooted {
                *path == case.file
            } else {
                !case.file.is_empty() && same_file(&case.file, file)
            }
        });
        match (fits.next(), fits.next()) {
            (Some((file, _)), None) => Some(file),
            _ => None,
        }
    }

    /// The selected file and the classes that hold the test of `case`, or `None` when that is
    /// not certain.
    fn place(&self, case: &Case) -> Option<(&str, Vec<String>)> {
        let file = self.defining(case)?;
        // The classname has the module that pytest collected the test from. It is another one
        // when that module imports the test or inherits it.
        let own = case
            .classname
            .strip_prefix(&module(&case.file))
            .filter(|rest| rest.is_empty() || rest.starts_with('.'));
        // It has no module for a file that did not load, or for one outside rootdir.
        let no_module = case.classname.is_empty() || case.classname.starts_with('.');
        let rest = own.or(no_module.then_some(case.classname.as_str()))?;
        Some((file, classes(rest)))
    }
}

fn classes(dotted: &str) -> Vec<String> {
    let parts = dotted.split('.').filter(|part| !part.is_empty());
    parts.map(str::to_string).collect()
}

/// `path` relative to `root`, with `..` where it is outside, as pytest gives it.
fn relative(path: &Path, root: &Path) -> String {
    let shared = path
        .components()
        .zip(root.components())
        .take_while(|(a, b)| a == b)
        .count();
    let up = root.components().skip(shared).map(|_| "..".into());
    let down = path.components().skip(shared);
    let parts: Vec<_> = up
        .chain(down.map(|c| c.as_os_str().to_string_lossy()))
        .collect();
    parts.join("/")
}

/// A file's name in the `classname` of its tests.
fn module(path: &str) -> String {
    path.strip_suffix(".py").unwrap_or(path).replace('/', ".")
}

#[derive(Debug, Default)]
struct Parsed {
    outcomes: Vec<TestOutcome>,
    file_errors: Vec<FileError>,
    /// An exception in pytest itself or in a hook, which the report gives as a test case.
    internal_error: Option<FileError>,
}

#[derive(Debug, Default, Deserialize)]
struct Case {
    classname: String,
    name: String,
    file: String,
    /// The result element of a test that did not pass: its tag, message, and text.
    result: Option<(String, String, String)>,
}

/// The lines that [`STREAM`] wrote. A line that was cut off while it was written is left out,
/// and so is a test that has not failed but has parameters that did not finish.
fn parse_stream(lines: &str) -> Vec<Case> {
    let mut unfinished: HashSet<(String, String)> = HashSet::new();
    let mut finished: Vec<Case> = Vec::new();
    for case in lines
        .lines()
        .filter_map(|l| serde_json::from_str::<Case>(l).ok())
    {
        let key = (case.classname.clone(), case.name.clone());
        if matches!(&case.result, Some((tag, _, _)) if tag == "pending") {
            unfinished.insert(key);
        } else {
            unfinished.remove(&key);
            finished.push(case);
        }
    }
    let cut_off: HashSet<(&str, &str)> = unfinished
        .iter()
        .map(|(class, name)| (class.as_str(), without_params(name)))
        .collect();
    let cut_off =
        |case: &Case| cut_off.contains(&(case.classname.as_str(), without_params(&case.name)));
    finished
        .into_iter()
        .filter(|case| {
            let failed = matches!(&case.result, Some((tag, _, _)) if tag != "skipped");
            failed || !cut_off(case)
        })
        .collect()
}

/// The rootdirs that [`STREAM`] wrote, one for each time that the command ran pytest.
fn stream_rootdirs(lines: &str) -> Vec<PathBuf> {
    #[derive(Deserialize)]
    struct Root {
        rootdir: PathBuf,
    }
    let roots = lines
        .lines()
        .filter_map(|l| serde_json::from_str::<Root>(l).ok());
    roots.map(|r| r.rootdir).collect()
}

fn without_params(name: &str) -> &str {
    name.split_once('[').map_or(name, |(test, _)| test)
}

fn parse_junit(xml: &str) -> Vec<Case> {
    let mut cases = Vec::new();
    let mut current: Option<Case> = None;
    // The result element whose text we are reading: (tag, message).
    let mut open: Option<(String, String)> = None;
    let mut text = String::new();
    for event in xml::events(xml) {
        match event {
            xml::Event::Start { name, attrs, empty } if name == "testcase" => {
                if let Some(case) = current.take() {
                    cases.push(case);
                }
                let get = |k| xml::attr(&attrs, k).unwrap_or_default().to_string();
                let case = Case {
                    classname: get("classname"),
                    name: get("name"),
                    file: get("file"),
                    result: None,
                };
                if empty {
                    cases.push(case);
                } else {
                    current = Some(case);
                }
            }
            xml::Event::Start { name, attrs, empty }
                if matches!(name.as_str(), "failure" | "error" | "skipped") =>
            {
                let message = xml::attr(&attrs, "message").unwrap_or_default().to_string();
                if empty {
                    if let Some(case) = current.as_mut() {
                        case.result.get_or_insert((name, message, String::new()));
                    }
                } else {
                    open = Some((name, message));
                    text.clear();
                }
            }
            xml::Event::Text(t) if open.is_some() => text.push_str(&t),
            xml::Event::End(name) if matches!(name.as_str(), "failure" | "error" | "skipped") => {
                if let (Some((tag, message)), Some(case)) = (open.take(), current.as_mut()) {
                    case.result
                        .get_or_insert((tag, message, std::mem::take(&mut text)));
                }
            }
            xml::Event::End(name) if name == "testcase" => {
                if let Some(case) = current.take() {
                    cases.push(case);
                }
            }
            _ => {}
        }
    }
    if let Some(case) = current.take() {
        cases.push(case);
    }
    cases
}

/// The results in `cases`, for a run of the `selected` files, or of the whole suite when
/// there are none. `rootdirs` are the dirs that pytest's paths can be relative to.
fn read_cases(
    cases: Vec<Case>,
    selected: &[String],
    cwd: &Path,
    worktree: &Path,
    rootdirs: Vec<PathBuf>,
) -> Parsed {
    let rootdir = rootdir_of(&cases, rootdirs);
    let files = Files::new(selected, cwd, worktree, rootdir.as_deref(), &cases);
    let mut parsed = Parsed::default();
    for case in cases {
        let (file, suite) = match files.place(&case) {
            Some((file, suite)) => (format!("./{file}"), suite),
            None => {
                let reported = match case.file.as_str() {
                    "" => format!("{}.py", case.name.replace('.', "/")),
                    file => file.to_string(),
                };
                let suite = suite_from(&case.classname, &reported);
                if selected.is_empty() {
                    (reported, suite)
                } else {
                    // Matches no selected file.
                    (format!("./?/{reported}"), suite)
                }
            }
        };
        finish(case, file, suite, &mut parsed);
    }
    parsed
}

fn finish(case: Case, file: String, suite: Vec<String>, parsed: &mut Parsed) {
    if case.classname == "pytest"
        && case.name == "internal"
        && let Some((tag, message, text)) = &case.result
        && tag == "error"
        && message == "internal error"
    {
        parsed.internal_error = Some(internal_error(text));
        return;
    }
    if case.classname.is_empty()
        && let Some((tag, message, text)) = &case.result
        && tag == "error"
        && message == "collection failure"
    {
        parsed.file_errors.push(FileError {
            file,
            failure: failure_from(message, text),
        });
        return;
    }
    let status = match &case.result {
        None => Status::Passed,
        Some((tag, _, _)) if tag == "skipped" => Status::Skipped,
        Some((_, message, text)) => Status::Failed(failure_from(message, text)),
    };
    let name = without_params(&case.name).to_string();
    parsed.outcomes.push(TestOutcome {
        id: None,
        suite,
        file,
        name,
        line: None,
        status,
    });
}

/// The classes in `classname` after the module, such as `["TestX", "TestNested"]` for
/// `tests.test_a.TestX.TestNested` in `tests/test_a.py`.
fn suite_from(classname: &str, file: &str) -> Vec<String> {
    let stem = file
        .rsplit('/')
        .next()
        .unwrap_or(file)
        .trim_end_matches(".py");
    let parts: Vec<&str> = classname.split('.').collect();
    match parts.iter().rposition(|p| *p == stem) {
        Some(i) => parts[i + 1..].iter().map(|p| p.to_string()).collect(),
        None => Vec::new(),
    }
}

static LOCATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\S.*:\d+: ([A-Za-z_][\w.]*)$").unwrap());
static TYPED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z_][\w.]*(?:Error|Exception|Exit|Failed|Warning|Interrupt|Iteration)):")
        .unwrap()
});

/// What pytest prints between an exception and the one raised while it was handled.
const CHAINS: [&str; 2] = [
    "During handling of the above exception, another exception occurred:",
    "The above exception was the direct cause of the following exception:",
];

/// The failure that pytest reports in `text`. Of a chain of exceptions, only the last one
/// failed the test.
fn failure_from(message: &str, text: &str) -> Failure {
    let mut lines: Vec<&str> = text.lines().collect();
    if let Some(i) = lines.iter().rposition(|l| CHAINS.contains(&l.trim())) {
        lines.drain(..=i);
    }
    let e_lines: Vec<&str> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("E ").map(str::trim))
        .collect();
    let exception_type = lines
        .iter()
        .rev()
        .find(|l| !l.trim().is_empty())
        .and_then(|l| LOCATION.captures(l))
        .map(|c| c[1].to_string())
        .or_else(|| TYPED.captures(message).map(|c| c[1].to_string()))
        .or_else(|| {
            e_lines
                .iter()
                .rev()
                .find_map(|l| TYPED.captures(l).map(|c| c[1].to_string()))
        });
    let detail = if e_lines.is_empty() {
        message.to_string()
    } else {
        e_lines
            .iter()
            .take(6)
            .copied()
            .collect::<Vec<_>>()
            .join("\n")
    };
    let kind = match exception_type.as_deref() {
        Some(t) if is_assertion(t) => FailureKind::Assertion,
        None if message.starts_with("assert ") => FailureKind::Assertion,
        _ => FailureKind::Exception,
    };
    Failure {
        kind,
        exception_type,
        message: detail,
    }
}

fn is_assertion(exception_type: &str) -> bool {
    let short = exception_type.rsplit('.').next().unwrap_or(exception_type);
    matches!(short, "AssertionError" | "Failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_ids_join_the_suite() {
        assert_eq!(
            node_id("tests/t.py", &["A".into(), "B".into()], "test_x"),
            "tests/t.py::A::B::test_x"
        );
        assert_eq!(node_id("t.py", &[], "test_x"), "t.py::test_x");
    }

    #[test]
    fn suite_comes_from_the_classname_after_the_module() {
        assert_eq!(
            suite_from("tests.test_a.TestX.TestN", "tests/test_a.py"),
            vec!["TestX", "TestN"]
        );
        assert_eq!(suite_from("test_a", "test_a.py"), Vec::<String>::new());
    }

    #[test]
    fn paths_are_relative_to_rootdir() {
        let rel = |path: &str, root: &str| relative(Path::new(path), Path::new(root));
        assert_eq!(rel("/w/tests/a.py", "/w"), "tests/a.py");
        assert_eq!(rel("/w/tests/a.py", "/w/api/b"), "../../tests/a.py");
    }

    #[test]
    fn the_header_gives_rootdir() {
        for line in [
            "rootdir: /my w",
            "rootdir: /my w, configfile: pytest.ini, testpaths: tests",
            "rootdir: /my w, inifile: ",
        ] {
            let text = format!("platform linux\n{line}\nplugins: cov\nrootdir: /other\n");
            assert_eq!(&ROOTDIR.captures(&text).unwrap()[1], "/my w");
        }
    }

    fn placed(rootdir: Option<&str>, files: &[&str], classname: &str, file: &str) -> String {
        let case = Case {
            classname: classname.to_string(),
            name: "test_a".to_string(),
            file: file.to_string(),
            result: None,
        };
        let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
        let worktree = Path::new("/w");
        let rootdirs = rootdir.map(PathBuf::from).into_iter().collect();
        let parsed = read_cases(vec![case], &files, worktree, worktree, rootdirs);
        node_id(&parsed.outcomes[0].file, &parsed.outcomes[0].suite, "")
    }

    #[test]
    fn a_rootdir_from_another_machine_matches_files_by_their_ending() {
        let place =
            |files: &[&str], class: &str, file: &str| placed(Some("/app"), files, class, file);
        assert_eq!(
            place(&["tests/a.py"], "api.tests.a.A", "api/tests/a.py"),
            "./tests/a.py::A::"
        );
        assert_eq!(
            place(&["tests/a.py", "x/tests/a.py"], "tests.a", "tests/a.py"),
            "./?/tests/a.py::"
        );
        // Another file imports the test.
        assert_eq!(
            place(&["tests/a.py"], "tests.b", "tests/a.py"),
            "./?/tests/a.py::"
        );
    }

    #[test]
    fn unresolved_selectors_match_absolute_reports() {
        let text = "ERROR: not found: /w/api/tests/test_a.py::nope\n(no match)\nERROR: found no collectors for /w/api/tests/test_b.py::test_b\n";
        let selectors = vec![
            "tests/test_a.py::nope".to_string(),
            "tests/test_b.py::test_b".to_string(),
            "tests/test_c.py::test_c".to_string(),
        ];
        assert_eq!(
            unresolved_selectors(text, &selectors, Path::new("/w/api")),
            selectors[..2].to_vec()
        );
        assert_eq!(
            unresolved_selectors(text, &selectors, Path::new("/elsewhere")),
            selectors[..2].to_vec()
        );
    }
}
