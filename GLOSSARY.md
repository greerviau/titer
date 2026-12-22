# Glossary

Code, docs, the report, and the repo skill use these terms with these meanings.

- Base: the merge-base of the head commit and `--base`. `--base` defaults to `base` in `titer.toml`, then to the remote default branch.
- Head: a snapshot of the working tree, including untracked files that are not ignored. It is never just HEAD.
- Changed line: a line added or modified in head relative to base.
- Test file: a file that matches a runner's `test_globs`.
- Test path: a test file or a file that matches a runner's `support_globs`. titer copies changed test paths onto base and never mutates them.
- Source file: a file in a supported language that is not a test path. A Rust source file can also hold unit tests in `#[cfg(test)]` items.
- Changed test: a test function or `it`/`test` call whose span intersects a changed line in a test file, or a Rust test function in a source file whose span intersects a changed line. A test also counts when it reads changed test data: a declaration in the same file, such as a table of cases or a helper, that holds a changed line outside every test span, or that reads another such declaration. In a Rust source file only declarations in test code count.
- Head-green: every selected test passes on head. Skipped tests do not count as passing.
- Proven test: a changed test that fails on base with an assertion, or with an exception from the code under test. It shows that the test detects a difference from base, not that the difference is the intended one.
- Missing symbol: a failure on base caused by a name that exists only in head, or a Rust test that does not compile against base or whose source file base lacks. Such a test is not proven.
- Verdict: the prove tier's classification of a changed test: assertion, exception, missing symbol, passes on base, skipped, no result, or timeout.
- Mutant: one edit to a changed line in a source file. A generated mutant comes from an operator; an agent mutant comes from `--mutants`.
- Killed: a mutant that makes a selected test fail.
- Survivor: a mutant that the changed tests do not kill.
- Unchanged from base: a mutant whose code also appears in the base lines that its hunk replaces. The change may only have moved or reformatted that code.
- Not executed: a mutant on a line that the changed tests never run. A sentinel run on a survivor's line detects this, as does coverage of the changed tests that shows they never execute the line.
- Sentinel: a raise, throw, or Rust abort inserted before the statement that encloses a survivor's line, or inside the condition when that line is part of an `elif` or `else if` condition that has its lines to itself.
- Caught by other tests: a survivor that the other tests in the changed test files kill.
- Not run: a mutant whose run, canary, or survivor follow-up the budget did not let finish.
- No result: a run in which zero tests executed or every test skipped. It is never a kill or a survivor.
- Canary: a mutant that raises at the top of a changed module, or for Rust and Go a compile error that fails the build: `compile_error!` in Rust, a mistyped `var` in Go. Before it raises, a Python or TypeScript canary writes a marker file; a compile-error canary writes none. It must be killed, stop the setup before the tests with its own error, or leave its marker, or the worktree is not loading the code it mutates.
- Worktree: a temporary directory that holds a materialized tree (head or base) plus symlinks to the checkout's dependency dirs.
- Gate: the pass, fail, or error decision and its exit code.
