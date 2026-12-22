mod common;

use common::{Fixture, fixture_node_modules};
use titer::config::Config;
use titer::runner::{CaseResult, FailureKind, RunRequest, Runner, Selection, TestCase, TestRun};

const MATH: &str = r#"export function add(a: number, b: number): number {
  return a + b;
}

export function get(d: Record<string, number>): number {
  if (!("x" in d)) throw new TypeError("no x");
  return d.x;
}
"#;

// Lines matter: tests select by file:line.
const TESTS: &str = r#"import { describe, it, test, expect } from "vitest";
import { add, get } from "./math";

describe("outer", () => {
  describe("inner", () => {
    it("works", () => {
      expect(add(1, 2)).toBe(3);
    });
    it("works", () => {
      expect(add(1, 2)).toBe(4);
    });
  });
  it("works", () => {
    expect(add(2, 2)).toBe(4);
  });
  it.skip("skipped", () => {});
  test("throws", () => {
    get({});
  });
});
"#;

const BROKEN: &str = "import { it, expect } from \"vitest\";\nimport { nothere } from \"./nothere\";\n\nit(\"b\", () => {\n  expect(nothere).toBe(1);\n});\n";

fn fixture() -> Fixture {
    let repo = Fixture::new();
    repo.write("web/package.json", "{\"type\": \"module\"}\n")
        .write("web/src/math.ts", MATH)
        .write("web/src/math.test.ts", TESTS)
        .write("web/src/broken.test.ts", BROKEN);
    std::os::unix::fs::symlink(fixture_node_modules(), repo.path().join("web/node_modules"))
        .unwrap();
    repo
}

fn runner() -> Runner {
    let vitest = fixture_node_modules().join(".bin/vitest");
    let toml = format!(
        "[[runner]]\nkind = \"vitest\"\ncwd = \"web\"\ncommand = [\"{}\", \"run\"]\n",
        vitest.display()
    );
    Runner::new(Config::parse(&toml).unwrap().runners.remove(0))
}

fn case(runner: &Runner, file: &str, suite: &[&str], name: &str, line: u32) -> TestCase {
    let suite: Vec<String> = suite.iter().map(|s| s.to_string()).collect();
    TestCase {
        runner: runner.name().to_string(),
        file: file.to_string(),
        line,
        end_line: line,
        id: runner.test_id(file, &suite, name, line),
        suite,
        name: name.to_string(),
        skip: false,
    }
}

fn run(repo: &Fixture, runner: &Runner, selection: Selection, fail_fast: bool) -> TestRun {
    let scratch = repo.scratch().join("run");
    runner
        .run(&RunRequest {
            worktree: repo.path(),
            selection,
            fail_fast,
            timeout: None,
            deadline: titer::deadline::Deadline::NONE,
            scratch: &scratch,
        })
        .unwrap()
}

const FILE: &str = "web/src/math.test.ts";

#[test]
fn file_line_selects_exactly_one_of_two_tests_with_the_same_full_name() {
    let repo = fixture();
    let runner = runner();
    let second = case(&runner, FILE, &["outer", "inner"], "works", 9);
    assert_eq!(second.id, "src/math.test.ts:9");

    let run = run(
        &repo,
        &runner,
        Selection::Tests(std::slice::from_ref(&second)),
        false,
    );

    assert_eq!(run.executed(), 1, "{run:?}");
    let CaseResult::Failed(failure) = run.result_for(&second, "web") else {
        panic!("{run:?}")
    };
    assert_eq!(failure.kind, FailureKind::Assertion);
    assert_eq!(failure.exception_type.as_deref(), Some("AssertionError"));
    assert!(
        failure.message.contains("expected 3 to be 4"),
        "{}",
        failure.message
    );
    let first = case(&runner, FILE, &["outer", "inner"], "works", 6);
    assert_eq!(run.result_for(&first, "web"), CaseResult::NotRun);
}

#[test]
fn reports_green_red_skipped_file_errors_and_bad_lines() {
    let repo = fixture();
    let runner = runner();
    let mut skipped = case(&runner, FILE, &["outer"], "skipped", 16);
    skipped.skip = true;
    let cases = vec![
        case(&runner, FILE, &["outer", "inner"], "works", 6),
        case(&runner, FILE, &["outer"], "works", 13),
        case(&runner, FILE, &["outer"], "throws", 17),
        skipped,
        case(&runner, FILE, &["outer"], "gone", 3),
        case(&runner, "web/src/broken.test.ts", &[], "b", 4),
        case(&runner, "web/src/missing.test.ts", &[], "m", 1),
    ];

    let run = run(&repo, &runner, Selection::Tests(&cases), false);

    let results: Vec<CaseResult> = cases.iter().map(|c| run.result_for(c, "web")).collect();
    assert_eq!(results[0], CaseResult::Passed, "{run:?}");
    assert_eq!(results[1], CaseResult::Passed);
    let CaseResult::Failed(exception) = &results[2] else {
        panic!("{:?}", results[2])
    };
    assert_eq!(exception.kind, FailureKind::Exception);
    assert_eq!(exception.exception_type.as_deref(), Some("TypeError"));
    assert_eq!(exception.message, "no x");
    assert_eq!(results[3], CaseResult::Skipped);
    assert_eq!(results[4], CaseResult::NotRun);
    let CaseResult::Failed(import) = &results[5] else {
        panic!("{:?}", results[5])
    };
    assert!(import.message.contains("./nothere"), "{}", import.message);
    assert_eq!(results[6], CaseResult::NotRun);
    assert!(run.runner_error.is_none());
}

#[test]
fn a_selection_that_matches_nothing_executes_zero_tests() {
    let repo = fixture();
    let runner = runner();
    let cases = vec![case(&runner, FILE, &["outer"], "gone", 2)];

    let run = run(&repo, &runner, Selection::Tests(&cases), false);

    assert_eq!(run.executed(), 0);
    assert_eq!(run.result_for(&cases[0], "web"), CaseResult::NotRun);
}

#[test]
fn bail_stops_after_the_first_failure() {
    let repo = fixture();
    let runner = runner();
    let cases = vec![
        case(&runner, FILE, &["outer", "inner"], "works", 9),
        case(&runner, FILE, &["outer"], "throws", 17),
    ];

    let run = run(&repo, &runner, Selection::Tests(&cases), true);

    assert!(matches!(
        run.result_for(&cases[0], "web"),
        CaseResult::Failed(_)
    ));
    assert_eq!(run.result_for(&cases[1], "web"), CaseResult::NotRun);
}

#[test]
fn files_and_suite_select_whole_files() {
    let repo = fixture();
    let runner = runner();
    let files = vec![FILE.to_string()];

    let by_file = run(&repo, &runner, Selection::Files(&files), false);
    let suite = run(&repo, &runner, Selection::Suite, false);

    // Five tests, one of them skipped.
    assert_eq!(by_file.executed(), 4, "{by_file:?}");
    assert_eq!(suite.executed(), 4);
    assert_eq!(suite.file_errors.len(), 1);
}

#[test]
fn a_file_error_never_lands_on_a_test_in_another_file_with_the_same_name() {
    let repo = fixture();
    // web/x.test.ts is a path suffix of web/src/x.test.ts, which fails to load.
    repo.write("web/x.test.ts", &TESTS.replace("./math", "./src/math"))
        .write("web/src/x.test.ts", BROKEN);
    let runner = runner();
    let cases = vec![
        case(&runner, "web/x.test.ts", &["outer"], "works", 13),
        case(&runner, "web/src/x.test.ts", &[], "b", 4),
    ];

    let run = run(&repo, &runner, Selection::Tests(&cases), false);

    assert_eq!(
        run.result_for(&cases[0], "web"),
        CaseResult::Passed,
        "{run:?}"
    );
    assert!(matches!(
        run.result_for(&cases[1], "web"),
        CaseResult::Failed(_)
    ));
}

const EACH: &str = r#"import { it, expect } from "vitest";

it.each([
  ["a", 1],
  ["b", 2],
])("maps %s", (name, n) => {
  expect(n).toBeLessThan(2);
});
"#;

#[test]
fn an_each_table_is_one_test_selected_by_its_call_line() {
    let repo = fixture();
    repo.write("web/src/each.test.ts", EACH);
    let runner = runner();
    // The title is formatted at run time, so only the line identifies the test.
    let table = case(&runner, "web/src/each.test.ts", &[], "maps %s", 6);

    let run = run(
        &repo,
        &runner,
        Selection::Tests(std::slice::from_ref(&table)),
        false,
    );

    assert_eq!(run.executed(), 2, "{run:?}");
    assert!(matches!(
        run.result_for(&table, "web"),
        CaseResult::Failed(_)
    ));
}

#[test]
fn a_throwing_after_all_hook_is_a_file_error() {
    let repo = fixture();
    repo.write(
        "web/src/hook.test.ts",
        "import { it, expect, afterAll } from \"vitest\";\n\nafterAll(() => {\n  throw new Error(\"hook\");\n});\n\nit(\"passes\", () => {\n  expect(1).toBe(1);\n});\n",
    );
    let runner = runner();
    let test = case(&runner, "web/src/hook.test.ts", &[], "passes", 7);

    let run = run(
        &repo,
        &runner,
        Selection::Tests(std::slice::from_ref(&test)),
        false,
    );

    assert_eq!(run.result_for(&test, "web"), CaseResult::Passed, "{run:?}");
    assert_eq!(run.file_errors.len(), 1, "{run:?}");
}

#[test]
fn an_unhandled_error_outside_tests_fails_the_selected_file() {
    let repo = fixture();
    repo.write(
        "web/src/unhandled.test.ts",
        "import { it, expect } from \"vitest\";\n\nit(\"passes\", () => {\n  setTimeout(() => { throw new Error(\"late\"); }, 0);\n  expect(1).toBe(1);\n});\n\nit(\"waits\", async () => {\n  await new Promise((r) => setTimeout(r, 50));\n});\n",
    );
    let runner = runner();
    let test = case(&runner, "web/src/unhandled.test.ts", &[], "passes", 3);
    let wait = case(&runner, "web/src/unhandled.test.ts", &[], "waits", 8);

    let run = run(&repo, &runner, Selection::Tests(&[test, wait]), false);

    assert_eq!(run.file_errors.len(), 1, "{run:?}");
    assert!(
        run.file_errors[0].failure.message.contains("unhandled"),
        "{run:?}"
    );
}

// vitest cannot select a conditional test by line and still apply its condition.
const CONDITIONAL: &str = r#"import { describe, expect, it } from "vitest";

it.skipIf(false)("runs", () => {});
it.skipIf(true)("a (b|c) $1", () => {
  throw new Error("skipped");
});
describe("suite", () => {
  it.runIf(false).each([1, 2])("case %i", () => {
    throw new Error("skipped");
  });
});
"#;

fn conditional() -> Fixture {
    let repo = fixture();
    repo.write("web/src/cond.test.ts", CONDITIONAL);
    repo
}

const CONDITIONAL_FILE: &str = "web/src/cond.test.ts";

#[test]
fn a_conditional_test_is_skipped_by_its_condition() {
    let repo = conditional();
    let runner = runner();
    let cases = [
        case(&runner, CONDITIONAL_FILE, &[], "runs", 3),
        case(&runner, CONDITIONAL_FILE, &[], "a (b|c) $1", 4),
        case(&runner, CONDITIONAL_FILE, &["suite"], "case %i", 8),
        case(&runner, FILE, &["outer"], "works", 13),
    ];

    // Alone and beside the others, since the others decide which tests vitest selects.
    for selected in [&cases[..], &cases[..2]] {
        let run = run(&repo, &runner, Selection::Tests(selected), false);

        let results: Vec<CaseResult> = selected.iter().map(|c| run.result_for(c, "web")).collect();
        let expected = [
            CaseResult::Passed,
            CaseResult::Skipped,
            CaseResult::Skipped,
            CaseResult::Passed,
        ];
        assert_eq!(results, expected[..selected.len()], "{run:?}");
        assert!(run.file_errors.is_empty(), "{run:?}");
    }
}

// Each test that is not selected changes what the selected ones read, now or in a later run,
// and has a selected test's name or a longer one that ends in it.
const NEIGHBORS: &str = r#"import { existsSync, writeFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
const change = () => writeFileSync("changed", "");
const check = () => expect(existsSync("changed")).toBe(false);
const skipped = () => { change(); throw new Error("skipped"); };

it("adds", change);
it("math adds", () => { change(); expect(1).toBe(2); });
it("fails", () => expect(1).toBe(2));
it.runIf(true)("adds", check);
it.runIf(false)("adds", skipped);
describe("math", () => {
  it.runIf(true)("adds", check);
  it.skipIf(true)("adds", skipped);
});
describe.each([[1, true], [2, false]])("case (%i)", (_, on) => {
  it.runIf(on)("adds", on ? check : skipped);
  describe("$1", () => { it.skipIf(!on)("subtracts", on ? check : skipped); });
});
it("case (2) adds", check);
"#;

#[test]
fn only_the_selected_tests_run_beside_a_conditional_one() {
    let repo = conditional();
    repo.write(CONDITIONAL_FILE, NEIGHBORS);
    let runner = runner();
    let cases = [
        case(&runner, CONDITIONAL_FILE, &[], "fails", 9),
        case(&runner, CONDITIONAL_FILE, &[], "adds", 10),
        case(&runner, CONDITIONAL_FILE, &[], "adds", 11),
        case(&runner, CONDITIONAL_FILE, &["math"], "adds", 13),
        case(&runner, CONDITIONAL_FILE, &["math"], "adds", 14),
        case(&runner, CONDITIONAL_FILE, &["case (%i)"], "adds", 17),
        case(
            &runner,
            CONDITIONAL_FILE,
            &["case (%i)", "$1"],
            "subtracts",
            18,
        ),
        // vitest 5 calls the skipped test "case (2) > adds".
        case(&runner, CONDITIONAL_FILE, &[], "case (2) adds", 20),
        case(&runner, FILE, &["outer"], "works", 13),
    ];

    for selected in cases[1..].chunks(1).chain([&cases[..]]) {
        let run = run(&repo, &runner, Selection::Tests(selected), false);

        for case in selected {
            let result = run.result_for(case, "web");
            match case.line {
                9 => assert!(matches!(result, CaseResult::Failed(_)), "{run:?}"),
                11 | 14 => assert_eq!(result, CaseResult::Skipped, "{case:?}: {run:?}"),
                _ => assert_eq!(result, CaseResult::Passed, "{case:?}: {run:?}"),
            }
        }
        assert!(run.file_errors.is_empty(), "{run:?}");
        assert!(!repo.path().join("web/changed").exists(), "{selected:?}");
    }
}

const ROWS: &str = r#"import { describe, expect, it } from "vitest";

describe.each([true, false])("case %s", (on) => {
  it.runIf(on)("row", () => expect(on).toBe(true));
});
it("excluded", () => expect(1).toBe(2));
it.skipIf(true)("skipped", () => expect(1).toBe(2));
it.skipIf(false)("row", () => {});
"#;

#[test]
fn a_name_filter_of_the_repo_stays_in_force() {
    let mut in_command = runner();
    in_command
        .config
        .command
        .extend(["-t".into(), "row".into()]);
    let config = "export default { test: { testNamePattern: /row/ } };\n";
    for (runner, config) in [(runner(), config), (in_command, "export default {};\n")] {
        let repo = conditional();
        repo.write(CONDITIONAL_FILE, ROWS)
            .write("web/vitest.config.mjs", config);
        let cases = [
            case(&runner, CONDITIONAL_FILE, &["case %s"], "row", 4),
            case(&runner, CONDITIONAL_FILE, &[], "excluded", 6),
            case(&runner, CONDITIONAL_FILE, &[], "row", 8),
        ];

        let run = run(&repo, &runner, Selection::Tests(&cases), false);

        let results: Vec<CaseResult> = cases.iter().map(|c| run.result_for(c, "web")).collect();
        // A second filter for the skipped case would replace the repo's, so all cases stay out.
        let expected = [CaseResult::Skipped, CaseResult::Skipped, CaseResult::Passed];
        assert_eq!(results, expected, "{run:?}");
    }
}

#[test]
fn a_condition_counts_in_every_vitest_project() {
    let repo = conditional();
    let test = r#"import { expect, it } from "vitest";
it.skipIf(true)("never", () => expect(1).toBe(2));
it.skipIf(process.env.PROJECT === "b")("in a", () => expect(process.env.PROJECT).toBe("a"));
it.runIf(process.env.PROJECT)("in both", () => {});
"#;
    let project = |name: &str| {
        format!(
            "{{ test: {{ name: '{name}', env: {{ PROJECT: '{name}' }}, include: ['src/cond.test.ts'] }} }}"
        )
    };
    // One worker, so vitest has not loaded the file for both projects when titer cancels.
    let config = format!(
        "export default {{ test: {{ maxWorkers: 1, projects: [{}, {}] }} }};\n",
        project("a"),
        project("b")
    );
    repo.write(CONDITIONAL_FILE, test)
        .write("web/vitest.config.mjs", &config);
    let runner = runner();
    let cases = [
        case(&runner, CONDITIONAL_FILE, &[], "never", 2),
        case(&runner, CONDITIONAL_FILE, &[], "in a", 3),
        case(&runner, CONDITIONAL_FILE, &[], "in both", 4),
    ];

    let run = run(&repo, &runner, Selection::Tests(&cases), false);

    let results: Vec<CaseResult> = cases.iter().map(|c| run.result_for(c, "web")).collect();
    let expected = [CaseResult::Skipped, CaseResult::Skipped, CaseResult::Passed];
    assert_eq!(results, expected, "{run:?}");
}

#[test]
fn a_condition_comes_from_the_selected_file_only() {
    let repo = conditional();
    let test = r#"import { expect, it } from "vitest";
it.runIf(true)("runs", () => {});
it.runIf(false)("is skipped", () => expect(1).toBe(2));
"#;
    let other = r#"import { it } from "vitest";
it.skip("other", () => {});
it("other too", () => {});
"#;
    // vitest matches a file argument anywhere in a path, and one worker loads this file first.
    repo.write(CONDITIONAL_FILE, test)
        .write("web/lib/src/cond.test.ts", other)
        .write(
            "web/vitest.config.mjs",
            // An instance field hides a method that a subclass of this sequencer defines.
            "class ByPath { sort = (files) => files.sort((a, b) => a.moduleId < b.moduleId ? -1 : 1); }\n\
             export default { test: { maxWorkers: 1, sequence: { sequencer: ByPath } } };\n",
        );
    let runner = runner();
    let cases = [
        case(&runner, CONDITIONAL_FILE, &[], "runs", 2),
        case(&runner, CONDITIONAL_FILE, &[], "is skipped", 3),
    ];

    let run = run(&repo, &runner, Selection::Tests(&cases), false);

    let results: Vec<CaseResult> = cases.iter().map(|c| run.result_for(c, "web")).collect();
    let expected = [CaseResult::Passed, CaseResult::Skipped];
    assert_eq!(results, expected, "{run:?}");
}

#[test]
fn a_shard_of_the_command_does_not_hide_a_condition() {
    let repo = conditional();
    let test = r#"import { expect, it } from "vitest";
it.skipIf(true)("never", () => expect(1).toBe(2));
"#;
    let files = [CONDITIONAL_FILE, "web/src/other.test.ts"];
    let mut runner = runner();
    runner.config.command.push("--shard=2/2".into());
    let cases = files.map(|file| {
        repo.write(file, test);
        case(&runner, file, &[], "never", 2)
    });

    let run = run(&repo, &runner, Selection::Tests(&cases), false);

    let results = cases.each_ref().map(|c| run.result_for(c, "web"));
    assert_eq!(
        results,
        [CaseResult::Skipped, CaseResult::Skipped],
        "{run:?}"
    );
}
