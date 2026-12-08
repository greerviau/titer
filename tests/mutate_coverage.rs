//! Coverage of the changed tests lets mutants on lines no changed test runs skip their runs.

mod common;

use std::path::{Path, PathBuf};

use common::{
    Fixture, assert_schema_valid, fixture_node_modules, fixture_node_modules_with_coverage,
    fixture_python, fixture_python_with_coverage, stdout_json,
};
use serde_json::Value;

const APP_BASE: &str = "def double(x):\n    return x\n";
const APP_HEAD: &str = "def double(x):\n    return x * 2\n\n\ndef never(x):\n    return x - 7\n";

/// Logs, for every pytest process, whether app.py still holds never's original line, so the
/// log shows each run of a mutant of never, and whether it holds the canary.
fn conftest(log: &Path) -> String {
    format!(
        "import pathlib\n\n_text = (pathlib.Path(__file__).parent / \"app.py\").read_text()\nwith open({log:?}, \"a\") as out:\n    out.write(\"original\\n\" if \"return x - 7\\n\" in _text else \"mutated\\n\")\n    if \"titer canary\" in _text:\n        out.write(\"canary\\n\")\n",
        log = log.display().to_string()
    )
}

fn python_repo(python: &str) -> Fixture {
    let repo = Fixture::new();
    let log = repo.scratch().join("runs.log");
    repo.write(
        "titer.toml",
        &format!("[[runner]]\nkind = \"pytest\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n"),
    )
    .write("conftest.py", &conftest(&log))
    .write("app.py", APP_BASE);
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.py", APP_HEAD).write(
        "test_app.py",
        "from app import double\n\n\ndef test_double():\n    assert double(2) == 4\n",
    );
    repo
}

fn runs_of_mutated_never(repo: &Fixture) -> usize {
    logged(repo, "mutated")
}

fn logged(repo: &Fixture, entry: &str) -> usize {
    std::fs::read_to_string(repo.scratch().join("runs.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == entry)
        .count()
}

/// (line, outcome, whether the mutant ran in its own process), sorted.
fn outcomes(report: &Value) -> Vec<(u64, String, bool)> {
    let mut got: Vec<(u64, String, bool)> = report["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["line"].as_u64().unwrap(),
                m["outcome"].as_str().unwrap().to_string(),
                !m["duration_ms"].is_null(),
            )
        })
        .collect();
    got.sort();
    got
}

fn check(repo: &Fixture) -> Value {
    let output = repo.titer(&["check", "--json", "--only", "mutate", "--budget", "600s"]);
    let report = stdout_json(&output);
    assert_schema_valid(&report);
    assert_eq!(output.status.code(), Some(0), "{report:#}");
    report
}

fn on_line(report: &Value, line: u64) -> Vec<(String, bool)> {
    outcomes(report)
        .into_iter()
        .filter(|o| o.0 == line)
        .map(|o| (o.1, o.2))
        .collect()
}

#[test]
fn with_coverage_mutants_no_changed_test_runs_start_no_process() {
    let repo = python_repo(&fixture_python_with_coverage());

    let report = check(&repo);

    let never = on_line(&report, 6);
    assert!(!never.is_empty(), "{report:#}");
    assert!(
        never
            .iter()
            .all(|o| *o == ("not_executed".to_string(), false)),
        "{report:#}"
    );
    assert_eq!(runs_of_mutated_never(&repo), 0, "{report:#}");
    // Coverage shows that the head worktree loads app.py, so it needs no canary.
    assert_eq!(logged(&repo, "canary"), 0, "{report:#}");
    assert!(
        on_line(&report, 2).iter().all(|o| o.0 == "killed"),
        "{report:#}"
    );
    assert_eq!(report["warnings"], serde_json::json!([]), "{report:#}");
    assert!(repo.leftover_tmp().is_empty());
}

#[test]
fn without_coverage_every_mutant_runs() {
    let with = check(&python_repo(&fixture_python_with_coverage()));
    let repo = python_repo(&fixture_python());

    let report = check(&repo);

    let never = on_line(&report, 6);
    assert!(
        never
            .iter()
            .all(|o| *o == ("not_executed".to_string(), true)),
        "{report:#}"
    );
    assert_eq!(runs_of_mutated_never(&repo), never.len(), "{report:#}");
    assert_eq!(logged(&repo, "canary"), 1, "{report:#}");
    // Coverage changes which mutants run, never their outcomes.
    let outcome = |report: &Value| -> Vec<(u64, String)> {
        outcomes(report).into_iter().map(|o| (o.0, o.1)).collect()
    };
    assert_eq!(outcome(&report), outcome(&with));
}

#[test]
fn a_test_that_fails_under_coverage_leaves_every_mutant_running() {
    let repo = python_repo(&fixture_python_with_coverage());
    repo.write(
        "test_app.py",
        "import os\n\nfrom app import double\n\n\ndef test_double():\n    assert \"COVERAGE_PROCESS_START\" not in os.environ\n    assert double(2) == 4\n",
    );

    let report = check(&repo);

    // The head run repeats without coverage, so the test stays green and every mutant runs.
    let never = on_line(&report, 6);
    assert!(
        !never.is_empty()
            && never
                .iter()
                .all(|o| *o == ("not_executed".to_string(), true)),
        "{report:#}"
    );
    assert_eq!(runs_of_mutated_never(&repo), never.len(), "{report:#}");
    assert!(
        on_line(&report, 2).iter().all(|o| o.0 == "killed"),
        "{report:#}"
    );
}

#[test]
fn code_run_through_a_subprocess_exec_or_dynamic_import_still_kills() {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        &format!(
            "[[runner]]\nkind = \"pytest\"\ncommand = [\"{}\", \"-m\", \"pytest\"]\n",
            fixture_python_with_coverage()
        ),
    )
    .write("sub.py", "def triple(x):\n    return x\n")
    .write("execd.py", "def halve(x):\n    return x\n")
    .write("dyn.py", "def square(x):\n    return x\n");
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("sub.py", "def triple(x):\n    return x * 3\n")
        .write("execd.py", "def halve(x):\n    return x // 2\n")
        .write("dyn.py", "def square(x):\n    return x * x\n")
        // execd is also imported, so coverage measures the file but not its exec'd copy.
        .write(
            "test_paths.py",
            "import importlib\nimport os\nimport subprocess\nimport sys\n\nimport execd\n\nHERE = os.path.dirname(os.path.abspath(__file__))\n\n\ndef test_subprocess():\n    out = subprocess.run([sys.executable, \"-c\", \"from sub import triple; print(triple(2))\"], cwd=HERE, capture_output=True, text=True)\n    assert out.stdout.strip() == \"6\"\n\n\ndef test_exec():\n    namespace = {}\n    with open(os.path.join(HERE, \"execd.py\")) as source:\n        exec(source.read(), namespace)\n    assert namespace[\"halve\"](9) == 4\n    assert execd.__name__ == \"execd\"\n\n\ndef test_dynamic_import():\n    assert importlib.import_module(\"dyn\").square(3) == 9\n",
        );

    let report = check(&repo);

    let mutants = report["mutants"].as_array().unwrap();
    for file in ["sub.py", "execd.py", "dyn.py"] {
        let of: Vec<&Value> = mutants.iter().filter(|m| m["file"] == file).collect();
        assert!(!of.is_empty(), "{file}: {report:#}");
        assert!(
            of.iter().all(|m| m["outcome"] == "killed"),
            "{file}: {report:#}"
        );
    }
}

#[test]
fn with_vitest_coverage_mutants_no_changed_test_runs_start_no_process() {
    let repo = Fixture::new();
    repo.write(".gitignore", "node_modules\n")
        .write(
            "titer.toml",
            "[[runner]]\nkind = \"vitest\"\ncommand = [\"npx\", \"--no-install\", \"vitest\", \"run\"]\n",
        )
        .write("package.json", "{\n  \"type\": \"module\"\n}\n")
        .write("src/m.ts", "export function double(x: number) {\n  return x;\n}\n");
    std::os::unix::fs::symlink(
        fixture_node_modules_with_coverage(),
        repo.path().join("node_modules"),
    )
    .unwrap();
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write(
        "src/m.ts",
        "export function double(x: number) {\n  return x * 2;\n}\n\nexport function never(x: number) {\n  return x - 7;\n}\n",
    )
    .write(
        "src/m.test.ts",
        "import { it, expect } from \"vitest\";\nimport { double } from \"./m\";\n\nit(\"doubles\", () => {\n  expect(double(2)).toBe(4);\n});\n",
    );

    let report = check(&repo);

    let never = on_line(&report, 6);
    assert!(!never.is_empty(), "{report:#}");
    assert!(
        never
            .iter()
            .all(|o| *o == ("not_executed".to_string(), false)),
        "{report:#}"
    );
    assert!(
        on_line(&report, 2).iter().all(|o| o.0 == "killed"),
        "{report:#}"
    );
}

/// A test that runs app.py's text through exec, so coverage sees none of it. It swallows f's
/// sentinel, falls back to g, and swallows g's too, so a run with both sentinels passes.
fn swallowing_repo(python: &str) -> Fixture {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        &format!("[[runner]]\nkind = \"pytest\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n"),
    )
    .write(
        "app.py",
        "def f(x):\n    return x\n\n\ndef g(x):\n    return x\n",
    );
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write(
        "app.py",
        "def f(x):\n    return x * 2\n\n\ndef g(x):\n    return x - 7\n",
    )
    .write(
        "test_app.py",
        "import pathlib\n\nimport app\n\n\ndef test_exec():\n    ns = {}\n    exec(pathlib.Path(app.__file__).read_text(), ns)\n    try:\n        try:\n            value = ns[\"f\"](2)\n        except SystemExit:\n            value = ns[\"g\"](2)\n        assert value == 4\n    except SystemExit:\n        pass\n",
    );
    repo
}

#[test]
fn a_sentinel_a_test_swallows_still_sends_its_mutants_to_run() {
    let without = check(&swallowing_repo(&fixture_python()));

    let report = check(&swallowing_repo(&fixture_python_with_coverage()));

    let outcome = |report: &Value| -> Vec<(u64, String)> {
        outcomes(report).into_iter().map(|o| (o.0, o.1)).collect()
    };
    let f = on_line(&report, 2);
    assert!(
        !f.is_empty() && f.iter().all(|o| o.0 == "killed"),
        "{report:#}"
    );
    assert_eq!(outcome(&report), outcome(&without), "{report:#}");
}

#[test]
fn a_survivor_on_a_line_coverage_shows_ran_needs_no_sentinel_run() {
    let run_with = |python: &str| -> (Value, usize) {
        let repo = Fixture::new();
        let log = repo.scratch().join("sentinels.log");
        repo.write(
            "titer.toml",
            &format!("[[runner]]\nkind = \"pytest\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n"),
        )
        .write(
            "conftest.py",
            &format!(
                "import pathlib\n\nif \"titer sentinel\" in (pathlib.Path(__file__).parent / \"app.py\").read_text():\n    with open({:?}, \"a\") as out:\n        out.write(\"sentinel\\n\")\n",
                log.display().to_string()
            ),
        )
        .write("app.py", APP_BASE);
        repo.commit_all("base");
        repo.git(&["checkout", "-q", "-b", "fix"]);
        // double(0) cannot tell `* 2` from `/ 2` or `* 3`, so those mutants survive.
        repo.write("app.py", "def double(x):\n    return x * 2\n")
            .write(
                "test_app.py",
                "from app import double\n\n\ndef test_double():\n    assert double(0) == 0\n",
            );
        let report = check(&repo);
        let sentinels = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .count();
        (report, sentinels)
    };

    let (with, sentinels_with) = run_with(&fixture_python_with_coverage());
    let (without, sentinels_without) = run_with(&fixture_python());

    let outcome = |report: &Value| -> Vec<(u64, String)> {
        outcomes(report).into_iter().map(|o| (o.0, o.1)).collect()
    };
    assert!(outcome(&with).iter().any(|o| o.1 == "survived"), "{with:#}");
    assert_eq!(outcome(&with), outcome(&without));
    assert_eq!(sentinels_with, 0, "{with:#}");
    assert!(sentinels_without > 0, "{without:#}");
}

/// A test that runs app.py's text through exec and catches every SystemExit, checking only
/// an integer code, so it swallows a sentinel that raises before `raise SystemExit(2)`.
fn raising_repo(python: &str) -> Fixture {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        &format!("[[runner]]\nkind = \"pytest\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n"),
    )
    .write("app.py", "def f():\n    raise SystemExit(1)\n");
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.py", "def f():\n    raise SystemExit(2)\n").write(
        "test_app.py",
        "import pathlib\n\nimport app\n\n\ndef test_f():\n    ns = {}\n    exec(pathlib.Path(app.__file__).read_text(), ns)\n    try:\n        ns[\"f\"]()\n    except SystemExit as e:\n        if isinstance(e.code, int):\n            assert e.code == 2\n",
    );
    repo
}

#[test]
fn a_sentinel_before_a_statement_that_starts_like_it_still_marks_its_run() {
    let without = check(&raising_repo(&fixture_python()));

    let report = check(&raising_repo(&fixture_python_with_coverage()));

    let outcome = |report: &Value| -> Vec<(String, String)> {
        let mut got: Vec<(String, String)> = report["mutants"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["operator"].as_str().unwrap().to_string(),
                    m["outcome"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        got.sort();
        got
    };
    assert!(
        outcome(&report).contains(&("increment_int".to_string(), "killed".to_string())),
        "{report:#}"
    );
    assert_eq!(outcome(&report), outcome(&without), "{report:#}");
}

#[test]
fn with_vitest_coverage_javascript_mutants_no_changed_test_runs_start_no_process() {
    let repo = Fixture::new();
    repo.write(".gitignore", "node_modules\n")
        .write(
            "titer.toml",
            "[[runner]]\nkind = \"vitest\"\ncommand = [\"npx\", \"--no-install\", \"vitest\", \"run\"]\n",
        )
        .write("package.json", "{\n  \"type\": \"module\"\n}\n")
        .write("app.js", "export function double(x) {\n  return x;\n}\n");
    std::os::unix::fs::symlink(
        fixture_node_modules_with_coverage(),
        repo.path().join("node_modules"),
    )
    .unwrap();
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write(
        "app.js",
        "export function double(x) {\n  return x * 2;\n}\n\nexport function never(x) {\n  return x - 7;\n}\n",
    )
    .write(
        "app.test.js",
        "import { it, expect } from \"vitest\";\nimport { double } from \"./app.js\";\n\nit(\"doubles\", () => {\n  expect(double(2)).toBe(4);\n});\n",
    );

    let report = check(&repo);

    let never = on_line(&report, 6);
    assert!(!never.is_empty(), "{report:#}");
    assert!(
        never
            .iter()
            .all(|o| *o == ("not_executed".to_string(), false)),
        "{report:#}"
    );
    assert!(
        on_line(&report, 2).iter().all(|o| o.0 == "killed"),
        "{report:#}"
    );
}

/// A module with its own `open`, run through exec by a test that catches every SystemExit.
fn shadowing_repo(python: &str) -> Fixture {
    let repo = Fixture::new();
    let module = |body: &str| {
        format!(
            "import io\n\n\ndef open(*args, **kwargs):\n    return io.StringIO()\n\n\ndef f(x):\n    {body}\n"
        )
    };
    repo.write(
        "titer.toml",
        &format!("[[runner]]\nkind = \"pytest\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n"),
    )
    .write("app.py", &module("return x"));
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.py", &module("return x * 2")).write(
        "test_app.py",
        "import pathlib\n\nimport app\n\n\ndef test_f():\n    ns = {}\n    exec(pathlib.Path(app.__file__).read_text(), ns)\n    try:\n        assert ns[\"f\"](3) == 6\n    except SystemExit:\n        pass\n",
    );
    repo
}

#[test]
fn a_sentinel_marks_its_run_in_a_module_that_defines_its_own_open() {
    let without = check(&shadowing_repo(&fixture_python()));

    let report = check(&shadowing_repo(&fixture_python_with_coverage()));

    let killed = on_line(&report, 9);
    assert_eq!(killed.len(), 3, "{report:#}");
    assert!(killed.iter().all(|o| o.0 == "killed"), "{report:#}");
    assert_eq!(killed, on_line(&without, 9), "{report:#}");
}

/// A test that runs app.py's text through exec while an audit hook denies frame
/// introspection, and catches what a sentinel raises there.
fn denied_introspection_repo(python: &str) -> Fixture {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        &format!("[[runner]]\nkind = \"pytest\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n"),
    )
    .write("app.py", "def f(x):\n    return x\n");
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.py", "def f(x):\n    return x * 2\n").write(
        "test_app.py",
        "import pathlib\nimport sys\n\nimport app\n\n\ndef test_f():\n    ns = {}\n    exec(pathlib.Path(app.__file__).read_text(), ns)\n    active = [True]\n\n    def deny(event, args):\n        if active[0] and event == \"object.__getattr__\":\n            raise PermissionError(\"denied\")\n\n    sys.addaudithook(deny)\n    try:\n        assert ns[\"f\"](3) == 6\n    except (SystemExit, PermissionError):\n        pass\n    finally:\n        active[0] = False\n",
    );
    repo
}

#[test]
fn a_sentinel_whose_setup_an_audit_hook_denies_still_sends_its_mutants_to_run() {
    let without = check(&denied_introspection_repo(&fixture_python()));

    let report = check(&denied_introspection_repo(&fixture_python_with_coverage()));

    let killed = on_line(&report, 2);
    assert_eq!(killed.len(), 3, "{report:#}");
    assert!(killed.iter().all(|o| o.0 == "killed"), "{report:#}");
    assert_eq!(killed, on_line(&without, 2), "{report:#}");
}

/// A module that defines `_titer_sentinel` itself, run through exec by a test that catches
/// every SystemExit.
fn colliding_helper_repo(python: &str) -> Fixture {
    let repo = Fixture::new();
    let module = |body: &str| {
        format!("def _titer_sentinel():\n    return SystemExit()\n\n\ndef f(x):\n    {body}\n")
    };
    repo.write(
        "titer.toml",
        &format!("[[runner]]\nkind = \"pytest\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n"),
    )
    .write("app.py", &module("return x"));
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.py", &module("return x * 2")).write(
        "test_app.py",
        "import pathlib\n\nimport app\n\n\ndef test_f():\n    ns = {}\n    exec(pathlib.Path(app.__file__).read_text(), ns)\n    try:\n        assert ns[\"f\"](3) == 6\n    except SystemExit:\n        pass\n",
    );
    repo
}

#[test]
fn a_sentinel_marks_its_run_in_a_module_that_defines_a_name_like_its_helper() {
    let without = check(&colliding_helper_repo(&fixture_python()));

    let report = check(&colliding_helper_repo(&fixture_python_with_coverage()));

    let killed = on_line(&report, 6);
    assert_eq!(killed.len(), 3, "{report:#}");
    assert!(killed.iter().all(|o| o.0 == "killed"), "{report:#}");
    assert_eq!(killed, on_line(&without, 6), "{report:#}");
}

/// A test that runs app.py's text through exec while `__import__` refuses `os`, and catches
/// the ImportError.
fn blocked_import_repo(python: &str) -> Fixture {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        &format!("[[runner]]\nkind = \"pytest\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n"),
    )
    .write("app.py", "def f(x):\n    return x\n");
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.py", "def f(x):\n    return x * 2\n").write(
        "test_app.py",
        "import builtins\nimport pathlib\n\nimport app\n\n\ndef test_f(monkeypatch):\n    original = builtins.__import__\n\n    def restricted(name, *args, **kwargs):\n        if name == \"os\":\n            raise ImportError(\"os is unavailable\")\n        return original(name, *args, **kwargs)\n\n    text = pathlib.Path(app.__file__).read_text()\n    ns = {}\n    with monkeypatch.context() as m:\n        m.setattr(builtins, \"__import__\", restricted)\n        try:\n            exec(text, ns)\n            assert ns[\"f\"](3) == 6\n        except ImportError:\n            pass\n",
    );
    repo
}

#[test]
fn a_sentinel_whose_helper_cannot_import_os_still_sends_its_mutants_to_run() {
    let without = check(&blocked_import_repo(&fixture_python()));

    let report = check(&blocked_import_repo(&fixture_python_with_coverage()));

    let killed = on_line(&report, 2);
    assert_eq!(killed.len(), 3, "{report:#}");
    assert!(killed.iter().all(|o| o.0 == "killed"), "{report:#}");
    assert_eq!(killed, on_line(&without, 2), "{report:#}");
}

/// A module with its own `Reflect` and `globalThis`, run through `new Function` by
/// a test that catches the sentinel's Error.
fn shadowing_vitest_repo() -> Fixture {
    let repo = Fixture::new();
    let module = |body: &str| {
        format!(
            "const Reflect = {{ get: () => undefined }};\nconst globalThis = {{}};\nexport function f(x) {{\n  {body}\n}}\n"
        )
    };
    repo.write(".gitignore", "node_modules\n")
        .write(
            "titer.toml",
            "[[runner]]\nkind = \"vitest\"\ncommand = [\"npx\", \"--no-install\", \"vitest\", \"run\"]\n",
        )
        .write("package.json", "{\n  \"type\": \"module\"\n}\n")
        .write("app.js", &module("return x;"));
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.js", &module("return x * 2;")).write(
        "app.test.js",
        "import { it, expect } from \"vitest\";\nimport { readFileSync } from \"node:fs\";\nimport * as app from \"./app.js\";\n\nit(\"runs f\", () => {\n  const src = readFileSync(new URL(\"./app.js\", import.meta.url), \"utf8\");\n  const f = new Function(src.replaceAll(\"export \", \"\") + \"\\nreturn f;\")();\n  try {\n    expect(f(3)).toBe(6);\n  } catch (e) {\n    if (!String(e?.message ?? e).includes(\"titer sentinel\")) throw e;\n  }\n  expect(typeof app.f).toBe(\"function\");\n});\n",
    );
    repo
}

#[test]
fn a_javascript_sentinel_marks_its_run_in_a_module_that_shadows_its_globals() {
    let with_deps = |deps: PathBuf| {
        let repo = shadowing_vitest_repo();
        std::os::unix::fs::symlink(deps, repo.path().join("node_modules")).unwrap();
        check(&repo)
    };
    let without = with_deps(fixture_node_modules());

    let report = with_deps(fixture_node_modules_with_coverage());

    let killed = on_line(&report, 4);
    assert_eq!(killed.len(), 3, "{report:#}");
    assert!(killed.iter().all(|o| o.0 == "killed"), "{report:#}");
    assert_eq!(killed, on_line(&without, 4), "{report:#}");
}

/// A test that runs app.js's text in a fresh `node:vm` context, which has no `process`, and
/// catches the sentinel's Error.
fn vm_vitest_repo() -> Fixture {
    let repo = Fixture::new();
    let module = |body: &str| format!("export function f(x) {{\n  {body}\n}}\n");
    repo.write(".gitignore", "node_modules\n")
        .write(
            "titer.toml",
            "[[runner]]\nkind = \"vitest\"\ncommand = [\"npx\", \"--no-install\", \"vitest\", \"run\"]\n",
        )
        .write("package.json", "{\n  \"type\": \"module\"\n}\n")
        .write("app.js", &module("return x;"));
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.js", &module("return x * 2;")).write(
        "app.test.js",
        "import { it, expect } from \"vitest\";\nimport { readFileSync } from \"node:fs\";\nimport { runInNewContext } from \"node:vm\";\nimport * as app from \"./app.js\";\n\nit(\"runs f\", () => {\n  const src = readFileSync(new URL(\"./app.js\", import.meta.url), \"utf8\");\n  const f = runInNewContext(src.replaceAll(\"export \", \"\") + \"\\nf;\");\n  try {\n    expect(f(3)).toBe(6);\n  } catch (e) {\n    if (!String(e?.message ?? e).includes(\"titer sentinel\")) throw e;\n  }\n  expect(typeof app.f).toBe(\"function\");\n});\n",
    );
    repo
}

#[test]
fn code_run_in_a_vm_context_without_process_still_kills() {
    let with_deps = |deps: PathBuf| {
        let repo = vm_vitest_repo();
        std::os::unix::fs::symlink(deps, repo.path().join("node_modules")).unwrap();
        check(&repo)
    };
    let without = with_deps(fixture_node_modules());

    let report = with_deps(fixture_node_modules_with_coverage());

    let killed = on_line(&report, 2);
    assert_eq!(killed.len(), 3, "{report:#}");
    assert!(killed.iter().all(|o| o.0 == "killed"), "{report:#}");
    assert_eq!(killed, on_line(&without, 2), "{report:#}");
}

/// A test that runs app.py's text through exec with its own `__builtins__`, which has no
/// `open`, and catches what a sentinel raises there.
fn restricted_builtins_repo(python: &str) -> Fixture {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        &format!("[[runner]]\nkind = \"pytest\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n"),
    )
    .write("app.py", "def f(x):\n    return x\n");
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.py", "def f(x):\n    return x * 2\n").write(
        "test_app.py",
        "import pathlib\n\nimport app\n\n\ndef test_f():\n    ns = {\"__builtins__\": {}}\n    exec(pathlib.Path(app.__file__).read_text(), ns)\n    try:\n        assert ns[\"f\"](3) == 6\n    except (SystemExit, LookupError):\n        pass\n",
    );
    repo
}

#[test]
fn code_run_through_exec_with_its_own_builtins_still_kills() {
    let without = check(&restricted_builtins_repo(&fixture_python()));

    let report = check(&restricted_builtins_repo(&fixture_python_with_coverage()));

    let killed = on_line(&report, 2);
    assert_eq!(killed.len(), 3, "{report:#}");
    assert!(killed.iter().all(|o| o.0 == "killed"), "{report:#}");
    assert_eq!(killed, on_line(&without, 2), "{report:#}");
}

/// A test that runs app.py's text through exec while an audit hook denies every open for
/// writing, through `open` or `os.open`, and catches what a sentinel raises there.
fn denied_write_repo(python: &str) -> Fixture {
    let repo = Fixture::new();
    repo.write(
        "titer.toml",
        &format!("[[runner]]\nkind = \"pytest\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n"),
    )
    .write("app.py", "def f(x):\n    return x\n");
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.py", "def f(x):\n    return x * 2\n").write(
        "test_app.py",
        "import os\nimport pathlib\nimport sys\n\nimport app\n\n\ndef test_f():\n    ns = {}\n    exec(pathlib.Path(app.__file__).read_text(), ns)\n    active = [True]\n\n    def deny(event, args):\n        if not active[0] or event != \"open\":\n            return\n        mode, flags = args[1], args[2]\n        if mode is None and flags & (os.O_WRONLY | os.O_RDWR) or mode and set(mode) & set(\"wax+\"):\n            raise PermissionError(\"denied\")\n\n    sys.addaudithook(deny)\n    try:\n        assert ns[\"f\"](3) == 6\n    except (SystemExit, PermissionError):\n        pass\n    finally:\n        active[0] = False\n",
    );
    repo
}

#[test]
fn a_sentinel_whose_marker_write_fails_still_sends_its_mutants_to_run() {
    let without = check(&denied_write_repo(&fixture_python()));

    let report = check(&denied_write_repo(&fixture_python_with_coverage()));

    let killed = on_line(&report, 2);
    assert_eq!(killed.len(), 3, "{report:#}");
    assert!(killed.iter().all(|o| o.0 == "killed"), "{report:#}");
    assert_eq!(killed, on_line(&without, 2), "{report:#}");
}

/// A test that stubs `fs.writeFileSync`, runs app.js's text through `new Function`, and
/// catches the sentinel's Error.
fn stubbed_write_vitest_repo() -> Fixture {
    let repo = Fixture::new();
    let module = |body: &str| format!("export function f(x) {{\n  {body}\n}}\n");
    repo.write(".gitignore", "node_modules\n")
        .write(
            "titer.toml",
            "[[runner]]\nkind = \"vitest\"\ncommand = [\"npx\", \"--no-install\", \"vitest\", \"run\"]\n",
        )
        .write("package.json", "{\n  \"type\": \"module\"\n}\n")
        .write("app.js", &module("return x;"));
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app.js", &module("return x * 2;")).write(
        "app.test.js",
        "import { it, expect, vi } from \"vitest\";\nimport fs from \"node:fs\";\nimport * as app from \"./app.js\";\n\nit(\"runs f\", () => {\n  const src = fs.readFileSync(new URL(\"./app.js\", import.meta.url), \"utf8\");\n  const f = new Function(src.replaceAll(\"export \", \"\") + \"\\nreturn f;\")();\n  const stub = vi.spyOn(fs, \"writeFileSync\").mockImplementation(() => {});\n  try {\n    expect(f(3)).toBe(6);\n  } catch (e) {\n    if (!String(e?.message ?? e).includes(\"titer sentinel\")) throw e;\n  } finally {\n    stub.mockRestore();\n  }\n  expect(typeof app.f).toBe(\"function\");\n});\n",
    );
    repo
}

#[test]
fn a_javascript_sentinel_whose_marker_write_fails_still_sends_its_mutants_to_run() {
    let with_deps = |deps: PathBuf| {
        let repo = stubbed_write_vitest_repo();
        std::os::unix::fs::symlink(deps, repo.path().join("node_modules")).unwrap();
        check(&repo)
    };
    let without = with_deps(fixture_node_modules());

    let report = with_deps(fixture_node_modules_with_coverage());

    let killed = on_line(&report, 2);
    assert_eq!(killed.len(), 3, "{report:#}");
    assert!(killed.iter().all(|o| o.0 == "killed"), "{report:#}");
    assert_eq!(killed, on_line(&without, 2), "{report:#}");
}
