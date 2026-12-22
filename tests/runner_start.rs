//! A runner that fails on head without a result for any test: the gate says so, with the
//! runner's error, and does not blame the changed tests.

mod common;

use common::{Fixture, assert_schema_valid, fixture_node_modules, fixture_python, stdout_json};
use serde_json::Value;

fn check(repo: &Fixture, args: &[&str]) -> (Option<i32>, Value) {
    let output = repo.titer(&[&["check", "--json", "--base", "main"], args].concat());
    let report = stdout_json(&output);
    assert_schema_valid(&report);
    (output.status.code(), report)
}

/// Asserts that prove stops with one reason, which names `runner` and holds `error`, and that
/// no changed test is red.
fn assert_no_results(repo: &Fixture, runner: &str, error: &str) -> String {
    let (code, report) = check(repo, &["--only", "prove"]);
    assert_eq!(code, Some(2), "{report:#}");
    let reasons = report["gate"]["reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 1, "{report:#}");
    let reason = reasons[0].as_str().unwrap();
    assert!(
        reason.starts_with(&format!(
            "runner {runner:?} failed on head and reported no test results:\n"
        )),
        "{reason}"
    );
    assert!(reason.contains(error), "{reason}");
    let tests = report["tests"].as_array().unwrap();
    assert!(!tests.is_empty(), "{report:#}");
    for test in tests {
        assert_eq!(test["head"], "no_result", "{report:#}");
        assert_eq!(test["verdict"], Value::Null, "{report:#}");
        assert_eq!(test["message"], Value::Null, "{report:#}");
    }
    reason.to_string()
}

/// A TypeScript change with two changed tests, and more files in `base` and in `head`.
fn vitest_repo(base: &[(&str, &str)], head: &[(&str, &str)]) -> Fixture {
    let repo = Fixture::new();
    let vitest = fixture_node_modules().join(".bin/vitest");
    repo.write(
        "titer.toml",
        &format!(
            "[[runner]]\nname = \"web\"\nkind = \"vitest\"\ncommand = [\"{}\", \"run\"]\n",
            vitest.display()
        ),
    )
    .write(".gitignore", "node_modules\n")
    .write("package.json", "{\"type\": \"module\"}\n")
    .write("src/f.ts", "export const f = (x: number) => x;\n");
    for (path, text) in base {
        repo.write(path, text);
    }
    std::os::unix::fs::symlink(fixture_node_modules(), repo.path().join("node_modules")).unwrap();
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("src/f.ts", "export const f = (x: number) => x + 1;\n")
        .write(
            "src/f.test.ts",
            "import { expect, it } from \"vitest\";\nimport { f } from \"./f\";\n\nit(\"adds one\", () => {\n  expect(f(1)).toBe(2);\n});\n\nit(\"adds one again\", () => {\n  expect(f(2)).toBe(3);\n});\n",
        );
    for (path, text) in head {
        repo.write(path, text);
    }
    repo
}

/// A Python change with two changed tests. `module` is what the runner's command runs.
fn python_repo(kind: &str, module: &str, extra: &[(&str, &str)]) -> Fixture {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        &format!(
            "[[runner]]\nkind = \"{kind}\"\ncommand = [\"{}\", \"-m\", \"{module}\"]\n",
            fixture_python()
        ),
    )
    .write("app.py", "def f(x):\n    return x\n");
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.py", "def f(x):\n    return x + 1\n").write(
        "test_app.py",
        "import unittest\n\nfrom app import f\n\n\nclass T(unittest.TestCase):\n    def test_one(self):\n        self.assertEqual(f(1), 2)\n\n    def test_two(self):\n        self.assertEqual(f(2), 3)\n",
    );
    for (path, text) in extra {
        repo.write(path, text);
    }
    repo
}

fn cargo_repo(extra: &[(&str, &str)]) -> Fixture {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        "[[runner]]\nkind = \"cargo\"\ncommand = [\"cargo\", \"test\"]\n",
    )
    .write(".gitignore", "target\n")
    .write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .write("src/lib.rs", "pub fn f(x: i32) -> i32 {\n    x\n}\n");
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("src/lib.rs", "pub fn f(x: i32) -> i32 {\n    x + 1\n}\n")
        .write(
            "tests/api.rs",
            "#[test]\nfn adds_one() {\n    assert_eq!(demo::f(1), 2);\n}\n",
        );
    for (path, text) in extra {
        repo.write(path, text);
    }
    repo
}

#[test]
fn a_vitest_config_that_throws_is_the_reason() {
    let repo = vitest_repo(
        &[],
        &[("vitest.config.ts", "throw new Error(\"bad config\");\n")],
    );

    let reason = assert_no_results(&repo, "web", "Error: bad config");

    // The worktree is gone when the reader sees its path.
    assert!(
        reason.contains("failed to load config from vitest.config.ts"),
        "{reason}"
    );
    assert!(!reason.contains("\n    at "), "{reason}");
}

#[test]
fn a_vitest_failure_without_a_message_says_so() {
    let repo = vitest_repo(
        &[],
        &[(
            "vitest.config.ts",
            "export default { test: { pool: \"missing\" } };\n",
        )],
    );

    assert_no_results(&repo, "web", "it printed no error and exited with code 1");
}

#[test]
fn a_long_message_keeps_its_first_line() {
    let repo = vitest_repo(
        &[],
        &[(
            "vitest.config.ts",
            "throw new Error(\"bad config\\n\" + \"detail\\n\".repeat(20));\n",
        )],
    );

    assert_no_results(&repo, "web", "Error: bad config\ndetail\n");
}

#[test]
fn a_long_stack_in_the_repo_does_not_hide_the_error() {
    let mut config = "Error.stackTraceLimit = 50;\n".to_string();
    for i in 0..20 {
        config.push_str(&format!("const f{i} = () => f{}();\n", i + 1));
    }
    config.push_str("const f20 = () => {\n  throw new Error(\"no database\");\n};\n");
    let setup = format!("{config}export default () => f0();\n");
    let repo = vitest_repo(&[], &[GLOBAL_SETUP, ("test/setup.test.ts", &setup)]);

    assert_no_results(&repo, "web", "Error: no database");
}

const GLOBAL_SETUP: (&str, &str) = (
    "vitest.config.ts",
    "export default { test: { globalSetup: \"./test/setup.test.ts\" } };\n",
);

#[test]
fn a_vitest_global_setup_that_throws_is_the_reason() {
    let repo = vitest_repo(
        &[],
        &[
            GLOBAL_SETUP,
            (
                "test/setup.test.ts",
                "export default () => {\n  throw new Error(\"no database\");\n};\n",
            ),
        ],
    );

    assert_no_results(&repo, "web", "Error: no database");
}

#[test]
fn a_vitest_global_setup_that_needs_a_module_only_head_has_is_a_missing_symbol() {
    let repo = vitest_repo(
        &[
            GLOBAL_SETUP,
            ("test/setup.test.ts", "export default () => {};\n"),
        ],
        &[
            (
                "test/setup.test.ts",
                "import { connect } from \"../src/db\";\n\nexport default () => {\n  connect();\n};\n",
            ),
            ("src/db.ts", "export const connect = () => {};\n"),
        ],
    );

    let (_, report) = check(&repo, &["--only", "prove"]);

    for test in report["tests"].as_array().unwrap() {
        assert_eq!(test["head"], "green", "{report:#}");
        assert_eq!(test["verdict"], "missing_symbol", "{report:#}");
    }
}

#[test]
fn a_pytest_option_that_does_not_exist_is_the_reason() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[("pytest.ini", "[pytest]\naddopts = --nope\n")],
    );

    let reason = assert_no_results(&repo, "pytest", "unrecognized arguments: --nope");

    assert!(reason.ends_with("\n  rootdir: ."), "{reason}");
}

#[test]
fn a_crash_after_a_test_passed_does_not_claim_that_none_ran() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[(
            "test_app.py",
            "import os\n\nfrom app import f\n\n\ndef test_one():\n    assert f(1) == 2\n\n\ndef test_two():\n    os._exit(1)\n",
        )],
    );

    assert_no_results(&repo, "pytest", "");
}

#[test]
fn a_test_that_pytest_does_not_find_in_a_dir_with_a_space_is_no_runner_error() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[(
            "my tests/test_new.py",
            "def test_never():\n    pass\n\n\ndel test_never\n",
        )],
    );

    let (code, report) = check(&repo, &["--only", "prove"]);

    assert_eq!(code, Some(0), "{report:#}");
    let tests = report["tests"].as_array().unwrap();
    let never = tests.iter().find(|t| t["name"] == "test_never").unwrap();
    assert_eq!(never["verdict"], "no_result", "{report:#}");
}

#[test]
fn a_result_of_another_file_does_not_prove_a_test_pytest_does_not_find() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[
            (
                "pytest.ini",
                "[pytest]\naddopts = --import-mode=importlib\npythonpath = .\n",
            ),
            (
                "my tests/test_a.py",
                "from app import f\n\n\ndef test_a():\n    assert False\n\n\ntest_a.__test__ = f(1) == 1\n",
            ),
            ("nested/my tests/test_a.py", "def test_a():\n    pass\n"),
        ],
    );
    repo.remove("test_app.py");

    let (_, report) = check(&repo, &["--only", "prove"]);

    let verdict = |file: &str| {
        let tests = report["tests"].as_array().unwrap();
        tests.iter().find(|t| t["file"] == file).unwrap()["verdict"].clone()
    };
    assert_eq!(verdict("my tests/test_a.py"), "no_result", "{report:#}");
    assert_eq!(
        verdict("nested/my tests/test_a.py"),
        "passes_on_base",
        "{report:#}"
    );
}

#[test]
fn a_pytest_hook_that_raises_during_collection_is_the_reason() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[(
            "conftest.py",
            "def pytest_collection_modifyitems():\n    raise RuntimeError(\"no database\")\n",
        )],
    );

    assert_no_results(&repo, "pytest", "RuntimeError: no database");
}

#[test]
fn a_path_in_the_pytest_config_that_does_not_exist_is_the_reason() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[("pytest.ini", "[pytest]\naddopts = no_such_dir\n")],
    );

    assert_no_results(&repo, "pytest", "file or directory not found: no_such_dir");
}

#[test]
fn a_pytest_that_dies_without_output_gives_its_signal() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[(
            "conftest.py",
            "import os\nimport signal\n\nos.kill(os.getpid(), signal.SIGTERM)\n",
        )],
    );

    assert_no_results(&repo, "pytest", "signal 15");
}

#[test]
fn a_missing_pytest_is_the_reason() {
    let repo = python_repo("pytest", "no_such_runner", &[]);

    assert_no_results(&repo, "pytest", "No module named no_such_runner");
}

#[test]
fn a_conftest_that_raises_is_the_reason() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[("conftest.py", "raise RuntimeError(\"no database\")\n")],
    );

    assert_no_results(&repo, "pytest", "RuntimeError: no database");
}

#[test]
fn a_module_that_crashes_the_unittest_loader_is_the_reason() {
    let repo = python_repo(
        "unittest",
        "unittest",
        &[(
            "test_new.py",
            "import unittest\n\nraise RuntimeError(\"no database\")\n\n\nclass N(unittest.TestCase):\n    def test_new(self):\n        pass\n",
        )],
    );

    let reason = assert_no_results(&repo, "unittest", "RuntimeError: no database");

    assert!(reason.contains("test_new.py"), "{reason}");
}

#[test]
fn a_cargo_manifest_that_does_not_parse_is_the_reason() {
    let repo = cargo_repo(&[("Cargo.toml", "[package\n")]);

    assert_no_results(&repo, "cargo", "Cargo.toml");
}

#[test]
fn a_crate_that_does_not_compile_is_the_reason() {
    let repo = cargo_repo(&[(
        "src/lib.rs",
        "pub fn f(x: i32) -> i32 {\n    x + \"1\"\n}\n",
    )]);

    assert_no_results(&repo, "cargo", "src/lib.rs:2:7: error[E0277]");
}

#[test]
fn a_suite_that_cannot_start_is_the_reason_mutants_do_not_run() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[("pytest.ini", "[pytest]\naddopts = --nope\n")],
    );
    repo.remove("test_app.py");

    let (code, report) = check(&repo, &["--only", "mutate"]);

    assert_eq!(code, Some(2), "{report:#}");
    let reason = report["gate"]["reasons"][0].as_str().unwrap();
    assert!(
        reason.starts_with("runner \"pytest\" failed on head and reported no test results:\n"),
        "{reason}"
    );
    assert!(
        reason.contains("unrecognized arguments: --nope"),
        "{reason}"
    );
}

#[test]
fn a_test_that_does_not_build_beside_one_that_runs_fails_on_head() {
    let repo = cargo_repo(&[(
        "tests/broken.rs",
        "#[test]\nfn broken() {\n    let _: i32 = \"a\";\n}\n",
    )]);

    let (code, report) = check(&repo, &["--only", "prove"]);

    assert_eq!(code, Some(2), "{report:#}");
    assert_eq!(
        report["gate"]["reasons"],
        serde_json::json!([
            "head is not green: 1 changed test(s) fail on head: tests/broken.rs::broken"
        ])
    );
}

#[test]
fn a_test_that_does_not_build_beside_an_ignored_one_fails_on_head() {
    let repo = cargo_repo(&[
        (
            "tests/api.rs",
            "#[test]\n#[ignore]\nfn slow() {\n    assert_eq!(demo::f(1), 2);\n}\n",
        ),
        (
            "tests/broken.rs",
            "#[test]\nfn broken() {\n    let _: i32 = \"a\";\n}\n",
        ),
    ]);

    let (code, report) = check(&repo, &["--only", "prove"]);

    assert_eq!(code, Some(2), "{report:#}");
    assert_eq!(
        report["gate"]["reasons"],
        serde_json::json!([
            "head is not green: 1 changed test(s) fail on head: tests/broken.rs::broken"
        ])
    );
}

#[test]
fn the_comment_shows_the_whole_error() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[("pytest.ini", "[pytest]\naddopts = --nope\n")],
    );
    let comment = repo.scratch().join("comment.md");

    repo.titer(&[
        "check",
        "--only",
        "prove",
        "--markdown",
        comment.to_str().unwrap(),
    ]);

    let text = std::fs::read_to_string(&comment).unwrap();
    assert!(
        text.contains("> runner \"pytest\" failed on head and reported no test results:\n\n```\n"),
        "{text}"
    );
    assert!(text.contains("unrecognized arguments: --nope"), "{text}");
}
