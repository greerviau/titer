mod common;

use common::{Fixture, fixture_node_modules};
use titer::config::Config;
use titer::runner::{
    CaseResult, FailureKind, RunRequest, Runner, Selection, TestCase, TestRun, Warm,
};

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
        "[[runner]]\nkind = \"vitest\"\nwarm = true\ncwd = \"web\"\ncommand = [\"{}\", \"run\"]\n",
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

fn run_warm(
    repo: &Fixture,
    runner: &Runner,
    warm: &mut Warm,
    selection: Selection,
    timeout: Option<std::time::Duration>,
) -> TestRun {
    run_warm_after(repo, runner, warm, selection, timeout, "web/src/math.ts")
}

/// A warm run after the mutate tier wrote `edited`.
fn run_warm_after(
    repo: &Fixture,
    runner: &Runner,
    warm: &mut Warm,
    selection: Selection,
    timeout: Option<std::time::Duration>,
    edited: &str,
) -> TestRun {
    let scratch = repo.scratch().join("warm");
    runner
        .run_warm(
            warm,
            &RunRequest {
                worktree: repo.path(),
                selection,
                fail_fast: true,
                timeout,
                deadline: titer::deadline::Deadline::NONE,
                scratch: &scratch,
            },
            edited,
        )
        .unwrap()
}

fn statuses(run: &TestRun, cases: &[TestCase]) -> Vec<CaseResult> {
    cases.iter().map(|c| run.result_for(c, "web")).collect()
}

#[test]
fn a_warm_vitest_sees_each_edit_and_matches_a_fresh_process() {
    let repo = fixture();
    let runner = runner();
    let cases = vec![
        case(&runner, FILE, &["outer", "inner"], "works", 6),
        case(&runner, FILE, &["outer"], "works", 13),
    ];
    let mut warm = Warm::default();

    let fresh = run(&repo, &runner, Selection::Tests(&cases), true);
    let first = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);
    assert_eq!(statuses(&first, &cases), statuses(&fresh, &cases));
    assert_eq!(
        statuses(&first, &cases),
        [CaseResult::Passed, CaseResult::Passed],
        "{first:?}"
    );

    repo.write("web/src/math.ts", &MATH.replace("a + b", "a - b"));
    let fresh = run(&repo, &runner, Selection::Tests(&cases), true);
    let mutated = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);
    assert!(
        matches!(statuses(&mutated, &cases)[0], CaseResult::Failed(_)),
        "{mutated:?}"
    );
    assert_eq!(statuses(&mutated, &cases), statuses(&fresh, &cases));

    // A file restored after a run is reloaded too, when the next run edits another file.
    repo.write("web/src/math.ts", MATH)
        .write("web/src/other.ts", "export const other = 1;\n");
    let restored = run_warm_after(
        &repo,
        &runner,
        &mut warm,
        Selection::Tests(&cases),
        None,
        "web/src/other.ts",
    );
    assert_eq!(
        statuses(&restored, &cases),
        [CaseResult::Passed, CaseResult::Passed],
        "{restored:?}"
    );

    // A file error and a missing file come back as from a fresh process.
    let broken = [
        case(&runner, "web/src/broken.test.ts", &[], "b", 4),
        case(&runner, "web/src/missing.test.ts", &[], "m", 1),
    ];
    let fresh = run(&repo, &runner, Selection::Tests(&broken), true);
    let warm_run = run_warm(&repo, &runner, &mut warm, Selection::Tests(&broken), None);
    assert_eq!(statuses(&warm_run, &broken), statuses(&fresh, &broken));
    assert!(
        matches!(statuses(&warm_run, &broken)[0], CaseResult::Failed(_)),
        "{warm_run:?}"
    );
}

#[test]
fn a_warm_vitest_that_hangs_times_out_and_the_next_run_gets_a_new_one() {
    let repo = fixture();
    let runner = runner();
    let cases = vec![case(&runner, FILE, &["outer"], "works", 13)];
    let mut warm = Warm::default();
    let timeout = Some(std::time::Duration::from_secs(5));
    assert!(run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), timeout).executed() == 1);

    repo.write(
        "web/src/math.ts",
        &MATH.replace("return a + b;", "while (true) {}"),
    );
    let started = std::time::Instant::now();
    let hung = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), timeout);
    assert!(hung.timed_out && !hung.past_deadline, "{hung:?}");
    // Only a run that waited on the hang itself would take this long; killing a busy
    // machine's vitest can take seconds past the timeout.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "took {:?}",
        started.elapsed()
    );

    repo.write("web/src/math.ts", MATH);
    let after = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), timeout);
    assert_eq!(statuses(&after, &cases), [CaseResult::Passed], "{after:?}");
}

#[test]
fn a_run_that_kills_the_warm_vitest_reruns_in_its_own_process() {
    let repo = fixture();
    let runner = runner();
    let cases = vec![case(&runner, FILE, &["outer"], "works", 13)];
    let mut warm = Warm::default();
    run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);

    // The test worker kills the vitest that started it, warm or not.
    repo.write(
        "web/src/math.ts",
        &MATH.replace(
            "return a + b;",
            "process.kill(process.ppid, \"SIGKILL\");\n  return a + b;",
        ),
    );
    let fresh = run(&repo, &runner, Selection::Tests(&cases), true);
    let killed = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);
    assert_eq!(statuses(&killed, &cases), statuses(&fresh, &cases));
    assert_eq!(killed.executed(), 0, "{killed:?}");

    repo.write("web/src/math.ts", MATH);
    let after = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);
    assert_eq!(statuses(&after, &cases), [CaseResult::Passed], "{after:?}");
}

#[test]
fn a_vitest_runner_runs_a_process_per_mutant_unless_it_sets_warm() {
    for (setting, loads) in [("", 3), ("warm = true\n", 1)] {
        let repo = fixture();
        repo.write(
            "web/vite.config.ts",
            "import { appendFileSync } from \"node:fs\";\n\nappendFileSync(\"loads.txt\", \"x\");\nexport default {};\n",
        );
        let toml = format!(
            "[[runner]]\nkind = \"vitest\"\n{setting}cwd = \"web\"\ncommand = [\"{}\", \"run\"]\n",
            fixture_node_modules().join(".bin/vitest").display()
        );
        let runner = Runner::new(Config::parse(&toml).unwrap().runners.remove(0));
        let cases = vec![case(&runner, FILE, &["outer"], "works", 13)];
        let mut warm = Warm::default();

        for _ in 0..3 {
            let run = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);
            assert_eq!(statuses(&run, &cases), [CaseResult::Passed], "{run:?}");
        }

        let loaded = std::fs::read_to_string(repo.path().join("web/loads.txt")).unwrap();
        assert_eq!(loaded.len(), loads, "{setting:?}");
    }
}

#[test]
fn a_command_that_does_not_name_vitest_runs_a_process_per_run() {
    let repo = fixture();
    repo.write(
        "web/package.json",
        &format!(
            "{{\"type\": \"module\", \"scripts\": {{\"test\": \"{} run\"}}}}\n",
            fixture_node_modules().join(".bin/vitest").display()
        ),
    );
    let toml = "[[runner]]\nkind = \"vitest\"\nwarm = true\ncwd = \"web\"\ncommand = [\"npm\", \"test\", \"--\"]\n";
    let runner = Runner::new(Config::parse(toml).unwrap().runners.remove(0));
    let cases = vec![case(&runner, FILE, &["outer"], "works", 13)];
    let mut warm = Warm::default();

    let first = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);

    assert_eq!(statuses(&first, &cases), [CaseResult::Passed], "{first:?}");
}

#[test]
fn a_warm_vitest_loads_its_config_with_the_environment_of_vitest_run() {
    let repo = fixture();
    repo.write(
        "web/vite.config.ts",
        "export default {\n  define: { __UNDER_VITEST__: JSON.stringify(process.env.VITEST === \"true\" && process.env.TEST === \"true\") },\n};\n",
    )
    .write(
        "web/src/env.test.ts",
        "import { it, expect } from \"vitest\";\n\ndeclare const __UNDER_VITEST__: boolean;\n\nit(\"sees vitest\", () => {\n  expect(__UNDER_VITEST__).toBe(true);\n});\n",
    );
    let runner = runner();
    let cases = vec![case(&runner, "web/src/env.test.ts", &[], "sees vitest", 5)];
    let mut warm = Warm::default();

    let fresh = run(&repo, &runner, Selection::Tests(&cases), true);
    let warm_run = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);

    assert_eq!(statuses(&fresh, &cases), [CaseResult::Passed], "{fresh:?}");
    assert_eq!(
        statuses(&warm_run, &cases),
        [CaseResult::Passed],
        "{warm_run:?}"
    );
}

#[test]
fn waiting_for_a_warm_vitest_to_start_counts_against_the_timeout() {
    let repo = fixture();
    repo.write(
        "web/vite.config.ts",
        "await new Promise((r) => setTimeout(r, 4000));\nexport default {};\n",
    );
    let runner = runner();
    let cases = vec![case(&runner, FILE, &["outer"], "works", 13)];
    let mut warm = Warm::default();
    let timeout = std::time::Duration::from_secs(1);

    let started = std::time::Instant::now();
    let slow = run_warm(
        &repo,
        &runner,
        &mut warm,
        Selection::Tests(&cases),
        Some(timeout),
    );

    assert!(slow.timed_out && !slow.past_deadline, "{slow:?}");
    // Waiting out the 4 s config would take past 4 s, so 2.5 s leaves room for a busy machine.
    assert!(
        started.elapsed() < timeout + std::time::Duration::from_millis(1500),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn a_fallback_after_the_warm_vitest_dies_gets_only_the_time_left() {
    let repo = fixture();
    let runner = runner();
    let cases = vec![case(&runner, FILE, &["outer"], "works", 13)];
    let mut warm = Warm::default();
    run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);

    // The test worker waits 3 s, then kills the vitest that started it. A fallback with the
    // 1 s left times out at about 4 s; one that got the whole 4 s again would run its own
    // vitest and test for at least another 3 s, past 7 s. The bound sits between the two,
    // with room for a busy machine.
    repo.write(
        "web/src/math.ts",
        &MATH.replace(
            "return a + b;",
            "Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 3000);\n  process.kill(process.ppid, \"SIGKILL\");\n  return a + b;",
        ),
    );
    let timeout = std::time::Duration::from_secs(4);
    let started = std::time::Instant::now();
    let killed = run_warm(
        &repo,
        &runner,
        &mut warm,
        Selection::Tests(&cases),
        Some(timeout),
    );

    assert!(killed.timed_out, "{killed:?}");
    assert!(
        started.elapsed() < timeout + std::time::Duration::from_millis(1500),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn a_command_that_wraps_vitest_keeps_what_the_wrapper_sets() {
    let repo = fixture();
    repo.write(
        "web/src/env.test.ts",
        "import { it, expect } from \"vitest\";\n\nit(\"sees the wrapper\", () => {\n  expect(process.env.FROM_COMMAND).toBe(\"yes\");\n});\n",
    );
    let toml = format!(
        "[[runner]]\nkind = \"vitest\"\nwarm = true\ncwd = \"web\"\ncommand = [\"env\", \"FROM_COMMAND=yes\", \"{}\", \"run\"]\n",
        fixture_node_modules().join(".bin/vitest").display()
    );
    let runner = Runner::new(Config::parse(&toml).unwrap().runners.remove(0));
    let cases = vec![case(
        &runner,
        "web/src/env.test.ts",
        &[],
        "sees the wrapper",
        3,
    )];
    let mut warm = Warm::default();

    let fresh = run(&repo, &runner, Selection::Tests(&cases), true);
    let first = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);
    let second = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);

    assert_eq!(statuses(&fresh, &cases), [CaseResult::Passed], "{fresh:?}");
    assert_eq!(statuses(&first, &cases), [CaseResult::Passed], "{first:?}");
    assert_eq!(
        statuses(&second, &cases),
        [CaseResult::Passed],
        "{second:?}"
    );
}

/// A web dir whose root config imports `settings.ts` and lists project configs.
fn root_config_fixture(root_config: &str, test: &str) -> Fixture {
    let repo = Fixture::new();
    repo.write("web/package.json", "{\"type\": \"module\"}\n")
        .write("web/settings.ts", "export const value = 1;\n")
        .write("web/vitest.config.ts", root_config)
        .write(
            "web/vitest.one.config.ts",
            "export default { define: { VALUE: 1 }, test: { name: \"one\", include: [\"*.test.ts\"] } };\n",
        )
        .write(
            "web/vitest.two.config.ts",
            "export default { define: { VALUE: 2 }, test: { name: \"two\", include: [\"*.test.ts\"] } };\n",
        )
        .write("web/src/math.ts", MATH)
        .write("web/a.test.ts", test);
    std::os::unix::fs::symlink(fixture_node_modules(), repo.path().join("web/node_modules"))
        .unwrap();
    repo
}

/// Starts a warm vitest with `settings.ts` at 1, sets it to 2, and checks that the warm
/// run after that edit fails as a fresh process does.
fn assert_settings_edit_matches_a_fresh_process(repo: &Fixture) {
    let runner = runner();
    let cases = vec![case(&runner, "web/a.test.ts", &[], "value", 4)];
    let mut warm = Warm::default();
    let first = run_warm(repo, &runner, &mut warm, Selection::Tests(&cases), None);
    assert_eq!(statuses(&first, &cases), [CaseResult::Passed], "{first:?}");

    repo.write("web/settings.ts", "export const value = 2;\n");
    let edited = run_warm_after(
        repo,
        &runner,
        &mut warm,
        Selection::Tests(&cases),
        None,
        "web/settings.ts",
    );
    // A fresh run after the warm one, since a global setup's output outlives its run.
    let fresh = run(repo, &runner, Selection::Tests(&cases), true);

    assert!(
        matches!(statuses(&fresh, &cases)[0], CaseResult::Failed(_)),
        "{fresh:?}"
    );
    assert_eq!(
        statuses(&edited, &cases),
        statuses(&fresh, &cases),
        "{edited:?}"
    );
}

#[test]
fn a_file_the_root_config_imports_runs_in_a_fresh_process_once_edited() {
    let repo = root_config_fixture(
        "import { value } from \"./settings\";\n\nexport default {\n  test: { projects: [value === 1 ? \"./vitest.one.config.ts\" : \"./vitest.two.config.ts\"] },\n};\n",
        "import { it, expect } from \"vitest\";\n\ndeclare const VALUE: number;\nit(\"value\", () => {\n  expect(VALUE).toBe(1);\n});\n",
    );
    assert_settings_edit_matches_a_fresh_process(&repo);
}

#[test]
fn a_file_the_root_config_reads_runs_in_a_fresh_process_once_edited() {
    let test = "import { it, expect } from \"vitest\";\n\ndeclare const VALUE: number;\nit(\"value\", () => {\n  expect(VALUE).toBe(1);\n});\n";
    let configs = [
        "import { readFileSync } from \"node:fs\";\n\nconst value = Number(readFileSync(new URL(\"./settings.ts\", import.meta.url), \"utf8\").match(/\\d+/)[0]);\nexport default { define: { VALUE: value } };\n",
        "import fs from \"node:fs\";\n\nconst text = await fs.promises.readFile(\"settings.ts\", \"utf8\");\nexport default { define: { VALUE: Number(text.match(/\\d+/)[0]) } };\n",
        "const file = \"./settings\" + \".ts\";\nconst { value } = await import(new URL(file, import.meta.url).href);\nexport default { define: { VALUE: value } };\n",
        "import { readFileSync } from \"node:fs\";\n\nconst text = readFileSync(Buffer.from(\"settings.ts\"), \"utf8\");\nexport default { define: { VALUE: Number(text.match(/\\d+/)[0]) } };\n",
        "import { execFileSync } from \"node:child_process\";\n\nconst text = execFileSync(\"cat\", [\"settings.ts\"], { encoding: \"utf8\" });\nexport default { define: { VALUE: Number(text.match(/\\d+/)[0]) } };\n",
        "import { Worker } from \"node:worker_threads\";\n\nconst text = await new Promise((done) => new Worker(\"require('node:worker_threads').parentPort.postMessage(require('node:fs').readFileSync('settings.ts', 'utf8'))\", { eval: true }).once(\"message\", done));\nexport default { define: { VALUE: Number(text.match(/\\d+/)[0]) } };\n",
    ];
    for config in configs {
        let repo = root_config_fixture(config, test);
        assert_settings_edit_matches_a_fresh_process(&repo);
    }
}

#[test]
fn a_root_global_setup_runs_in_a_fresh_process_per_run() {
    let repo = root_config_fixture(
        "export default {\n  test: { globalSetup: [\"./setup.ts\"], projects: [\"./vitest.one.config.ts\"] },\n};\n",
        "import { it, expect } from \"vitest\";\nimport { readFileSync } from \"node:fs\";\n\nit(\"value\", () => {\n  expect(readFileSync(\"value.txt\", \"utf8\")).toBe(\"1\");\n});\n",
    );
    repo.write(
        "web/setup.ts",
        "import { writeFileSync } from \"node:fs\";\nimport { value } from \"./settings\";\n\nexport default function () {\n  writeFileSync(\"value.txt\", String(value));\n}\n",
    );
    assert_settings_edit_matches_a_fresh_process(&repo);
}

#[test]
fn a_changed_filter_in_the_command_holds_for_every_warm_run() {
    let repo = Fixture::new();
    repo.write(".gitignore", "node_modules\n")
        .write("web/package.json", "{\"type\": \"module\"}\n")
        .write("web/src/math.ts", MATH)
        .write("web/a.ts", "export const value = 1;\n")
        .write("web/b.ts", "export const value = 1;\n")
        .write(
            "web/a.test.ts",
            "import { it, expect } from \"vitest\";\nimport { value } from \"./a\";\n\nit(\"a\", () => {\n  expect(value).toBe(1);\n});\n",
        )
        .write(
            "web/b.test.ts",
            "import { it, expect } from \"vitest\";\nimport { value } from \"./b\";\n\nit(\"b\", () => {\n  expect(value).toBe(2);\n});\n",
        );
    std::os::unix::fs::symlink(fixture_node_modules(), repo.path().join("web/node_modules"))
        .unwrap();
    repo.commit_all("base");
    repo.write("web/a.ts", "export const value = 1; // changed\n");
    let toml = format!(
        "[[runner]]\nkind = \"vitest\"\nwarm = true\ncwd = \"web\"\ncommand = [\"{}\", \"run\", \"--changed\", \"HEAD\"]\n",
        fixture_node_modules().join(".bin/vitest").display()
    );
    let runner = Runner::new(Config::parse(&toml).unwrap().runners.remove(0));
    let cases = vec![
        case(&runner, "web/a.test.ts", &[], "a", 4),
        case(&runner, "web/b.test.ts", &[], "b", 4),
    ];
    let mut warm = Warm::default();

    let fresh = run(&repo, &runner, Selection::Tests(&cases), true);
    let runs: Vec<TestRun> = (0..3)
        .map(|_| run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None))
        .collect();

    assert_eq!(
        statuses(&fresh, &cases),
        [CaseResult::Passed, CaseResult::NotRun],
        "{fresh:?}"
    );
    for warm_run in &runs {
        assert_eq!(
            statuses(warm_run, &cases),
            statuses(&fresh, &cases),
            "{warm_run:?}"
        );
    }
}

#[test]
fn a_wrapper_script_named_vitest_keeps_what_it_sets() {
    let repo = fixture();
    repo.write(
        "web/tools/vitest",
        &format!(
            "#!/bin/sh\nexport FROM_COMMAND=yes\nexec {} \"$@\"\n",
            fixture_node_modules().join(".bin/vitest").display()
        ),
    )
    .write(
        "web/src/env.test.ts",
        "import { it, expect } from \"vitest\";\n\nit(\"sees the wrapper\", () => {\n  expect(process.env.FROM_COMMAND).toBe(\"yes\");\n});\n",
    );
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        repo.path().join("web/tools/vitest"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let toml = "[[runner]]\nkind = \"vitest\"\nwarm = true\ncwd = \"web\"\ncommand = [\"tools/vitest\", \"run\"]\n";
    let runner = Runner::new(Config::parse(toml).unwrap().runners.remove(0));
    let cases = vec![case(
        &runner,
        "web/src/env.test.ts",
        &[],
        "sees the wrapper",
        3,
    )];
    let mut warm = Warm::default();

    let fresh = run(&repo, &runner, Selection::Tests(&cases), true);
    let first = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);
    let second = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);

    assert_eq!(statuses(&fresh, &cases), [CaseResult::Passed], "{fresh:?}");
    assert_eq!(statuses(&first, &cases), [CaseResult::Passed], "{first:?}");
    assert_eq!(
        statuses(&second, &cases),
        [CaseResult::Passed],
        "{second:?}"
    );
}

/// Runs the selection fresh and then twice warm with `args` after `vitest run`, and checks
/// that every warm run matches the fresh one.
fn assert_warm_matches_fresh_with(args: &str, cases_of: impl Fn(&Runner) -> Vec<TestCase>) {
    let repo = fixture();
    repo.write("web/src/other.test.ts", "import { it, expect } from \"vitest\";\n\nit(\"other\", () => {\n  expect(1).toBe(1);\n});\n");
    let toml = format!(
        "[[runner]]\nkind = \"vitest\"\nwarm = true\ncwd = \"web\"\ncommand = [\"{}\", \"run\", {args}]\n",
        fixture_node_modules().join(".bin/vitest").display()
    );
    let runner = Runner::new(Config::parse(&toml).unwrap().runners.remove(0));
    let cases = cases_of(&runner);
    let mut warm = Warm::default();

    let fresh = run(&repo, &runner, Selection::Tests(&cases), true);
    let first = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);
    let second = run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None);

    assert_eq!(
        statuses(&first, &cases),
        statuses(&fresh, &cases),
        "{first:?}\n{fresh:?}"
    );
    assert_eq!(
        statuses(&second, &cases),
        statuses(&fresh, &cases),
        "{second:?}"
    );
}

#[test]
fn typecheck_only_in_the_command_runs_as_a_fresh_process_does() {
    assert_warm_matches_fresh_with("\"--typecheck.only\"", |runner| {
        vec![case(runner, FILE, &["outer"], "works", 13)]
    });
}

#[test]
fn an_option_outside_the_known_set_runs_as_a_fresh_process_does() {
    assert_warm_matches_fresh_with("\"--listTags\"", |runner| {
        vec![
            case(runner, FILE, &["outer"], "works", 13),
            case(runner, "web/src/other.test.ts", &[], "other", 3),
        ]
    });
}

#[test]
fn a_config_plugin_with_state_runs_as_a_fresh_process_does() {
    assert_plugin_with_state_runs_as_a_fresh_process_does("counter");
}

#[test]
fn a_config_plugin_named_like_vites_own_runs_as_a_fresh_process_does() {
    for name in [
        "vite:counter",
        "vitest:counter",
        "builtin:counter",
        "alias",
        "vite:json",
    ] {
        assert_plugin_with_state_runs_as_a_fresh_process_does(name);
    }
}

fn assert_plugin_with_state_runs_as_a_fresh_process_does(name: &str) {
    let repo = fixture();
    repo.write(
        "web/vite.config.ts",
        &"let count = 0;\n\nexport default {\n  test: { fsModuleCache: false },\n  plugins: [\n    {\n      name: \"PLUGIN\",\n      transform(code: string, id: string) {\n        if (id.endsWith(\"/math.ts\")) return code.replace(\"a + b\", \"a + b + \" + (++count - 1));\n      },\n    },\n  ],\n};\n"
            .replace("PLUGIN", name),
    );
    let runner = runner();
    let cases = vec![case(&runner, FILE, &["outer"], "works", 13)];
    let mut warm = Warm::default();

    let fresh = run(&repo, &runner, Selection::Tests(&cases), true);
    let runs: Vec<TestRun> = (0..3)
        .map(|_| run_warm(&repo, &runner, &mut warm, Selection::Tests(&cases), None))
        .collect();

    assert_eq!(
        statuses(&fresh, &cases),
        vec![CaseResult::Passed],
        "{fresh:?}"
    );
    for warm_run in &runs {
        assert_eq!(
            statuses(warm_run, &cases),
            statuses(&fresh, &cases),
            "{name}: {warm_run:?}"
        );
    }
}
