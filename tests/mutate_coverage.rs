//! Coverage of the changed tests lets mutants on lines no changed test runs skip their runs.

mod common;

use std::path::Path;

use common::{
    Fixture, assert_schema_valid, fixture_node_modules_with_coverage, fixture_python,
    fixture_python_with_coverage, stdout_json,
};
use serde_json::Value;

const APP_BASE: &str = "def double(x):\n    return x\n";
const APP_HEAD: &str = "def double(x):\n    return x * 2\n\n\ndef never(x):\n    return x - 7\n";

/// Logs, for every pytest process, whether app.py still holds never's original line, so the
/// log shows each run of a mutant of never.
fn conftest(log: &Path) -> String {
    format!(
        "import pathlib\n\n_text = (pathlib.Path(__file__).parent / \"app.py\").read_text()\nwith open({log:?}, \"a\") as out:\n    out.write(\"original\\n\" if \"return x - 7\\n\" in _text else \"mutated\\n\")\n",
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
    std::fs::read_to_string(repo.scratch().join("runs.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == "mutated")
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
    // Coverage changes which mutants run, never their outcomes.
    let outcome = |report: &Value| -> Vec<(u64, String)> {
        outcomes(report).into_iter().map(|o| (o.0, o.1)).collect()
    };
    assert_eq!(outcome(&report), outcome(&with));
}

#[test]
fn coverage_that_changes_a_test_result_is_not_used() {
    let repo = python_repo(&fixture_python_with_coverage());
    repo.write(
        "test_app.py",
        "import os\n\nfrom app import double\n\n\ndef test_double():\n    assert \"COVERAGE_PROCESS_START\" not in os.environ\n    assert double(2) == 4\n",
    );

    let report = check(&repo);

    let never = on_line(&report, 6);
    assert!(
        !never.is_empty()
            && never
                .iter()
                .all(|o| *o == ("not_executed".to_string(), true)),
        "{report:#}"
    );
    assert_eq!(runs_of_mutated_never(&repo), never.len(), "{report:#}");
    let warnings = report["warnings"].to_string();
    assert!(
        warnings.contains("coverage") && warnings.contains("did not pass"),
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
