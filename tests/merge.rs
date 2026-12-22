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

/// Asserts that merging a partial per runner, and merging one partial from
/// `--runner api --runner nlp`, each give the full check's report, apart from timing, and
/// its exit code. Returns the merged report.
fn assert_merge_matches_full_check(repo: &Fixture, extra: &[&str]) -> Value {
    let mut args = vec!["check", "--base", "main", "--json"];
    args.extend(extra);
    let full = repo.titer(&args);
    let full_report = without_timing(stdout_json(&full));
    let (api, _) = partial(repo, "api", extra);
    let (nlp, _) = partial(repo, "nlp", extra);
    let merged = merge(repo, &[&nlp, &api]);
    args.extend(["--runner", "api", "--runner", "nlp"]);
    let both = repo.titer(&args);
    let both_path = repo.scratch().join("both.json");
    std::fs::write(&both_path, &both.stdout).unwrap();
    let both_report = stdout_json(&both);
    let merged_both = merge(repo, &[&both_path]);

    assert_eq!(
        both_report["partial"]["runners"],
        serde_json::json!(["api", "nlp"])
    );
    for output in [&merged, &merged_both] {
        let report = stdout_json(output);
        assert_schema_valid(&report);
        assert_eq!(output.status.code(), full.status.code());
        assert_eq!(without_timing(report), full_report);
    }
    stdout_json(&merged)
}

#[test]
fn merging_a_partial_per_runner_matches_one_full_check() {
    let repo = two_runner_repo();

    let merged_report = assert_merge_matches_full_check(&repo, &["--workers", "2"]);
    let (_, api_report) = partial(&repo, "api", &["--only", "scan"]);

    assert_eq!(merged_report["gate"]["status"], "fail", "{merged_report:#}");
    assert_schema_valid(&api_report);
    assert_eq!(api_report["partial"]["runners"], serde_json::json!(["api"]));
    assert_eq!(api_report["base_sha"], merged_report["base_sha"]);
    assert_eq!(api_report["head_tree"], merged_report["head_tree"]);
    assert_eq!(api_report["tiers"], serde_json::json!(["scan"]));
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
fn a_partial_whose_head_is_not_green_stops_every_runner_after_merge() {
    let repo = two_runner_repo();
    repo.write(
        "api/tests/test_clamp.py",
        "from app import clamp\n\n\ndef test_clamps_high_values():\n    assert clamp(5, 3) == 4\n",
    )
    .write(
        "nlp/tests/test_scale.py",
        "from app import scale\n\n\ndef test_doubles():\n    assert scale(2) == 4\n    assert scale(-1) == 0\n",
    );

    let report = assert_merge_matches_full_check(&repo, &["--only", "prove"]);

    assert_eq!(report["gate"]["status"], "error");
    // nlp's test is green on head, but a full check gives no verdict once api fails there.
    assert!(
        report["tests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["runner"] == "nlp")
    );
    assert!(
        report["tests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["verdict"].is_null()),
        "{report:#}"
    );
    assert!(
        report["gate"]["reasons"][0]
            .as_str()
            .unwrap()
            .contains("head is not green"),
        "{report:#}"
    );
}

#[test]
fn a_runner_that_cannot_start_and_one_with_a_failing_test_both_give_a_reason() {
    let repo = two_runner_repo();
    repo.write("api/pytest.ini", "[pytest]\naddopts = --nope\n")
        .write(
            "nlp/tests/test_scale.py",
            "from app import scale\n\n\ndef test_doubles():\n    assert scale(2) == 5\n",
        );

    let report = assert_merge_matches_full_check(&repo, &["--only", "prove"]);

    let reasons = report["gate"]["reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 2, "{report:#}");
    let first = reasons[0].as_str().unwrap();
    assert!(
        first.starts_with("runner \"api\" failed on head and reported no test results:\n"),
        "{first}"
    );
    assert!(first.contains("unrecognized arguments: --nope"), "{first}");
    assert_eq!(
        reasons[1],
        "head is not green: 1 changed test(s) fail on head: tests/test_scale.py::test_doubles"
    );
}

#[test]
fn a_runner_whose_tests_never_load_its_module_is_not_an_error_when_another_loads_its_own() {
    let repo = two_runner_repo();
    // nlp's changed test no longer imports the module that its change mutates.
    repo.write(
        "nlp/tests/test_scale.py",
        "def test_doubles():\n    assert 2 * 2 == 4\n",
    );

    let report = assert_merge_matches_full_check(&repo, &["--only", "mutate", "--workers", "2"]);

    assert_eq!(report["gate"]["status"], "pass", "{report:#}");
}

#[test]
fn canaries_that_survive_in_every_runner_make_the_merged_gate_error() {
    let repo = two_runner_repo();
    repo.write(
        "api/tests/test_clamp.py",
        "def test_unrelated():\n    assert True\n",
    )
    .write(
        "nlp/tests/test_scale.py",
        "def test_doubles():\n    assert 2 * 2 == 4\n",
    );

    let report = assert_merge_matches_full_check(&repo, &["--only", "mutate", "--workers", "2"]);

    assert_eq!(report["gate"]["status"], "error");
    assert!(
        report["gate"]["reasons"][0]
            .as_str()
            .unwrap()
            .contains("canary survived in every mutated module (api/app.py, nlp/app.py)"),
        "{report:#}"
    );
}

#[test]
fn a_budget_that_cuts_one_runner_short_leaves_the_others_their_own() {
    let repo = two_runner_repo();
    // Every mutant of the condition makes pause(1) sleep past the budget.
    repo.write(
        "api/app.py",
        "import time\n\n\ndef pause(x):\n    if x > 0:\n        time.sleep(60)\n    return x\n",
    )
    .write(
        "api/tests/test_clamp.py",
        "from app import pause\n\n\ndef test_pause():\n    assert pause(-1) == -1\n",
    )
    .write("nlp/app.py", "def scale(x):\n    return x + x\n")
    .write(
        "nlp/tests/test_scale.py",
        "from app import scale\n\n\ndef test_doubles():\n    assert scale(3) == 6\n",
    );

    let extra = ["--only", "mutate", "--budget", "6s", "--workers", "1"];
    let mut args = vec!["check", "--base", "main", "--json"];
    args.extend(extra);
    let full = repo.titer(&args);
    let (api, _) = partial(&repo, "api", &extra);
    let (nlp, _) = partial(&repo, "nlp", &extra);
    let separate = merge(&repo, &[&api, &nlp]);
    args.extend(["--runner", "api", "--runner", "nlp"]);
    let both = repo.titer(&args);
    let both_path = repo.scratch().join("both.json");
    std::fs::write(&both_path, &both.stdout).unwrap();
    let together = merge(&repo, &[&both_path]);

    // Where the budget cuts a run short, outcomes depend on wall-clock time, so each run is
    // checked for what the per-runner budget guarantees rather than compared with the others.
    for output in [&full, &separate, &together] {
        let report = stdout_json(output);
        let outcomes = |runner: &str| -> Vec<String> {
            report["mutants"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["runner"] == runner)
                .map(|m| m["outcome"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(output.status.code(), Some(0), "{report:#}");
        assert!(!outcomes("api").is_empty(), "{report:#}");
        assert!(outcomes("api").iter().all(|o| o == "not_run"), "{report:#}");
        assert!(outcomes("nlp").iter().any(|o| o == "killed"), "{report:#}");
    }
}

#[test]
fn every_runner_whose_suite_fails_on_head_is_named_after_merge() {
    let repo = Fixture::new();
    let python = fixture_python();
    let mut config = String::new();
    for runner in ["api", "nlp"] {
        config.push_str(&format!(
            "[[runner]]\nname = \"{runner}\"\nkind = \"pytest\"\ncwd = \"{runner}\"\ncommand = [\"{python}\", \"-m\", \"pytest\"]\n\n"
        ));
        repo.write(&format!("{runner}/app.py"), SCALE_BASE).write(
            &format!("{runner}/tests/test_app.py"),
            "def test_failure():\n    assert False\n",
        );
    }
    repo.write("titer.toml", &config);
    repo.commit_all("base");
    repo.git(&["checkout", "-q", "-b", "fix"]);
    for runner in ["api", "nlp"] {
        repo.write(&format!("{runner}/app.py"), SCALE_HEAD);
    }

    let report = assert_merge_matches_full_check(&repo, &["--only", "mutate"]);

    assert_eq!(report["gate"]["status"], "error");
    let reasons = report["gate"]["reasons"].to_string();
    assert!(
        reasons.contains("\\\"api\\\"") && reasons.contains("\\\"nlp\\\""),
        "{reasons}"
    );
}

#[test]
fn merge_refuses_a_partial_stopped_at_head_without_a_failure() {
    let repo = two_runner_repo();
    let (path, mut report) = partial(&repo, "api", &["--only", "scan"]);
    report["partial"]["stopped"] = serde_json::json!("head");
    std::fs::write(&path, report.to_string()).unwrap();

    let output = merge(&repo, &[&path]);

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("stopped at head"), "stderr: {stderr}");
}
