//! Base runs that reach titer's timeout. Each check here takes at least that long: 10 s on
//! top of three times the head run.

mod common;

use common::{Fixture, assert_schema_valid, fixture_node_modules, fixture_python, stdout_json};
use serde_json::Value;

/// A repo with one runner on a branch whose working tree changes `source` from its first
/// text to its second and adds `test`.
fn repo(runner: &str, source: (&str, &str, &str), test: (&str, &str)) -> Fixture {
    let repo = Fixture::new();
    repo.write("titer.toml", &format!("[[runner]]\n{runner}\n"))
        .write(".gitignore", "node_modules\ntarget\n")
        .write("package.json", "{\"type\": \"module\"}\n")
        .write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .write(source.0, source.1);
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write(source.0, source.2).write(test.0, test.1);
    repo
}

fn prove(repo: &Fixture) -> Value {
    let report = stdout_json(&repo.titer(&["check", "--json", "--only", "prove"]));
    assert_schema_valid(&report);
    report
}

/// The name, verdict, and first message line of each changed test.
fn verdicts(report: &Value) -> Vec<String> {
    report["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            let message = t["message"].as_str().unwrap_or("-");
            format!(
                "{}: {}: {}",
                t["name"].as_str().unwrap(),
                t["verdict"].as_str().unwrap_or("-"),
                message.lines().next().unwrap_or_default()
            )
        })
        .collect()
}

// On base, "waits for one" runs into vitest's own 5 s limit. "waits for %i" gets a second
// case there that never ends, so titer stops the run before it reaches the last test.
// These tests set TITER_TMPDIR themselves, on head too.
const WAITS: &str = r#"import { expect, it } from "vitest";
import { f } from "./f";

async function changed(x: number) {
  while (f(x) === x) await new Promise((r) => setTimeout(r, 50));
}

it("adds one", () => {
  expect(f(1)).toBe(2);
});

it("sees no trace of titer", () => {
  const names = Object.keys(process.env).filter((k) => k.startsWith("TITER"));
  expect(names).toEqual(["TITER_TMPDIR"]);
});

it("waits for one", async () => {
  await changed(1);
});

it.each([0, 1].slice(0, 2 - f(0)))("waits for %i", async (x) => {
  if (x) await changed(x);
}, 60_000);

it("adds two", () => {
  expect(f(2)).toBe(3);
});
"#;

#[test]
fn a_vitest_base_run_that_times_out_keeps_the_results_of_finished_tests() {
    let repo = repo(
        &format!(
            "kind = \"vitest\"\ncommand = [\"{}\", \"run\"]",
            fixture_node_modules().join(".bin/vitest").display()
        ),
        (
            "src/f.ts",
            "export const f = (x: number) => x;\n",
            "export const f = (x: number) => x + 1;\n",
        ),
        ("src/f.test.ts", WAITS),
    );
    std::os::unix::fs::symlink(fixture_node_modules(), repo.path().join("node_modules")).unwrap();

    let report = prove(&repo);

    assert_eq!(
        verdicts(&report),
        vec![
            "adds one: assertion: expected 1 to be 2 // Object.is equality",
            "sees no trace of titer: passes_on_base: -",
            "waits for one: exception: Error: Test timed out in 5000ms.",
            "waits for %i: timeout: the base run timed out",
            "adds two: timeout: the base run timed out",
        ],
        "{report:#}"
    );
    assert_eq!(report["gate"]["exit_code"], 0, "{report:#}");
}

// Base passes the first case of `test_wait` and hangs in the second, which head does not
// have. The assertion after the loop fails there only if something ends the loop.
const PYTEST_WAITS: &str = r#"import os
import sys
import time

import pytest

from app import f


def test_adds():
    assert f(1) == 2


def test_keeps_numbers():
    assert f(0) >= 0


def test_sees_no_trace_of_titer():
    paths = [os.environ.get("PYTHONPATH", ""), *sys.path]
    assert not any("titer_stream" in p for p in paths)


@pytest.mark.parametrize("x", [0, 1][: 2 - f(0)])
def test_wait(x):
    try:
        while x and f(x) == x:
            time.sleep(0.05)
    finally:
        assert x == 0 or f(x) != x


def test_later():
    assert f(2) == 3
"#;

fn pytest_repo(python_flags: &str, test: &str) -> Fixture {
    repo(
        &format!(
            "kind = \"pytest\"\ncommand = [\"{}\", {python_flags}\"-m\", \"pytest\"]",
            fixture_python()
        ),
        (
            "app.py",
            "def f(x):\n    return x\n",
            "def f(x):\n    return x + 1\n",
        ),
        ("test_app.py", test),
    )
}

#[test]
fn a_pytest_base_run_that_times_out_keeps_the_results_of_finished_tests() {
    let report = prove(&pytest_repo("", PYTEST_WAITS));

    assert_eq!(
        verdicts(&report),
        vec![
            "test_adds: assertion: assert 1 == 2",
            "test_keeps_numbers: passes_on_base: -",
            "test_sees_no_trace_of_titer: passes_on_base: -",
            "test_wait: timeout: the base run timed out",
            "test_later: timeout: the base run timed out",
        ],
        "{report:#}"
    );
}

// The module's fixture is torn down as part of the last test, which passes until then.
const PYTEST_WAITS_IN_TEARDOWN: &str = r#"import time

import pytest

from app import f


@pytest.fixture(autouse=True, scope="module")
def server():
    yield
    while f(1) == 1:
        time.sleep(0.05)


def test_adds():
    assert f(1) == 2


def test_keeps_numbers():
    assert f(0) >= 0
"#;

#[test]
fn a_pytest_test_whose_teardown_the_timeout_stops_has_no_result() {
    let report = prove(&pytest_repo("", PYTEST_WAITS_IN_TEARDOWN));

    assert_eq!(
        verdicts(&report),
        vec![
            "test_adds: assertion: assert 1 == 2",
            "test_keeps_numbers: timeout: the base run timed out",
        ],
        "{report:#}"
    );
}

// `-I` ignores PYTHONPATH, so pytest cannot import titer's plugin.
#[test]
fn a_pytest_that_cannot_load_the_plugin_still_runs_on_base() {
    let test = "from app import f\n\n\ndef test_adds():\n    assert f(1) == 2\n";
    let report = prove(&pytest_repo("\"-I\", ", test));

    assert_eq!(
        verdicts(&report),
        vec!["test_adds: assertion: assert 1 == 2"],
        "{report:#}"
    );
}

#[test]
fn a_pytest_base_run_leaves_the_pythonpath_of_the_tests_as_it_was() {
    let test = r#"import os


def test_path():
    assert os.environ.get("PYTHONPATH") == os.environ.get("EXPECTED")
"#;
    let repo = pytest_repo("", test);
    for path in [None, Some(""), Some("lib")] {
        let mut titer = repo.titer_cmd();
        titer.env_remove("PYTHONPATH");
        if let Some(path) = path {
            titer.env("PYTHONPATH", path).env("EXPECTED", path);
        }
        let args = ["check", "--json", "--only", "prove"];
        let report = stdout_json(&titer.args(args).output().unwrap());

        assert_eq!(
            verdicts(&report),
            vec!["test_path: passes_on_base: -"],
            "{path:?}: {report:#}"
        );
    }
}

// unittest prints why a test failed only after the last one, which never ends on base.
// `test_b` fails only because base lacks `new`, so it must not count as proof. Without
// `test_a_1` before it, it would fail an assertion instead.
const UNITTEST_WAITS: &str = r#"import time
import unittest

import app


class AppTests(unittest.TestCase):
    ready = False

    def test_a_1_prepares(self):
        AppTests.ready = True

    def test_a_adds(self):
        self.assertEqual(app.f(1), 2)

    def test_b_new(self):
        self.assertTrue(self.ready)
        self.assertEqual(getattr(app, "new")(), 1)

    def test_c_key(self):
        self.assertEqual(app.g({}), 0)

    def test_d_wait(self):
        while app.f(1) == 1:
            time.sleep(0.05)
"#;

#[test]
fn a_unittest_base_run_that_times_out_explains_the_tests_that_failed() {
    let repo = repo(
        &format!(
            "kind = \"unittest\"\ncommand = [\"{}\", \"-m\", \"unittest\"]",
            fixture_python()
        ),
        (
            "app.py",
            "def f(x):\n    return x\n\n\ndef g(d):\n    return d[\"x\"]\n",
            "def f(x):\n    return x + 1\n\n\ndef g(d):\n    return d.get(\"x\", 0)\n\n\ndef new():\n    return 1\n",
        ),
        ("test_app.py", UNITTEST_WAITS),
    );

    let report = prove(&repo);

    assert_eq!(
        verdicts(&report),
        vec![
            "AppTests > test_a_1_prepares: passes_on_base: -",
            "AppTests > test_a_adds: assertion: 1 != 2",
            "AppTests > test_b_new: missing_symbol: module 'app' has no attribute 'new'",
            "AppTests > test_c_key: exception: 'x'",
            "AppTests > test_d_wait: timeout: the base run timed out",
        ],
        "{report:#}"
    );
}

const CARGO_WAITS: &str = r#"use demo::f;

#[test]
fn adds() {
    assert_eq!(f(1), 2);
}

#[test]
fn waits() {
    while f(1) == 1 {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
"#;

#[test]
fn a_cargo_base_run_that_times_out_explains_the_tests_that_failed() {
    let repo = repo(
        "kind = \"cargo\"\ncommand = [\"cargo\", \"test\"]",
        (
            "src/lib.rs",
            "pub fn f(x: i32) -> i32 {\n    x\n}\n",
            "pub fn f(x: i32) -> i32 {\n    x + 1\n}\n",
        ),
        ("tests/api.rs", CARGO_WAITS),
    );
    let report = prove(&repo);

    assert_eq!(
        verdicts(&report),
        vec![
            "adds: assertion: assertion `left == right` failed",
            "waits: timeout: the base run timed out",
        ],
        "{report:#}"
    );
}

// On base, `helpers::ready` panics because `new_api` is missing.
const EXPECTS_A_PANIC: &str = r#"
mod helpers {
    pub fn ready(x: i32) {
        demo::new_api();
        assert!(x > 0);
    }
}

#[test]
#[should_panic]
fn expects_a_panic() {
    helpers::ready(0);
}

// Titer does not run `waits` again, so this fails in the second run.
#[test]
fn passes_beside_the_others() {
    assert!(std::env::args().any(|a| a == "waits"));
}
"#;

/// The name and verdict of each changed test beside `EXPECTS_A_PANIC`.
fn verdicts_with_a_broken_helper(tests: &str) -> Vec<String> {
    let repo = repo(
        "kind = \"cargo\"\ncommand = [\"cargo\", \"test\"]",
        (
            "src/lib.rs",
            "pub fn f(x: i32) -> i32 {\n    x\n}\n",
            "pub fn f(x: i32) -> i32 {\n    x + 1\n}\n\npub fn new_api() {}\n",
        ),
        ("tests/api.rs", &format!("{CARGO_WAITS}{tests}")),
    );
    verdicts(&prove(&repo))
        .iter()
        .map(|v| v.split(": ").take(2).collect::<Vec<_>>().join(": "))
        .collect()
}

#[test]
fn a_cargo_base_run_that_times_out_does_not_count_a_pass_with_a_broken_helper() {
    assert_eq!(
        verdicts_with_a_broken_helper(EXPECTS_A_PANIC),
        vec![
            "adds: assertion",
            "waits: timeout",
            "expects_a_panic: missing_symbol",
            "passes_beside_the_others: no_result",
        ]
    );
}

#[test]
fn a_cargo_base_run_that_times_out_twice_gives_no_verdict_beside_a_broken_helper() {
    let hangs = EXPECTS_A_PANIC
        .replace("assert!(std::env", "while !(std::env")
        .replace(
            "a == \"waits\"));",
            "a == \"waits\")) {\n        std::thread::yield_now();\n    }",
        );
    assert_eq!(
        verdicts_with_a_broken_helper(&hangs),
        vec![
            "adds: timeout",
            "waits: timeout",
            "expects_a_panic: missing_symbol",
            "passes_beside_the_others: timeout",
        ]
    );
}
