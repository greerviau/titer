# CLI reference

## titer init

```sh
titer init [--dry-run] [--update]
```

`init` opts a repo in. It detects the repo's runners and writes:

- `titer.toml`, with one `[[runner]]` per project. A runner's `support_globs` gets the kind's defaults plus the test helpers that they miss (see below)
- a pinned dev dependency: `@greerviau/titer` in `package.json`, or `titer` in `pyproject.toml`
- the repo skill in `.agents/skills/titer/SKILL.md` (Codex, Cursor, OpenCode) and `.claude/skills/titer/SKILL.md` (Claude Code)

| Option | Effect |
|---|---|
| `--dry-run` | Prints the config and the file list without writing. |
| `--update` | Rewrites the repo skill and the pin for the installed titer version. |

A test helper is a file in the runner's dir that is one of these:

- a file that the vitest config names in `setupFiles` or `globalSetup`. `init` reads the config that vitest loads: the `--config` file in the runner's command, else the first `vitest.config.*` or `vite.config.*`, plus any `vitest.workspace.*`. It resolves paths against the config's `root`. It reads string literals only, so a computed path is missed.
- a file that test paths import, directly or through other helpers, and that imports a test framework or testing library or has a helper name such as `testing`, `mocks`, or `fixtures`.

A file stays source when any other file in the repo imports it, when the package publishes it (`main`, `module`, `browser`, `bin`, or `exports` in `package.json`; `[project.scripts]` in `pyproject.toml`), or when a test named after it imports it, such as `testing.test.ts` for `testing.ts`. A module that only its tests import and that has no helper name or framework import also stays source. Add such a helper to `support_globs` by hand.

`init` prints what it could not decide for you. It lists the test helpers it added, the `scripts/` or `tools/` dirs you may want to exclude from mutation, and the test scripts it found (`package.json`'s `test` script and `scripts/test*.sh`). titer runs the runner's `command`, not those scripts, so copy any environment variable they set that the suite needs into the runner's `env`.

You can run `init` before you install titer:

```sh
npx @greerviau/titer init
uvx titer init
```

## titer check

```sh
titer check [OPTIONS]
```

| Option | Effect |
|---|---|
| `--base REF` | The base ref. Defaults to `base` in `titer.toml`, then to the remote default branch. |
| `--only TIERS` | Runs only these tiers, comma separated: `scan`, `prove`, `mutate`, `crap`. |
| `--json` | Prints the JSON report on stdout instead of the text summary. |
| `--budget DURATION` | The deadline for mutation, counted from the start of the check, for example `120s` or `3m`. titer stops every canary, mutant, and survivor follow-up run at the deadline, and mutants they leave unfinished are `not_run`. The head and base test runs keep their own timeouts, so a check can run longer. |
| `--workers N` | The number of mutation workers. Defaults to a value sized from cores and memory. |
| `--mutants FILE` | Adds agent-written mutants from a JSON lines file. |
| `--coverage FILE` | A coverage file for CRAP: lcov, Cobertura XML, or coverage.py JSON. |
| `--markdown FILE` | Also writes a Markdown summary to this file, for a CI job summary or PR comment. |
| `--link-base URL` | Links file locations in the Markdown summary under this URL, such as `https://github.com/owner/repo/blob/<sha>`. |
| `--commit SHA` | The commit the Markdown summary names in its heading. |
| `--annotations FILE` | Also writes GitHub workflow commands that annotate the diff to this file. |

## titer mcp

```sh
titer mcp
```

`mcp` serves titer to MCP clients, such as agent harnesses, over stdio. It serves one tool, `check`, which runs `titer check` in the directory that `titer mcp` started in. Configure the client to start `titer mcp` from the repo root, with the same pinned titer the repo uses, for example:

```json
{"mcpServers": {"titer": {"command": "npx", "args": ["titer", "mcp"]}}}
```

The tool's arguments are the `check` options, with the same meanings. Each one is optional.

| Argument | Type | Option |
|---|---|---|
| `base` | string | `--base` |
| `only` | array of `scan`, `prove`, `mutate`, `crap` | `--only` |
| `budget` | string, such as `"120s"` | `--budget` |
| `workers` | integer | `--workers` |
| `mutants` | path | `--mutants` |
| `coverage` | path | `--coverage` |
| `markdown` | path | `--markdown` |
| `link_base` | string | `--link-base` |
| `commit` | string | `--commit` |
| `annotations` | path | `--annotations` |

A relative path is relative to the directory that `titer mcp` started in. The result is always the [JSON report](#json-report): in `structuredContent`, and as text in `content`. The tool's `outputSchema` is the report schema. A failing gate is a normal result. When the check could not run, the result still holds the report, with `gate.exit_code` 2, and `isError` is true. Invalid arguments give a result with `isError` true and a message instead of a report.

titer writes only MCP messages to stdout, and logs to stderr. The server exits when stdin closes.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | The gate passes. |
| 1 | The gate fails. |
| 2 | The check could not run: a changed test fails on head, the canary survives, the config is invalid, or a git command fails. |

[How titer works](how-it-works.md#the-gate) describes what the gate checks.

## Agent mutants

`--mutants FILE` adds mutants that an agent writes. The file has one JSON object per line:

```json
{"file": "app.py", "line": 3, "end_line": 3, "replacement": "    return x", "id": "optional"}
```

`replacement` replaces lines `line` through `end_line` of `file`. `end_line` defaults to `line`, and `id` is optional.

## JSON report

`titer check --json` prints a report, and the `check` tool of `titer mcp` returns one, that follows [`schema/report.schema.json`](../schema/report.schema.json). Its main fields are:

| Field | Contents |
|---|---|
| `gate` | The status (pass, fail, or error), the exit code, and the reasons. |
| `tests` | One entry per changed test, with its verdict and failure message. |
| `mutants` | One entry per mutant, with its location, operator, and outcome. |
| `findings` | Weakened tests that `scan` found. |
| `crap` | CRAP scores of changed functions. |
| `warnings` | Problems that did not stop the check. |
| `not_analyzed` | Changed files titer does not analyze. |
| `timing` | How long each tier and the whole check took, and the number of mutation workers. |

## Environment variables

| Variable | Effect |
|---|---|
| `TITER_TMPDIR` | The directory for temporary worktrees. Defaults to the user cache dir. Use a disk-backed directory. |
