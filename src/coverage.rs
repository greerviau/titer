//! Line coverage. The CRAP tier reads a coverage file that the repo writes. The mutate tier
//! collects the coverage of each runner's head-green changed tests itself, with the repo's
//! own command, to find the mutants that no changed test can reach.
//!
//! pytest and unittest: the changed tests run once more with `COVERAGE_PROCESS_START`, which
//! makes coverage.py's `.pth` file start coverage in the test process and in every Python
//! process it starts. vitest: the changed tests run once more with the repo's coverage
//! provider. Cargo has none.
//!
//! Coverage misses code that runs under another file name, such as source text passed to
//! `exec` or `eval`, and code in a process the tool does not start in, so the mutate tier
//! confirms each line with a sentinel before it trusts the data.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use serde_json::Value;

use crate::config::RunnerKind;
use crate::deadline::Deadline;
use crate::runner::{CaseResult, RunRequest, Runner, Selection, TestCase};
use crate::xml;

/// Line coverage per file: line number to whether any test ran it.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Coverage {
    pub files: BTreeMap<String, BTreeMap<u32, bool>>,
}

impl Coverage {
    /// Parses lcov, Cobertura XML, or coverage.py JSON, by content.
    pub fn parse(text: &str) -> anyhow::Result<Coverage> {
        let trimmed = text.trim_start();
        if trimmed.starts_with('<') {
            return Ok(parse_cobertura(text));
        }
        if trimmed.starts_with('{') {
            return parse_coverage_py(text);
        }
        if text.lines().any(|l| l.starts_with("SF:")) {
            return Ok(parse_lcov(text));
        }
        anyhow::bail!("unknown coverage format; expected lcov, Cobertura XML, or coverage.py JSON")
    }

    /// The coverage of a repo-relative file. Coverage tools write paths relative to their
    /// own root or absolute, so the longest path that ends with, or is a suffix of, the
    /// repo-relative path wins.
    pub fn for_file(&self, repo_rel: &str) -> Option<&BTreeMap<u32, bool>> {
        if let Some((_, lines)) = self
            .files
            .iter()
            .find(|(path, _)| path.trim_start_matches("./") == repo_rel)
        {
            return Some(lines);
        }
        self.files
            .iter()
            .filter(|(path, _)| {
                let path = path.trim_start_matches("./");
                path == repo_rel
                    || path.ends_with(&format!("/{repo_rel}"))
                    || repo_rel.ends_with(&format!("/{path}"))
            })
            .max_by_key(|(path, _)| path.len())
            .map(|(_, lines)| lines)
    }
}

fn parse_lcov(text: &str) -> Coverage {
    let mut coverage = Coverage::default();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("SF:") {
            current = Some(path.trim().to_string());
        } else if let Some(data) = line.strip_prefix("DA:") {
            let mut parts = data.split(',');
            let (Some(n), Some(hits), Some(file)) = (parts.next(), parts.next(), current.as_ref())
            else {
                continue;
            };
            if let (Ok(n), Ok(hits)) = (n.trim().parse::<u32>(), hits.trim().parse::<u64>()) {
                let lines = coverage.files.entry(file.clone()).or_default();
                let entry = lines.entry(n).or_insert(false);
                *entry |= hits > 0;
            }
        } else if line.starts_with("end_of_record") {
            current = None;
        }
    }
    coverage
}

fn parse_cobertura(text: &str) -> Coverage {
    let mut coverage = Coverage::default();
    let mut sources: Vec<String> = Vec::new();
    let mut in_source = false;
    let mut current: Option<String> = None;
    for event in xml::events(text) {
        match event {
            xml::Event::Start { name, attrs, .. } => match name.as_str() {
                "source" => in_source = true,
                "class" => current = xml::attr(&attrs, "filename").map(str::to_string),
                "line" => {
                    let (Some(file), Some(n), Some(hits)) = (
                        current.as_ref(),
                        xml::attr(&attrs, "number").and_then(|n| n.parse::<u32>().ok()),
                        xml::attr(&attrs, "hits").and_then(|h| h.parse::<u64>().ok()),
                    ) else {
                        continue;
                    };
                    let lines = coverage.files.entry(file.clone()).or_default();
                    *lines.entry(n).or_insert(false) |= hits > 0;
                }
                _ => {}
            },
            xml::Event::Text(t) if in_source => sources.push(t.trim().to_string()),
            xml::Event::End(name) if name == "source" => in_source = false,
            xml::Event::End(name) if name == "class" => current = None,
            _ => {}
        }
    }
    // Class filenames are relative to a <source> dir; keep both forms so either can match.
    if let Some(source) = sources.iter().find(|s| !s.is_empty()) {
        let joined: Vec<(String, BTreeMap<u32, bool>)> = coverage
            .files
            .iter()
            .filter(|(f, _)| !f.starts_with('/'))
            .map(|(f, l)| (format!("{}/{f}", source.trim_end_matches('/')), l.clone()))
            .collect();
        coverage.files.extend(joined);
    }
    coverage
}

fn parse_coverage_py(text: &str) -> anyhow::Result<Coverage> {
    let json: serde_json::Value =
        serde_json::from_str(text).context("coverage JSON does not parse")?;
    let files = json["files"]
        .as_object()
        .context("coverage JSON has no \"files\" object; expected coverage.py's `coverage json`")?;
    let mut coverage = Coverage::default();
    for (path, data) in files {
        let mut lines = BTreeMap::new();
        for (key, covered) in [("executed_lines", true), ("missing_lines", false)] {
            for n in data[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_u64())
            {
                lines.insert(n as u32, covered);
            }
        }
        coverage.files.insert(path.clone(), lines);
    }
    Ok(coverage)
}

/// The code that one run of a runner's head-green changed tests executed, keyed by
/// repo-relative path.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Executed {
    files: BTreeMap<String, FileCover>,
}

#[derive(Debug, Clone, PartialEq)]
enum FileCover {
    /// coverage.py: each measured line, by whether it ran.
    Lines(BTreeMap<u32, bool>),
    /// istanbul JSON, as vitest writes it.
    Statements(Vec<Statement>),
}

#[derive(Debug, Clone, PartialEq)]
struct Statement {
    /// 1-based line and 0-based UTF-16 column, as istanbul reports them.
    start: (u32, u32),
    /// The end, exclusive; no column means the end of the line.
    end: (u32, Option<u32>),
    ran: bool,
}

impl Executed {
    /// True only when the data shows that the tests never ran the code of an edit to
    /// `line..=end_line` of `file` that starts at byte `offset` of `source`, the file's head
    /// text. Anything the data does not measure may have run.
    pub fn never_ran(
        &self,
        file: &str,
        source: &str,
        offset: usize,
        line: u32,
        end_line: u32,
    ) -> bool {
        match self.files.get(file) {
            None => false,
            Some(FileCover::Lines(lines)) => {
                // A continuation line belongs to a statement that starts on an earlier line,
                // which the range may not include.
                lines.get(&line) == Some(&false)
                    && lines.range(line..=end_line.max(line)).all(|(_, ran)| !ran)
            }
            Some(FileCover::Statements(statements)) => {
                // Statement ranges say nothing about which part of a multi-line edit ran.
                if end_line != line || offset > source.len() || !source.is_char_boundary(offset) {
                    return false;
                }
                let line_start = source[..offset].rfind('\n').map_or(0, |i| i + 1);
                let column = source[line_start..offset].encode_utf16().count() as u32;
                let contains = |s: &&Statement| {
                    s.start <= (line, column)
                        && (s.end.0 > line
                            || (s.end.0 == line && s.end.1.is_none_or(|c| column < c)))
                };
                // The innermost statement: one that never ran ran nothing inside it.
                statements
                    .iter()
                    .filter(contains)
                    .max_by_key(|s| s.start)
                    .is_some_and(|s| !s.ran)
            }
        }
    }
}

/// The outcome of collecting coverage for one runner.
#[derive(Debug, Clone)]
pub enum Collected {
    /// The runner has no coverage tool installed, or no time was left to run it.
    Missing,
    Ready(Executed),
    /// The tool ran but its data cannot be trusted.
    Failed(String),
}

/// Runs the green changed tests `cases` once more with the runner's coverage tool in
/// `worktree`, keeping its files in `dir`. Every case must pass again, or the data may not
/// show what the mutant runs execute.
pub fn collect(
    runner: &Runner,
    worktree: &Path,
    dir: &Path,
    cases: &[TestCase],
    timeout: Duration,
    deadline: Deadline,
) -> Collected {
    if cases.is_empty() {
        return Collected::Missing;
    }
    let collected = match runner.config.kind {
        RunnerKind::Pytest | RunnerKind::Unittest => {
            collect_python(runner, worktree, dir, cases, timeout, deadline)
        }
        RunnerKind::Vitest => collect_vitest(runner, worktree, dir, cases, timeout, deadline),
        RunnerKind::Cargo => return Collected::Missing,
    };
    match collected {
        Ok(Some(executed)) => Collected::Ready(executed),
        Ok(None) => Collected::Missing,
        Err(e) => Collected::Failed(format!("{e:#}")),
    }
}

/// Fails unless every case passed.
fn all_passed(
    run: &crate::runner::TestRun,
    runner: &Runner,
    cases: &[TestCase],
) -> anyhow::Result<()> {
    if let Some(case) = cases
        .iter()
        .find(|c| run.result_for(c, &runner.config.cwd) != CaseResult::Passed)
    {
        anyhow::bail!("{} did not pass in the coverage run", case.id);
    }
    Ok(())
}

fn collect_python(
    runner: &Runner,
    worktree: &Path,
    dir: &Path,
    cases: &[TestCase],
    timeout: Duration,
    deadline: Deadline,
) -> anyhow::Result<Option<Executed>> {
    let Some(python) = python_for(runner, worktree) else {
        return Ok(None);
    };
    if !python_prefixes(runner, worktree, &python)
        .iter()
        .any(|prefix| has_coverage(prefix))
    {
        return Ok(None);
    }
    let logs = dir.join("logs");
    std::fs::create_dir_all(&logs)?;
    let rc = dir.join("coveragerc");
    let data = dir.join("data");
    // Parallel data files keep a subprocess from overwriting the test process's data, and
    // the patches save the data of subprocesses, forked children, and `os._exit`.
    // sys.monitoring costs far less than a trace function; before Python 3.12 coverage.py
    // warns and falls back to its default core.
    std::fs::write(
        &rc,
        format!(
            "[run]\nparallel = true\npatch = fork, _exit, subprocess\ncore = sysmon\ndata_file = {}\n",
            data.display()
        ),
    )?;
    let mut measured = runner.clone();
    measured.config.env.extend([
        (
            "COVERAGE_PROCESS_START".to_string(),
            rc.display().to_string(),
        ),
        ("COVERAGE_FILE".to_string(), data.display().to_string()),
    ]);
    let run = measured.run(&RunRequest {
        worktree,
        selection: Selection::Tests(cases),
        fail_fast: false,
        timeout: Some(timeout),
        deadline,
        scratch: &logs,
    })?;
    if run.past_deadline {
        return Ok(None);
    }
    all_passed(&run, runner, cases)?;
    let started = std::fs::read_dir(dir)?
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("data."));
    if !started {
        anyhow::bail!("coverage.py wrote no data");
    }
    let json = dir.join("coverage.json");
    // One process combines the data files and writes the JSON, which saves a Python start.
    let mut argv = python.clone();
    argv.extend([
        "-c".to_string(),
        "import coverage, sys; c = coverage.Coverage(config_file=sys.argv[1]); c.combine(); c.json_report(outfile=sys.argv[2])".to_string(),
        rc.display().to_string(),
        json.display().to_string(),
    ]);
    let mut cmd = runner.program(worktree, &argv);
    // COVERAGE_FILE beats the config's data_file, so an inherited one would point
    // coverage.py at data outside the run dir.
    cmd.env_remove("COVERAGE_PROCESS_START")
        .env("COVERAGE_FILE", &data);
    let out = crate::runner::run_limited(cmd, deadline.limit(Some(timeout)), &logs)?;
    if out.past_deadline {
        return Ok(None);
    }
    if !out.success() {
        anyhow::bail!(
            "coverage.py could not read its data: {}",
            crate::runner::output_tail(&out)
        );
    }
    let text = std::fs::read_to_string(&json).context("coverage.py wrote no JSON")?;
    let roots = roots(worktree);
    let mut executed = Executed::default();
    for (reported, lines) in parse_coverage_py(&text)?.files {
        if let Some(file) = repo_path(&reported, &roots, &runner.config.cwd) {
            executed.files.insert(file, FileCover::Lines(lines));
        }
    }
    Ok(Some(executed))
}

fn collect_vitest(
    runner: &Runner,
    worktree: &Path,
    dir: &Path,
    cases: &[TestCase],
    timeout: Duration,
    deadline: Deadline,
) -> anyhow::Result<Option<Executed>> {
    let cwd = runner.cwd_in(worktree);
    let installed = cwd
        .ancestors()
        .take_while(|d| d.starts_with(worktree))
        .any(|d| {
            ["coverage-v8", "coverage-istanbul"]
                .iter()
                .any(|p| d.join("node_modules/@vitest").join(p).exists())
        });
    if !installed {
        return Ok(None);
    }
    let reports = dir.join("reports");
    let logs = dir.join("logs");
    std::fs::create_dir_all(&logs)?;
    let run = crate::runner::vitest::run_with_coverage(
        runner,
        &RunRequest {
            worktree,
            selection: Selection::Tests(cases),
            fail_fast: false,
            timeout: Some(timeout),
            deadline,
            scratch: &logs,
        },
        &reports,
    )?;
    if run.past_deadline {
        return Ok(None);
    }
    all_passed(&run, runner, cases)?;
    let text = std::fs::read_to_string(reports.join("coverage-final.json"))
        .context("vitest wrote no coverage report")?;
    parse_istanbul(&text, &roots(worktree), &runner.config.cwd).map(Some)
}

/// Each file's statements from istanbul JSON. A file with a statement that has no counter
/// is left out, so the data says nothing about it.
fn parse_istanbul(text: &str, roots: &[PathBuf], cwd: &str) -> anyhow::Result<Executed> {
    let json: Value = serde_json::from_str(text).context("coverage JSON does not parse")?;
    let files = json.as_object().context("coverage JSON is not an object")?;
    let mut executed = Executed::default();
    'files: for (reported, data) in files {
        let Some(file) = repo_path(reported, roots, cwd) else {
            continue;
        };
        let (Some(map), Some(counts)) = (data["statementMap"].as_object(), data["s"].as_object())
        else {
            continue;
        };
        let pos = |p: &Value| -> Option<(u32, Option<u32>)> {
            Some((
                p["line"].as_u64()? as u32,
                p["column"].as_u64().map(|c| c as u32),
            ))
        };
        let mut statements = Vec::new();
        for (id, range) in map {
            let (Some((line, Some(column))), Some(end), Some(count)) = (
                pos(&range["start"]),
                pos(&range["end"]),
                counts.get(id).and_then(Value::as_u64),
            ) else {
                continue 'files;
            };
            statements.push(Statement {
                start: (line, column),
                end,
                ran: count > 0,
            });
        }
        executed
            .files
            .insert(file, FileCover::Statements(statements));
    }
    Ok(executed)
}

/// The repo-relative path of a path a coverage tool reported, which is absolute under one
/// of `roots` or relative to the runner's cwd.
fn repo_path(reported: &str, roots: &[PathBuf], cwd: &str) -> Option<String> {
    let path = Path::new(reported);
    if path.is_absolute() {
        return roots
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())
            .map(|rel| rel.to_string_lossy().into_owned());
    }
    let rel = reported.trim_start_matches("./");
    Some(if cwd == "." {
        rel.to_string()
    } else {
        format!("{cwd}/{rel}")
    })
}

/// The worktree root as given and as the OS resolves it, since tools report either.
fn roots(worktree: &Path) -> Vec<PathBuf> {
    let mut roots = vec![worktree.to_path_buf()];
    roots.extend(worktree.canonicalize().ok().filter(|c| c != worktree));
    roots
}

/// The argv prefix that runs the Python the runner's command runs, such as
/// `[".venv/bin/python"]` for `.venv/bin/python -m pytest` or `["uv", "run", "python"]` for
/// `uv run pytest`. None when the command does not show it.
fn python_argv(
    command: &[String],
    resolve: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<Vec<String>> {
    let module = command
        .windows(2)
        .position(|w| w[0] == "-m" && matches!(w[1].as_str(), "pytest" | "py.test" | "unittest"));
    if let Some(i) = module {
        return (i > 0).then(|| command[..i].to_vec());
    }
    let script = command.iter().position(|a| {
        matches!(
            Path::new(a).file_name().and_then(|n| n.to_str()),
            Some("pytest" | "py.test")
        )
    })?;
    if script > 0 {
        // A wrapper such as `uv run` or `poetry run` runs `python` the same way.
        let mut argv = command[..script].to_vec();
        argv.push("python".to_string());
        return Some(argv);
    }
    // An entry-point script names its interpreter on its first line.
    let text = std::fs::read_to_string(resolve(&command[0])?).ok()?;
    let shebang = text.lines().next()?.strip_prefix("#!")?.trim();
    let mut words = shebang.split_whitespace();
    let first = words.next()?;
    if Path::new(first).file_name().is_some_and(|n| n == "env") {
        return words
            .find(|w| !w.starts_with('-'))
            .map(|w| vec![w.to_string()]);
    }
    Some(vec![first.to_string()])
}

/// `program` as the runner's command would find it: relative to the runner's cwd when it
/// has a slash, else on the runner's PATH.
fn resolve(runner: &Runner, worktree: &Path, program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        return Some(runner.cwd_in(worktree).join(program));
    }
    let path = runner
        .config
        .env
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok())?;
    std::env::split_paths(&path)
        .map(|d| d.join(program))
        .find(|p| p.is_file())
}

/// The argv prefix that runs the runner's Python in `worktree`.
fn python_for(runner: &Runner, worktree: &Path) -> Option<Vec<String>> {
    python_argv(&runner.config.command, &|program| {
        resolve(runner, worktree, program)
    })
}

/// The environment dirs that the runner's Python may be in: the venv of the interpreter
/// that `python` names, or for `uv run` the `.venv` in or above the runner's cwd. titer
/// reads the installed packages rather than running Python, so a check without coverage.py
/// costs nothing.
fn python_prefixes(runner: &Runner, worktree: &Path, python: &[String]) -> Vec<PathBuf> {
    let cwd = runner.cwd_in(worktree);
    let program = Path::new(&python[0]);
    if program.file_name().is_some_and(|n| n == "uv") {
        if let Some(env) = runner
            .config
            .env
            .get("UV_PROJECT_ENVIRONMENT")
            .cloned()
            .or_else(|| std::env::var("UV_PROJECT_ENVIRONMENT").ok())
        {
            return vec![cwd.join(env)];
        }
        return cwd
            .ancestors()
            .take_while(|d| d.starts_with(worktree))
            .map(|d| d.join(".venv"))
            .collect();
    }
    if python.len() != 1 {
        return Vec::new();
    }
    // `<prefix>/bin/python`, without resolving the venv's symlink to the base interpreter.
    resolve(runner, worktree, &python[0])
        .as_deref()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(|p| vec![p.to_path_buf()])
        .unwrap_or_default()
}

/// True when `prefix` has coverage.py 7.13 or later installed, whose `.pth` file starts
/// coverage from `COVERAGE_PROCESS_START` and whose patches follow subprocesses.
fn has_coverage(prefix: &Path) -> bool {
    let libs = ["lib", "lib64"]
        .iter()
        .filter_map(|l| std::fs::read_dir(prefix.join(l)).ok())
        .flatten()
        .flatten()
        .map(|e| e.path().join("site-packages"));
    libs.filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let version = name
                .strip_prefix("coverage-")?
                .strip_suffix(".dist-info")?
                .to_string();
            let mut parts = version.split('.').map(|p| p.parse::<u32>().ok());
            Some((parts.next()??, parts.next()??))
        })
        .any(|v| v >= (7, 13))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exact_path_beats_a_longer_suffix_match() {
        let lcov = "SF:src/app.py\nDA:1,1\nend_of_record\nSF:packages/other/src/app.py\nDA:1,0\nend_of_record\n";
        let coverage = Coverage::parse(lcov).unwrap();
        assert!(coverage.for_file("src/app.py").unwrap()[&1]);
    }

    #[test]
    fn parses_each_coverage_format_into_the_same_lines() {
        let lcov = "TN:\nSF:/work/repo/src/app.py\nDA:1,1\nDA:2,0\nDA:3,4\nend_of_record\n";
        let cobertura = r#"<?xml version="1.0" ?><coverage><sources><source>/work/repo</source></sources><packages><package><classes><class filename="src/app.py"><lines><line number="1" hits="1"/><line number="2" hits="0"/><line number="3" hits="4"/></lines></class></classes></package></packages></coverage>"#;
        let coverage_py = r#"{"meta": {}, "files": {"src/app.py": {"executed_lines": [1, 3], "missing_lines": [2], "excluded_lines": []}}}"#;
        let expected: BTreeMap<u32, bool> =
            [(1, true), (2, false), (3, true)].into_iter().collect();
        for text in [lcov, cobertura, coverage_py] {
            let coverage = Coverage::parse(text).unwrap();
            assert_eq!(coverage.for_file("src/app.py"), Some(&expected), "{text}");
        }
    }

    #[test]
    fn coverage_py_lines_show_the_code_that_never_ran() {
        let text = r#"{"files": {
            "pkg/m.py": {"executed_lines": [1, 2, 4], "missing_lines": [5, 6, 9]},
            "/wt/api/lib.py": {"executed_lines": [1], "missing_lines": [2]},
            "/elsewhere/x.py": {"executed_lines": [], "missing_lines": [1]}
        }}"#;
        let roots = [PathBuf::from("/wt")];
        let mut executed = Executed::default();
        for (reported, lines) in parse_coverage_py(text).unwrap().files {
            if let Some(file) = repo_path(&reported, &roots, "api") {
                executed.files.insert(file, FileCover::Lines(lines));
            }
        }
        let never = |file: &str, line, end| executed.never_ran(file, "", 0, line, end);
        assert!(never("api/pkg/m.py", 5, 5));
        assert!(never("api/pkg/m.py", 5, 7));
        assert!(never("api/lib.py", 2, 2));
        assert!(!never("api/pkg/m.py", 4, 4));
        assert!(!never("api/pkg/m.py", 4, 5));
        // A continuation line, a file the data does not have, and one outside the worktree.
        assert!(!never("api/pkg/m.py", 7, 7));
        assert!(!never("api/pkg/n.py", 5, 5));
        assert_eq!(executed.files.len(), 2);
    }

    #[test]
    fn istanbul_statements_show_the_code_that_never_ran() {
        let source = "function f(x, y) {\n  if (x > 3) { return 3; }\n  const z = 1;\n  \u{e9}(y); return y - 1;\n}\n";
        let text = r#"{"/wt/src/m.ts": {
            "statementMap": {
                "0": {"start": {"line": 2, "column": 2}, "end": {"line": 2, "column": 26}},
                "1": {"start": {"line": 2, "column": 15}, "end": {"line": 2, "column": 24}},
                "2": {"start": {"line": 3, "column": 2}, "end": {"line": 3, "column": null}},
                "3": {"start": {"line": 4, "column": 2}, "end": {"line": 4, "column": 7}},
                "4": {"start": {"line": 4, "column": 8}, "end": {"line": 4, "column": 21}}
            },
            "s": {"0": 1, "1": 0, "2": 0, "3": 1, "4": 0}
        }, "/wt/src/n.ts": {"statementMap": {"0": {"start": {"line": 1, "column": 0}, "end": {"line": 1, "column": 5}}}, "s": {}}}"#;
        let executed = parse_istanbul(text, &[PathBuf::from("/wt")], ".").unwrap();
        let at = |needle: &str, line| {
            let offset = source.find(needle).unwrap();
            executed.never_ran("src/m.ts", source, offset, line, line)
        };
        assert!(!at("> 3", 2));
        assert!(at("3; }", 2));
        assert!(at("1;", 3));
        assert!(!at("(y)", 4));
        // The column counts UTF-16 units, so the two-byte character before it does not
        // shift the edit into another statement.
        assert!(at("- 1", 4));
        // Outside every statement, over several lines, or in a file without counters.
        assert!(!executed.never_ran("src/m.ts", source, 0, 1, 1));
        let offset = source.find("1;").unwrap();
        assert!(!executed.never_ran("src/m.ts", source, offset, 3, 4));
        assert!(!executed.never_ran("src/n.ts", "x;", 0, 1, 1));
    }

    #[test]
    fn coverage_py_counts_only_from_7_13_in_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join("lib/python3.12/site-packages");
        std::fs::create_dir_all(site.join("coverage-7.10.4.dist-info")).unwrap();
        assert!(!has_coverage(dir.path()));
        std::fs::create_dir_all(site.join("coverage-7.17.5.dist-info")).unwrap();
        assert!(has_coverage(dir.path()));
        assert!(!has_coverage(&dir.path().join("missing")));
    }

    #[test]
    fn the_python_comes_from_the_command() {
        let none = |_: &str| None;
        let argv = |c: &[&str]| -> Vec<String> { c.iter().map(|s| s.to_string()).collect() };
        assert_eq!(
            python_argv(&argv(&[".venv/bin/python", "-m", "pytest", "-x"]), &none),
            Some(argv(&[".venv/bin/python"]))
        );
        assert_eq!(
            python_argv(&argv(&["uv", "run", "python", "-m", "unittest"]), &none),
            Some(argv(&["uv", "run", "python"]))
        );
        assert_eq!(
            python_argv(&argv(&["uv", "run", "--no-sync", "pytest"]), &none),
            Some(argv(&["uv", "run", "--no-sync", "python"]))
        );
        assert_eq!(python_argv(&argv(&["make", "test"]), &none), None);
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("pytest");
        std::fs::write(&script, "#!/opt/venv/bin/python3\nimport sys\n").unwrap();
        let resolve = |_: &str| Some(script.clone());
        assert_eq!(
            python_argv(&argv(&["pytest"]), &resolve),
            Some(argv(&["/opt/venv/bin/python3"]))
        );
        std::fs::write(&script, "#!/usr/bin/env -S python3\n").unwrap();
        assert_eq!(
            python_argv(&argv(&["pytest"]), &resolve),
            Some(argv(&["python3"]))
        );
    }
}
