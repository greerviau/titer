# Configuration

titer reads `titer.toml` from the repo root. `titer init` writes one for you. titer does not run without it: `check` exits 2 and tells the caller to run `titer init`.

## Example

```toml
base = "origin/main"            # optional default for --base

[[runner]]
name = "api"                    # unique; defaults to the kind
kind = "unittest"               # pytest, unittest, vitest, or cargo
cwd = "services/api"            # repo-relative; globs and paths below are relative to it
command = ["uv", "run", "--no-sync", "python", "-m", "unittest"]
start_dir = "tests"             # unittest only: the dir dotted ids are relative to
test_globs = ["**/test*.py"]    # files that contain tests (defaults per kind)
support_globs = ["tests/**"]    # other test-only files: copied to base, never mutated
deps = [".venv"]                # dependency dirs linked into worktrees (defaults per kind)
env = { PYTHON_DOTENV_DISABLED = "1" }

[[runner]]
name = "web"
kind = "vitest"
cwd = "clients/web"
command = ["npx", "--no-install", "vitest", "run"]

[gate]
fail_on_survivors = false
fail_on_passes_on_base = false
fail_on_scan = false
fail_on_crap = false

[mutate]
budget = "120s"                 # deadline for mutation
exclude_operators = []          # for example ["remove_call"]
exclude_globs = []              # repo-relative source files never mutated
exclude_calls = []              # callees never removed, beyond logging calls

[crap]
coverage_command = ["uv", "run", "--no-sync", "coverage", "json", "-o", "coverage.json"]
coverage_file = "coverage.json" # written by coverage_command, relative to the repo root
threshold = 30
```

## Top level

| Key | Default | Meaning |
|---|---|---|
| `base` | remote default branch | The default for `--base`. |

## runner

Add one `[[runner]]` table per test project. A monorepo lists several.

| Key | Default | Meaning |
|---|---|---|
| `name` | the kind | A unique name for the runner. |
| `kind` | required | `pytest`, `unittest`, `vitest`, or `cargo`. |
| `cwd` | `.` | The repo-relative directory the command runs in. Globs and paths in this table are relative to it. |
| `command` | required | The repo's own command prefix. titer appends the runner's selection arguments. |
| `start_dir` | none | unittest only: the top-level dir that dotted ids are relative to. |
| `warm` | `false` | vitest only: run mutants in one long-lived vitest per worker instead of a fresh `vitest run` per mutant, which cuts each mutant's startup cost. See below before you turn it on. |
| `test_globs` | per kind | Files that contain tests. |
| `support_globs` | per kind | Other test-only files, such as fixtures and helpers. titer copies them onto base with the tests and never mutates them. Setting the key replaces the defaults. `init` writes the defaults plus the test helpers they miss, such as vitest `setupFiles`. |
| `deps` | per kind | Ignored dependency dirs that titer links from the checkout into each worktree. |
| `env` | `{}` | Extra environment variables for the command. Copy here any variable that the repo's own test script sets and the suite needs; `init` lists the test scripts it finds. |

Defaults per kind:

| Kind | `test_globs` | `support_globs` | `deps` |
|---|---|---|---|
| pytest | `**/test_*.py`, `**/*_test.py` | `**/conftest.py`, `tests/**`, `test/**` | `.venv`, `venv` |
| unittest | `**/test*.py` | `**/conftest.py`, `tests/**`, `test/**` | `.venv`, `venv` |
| vitest | `**/*.{test,spec}.{ts,tsx,mts,cts,js,jsx,mjs,cjs}` | `**/__tests__/**`, `**/__mocks__/**`, `**/__snapshots__/**`, `**/__fixtures__/**`, `**/test-utils/**`, `**/test-setup.*`, `**/setupTests.*`, `**/vitest.setup.*`, `test/**`, `tests/**` | `node_modules` |
| cargo | `**/tests/**/*.rs` | `**/tests/**`, `**/testdata/**`, `**/snapshots/**` | none |

`warm = true` reuses one vitest per worker, so vitest loads the config only once. titer runs a mutant in a fresh process when it sees that the config imports or reads the mutated file, but it cannot see every way a config can read files, such as `statSync`, `readdir`, or a value computed lazily during a run. If your vitest config reads repo files itself to compute values, leave `warm` off: warm mode can give such a mutant a stale result. titer also starts a fresh process per mutant, whatever `warm` says, when the command or config is one the long-lived vitest cannot reproduce, such as `npm test`, custom Vite plugins, `globalSetup`, or `isolate: false`. [How it works](how-it-works.md) lists every case.

Python commands should not sync the environment. Use `uv run --no-sync`, because worktrees share the checkout's `.venv`.

A cargo runner's command is `cargo test` plus any flags the repo needs, such as `["cargo", "test", "--features", "postgres"]`. titer picks the packages, targets, test names, output format, and target dir itself. After `test`, the command accepts only `--features`/`-F`, `--all-features`, `--no-default-features`, `--release`, `--profile`, `--target`, `-j`/`--jobs`, `--color`, `--locked`, `--offline`, `--frozen`, `--ignore-rust-version`, `--no-fail-fast`, and `-v`/`--verbose`. Anything may come before `test`, such as `+nightly`. Put the runner's `cwd` at the workspace root.

A cargo runner asks `cargo metadata` for the packages and targets, and follows `mod` declarations to learn how cargo compiles each file. A file is a test file when cargo compiles it only as test code: in an integration test target, or under a `#[cfg(test)]` module. Any other Rust file is source, wherever it lives. `test_globs` apply only to files that no target reaches. A cargo runner finds unit tests inside source files by their attributes.

Each worktree builds into its own target dir. titer sets `CARGO_TARGET_DIR` for every cargo command and overrides the environment, `env`, and cargo config, so no build writes into the checkout or into a dir that worktrees share. A check that would build through a symlinked `.titer-cache` or `Cargo.lock` exits 2. Detection runs `cargo metadata` in the checkout with cargo itself, never the runner's command, so no repo script runs there.

## gate

By default the gate fails only on an unproven change. Each key below adds a failure condition.

| Key | Default | Fails the gate when |
|---|---|---|
| `fail_on_survivors` | `false` | Any mutant is `survived` or `not_executed`. |
| `fail_on_passes_on_base` | `false` | Any changed test passes on base. |
| `fail_on_scan` | `false` | `scan` finds a weakened test. |
| `fail_on_crap` | `false` | A changed function scores above `[crap] threshold`. |

## mutate

| Key | Default | Meaning |
|---|---|---|
| `budget` | `"120s"` | The deadline for each runner's mutation, counted from the start of that runner's pass. A check runs its runners one after another, each with its own budget. titer stops every canary, mutant, and survivor follow-up run at the deadline, and mutants they leave unfinished are `not_run`. The head and base test runs keep their own timeouts, so a check can run longer. A budget above 300 s also raises those timeouts. `--budget` overrides it. |
| `exclude_operators` | `[]` | Mutation operators to skip, for example `["remove_call"]`. |
| `exclude_globs` | `[]` | Repo-relative source files that titer never mutates. `init` adds known tools' configs in each runner's dir, such as `vite.config.*` and `.eslintrc.*` for vitest and `setup.py` for Python. |
| `exclude_calls` | `[]` | Callee names whose calls titer never removes, in addition to logging calls. |

## crap

| Key | Default | Meaning |
|---|---|---|
| `coverage_command` | none | A command that writes a coverage file. It runs from the repo root. |
| `coverage_file` | none | The repo-relative file that `coverage_command` writes: lcov, Cobertura XML, or coverage.py JSON. |
| `threshold` | `30` | The CRAP score above which titer flags a function. |

`--coverage FILE` on the command line takes a coverage file directly instead.

These settings feed only the CRAP score. The mutate tier records its own coverage of the changed tests during the head run when coverage.py 7.13 or later, or a vitest coverage provider, is installed, and needs no setting. See [how it works](how-it-works.md#mutate).
