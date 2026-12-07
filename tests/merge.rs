mod common;

use std::path::{Path, PathBuf};

use common::{Fixture, assert_schema_valid, fixture_python, stdout_json};
use serde_json::Value;

const CLAMP_BASE: &str = "def clamp(x, hi):\n    return x\n";
const CLAMP_HEAD: &str = "def clamp(x, hi):\n    if x > hi:\n        return hi\n    return x\n";
const CLAMP_TEST: &str = "from app import clamp\n\n\ndef test_clamps_high_values():\n    assert clamp(5, 3) == 3\n\n\ndef test_keeps_low_values():\n    assert clamp(1, 3) == 1\n";
const SCALE_BASE: &str = "def scale(x):\n    return x * 2\n";
const SCALE_HEAD: &str = "def scale(x):\n    if x < 0:\n        return 0\n    return x * 2\n";
const SCALE_TEST_BASE: &str = "from app import scale\n\n\ndef test_doubles():\n    assert scale(2) == 4\n    assert scale(3) == 6\n";
// Passes on base, drops an assertion, and leaves the new branch untested.
const SCALE_TEST_HEAD: &str =
    "from app import scale\n\n\ndef test_doubles():\n    assert scale(2) == 4\n";

/// Two pytest runners in their own dirs, with a change to each and a file titer does not
/// analyze. Only the merge sees both the proof in api and the scan finding in nlp that fails
/// the gate.
fn two_runner_repo() -> Fixture {
    let repo = Fixture::new();
    let python = fixture_python();
    repo.write(
        "titer.toml",
        &format!(
            "[[runner]]\nname = \"api\"\nkind = \"pytest\"\ncwd = \"api\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n\n\
             [[runner]]\nname = \"nlp\"\nkind = \"pytest\"\ncwd = \"nlp\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n\n\
             [gate]\nfail_on_scan = true\n\n[mutate]\nbudget = \"120s\"\n"
        ),
    )
    .write("api/app.py", CLAMP_BASE)
    .write("nlp/app.py", SCALE_BASE)
    .write("nlp/tests/test_scale.py", SCALE_TEST_BASE)
    .write("README.md", "base\n");
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("api/app.py", CLAMP_HEAD)
        .write("api/tests/test_clamp.py", CLAMP_TEST)
        .write("nlp/app.py", SCALE_HEAD)
        .write("nlp/tests/test_scale.py", SCALE_TEST_HEAD)
        .write("README.md", "head\n");
    repo
}

fn without_timing(mut report: Value) -> Value {
    report.as_object_mut().unwrap().remove("timing");
    for mutant in report["mutants"].as_array_mut().unwrap() {
        mutant.as_object_mut().unwrap().remove("duration_ms");
    }
    report
}

/// Runs `check --runner NAME --json` and saves the partial report outside the repo.
fn partial(repo: &Fixture, runner: &str, extra: &[&str]) -> (PathBuf, Value) {
    let mut args = vec!["check", "--base", "main", "--json", "--runner", runner];
    args.extend(extra);
    let output = repo.titer(&args);
    let report = stdout_json(&output);
    let path = repo.scratch().join(format!("{runner}.json"));
    std::fs::write(&path, &output.stdout).unwrap();
    (path, report)
}

fn merge(repo: &Fixture, files: &[&Path]) -> std::process::Output {
    let mut cmd = repo.titer_cmd();
    cmd.args(["merge", "--json"]).args(files);
    cmd.output().unwrap()
}

#[test]
fn merging_a_partial_per_runner_matches_one_full_check() {
    let repo = two_runner_repo();

    let full = repo.titer(&["check", "--base", "main", "--json", "--workers", "2"]);
    let (api, api_report) = partial(&repo, "api", &["--workers", "2"]);
    let (nlp, _) = partial(&repo, "nlp", &["--workers", "2"]);
    let merged = merge(&repo, &[&nlp, &api]);

    let full_report = stdout_json(&full);
    assert_eq!(full_report["gate"]["status"], "fail", "{full_report:#}");
    assert_schema_valid(&api_report);
    assert_eq!(api_report["partial"]["runners"], serde_json::json!(["api"]));
    assert_eq!(api_report["base_sha"], full_report["base_sha"]);
    assert_eq!(api_report["head_tree"], full_report["head_tree"]);
    assert_eq!(api_report["tiers"], full_report["tiers"]);
    assert!(
        api_report["tests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["runner"] == "api"),
        "{api_report:#}"
    );
    let merged_report = stdout_json(&merged);
    assert_schema_valid(&merged_report);
    assert_eq!(merged.status.code(), full.status.code());
    assert_eq!(without_timing(merged_report), without_timing(full_report));
}

#[test]
fn a_partial_report_does_not_decide_the_gate() {
    let repo = two_runner_repo();

    let output = repo.titer(&["check", "--base", "main", "--json", "--runner", "nlp"]);

    // On its own, nlp's change is unproven, which fails a full check.
    assert_eq!(output.status.code(), Some(0));
    let report = stdout_json(&output);
    assert_eq!(report["gate"]["status"], "pass");
    assert!(
        report["gate"]["reasons"][0]
            .as_str()
            .unwrap()
            .contains("titer merge"),
        "{report:#}"
    );
}

#[test]
fn an_unknown_runner_is_a_config_error() {
    let repo = two_runner_repo();

    let output = repo.titer(&["check", "--json", "--runner", "web"]);

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("\"web\""), "stderr: {stderr}");
}

#[test]
fn merge_refuses_partials_of_different_heads() {
    let repo = two_runner_repo();
    let (api, _) = partial(&repo, "api", &["--only", "scan"]);
    repo.write("README.md", "later\n");
    let (nlp, _) = partial(&repo, "nlp", &["--only", "scan"]);

    let output = merge(&repo, &[&api, &nlp]);

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("head tree"), "stderr: {stderr}");
}

#[test]
fn merge_refuses_a_runner_covered_twice() {
    let repo = two_runner_repo();
    let (api, _) = partial(&repo, "api", &["--only", "scan"]);

    let output = merge(&repo, &[&api, &api]);

    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn a_partial_whose_head_is_not_green_makes_the_merged_gate_error() {
    let repo = two_runner_repo();
    repo.write(
        "api/tests/test_clamp.py",
        "from app import clamp\n\n\ndef test_clamps_high_values():\n    assert clamp(5, 3) == 4\n",
    );
    let (api, api_report) = partial(&repo, "api", &["--only", "prove"]);
    let (nlp, _) = partial(&repo, "nlp", &["--only", "prove"]);

    let output = merge(&repo, &[&api, &nlp]);

    assert_eq!(api_report["gate"]["status"], "error");
    assert_eq!(output.status.code(), Some(2));
    let report = stdout_json(&output);
    assert_eq!(report["gate"]["status"], "error");
    assert!(
        report["gate"]["reasons"][0]
            .as_str()
            .unwrap()
            .contains("head is not green"),
        "{report:#}"
    );
}
