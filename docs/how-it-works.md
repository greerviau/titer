# How titer works

`titer check` answers one question about a diff: do the tests in this change test the change? It cannot show that the change is correct. A test that fails on base detects a difference from base, and a reviewer still checks that the difference is the intended one.

The [glossary](../GLOSSARY.md) defines the terms on this page.

## Head, base, and worktrees

titer snapshots the working tree as head, including untracked files that are not ignored. It diffs head against base, the merge-base of HEAD and `--base`. `--base` defaults to `base` in `titer.toml`, then to the remote default branch.

Tests run in temporary worktrees under the user cache dir. Set `$TITER_TMPDIR` to use another disk-backed directory. Each worktree links the checkout's dependency dirs, such as `.venv` or `node_modules`. So base runs with head's dependencies. When the change edits `uv.lock`, `poetry.lock`, `requirements*.txt`, `package-lock.json`, `pnpm-lock.yaml`, or `yarn.lock` under a runner that links dependency dirs, or a JS lockfile at the repo root when the checkout has a root `node_modules`, prove adds a warning to the report. Cargo runners link nothing, so base builds from its own `Cargo.lock`.

titer runs tests through the repo's own command and the runner's native selection:

| Runner | Selection |
|---|---|
| pytest | node ids |
| unittest | dotted ids |
| vitest | `file:line` |
| cargo | the package and target (`-p`, `--lib`, `--bin`, or `--test`) and exact libtest names |

pytest reports paths relative to its rootdir, which titer reads from the header that pytest prints. When `--no-header` hides it, or pytest runs under another path, such as in a container, titer matches files by the end of their paths. A result that then fits two selected files counts for neither.

vitest runs a test that is selected by line even when `it.skipIf`, `it.runIf`, or a `skip` or `todo` option such as `it("name", { skip: cond }, fn)` would skip it. So before each run, titer has vitest load the files that hold such tests, reads which tests the conditions skip, and cancels before any test starts. Hooks at the top level of those files run once more. The run then leaves the skipped tests out. When a condition skips only some cases of a test, such as rows of a `describe.each` table, titer leaves those out by name. That also skips a selected test with the same full name, and a test that runs in only some vitest projects. When the runner's command or vitest config already filters tests by name, titer skips the whole test instead.

The checkout's status, index, stash, and worktree list never change. titer kills its own process groups on exit, on timeout, and on SIGINT.

## Changed tests

A changed test is a test whose span holds a changed line. Table-driven tests often get a new case as data outside any test, such as a row in a `tests` array that a `for` loop runs, a list passed to `@pytest.mark.parametrize`, or a `const CASES` slice in a Rust test module. So a test also counts as changed when it reads a declaration in the same file that holds a changed line outside every test span:

- TypeScript and JavaScript: each declarator of `const`, `let`, and `var`, and functions, classes, and enums.
- Python: assignments, including `self.name` and `cls.name` in a method such as `setUp`, and functions (including fixtures) and classes.
- Rust: `const`, `static`, functions, types, traits, and `macro_rules!`, each method of an `impl`, and the rest of an `impl`, which stands for its type. In a source file, only declarations in test code count, and a changed line that test code shares with other code does not.

A test reads a declaration when its own span names it, including decorators such as `parametrize` and names that a Rust format string captures, or when an enclosing construct names it beside the test, such as the iterable of a `for` loop, the receiver of `cases.forEach`, or the table of `describe.each`. Other statements and branches around the test do not count, so a table that only an `if` branch reads does not change a test in the `else` branch. Python tests also read `self.name` and `cls.name`, and a fixture by its parameter name; a parameter reads nothing else. A declaration that reads a changed declaration, such as a table that spreads another, also counts as changed. The declaration must be visible where the test is, so a table in one `describe` callback does not change the tests in another. Imports are not test data. titer matches names by text within that scope, so it does not resolve shadowing or Rust paths through another module.

## Tiers

| Tier | What it does |
|---|---|
| `scan` | Finds weakened tests: deleted tests, removed assertions, added skips, loosened matchers, and changed snapshots. |
| `prove` | Runs the changed tests against the base code and classifies each one. |
| `mutate` | Mutates changed source lines and runs the changed tests against each mutant. |
| `crap` | Scores each changed function by complexity and coverage. Informational. |

All tiers run by default. `--only` selects a subset, for example `--only scan,prove`.

### prove

`prove` runs the changed tests on head, then on base with head's test files copied in. Each changed test gets a verdict:

| Verdict | Meaning |
|---|---|
| `assertion` | The test fails on base with an assertion. The gate counts this as proof. |
| `exception` | The test fails on base with an exception from the code under test. The gate counts this as proof. |
| `missing_symbol` | The test fails on base only because a name exists only in head, or, in Rust, because it does not compile against base or its source file does not exist there. It is not proof. |
| `passes_on_base` | The test passes on base. It can still be a useful regression guard. |
| `skipped` | The test skipped. |
| `no_result` | Zero tests executed, for example because a `conftest.py` or global setup fails on base. |
| `timeout` | titer stopped the test before it finished on base. It is not proof. |

titer stops the base run after three times the head run plus 10 s. Tests that finished by then keep their verdicts, and the others get `timeout`. A pytest or vitest test counts as finished only once its own teardown has run. unittest and cargo say why a test failed only after the last test, so titer runs the finished tests once more to learn that, under the same timeout. A failure that stays unexplained is `timeout`, unless unittest marked it `FAIL`, which is an `assertion`.

Read the failure message of each proven test and check that it is the behavior the change targets. A test can also fail on base for an unrelated reason.

### mutate

`mutate` applies one mutant at a time to the changed source lines. The operators are:

- comparison, boolean, and arithmetic operator swaps
- bool flips and int +1
- removed `not` and `!`
- `return None` and `return undefined`
- removed calls (never logging calls)
- removed raise and throw, in Rust removed `panic!` and `return Err(...)`, and in Go removed `panic(...)` and a `return` of `errors.New(...)` or `fmt.Errorf(...)`
- negated `if`
- JSX attributes set to undefined

The head-green changed tests run against each mutant in parallel workers. If the change has no changed tests, the whole suite runs instead.

Before any mutant, a canary raises at the top of a changed module, unless the head run's coverage (below) shows code of that module that ran from the head worktree, which shows the same thing the canary would. Just before it raises, it writes a marker file. The canary must be killed, stop the setup before the tests with its own error, or leave its marker: a test that imports the module inside `try` and falls back on failure swallows the raise, but the marker shows the module loaded. A canary that survives without a marker shows that the selected tests never load that module, so its mutants are `not_executed`. When that holds for every module and coverage confirms none, the worktree is not loading the code titer mutates, for example because of an editable install, and the check exits 2. Code that runs outside Node, such as vitest browser mode, cannot write the marker. A Rust module runs no code when it loads, so its canary is a `compile_error!` instead. A Go canary is a compile error too, a mistyped `var`, since writing a marker would need an `os` import that can clash with the file's own. A build that fails counts as killed.

When the check runs the mutate tier, the head run of the changed tests also records which lines they execute in the source files that have generated one-line mutants, with the runner's coverage tool and the repo's own command:

- pytest and unittest: when coverage.py 7.13 or later is installed in the environment of the interpreter that the runner's command names (or, for `uv run`, its `.venv`, or the `UV_PROJECT_ENVIRONMENT` that the runner's `env` or titer's environment sets), the run sets `COVERAGE_PROCESS_START`, so coverage.py starts in the test process and in every Python process it starts.
- vitest: when `@vitest/coverage-v8` or `@vitest/coverage-istanbul` is installed, the run adds `--coverage.enabled`.
- cargo: no coverage.

If any changed test does not pass under coverage, the head run repeats without it, that run decides which tests are green, and every mutant runs. So coverage never changes a head result.

A generated mutant on one line that the data shows no changed test executes gets no run of its own and is `not_executed`. Coverage misses code that runs under another file name, such as source text passed to `exec`, `eval`, or `compile` (including a function's source from `inspect.getsource`), or to JavaScript's `eval`, `new Function`, or a `node:vm` context. It also misses code in a process or realm the tool does not measure, such as a Python with no coverage.py, a Node child process or worker under vitest, a ShadowRealm, a jsdom script, or vitest browser mode. So titer looks for these blind spots before it trusts the data. The check is token-based and conservative: it searches the head's files of the language for any of a list of names, as whole words, wherever they appear. It follows no bindings, so a name that is called, aliased, destructured, passed, reassigned, or only mentioned in a string counts. A name in a comment, a class `constructor` definition, and `re.compile` do not count, since they cannot run such code. If any name is found, every mutant in that language runs as usual, as it would without coverage, and the report warns with the name and the file that holds it. The names, by category:

- Code run from source text or code objects. Python: `exec`, `eval`, `compile`, `getsource`, `runpy`, `marshal`, `FunctionType`, `CodeType`, `__code__`. JavaScript and TypeScript: `eval`, `Function`, `constructor` (any function's `constructor` is `Function`), `_compile`.
- Builtins and modules reached by name. Python: `builtins`, `__builtins__`, `__import__`, `importlib`. JavaScript and TypeScript: `require`, `createRequire`, and a dynamic `import(`.
- Child processes. Python: `subprocess`, `multiprocessing`, `Popen`, `popen`, `system`, `pty`, `fork`, `forkpty`, and the `os.spawn*` and `os.exec*` names. JavaScript and TypeScript: `child_process`, `execa`, `exec`, `execSync`, `execFile`, `execFileSync`, `spawn`, `spawnSync`, `fork`.
- Other realms and workers, JavaScript and TypeScript only: `vm`, `ShadowRealm`, `runScripts`, `worker_threads`, `Worker`, `browser`.

Python files are `*.py`. JavaScript and TypeScript files are `*.js`, `*.jsx`, `*.mjs`, `*.cjs`, `*.ts`, `*.tsx`, `*.mts`, `*.cts`, and `package.json`. Many repos use one of these names for other reasons, for example `child_process` in a build script that no test loads, and then every mutant in that language runs as usual: matching too much only costs time. Code that reaches one of these features while none of the names appears in that language's files, for example code started from a file in another language or a Python child process without coverage.py started through a tool outside the repo, can still hide a kill. A line the data does not measure, such as the continuation of a multi-line statement, a mutant that spans lines, and an agent mutant all run as usual. Without a coverage tool, every mutant runs. If titer cannot read the data, it warns and runs every mutant. Reading the data counts against the budget.

A mutant whose code also appears in the base lines its hunk replaces gets `unchanged_from_base: true`. The change may only have moved or reformatted that code.

Each survivor gets two follow-up runs:

1. Unless coverage shows that the changed tests run the line's statement, titer inserts a sentinel raise before it. Where coverage shows it runs, the survivor stays `survived` without this run. On a line of an `elif` or `else if` condition that shares its lines with no other code, the sentinel goes inside the condition instead, so it raises only when a test evaluates that condition. A condition line that cannot take the probe gets no sentinel, such as a Rust `else if let` or a line that also holds an earlier branch, and neither does a line that starts with `}`, since a sentinel there would land in the previous arm. In Rust the sentinel is `std::process::abort()`, which `#[should_panic]` and `catch_unwind` cannot catch. In Go it is a `panic`. If no test fails, the outcome is `not_executed`: nothing runs the line.
2. titer reruns the whole changed test files. If another test kills the mutant, the outcome is `caught_by_other`.

Mutant outcomes are `killed`, `timed_out`, `survived`, `not_executed`, `caught_by_other`, `not_run` (the budget ran out first), and `no_result`.

The budget is a hard deadline for mutation. A check runs one pass per runner, one after another, and each pass counts its own budget from its start, so a runner's mutation gets the same time whether a full check or `titer check --runner` runs it. titer starts a canary, mutant, or follow-up run only when the head run's duration still fits before the deadline, and kills the process group of any run still going at the deadline. A mutant whose run the deadline stops is `not_run`, never killed, timed out, or survived. So is a mutant whose canary the deadline stops, and a survivor whose follow-up runs it stops. A mutant that reaches its own timeout first is `timed_out`. A mutant's own timeout, 3x the head run plus 10 s, covers every attempt of its run: a runner that retries without a missing test does not restart it.

titer runs mutants in an order that spreads a short budget across the change. Every changed line gets one mutant before any line gets a second. Within each of these passes, titer takes the first changed line of every changed file, then the second line of every file, and so on. titer builds this order from the mutants that still need a run, after coverage and canaries skip some, so a file whose first changed line no test runs still gets a mutant in the first round. A short budget thus spreads its runs across the changed files instead of spending them on the files that come first in path order.

A mutant survives only when every selected test ran and passed. A mutant that leaves any selected target unbuildable or unlistable, or a selected test missing, gets `no_result`, unless a selected test fails. A compile or link error is never a kill, and neither is a mutant that breaks a `conftest.py`, a vitest global setup, or the unittest loader before any test runs.

Agents can add their own mutants with `--mutants`. See the [CLI reference](cli.md#agent-mutants).

### crap

`crap` scores each changed function:

```text
CRAP = complexity^2 * (1 - coverage)^3 + complexity
```

Coverage comes from `--coverage` (lcov, Cobertura XML, or coverage.py JSON) or from `[crap] coverage_command` and the `coverage_file` it writes in `titer.toml`. Without a coverage source, `crap` reports complexity only. Functions that score above `[crap] threshold` (default 30) are flagged.

## Rust

Rust keeps unit tests in the source file they test. titer reads `#[cfg(test)]` items and test functions (`#[test]`, `#[tokio::test]`, `#[rstest]`, and the like) as test code:

- A changed test inside a source file is a changed test. `#[cfg_attr(condition, test)]` also marks a test.
- Test code is never mutated, and a change that edits only test code does not touch source. Code that shares a line with test code is still source.
- `prove` keeps base's source code and replaces its test items with head's. It rebuilds each module in head's item order: items both sides have keep base's text, items only base has stay, test items come from head, and other items only head has are left out. So every test sees the `macro_rules!` definitions it sees in head. A test module inside a module that base lacks goes into an empty module of that name. A file that cargo compiles only as test code, such as one under `#[cfg(test)] mod unit;` or `#![cfg(test)]`, goes onto base whole. A test in any other source file that base lacks gets `missing_symbol` without running, since base has no file to put it in.

titer asks `cargo metadata` for packages and targets, and maps each file to the targets that compile it by following `mod` declarations, including `#[path]`, from each target's root. A module that several targets declare, such as `tests/common/mod.rs`, belongs to each of them. It lists each target's tests and selects exact names; a test that a macro such as `rstest` expands into cases selects every case.

titer skips a target whose `required-features` the runner's command does not enable, as cargo does. Two files that can fill one module path, such as `#[cfg]` variants under `#[path]`, give their tests the same libtest name, so titer selects neither and they get `no_result`. titer reads a test binary's results only when they agree with its own `test result:` counts; a test that prints result lines of its own leaves the run without a result.

A test that uses a name only head has stops its whole target from compiling on base. `prove` gives such a test the `missing_symbol` verdict, removes it and the import of that exact path from base, and builds again, so the other changed tests in that target still run. A helper function that does not compile stays, with a body that prints a line and panics and, if needed, a signature without types, so its name still means what it means on head. A test that prints that line gets `missing_symbol`, whatever its own result. The other tests run again without it, since it can leave a poisoned lock or other state behind. One that passed beside it and then fails gets `no_result`. If one of these runs times out, the tests that did not pass get `timeout`. Other test data, such as a table row, goes together with the data and the tests that read it, and those tests get `missing_symbol`. A type goes with a broken `impl` of a trait. When titer cannot tell which tests an error affects, such as one in a glob import of a new module or in an import that no test names, it leaves all test code of that file out. The file's changed tests get `no_result` with the compiler's message, and the tests in other files still run. titer stops building, and every changed test that is left gets `no_result`, when it would have to remove test code that can affect tests which never name it: an `impl` for a type defined outside that test code, an item with an attribute such as `#[ctor]` or `#[global_allocator]`, a macro call that can expand to either, or an item that something left could still use and that hides another of its name from a glob import.

Worktrees hold the tree without `.git`, so a build script that runs git fails there, and the check exits 2.

Doc tests run with the suite, but a changed doc test is not a changed test: libtest names a doc test by its line, which differs between base and head.

Each worktree builds its own target dir, and the first build in each one is cold. The runner's timeouts and durations count only the test binaries, so a slow cold build does not stretch mutant timeouts. The head and base builds are also outside the budget: on a large workspace, they can take minutes each, and a check can run that long past `--budget`. Canary and mutant builds stop at the deadline, so a slow cold build can leave every mutant `not_run`. `--workers` limits how many cold builds run at once.

## The gate

By default the gate fails only on an unproven change. A change is unproven when all of these are true:

- It touches supported source lines.
- No changed test is proven.
- The selected tests kill none of its mutants.

Survivors, passes on base, scan findings, and CRAP scores fail the gate only when `[gate]` in `titer.toml` asks. See [configuration](configuration.md#gate).

The gate exits 2 when the check cannot run: a changed test fails on head, a runner fails on head and reports no test results, the canary survives, the config is invalid, or a git command fails.

A runner that fails on head and reports no test results, for example on a config error, a `conftest.py` or global setup that raises, or a crate that does not compile, is an error of its own. The reason names the runner and quotes its error, and its changed tests have no result.
