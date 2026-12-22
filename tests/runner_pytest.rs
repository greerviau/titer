mod common;

use common::{Fixture, fixture_python};
use titer::config::Config;
use titer::deadline::Deadline;
use titer::runner::{CaseResult, FailureKind, RunRequest, Runner, Selection, TestCase};

const APP: &str = "def get(d):\n    return d[\"exclude\"]\n";

const TESTS: &str = r#"import pytest
from pkg.app import get


class TestX:
    class TestNested:
        def test_n(self):
            assert 1 == 1

    def test_ok(self):
        assert get({"exclude": 1}) == 1

    def test_assert(self):
        assert get({"exclude": 1}) == 2

    def test_exc(self):
        get({})


def test_skip():
    pytest.skip("not today")


@pytest.mark.parametrize("x", [1, 2])
def test_param(x):
    assert x == 1
"#;

const BROKEN: &str = "from pkg.app import missing_name\n\n\ndef test_b():\n    pass\n";

fn runner(cwd: &str) -> Runner {
    let toml = format!(
        "[[runner]]\nkind = \"pytest\"\ncwd = \"{cwd}\"\ncommand = [\"{}\", \"-m\", \"pytest\"]\n",
        fixture_python()
    );
    Runner::new(Config::parse(&toml).unwrap().runners.remove(0))
}

fn case(runner: &Runner, file: &str, suite: &[&str], name: &str) -> TestCase {
    let suite: Vec<String> = suite.iter().map(|s| s.to_string()).collect();
    TestCase {
        runner: runner.name().to_string(),
        file: file.to_string(),
        line: 1,
        end_line: 1,
        id: runner.test_id(file, &suite, name, 1),
        suite,
        name: name.to_string(),
        skip: false,
    }
}

fn repo(prefix: &str) -> Fixture {
    let repo = Fixture::new();
    repo.write(&format!("{prefix}pkg/__init__.py"), "")
        .write(&format!("{prefix}pkg/app.py"), APP)
        .write(&format!("{prefix}tests/test_a.py"), TESTS)
        .write(&format!("{prefix}tests/test_b.py"), BROKEN);
    repo
}

#[test]
fn reports_green_red_skipped_and_not_run_per_test() {
    let repo = repo("");
    let runner = runner(".");
    let cases = vec![
        case(
            &runner,
            "tests/test_a.py",
            &["TestX", "TestNested"],
            "test_n",
        ),
        case(&runner, "tests/test_a.py", &["TestX"], "test_ok"),
        case(&runner, "tests/test_a.py", &["TestX"], "test_assert"),
        case(&runner, "tests/test_a.py", &["TestX"], "test_exc"),
        case(&runner, "tests/test_a.py", &[], "test_skip"),
        case(&runner, "tests/test_a.py", &[], "test_param"),
        case(&runner, "tests/test_a.py", &[], "test_missing"),
        case(&runner, "tests/test_b.py", &[], "test_b"),
        case(&runner, "tests/test_gone.py", &[], "test_gone"),
    ];
    let scratch = repo.scratch().join("run");

    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast: false,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &scratch,
        })
        .unwrap();

    let results: Vec<CaseResult> = cases.iter().map(|c| run.result_for(c, ".")).collect();
    assert_eq!(results[0], CaseResult::Passed);
    assert_eq!(results[1], CaseResult::Passed);
    let CaseResult::Failed(assertion) = &results[2] else {
        panic!("{:?}", results[2])
    };
    assert_eq!(assertion.kind, FailureKind::Assertion);
    assert_eq!(assertion.exception_type.as_deref(), Some("AssertionError"));
    assert!(
        assertion.message.contains("assert 1 == 2"),
        "{}",
        assertion.message
    );
    let CaseResult::Failed(exception) = &results[3] else {
        panic!("{:?}", results[3])
    };
    assert_eq!(exception.kind, FailureKind::Exception);
    assert_eq!(exception.exception_type.as_deref(), Some("KeyError"));
    assert!(
        exception.message.contains("'exclude'"),
        "{}",
        exception.message
    );
    assert_eq!(results[4], CaseResult::Skipped);
    assert!(matches!(&results[5], CaseResult::Failed(f) if f.kind == FailureKind::Assertion));
    assert_eq!(results[6], CaseResult::NotRun);
    let CaseResult::Failed(import) = &results[7] else {
        panic!("{:?}", results[7])
    };
    assert_eq!(import.exception_type.as_deref(), Some("ImportError"));
    assert!(
        import.message.contains("missing_name"),
        "{}",
        import.message
    );
    assert_eq!(run.executed(), 6);
    assert!(run.runner_error.is_none());
}

#[test]
fn a_selection_that_matches_nothing_executes_zero_tests() {
    let repo = repo("");
    let runner = runner(".");
    let cases = vec![case(&runner, "tests/test_a.py", &[], "test_nope")];
    let scratch = repo.scratch().join("run");

    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast: false,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &scratch,
        })
        .unwrap();

    assert_eq!(run.executed(), 0);
    assert_eq!(run.result_for(&cases[0], "."), CaseResult::NotRun);
}

#[test]
fn only_skips_count_as_zero_executed() {
    let repo = repo("");
    let runner = runner(".");
    let cases = vec![case(&runner, "tests/test_a.py", &[], "test_skip")];
    let scratch = repo.scratch().join("run");

    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast: false,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &scratch,
        })
        .unwrap();

    assert_eq!(run.executed(), 0);
    assert_eq!(run.result_for(&cases[0], "."), CaseResult::Skipped);
}

#[test]
fn runs_in_a_subdirectory_cwd_and_stops_at_the_first_failure() {
    let repo = repo("api/");
    let runner = runner("api");
    let cases = vec![
        case(&runner, "api/tests/test_a.py", &["TestX"], "test_assert"),
        case(&runner, "api/tests/test_a.py", &["TestX"], "test_exc"),
    ];
    let scratch = repo.scratch().join("run");

    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast: true,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &scratch,
        })
        .unwrap();

    assert!(matches!(
        run.result_for(&cases[0], "api"),
        CaseResult::Failed(_)
    ));
    assert_eq!(run.result_for(&cases[1], "api"), CaseResult::NotRun);
}

#[test]
fn whole_files_and_the_suite_select_every_test() {
    let repo = repo("");
    let runner = runner(".");
    let scratch = repo.scratch().join("run");
    let files = vec!["tests/test_a.py".to_string()];

    let by_file = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Files(&files),
            fail_fast: false,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &scratch,
        })
        .unwrap();
    let suite = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Suite,
            fail_fast: false,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &scratch,
        })
        .unwrap();

    assert_eq!(by_file.executed(), 6);
    assert_eq!(suite.executed(), 6);
    assert_eq!(suite.file_errors.len(), 1);
}

#[test]
fn a_conftest_that_fails_to_load_fails_the_selected_tests() {
    let repo = repo("");
    repo.write(
        "tests/conftest.py",
        "raise RuntimeError(\"titer canary\")\n",
    );
    let runner = runner(".");
    let cases = vec![case(&runner, "tests/test_a.py", &["TestX"], "test_ok")];
    let scratch = repo.scratch().join("run");

    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast: true,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &scratch,
        })
        .unwrap();

    let CaseResult::Failed(failure) = run.result_for(&cases[0], ".") else {
        panic!("{run:?}")
    };
    assert_eq!(failure.exception_type.as_deref(), Some("RuntimeError"));
}

#[test]
fn retries_share_one_timeout() {
    let repo = repo("");
    // The first attempt sleeps 1.5 s, which leaves room for a slow pytest startup on a loaded
    // machine, and drops the missing test. The retry hangs, so only the timeout ends it: a
    // shared timeout stops the run near 4 s, a fresh one only after attempt one plus 4 s.
    let loads = repo.scratch().join("loads");
    repo.write(
        "tests/conftest.py",
        &format!(
            "import os, time\n\npath = {:?}\nretry = os.path.exists(path)\nopen(path, 'a').write('x')\ntime.sleep(60 if retry else 1.5)\n",
            loads.display().to_string()
        ),
    );
    let runner = runner(".");
    let cases = vec![
        case(&runner, "tests/test_a.py", &["TestX"], "test_ok"),
        case(&runner, "tests/test_a.py", &[], "test_nope"),
    ];
    let scratch = repo.scratch().join("run");
    let started = std::time::Instant::now();

    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast: false,
            timeout: Some(std::time::Duration::from_millis(4000)),
            deadline: Deadline::NONE,
            scratch: &scratch,
        })
        .unwrap();

    let elapsed = started.elapsed();
    assert!(run.timed_out, "{run:?}");
    assert_eq!(
        std::fs::read_to_string(&loads).unwrap(),
        "xx",
        "the retry did not start"
    );
    assert!(
        elapsed < std::time::Duration::from_millis(5500),
        "the retry restarted the timeout: {elapsed:?}"
    );
}

/// Runs the first test of `tests/test_a.py`, which fails, and of `nested/tests/test_a.py`,
/// which passes, both under `prefix`, with more `args` in the command. Returns their results.
fn same_named_files(repo: &Fixture, prefix: &str, cwd: &str, args: &[&str]) -> [CaseResult; 2] {
    for dir in ["tests/", "nested/", "nested/tests/"] {
        repo.write(&format!("{prefix}{dir}__init__.py"), "");
    }
    let files = ["tests/test_a.py", "nested/tests/test_a.py"].map(|f| format!("{prefix}{f}"));
    repo.write(
        &files[0],
        "class TestA:\n    def test_a(self):\n        assert 1 == 2\n",
    )
    .write(
        &files[1],
        "class TestA:\n    def test_a(self):\n        pass\n",
    );
    let mut runner = runner(cwd);
    runner
        .config
        .command
        .extend(args.iter().map(|a| a.to_string()));
    let cases = files.map(|f| case(&runner, &f, &["TestA"], "test_a"));
    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast: false,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &repo.scratch().join("run"),
        })
        .unwrap();
    cases.map(|c| run.result_for(&c, cwd))
}

fn assert_each_file_keeps_its_result(results: [CaseResult; 2]) {
    assert!(matches!(results[0], CaseResult::Failed(_)), "{results:?}");
    assert_eq!(results[1], CaseResult::Passed);
}

#[test]
fn files_whose_paths_have_the_same_ending_keep_their_results() {
    let repo = Fixture::new();
    assert_each_file_keeps_its_result(same_named_files(&repo, "", ".", &[]));
}

#[test]
fn files_keep_their_results_when_rootdir_is_above_the_cwd() {
    let repo = Fixture::new();
    repo.write("pytest.ini", "[pytest]\n");
    assert_each_file_keeps_its_result(same_named_files(&repo, "api/", "api", &[]));
}

#[test]
fn files_keep_their_results_when_rootdir_is_below_the_cwd() {
    let repo = Fixture::new();
    repo.write("api/pytest.ini", "[pytest]\n");
    assert_each_file_keeps_its_result(same_named_files(&repo, "api/", ".", &[]));
}

#[test]
fn files_keep_their_results_when_rootdir_is_beside_the_tests() {
    let repo = Fixture::new();
    repo.write("config/pytest.ini", "[pytest]\n");
    let args = ["-c", "config/pytest.ini"];
    assert_each_file_keeps_its_result(same_named_files(&repo, "", ".", &args));
}

#[test]
fn a_missing_test_does_not_drop_one_of_its_name_in_another_file() {
    let repo = Fixture::new();
    repo.write(
        "pytest.ini",
        "[pytest]\naddopts = --import-mode=importlib\n",
    )
    .write("my tests/test_a.py", "")
    .write("nested/my tests/test_a.py", "def test_a():\n    pass\n");
    let runner = runner(".");
    let cases = ["my tests/test_a.py", "nested/my tests/test_a.py"]
        .map(|f| case(&runner, f, &[], "test_a"));

    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast: false,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &repo.scratch().join("run"),
        })
        .unwrap();

    assert_eq!(run.result_for(&cases[0], "."), CaseResult::NotRun);
    assert_eq!(run.result_for(&cases[1], "."), CaseResult::Passed);
}

#[test]
fn a_file_that_does_not_load_fails_only_its_own_tests() {
    let repo = Fixture::new();
    repo.write("pytest.ini", "[pytest]\naddopts = --import-mode=importlib\n")
        .write("tests/test_a.py", "import nothing_here\n\n\ndef test_a():\n    pass\n")
        .write("nested/tests/test_a.py", "import pytest\n\n\n@pytest.mark.skip\ndef test_a():\n    pass\n\n\ndef test_b():\n    pass\n");
    let runner = runner(".");
    let cases = [
        case(&runner, "tests/test_a.py", &[], "test_a"),
        case(&runner, "nested/tests/test_a.py", &[], "test_gone"),
        case(&runner, "nested/tests/test_a.py", &[], "test_b"),
    ];

    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast: false,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &repo.scratch().join("run"),
        })
        .unwrap();

    let results = cases.each_ref().map(|c| run.result_for(c, "."));
    assert!(matches!(results[0], CaseResult::Failed(_)), "{results:?}");
    assert_eq!(results[1], CaseResult::NotRun);
    assert_eq!(results[2], CaseResult::Passed);
}

/// Writes `files`, runs the test in each with more `args` in the command, and returns the
/// results in the same order. Each file is its path, the name of its test, and its text.
fn results_of(files: &[(&str, &str, &str)], args: &[&str], fail_fast: bool) -> Vec<CaseResult> {
    let repo = Fixture::new();
    for (file, _, text) in files {
        repo.write(file, text);
    }
    let mut runner = runner(".");
    let args = args.iter().map(|a| a.to_string());
    runner.config.command.extend(args);
    let cases: Vec<TestCase> = files
        .iter()
        .map(|(file, name, _)| case(&runner, file, &[], name))
        .collect();
    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &repo.scratch().join("run"),
        })
        .unwrap();
    cases.iter().map(|c| run.result_for(c, ".")).collect()
}

const PASSES: &str = "def test_a():\n    pass\n";
const ASSERTS: &str = "def test_a():\n    assert 1 == 2\n";

#[test]
fn a_junit_prefix_does_not_move_a_result_to_another_file() {
    let results = results_of(
        &[
            ("api.tests/test_a.py", "test_a", PASSES),
            ("tests/test_a.py", "test_a", ASSERTS),
        ],
        &["--import-mode=importlib", "--junit-prefix=api"],
        false,
    );
    assert_eq!(results[0], CaseResult::Passed);
    assert!(matches!(results[1], CaseResult::Failed(_)), "{results:?}");
}

#[test]
fn a_single_result_goes_to_the_file_under_rootdir() {
    let results = results_of(
        &[
            ("tests/test_a.py", "test_a", ASSERTS),
            (
                "tests/tests/test_a.py",
                "test_b",
                "def test_b():\n    pass\n",
            ),
        ],
        &["--import-mode=importlib", "--rootdir=."],
        true,
    );
    assert!(matches!(results[0], CaseResult::Failed(_)), "{results:?}");
    assert_eq!(results[1], CaseResult::NotRun);
}

#[test]
fn files_inside_and_outside_rootdir_keep_their_results() {
    let results = results_of(
        &[
            ("api/tests/test_a.py", "test_a", ASSERTS),
            (
                "other/tests/test_b.py",
                "test_b",
                "def test_b():\n    pass\n",
            ),
        ],
        &["--rootdir=api"],
        false,
    );
    assert!(matches!(results[0], CaseResult::Failed(_)), "{results:?}");
    assert_eq!(results[1], CaseResult::Passed);
}

#[test]
fn files_with_the_same_dotted_name_keep_their_results() {
    let results = results_of(
        &[
            ("a.b/tests/test_a.py", "test_a", ASSERTS),
            ("a/b/tests/test_a.py", "test_a", PASSES),
        ],
        &["--import-mode=importlib"],
        false,
    );
    assert!(matches!(results[0], CaseResult::Failed(_)), "{results:?}");
    assert_eq!(results[1], CaseResult::Passed);
}

#[test]
fn an_imported_test_gives_no_result_to_the_file_it_comes_from() {
    let results = results_of(
        &[
            (
                "test_a.py",
                "test_a",
                "import pytest\n\n\n@pytest.fixture\ndef value():\n    return 1\n\n\ndef test_a(value):\n    assert value == 1\n",
            ),
            (
                "test_b.py",
                "test_a",
                "import pytest\nfrom test_a import test_a\n\n\n@pytest.fixture\ndef value():\n    return 2\n",
            ),
        ],
        &["-qq"],
        false,
    );
    assert_eq!(results, [CaseResult::Passed, CaseResult::NotRun]);
}

#[test]
fn without_a_header_a_result_goes_to_the_only_file_that_fits() {
    let results = results_of(
        &[
            ("tests/test_a.py", "test_a", ASSERTS),
            ("tests/test_b.py", "test_b", "def test_b():\n    pass\n"),
            (
                "nested/tests/test_b.py",
                "test_b",
                "def test_b():\n    assert 1 == 2\n",
            ),
        ],
        &["--import-mode=importlib", "--no-header"],
        false,
    );
    assert!(matches!(results[0], CaseResult::Failed(_)), "{results:?}");
    assert_eq!(results[1..], [CaseResult::NotRun, CaseResult::NotRun]);
}

#[test]
fn a_run_that_reaches_its_timeout_keeps_results_in_their_files() {
    let repo = Fixture::new();
    repo.write("api/pytest.ini", "[pytest]\n")
        .write("api/tests/__init__.py", "")
        .write("api/tests/test_a.py", ASSERTS)
        .write("api/nested/__init__.py", "")
        .write("api/nested/tests/__init__.py", "")
        .write("api/nested/tests/test_a.py", "def test_b():\n    pass\n")
        .write(
            "api/test_hang.py",
            "import time\n\n\ndef test_hang():\n    time.sleep(60)\n",
        );
    let runner = runner(".");
    let cases = [
        case(&runner, "api/tests/test_a.py", &[], "test_a"),
        case(&runner, "api/nested/tests/test_a.py", &[], "test_b"),
        case(&runner, "api/test_hang.py", &[], "test_hang"),
    ];

    let run = runner
        .run_keeping_finished(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast: false,
            timeout: Some(std::time::Duration::from_secs(5)),
            deadline: Deadline::NONE,
            scratch: &repo.scratch().join("run"),
        })
        .unwrap();

    assert!(run.timed_out);
    let results = cases.each_ref().map(|c| run.result_for(c, "."));
    assert!(matches!(results[0], CaseResult::Failed(_)), "{results:?}");
    assert_eq!(results[1], CaseResult::Passed);
    assert_eq!(results[2], CaseResult::NotRun);
}

/// Runs `test_a` of `selected`, which passes, with more `args` in the command, one of which
/// makes pytest run `other` too, where `test_a` fails. Returns the result of `selected`.
fn result_beside(selected: &str, other: &str, args: &[&str]) -> CaseResult {
    let repo = Fixture::new();
    repo.write(selected, PASSES).write(other, ASSERTS);
    result_in(&repo, selected, args)
}

/// The result of `test_a` of `selected`, with more `args` in the command.
fn result_in(repo: &Fixture, selected: &str, args: &[&str]) -> CaseResult {
    let mut runner = runner(".");
    let args = args.iter().map(|a| a.to_string());
    runner.config.command.extend(args);
    let case = case(&runner, selected, &[], "test_a");
    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(std::slice::from_ref(&case)),
            fail_fast: false,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &repo.scratch().join("run"),
        })
        .unwrap();
    run.result_for(&case, ".")
}

#[test]
fn a_file_that_the_command_adds_does_not_give_its_result_to_a_selected_one() {
    let importlib = "--import-mode=importlib";
    assert_eq!(
        result_beside(
            "a.b/tests/test_a.py",
            "a/b/tests/test_a.py",
            &[importlib, "a/b/tests"]
        ),
        CaseResult::Passed
    );
    // The added file imports its test, and both modules are `a.b.tests.test_a`.
    let repo = Fixture::new();
    repo.write("common.py", ASSERTS)
        .write("a/b/tests/test_a.py", "from common import test_a\n")
        .write("a.b/tests/test_a.py", PASSES);
    let args = [importlib, "-o", "pythonpath=.", "a/b/tests"];
    let result = result_in(&repo, "a.b/tests/test_a.py", &args);
    assert_eq!(result, CaseResult::Passed);
    // pytest stops before it runs the selected file.
    assert_eq!(
        result_beside(
            "nested/tests/test_a.py",
            "tests/test_a.py",
            &[importlib, "-x", "tests"]
        ),
        CaseResult::NotRun
    );
}

#[test]
fn a_command_that_runs_pytest_twice_keeps_results() {
    let repo = Fixture::new();
    repo.write("pytest.ini", "[pytest]\n")
        .write("api/pytest.ini", "[pytest]\n")
        .write("api/tests/test_a.py", "def test_b():\n    pass\n")
        .write("tests/test_a.py", ASSERTS)
        .write(
            "run.sh",
            &format!(
                "py={}\n$py -m pytest --collect-only api && $py -m pytest \"$@\"\n",
                fixture_python()
            ),
        );
    let mut runner = runner(".");
    runner.config.command = ["sh", "run.sh", "--import-mode=importlib"]
        .map(str::to_string)
        .to_vec();
    let cases = [
        case(&runner, "tests/test_a.py", &[], "test_a"),
        case(&runner, "api/tests/test_a.py", &[], "test_b"),
    ];
    let run = runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection: Selection::Tests(&cases),
            fail_fast: false,
            timeout: None,
            deadline: Deadline::NONE,
            scratch: &repo.scratch().join("run"),
        })
        .unwrap();
    let results = cases.each_ref().map(|c| run.result_for(c, "."));
    assert!(matches!(results[0], CaseResult::Failed(_)), "{results:?}");
    assert_eq!(results[1], CaseResult::Passed);
}
