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
    let reason = "runner \"pytest\" failed on head and reported no test results:";
    assert!(text.contains(&format!("> {reason}\n")), "{text}");
    // The details go below the footer, so a comment cut to fit keeps the footer.
    let details = text
        .find(&format!("\n{reason}\n\n```\n"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(text.find("<sub>titer ").unwrap() < details, "{text}");
    assert!(text.contains("unrecognized arguments: --nope"), "{text}");
}

/// Asserts that no test is proven and no mutant is killed, each with `no_result`, and that
/// the gate does not pass.
fn assert_nothing_shown(repo: &Fixture, error: &str) {
    let (code, report) = check(repo, &["--only", "prove"]);
    assert_eq!(code, Some(1), "{report:#}");
    for test in report["tests"].as_array().unwrap() {
        assert_eq!(test["head"], "green", "{report:#}");
        assert_eq!(test["verdict"], "no_result", "{report:#}");
        let message = test["message"].as_str().unwrap();
        assert!(message.starts_with("no test ran on base: "), "{message}");
        assert!(message.contains(error), "{message}");
    }

    let (code, report) = check(repo, &["--only", "mutate"]);
    assert_eq!(code, Some(1), "{report:#}");
    let mutants = report["mutants"].as_array().unwrap();
    assert!(!mutants.is_empty(), "{report:#}");
    for mutant in mutants {
        assert_eq!(mutant["outcome"], "no_result", "{report:#}");
        assert_eq!(mutant["killed_by"], Value::Null, "{report:#}");
    }
}

#[test]
fn a_conftest_that_fails_on_base_or_under_a_mutant_shows_nothing() {
    let repo = python_repo("pytest", "pytest", &[]);
    repo.git(&["checkout", "-q", "main"]);
    repo.write("app.py", "def allowed(mode):\n    return mode == \"old\"\n")
        .write(
            "conftest.py",
            "from app import allowed\n\nif not allowed(\"old\"):\n    raise RuntimeError(\"mode is not allowed\")\n",
        );
    repo.remove("test_app.py");
    repo.commit_all("base with a conftest");
    repo.git(&["checkout", "-q", "-B", "fix"]);
    repo.write("app.py", "def allowed(mode):\n    return mode == \"new\"\n")
        .write(
            "conftest.py",
            "from app import allowed\n\nif not allowed(\"new\"):\n    raise RuntimeError(\"mode is not allowed\")\n",
        )
        .write("test_app.py", "def test_unrelated():\n    assert 1 + 1 == 2\n");

    assert_nothing_shown(&repo, "RuntimeError: mode is not allowed");
}

#[test]
fn a_global_setup_that_fails_on_base_or_under_a_mutant_shows_nothing() {
    let setup = |mode: &str| {
        format!(
            "import {{ allowed }} from \"../src/mode\";\n\nexport default () => {{\n  if (!allowed(\"{mode}\")) throw new Error(\"mode is not allowed\");\n}};\n"
        )
    };
    let allowed = |mode: &str| {
        format!("export const allowed = (mode: string) => {{\n  return mode === \"{mode}\";\n}};\n")
    };
    let repo = vitest_repo(
        &[
            GLOBAL_SETUP,
            ("test/setup.test.ts", &setup("old")),
            ("src/mode.ts", &allowed("old")),
        ],
        &[
            ("test/setup.test.ts", &setup("new")),
            ("src/mode.ts", &allowed("new")),
            ("src/f.ts", "export const f = (x: number) => x;\n"),
            (
                "src/f.test.ts",
                "import { expect, it } from \"vitest\";\n\nit(\"adds\", () => {\n  expect(1 + 1).toBe(2);\n});\n",
            ),
        ],
    );

    assert_nothing_shown(&repo, "Error: mode is not allowed");
}

#[test]
fn a_crash_of_the_unittest_loader_on_base_or_under_a_mutant_shows_nothing() {
    let repo = python_repo(
        "unittest",
        "unittest",
        &[(
            "test_new.py",
            "import unittest\n\nfrom app import f\n\nif f(1) != 2:\n    raise RuntimeError(\"f is broken\")\n\n\nclass N(unittest.TestCase):\n    def test_new(self):\n        self.assertEqual(1 + 1, 2)\n",
        )],
    );

    assert_nothing_shown(&repo, "f is broken");
}

#[test]
fn a_canary_in_a_module_that_only_conftest_imports_shows_that_it_loads() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[
            (
                "conftest.py",
                "import pytest\n\nimport app\n\n\n@pytest.fixture\ndef f():\n    return app.f\n",
            ),
            ("test_app.py", "def test_f(f):\n    assert f(1) == 2\n"),
        ],
    );

    let (code, report) = check(&repo, &["--only", "mutate"]);

    assert_eq!(code, Some(0), "{report:#}");
    let mutants = report["mutants"].as_array().unwrap();
    assert!(
        mutants
            .iter()
            .any(|m| m["killed_by"] == "test_app.py::test_f"),
        "{report:#}"
    );
}

#[test]
fn a_canary_in_a_module_that_only_a_session_hook_imports_shows_that_it_loads() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[
            (
                "conftest.py",
                "import pytest\n\n\ndef pytest_sessionstart(session):\n    import app\n\n    session.config.app = app\n\n\n@pytest.fixture\ndef f(pytestconfig):\n    return pytestconfig.app.f\n",
            ),
            ("test_app.py", "def test_f(f):\n    assert f(1) == 2\n"),
        ],
    );

    let (code, report) = check(&repo, &["--only", "mutate"]);

    assert_eq!(code, Some(0), "{report:#}");
}

#[test]
fn a_canary_that_leaves_no_marker_in_a_global_setup_shows_that_it_loads() {
    let config = format!(
        "// Node before 20.16 has no getBuiltinModule.\nprocess.getBuiltinModule = undefined;\n\n{}",
        GLOBAL_SETUP.1
    );
    let repo = vitest_repo(
        &[],
        &[
            ("vitest.config.ts", &config),
            (
                "test/setup.test.ts",
                "import { f } from \"../src/f\";\n\nexport default ({ provide }: any) => {\n  provide(\"two\", f(1));\n};\n",
            ),
            (
                "src/f.test.ts",
                "import { expect, inject, it } from \"vitest\";\n\nit(\"adds one\", () => {\n  expect(inject(\"two\" as never)).toBe(2);\n});\n",
            ),
        ],
    );

    let (code, report) = check(&repo, &["--only", "mutate"]);

    assert_eq!(code, Some(0), "{report:#}");
}

#[test]
fn a_canary_that_breaks_a_setup_without_loading_is_not_confirmed() {
    let repo = python_repo(
        "pytest",
        "pytest",
        &[
            (
                "conftest.py",
                "import ast\nimport pathlib\n\nsource = pathlib.Path(__file__).with_name(\"app.py\").read_text()\nif any(isinstance(node, ast.Raise) for node in ast.walk(ast.parse(source))):\n    raise ValueError(\"app.py must not raise\")\n",
            ),
            ("test_app.py", "def test_f():\n    assert 1 + 1 == 2\n"),
        ],
    );

    let (code, report) = check(&repo, &["--only", "mutate"]);

    assert_eq!(code, Some(2), "{report:#}");
    let reason = report["gate"]["reasons"][0].as_str().unwrap();
    assert!(
        reason.contains("the canary neither failed nor passed"),
        "{reason}"
    );
}

/// Asserts that every changed test is a missing symbol, for a reason that holds `error`.
fn assert_missing_symbol(repo: &Fixture, error: &str) {
    let (_, report) = check(repo, &["--only", "prove"]);
    let tests = report["tests"].as_array().unwrap();
    assert!(!tests.is_empty(), "{report:#}");
    for test in tests {
        assert_eq!(test["verdict"], "missing_symbol", "{report:#}");
        assert!(
            test["message"].as_str().unwrap().contains(error),
            "{report:#}"
        );
    }
}

#[test]
fn a_global_setup_that_calls_a_function_only_head_has_is_a_missing_symbol() {
    let repo = vitest_repo(
        &[
            GLOBAL_SETUP,
            ("test/setup.test.ts", "export default () => {};\n"),
        ],
        &[
            (
                "src/f.ts",
                "export const f = (x: number) => x + 1;\nexport const g = () => 1;\n",
            ),
            (
                "test/setup.test.ts",
                "import { g } from \"../src/f\";\n\nexport default () => {\n  g();\n};\n",
            ),
        ],
    );

    assert_missing_symbol(&repo, "is not a function");
}

#[test]
fn a_global_setup_that_constructs_a_class_only_head_has_is_a_missing_symbol() {
    let repo = vitest_repo(
        &[
            GLOBAL_SETUP,
            ("test/setup.test.ts", "export default () => {};\n"),
        ],
        &[
            (
                "src/f.ts",
                "export const f = (x: number) => x + 1;\nexport class G$ {}\n",
            ),
            (
                "test/setup.test.ts",
                "import { G$ } from \"../src/f\";\n\nexport default () => {\n  new G$();\n};\n",
            ),
        ],
    );

    assert_missing_symbol(&repo, "is not a constructor");
}

#[test]
fn a_hook_that_imports_a_name_only_head_has_is_a_missing_symbol() {
    // pytest reports a failure in each of these in another way.
    for hook in [
        "pytest_configure",
        "pytest_sessionstart",
        "pytest_collection_modifyitems",
    ] {
        let repo = python_repo(
            "pytest",
            "pytest",
            &[
                (
                    "app.py",
                    "def f(x):\n    return x + 1\n\n\ndef g():\n    return 1\n",
                ),
                (
                    "conftest.py",
                    &format!("def {hook}():\n    from app import g\n\n    g()\n"),
                ),
            ],
        );

        assert_missing_symbol(&repo, "cannot import name 'g'");
    }
}

#[test]
fn a_hook_that_fails_under_a_mutant_after_a_skipped_module_kills_nothing() {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        &format!(
            "[[runner]]\nkind = \"pytest\"\ncommand = [\"{}\", \"-m\", \"pytest\"]\n",
            fixture_python()
        ),
    )
    .write("app.py", "def f(x):\n    return x\n")
    .write(
        "conftest.py",
        "from app import f\n\n\ndef pytest_collection_modifyitems():\n    if f(1) not in (1, 2):\n        raise RuntimeError(\"f is broken\")\n",
    )
    .write("test_app.py", "def test_unrelated():\n    assert 1 + 1 == 2\n")
    .write(
        "test_skip.py",
        "import pytest\n\npytest.skip(\"not here\", allow_module_level=True)\n",
    );
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.py", "def f(x):\n    return x + 1\n");

    let (_, report) = check(&repo, &["--only", "mutate"]);

    let mutants = report["mutants"].as_array().unwrap();
    assert!(!mutants.is_empty(), "{report:#}");
    for mutant in mutants {
        assert_ne!(mutant["outcome"], "killed", "{report:#}");
    }
}
