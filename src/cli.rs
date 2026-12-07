//! Command-line interface.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};

use crate::check::{self, CheckOptions};
use crate::exit;
use crate::report::{GateStatus, Report, Tier};

#[derive(Parser, Debug)]
#[command(
    name = "titer",
    version,
    about = "Check whether a change's tests test the change."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Opt this repo in: write titer.toml, pin titer as a dev dependency, and write the repo skill.
    Init {
        /// Print the config and file list without writing.
        #[arg(long)]
        dry_run: bool,
        /// Rewrite the repo skill for this titer version.
        #[arg(long)]
        update: bool,
    },
    /// Check whether the tests in the change against the base ref test the change.
    Check(CheckArgs),
    /// Merge partial reports from `titer check --runner` into one report and its gate.
    Merge {
        /// Partial JSON reports of the same base and head.
        #[arg(required = true)]
        files: Vec<PathBuf>,
        #[command(flatten)]
        output: OutputArgs,
    },
    /// Print the report's JSON Schema.
    #[command(hide = true)]
    Schema,
    /// Run a command in a head worktree, the way titer runs tests.
    #[command(hide = true)]
    Exec {
        #[arg(long)]
        base: Option<String>,
        #[arg(trailing_var_arg = true, required = true)]
        argv: Vec<String>,
    },
}

#[derive(clap::Args, Debug)]
struct CheckArgs {
    /// The base ref. Defaults to `base` in titer.toml, then the remote default branch.
    #[arg(long)]
    base: Option<String>,
    /// Run only these tiers, comma separated.
    #[arg(long, value_delimiter = ',', value_parser = parse_tier)]
    only: Option<Vec<Tier>>,
    /// Check only this runner from titer.toml and write a partial report for `titer merge`.
    /// Repeat it for more runners.
    #[arg(long = "runner", value_name = "NAME")]
    runners: Vec<String>,
    /// Deadline for mutation, counted from the start of the check, for example 120s or 3m.
    /// Canary, mutant, and follow-up runs stop at it. The head and base runs keep their own
    /// timeouts.
    #[arg(long, value_parser = humantime::parse_duration)]
    budget: Option<Duration>,
    /// Mutation workers. Defaults to a value sized from cores and memory.
    #[arg(long)]
    workers: Option<u32>,
    /// Agent-written mutants as JSON lines.
    #[arg(long)]
    mutants: Option<PathBuf>,
    /// A coverage file for CRAP: lcov, cobertura XML, or coverage.py JSON.
    #[arg(long)]
    coverage: Option<PathBuf>,
    #[command(flatten)]
    output: OutputArgs,
}

#[derive(clap::Args, Debug)]
struct OutputArgs {
    /// Print the JSON report on stdout.
    #[arg(long)]
    json: bool,
    /// Also write a Markdown summary to this file, for a CI job summary or PR comment.
    #[arg(long)]
    markdown: Option<PathBuf>,
    /// Link file locations in the Markdown summary under this URL, such as
    /// https://github.com/owner/repo/blob/<sha>.
    #[arg(long, requires = "markdown")]
    link_base: Option<String>,
    /// The commit the Markdown summary describes, named in its heading.
    #[arg(long, requires = "markdown")]
    commit: Option<String>,
    /// Also write GitHub workflow commands that annotate the diff to this file.
    #[arg(long)]
    annotations: Option<PathBuf>,
}

fn parse_tier(text: &str) -> Result<Tier, String> {
    Tier::ALL
        .into_iter()
        .find(|t| t.name() == text)
        .ok_or_else(|| format!("unknown tier {text:?}; expected scan, prove, mutate, or crap"))
}

pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let code = match cli.command {
        Command::Init { dry_run, update } => run_init(dry_run, update),
        Command::Check(args) => run_check(args),
        Command::Merge { files, output } => run_merge(&files, &output),
        Command::Exec { base, argv } => run_exec(base.as_deref(), &argv),
        Command::Schema => {
            let schema = crate::report::schema();
            println!(
                "{}",
                serde_json::to_string_pretty(&schema).expect("schema serializes")
            );
            exit::PASS
        }
    };
    ExitCode::from(code)
}

fn run_init(dry_run: bool, update: bool) -> u8 {
    let result = std::env::current_dir()
        .map_err(anyhow::Error::from)
        .and_then(|cwd| crate::init::run(&cwd, dry_run, update));
    let plan = match result {
        Ok(plan) => plan,
        Err(e) => {
            eprintln!("titer: {e:#}");
            return exit::ERROR;
        }
    };
    let verb = if dry_run { "would write" } else { "wrote" };
    for (path, contents) in &plan.writes {
        println!("{verb} {}", path.display());
        if dry_run && path.ends_with(crate::config::FILE_NAME) {
            println!("{contents}");
        }
    }
    for note in &plan.notes {
        println!("next: {note}");
    }
    if !dry_run {
        println!("next: review and commit these files");
    }
    exit::PASS
}

fn run_exec(base: Option<&str>, argv: &[String]) -> u8 {
    let result = std::env::current_dir()
        .map_err(anyhow::Error::from)
        .and_then(|cwd| check::exec(&cwd, base, argv));
    match result {
        Ok(code) => u8::try_from(code).unwrap_or(exit::ERROR),
        Err(e) => {
            eprintln!("titer: {e:#}");
            exit::ERROR
        }
    }
}

fn run_check(args: CheckArgs) -> u8 {
    let options = CheckOptions {
        base: args.base,
        tiers: args.only.unwrap_or_else(|| Tier::ALL.to_vec()),
        budget: args.budget,
        workers: args.workers,
        mutants: args.mutants,
        coverage: args.coverage,
        runners: args.runners,
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(e) => {
            eprintln!("titer: cannot read the current directory: {e}");
            return exit::ERROR;
        }
    };
    let report = match check::run(&cwd, &options) {
        Ok(report) => report,
        Err(e) => Report::error(format!("{e:#}")),
    };
    emit(&report, &args.output)
}

fn run_merge(files: &[PathBuf], args: &OutputArgs) -> u8 {
    let read = |path: &PathBuf| -> anyhow::Result<Report> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
        serde_json::from_str(&text)
            .map_err(|e| anyhow::anyhow!("{} is not a titer report: {e}", path.display()))
    };
    let report = files
        .iter()
        .map(read)
        .collect::<anyhow::Result<Vec<_>>>()
        .and_then(crate::merge::merge)
        .unwrap_or_else(|e| Report::error(format!("{e:#}")));
    emit(&report, args)
}

/// Writes the report's outputs and returns the exit code.
fn emit(report: &Report, args: &OutputArgs) -> u8 {
    if report.gate.status == GateStatus::Error {
        for reason in &report.gate.reasons {
            eprintln!("titer: {reason}");
        }
    }
    let outputs = [
        (
            &args.markdown,
            crate::summary::markdown(report, args.link_base.as_deref(), args.commit.as_deref()),
        ),
        (&args.annotations, crate::summary::annotations(report)),
    ];
    for (path, text) in outputs {
        if let Some(path) = path
            && let Err(e) = std::fs::write(path, text)
        {
            eprintln!("titer: cannot write {}: {e}", path.display());
            return exit::ERROR;
        }
    }
    let mut stdout = std::io::stdout().lock();
    let written = if args.json {
        serde_json::to_writer_pretty(&mut stdout, report)
            .map_err(std::io::Error::from)
            .and_then(|()| writeln!(stdout))
    } else {
        stdout.write_all(render_text(report).as_bytes())
    };
    if let Err(e) = written {
        eprintln!("titer: cannot write the report: {e}");
        return exit::ERROR;
    }
    report.gate.exit_code
}

/// A short human-readable summary of a report.
pub fn render_text(report: &Report) -> String {
    use std::fmt::Write as _;

    use crate::report::MutantOutcome;

    let mut out = String::new();
    let status = match report.gate.status {
        GateStatus::Pass => "pass",
        GateStatus::Fail => "fail",
        GateStatus::Error => "error",
    };
    let _ = writeln!(out, "titer gate: {status}");
    for reason in &report.gate.reasons {
        let _ = writeln!(out, "  - {reason}");
    }
    if !report.tests.is_empty() {
        let _ = writeln!(out, "\nchanged tests:");
        for t in &report.tests {
            let verdict = t
                .verdict
                .map(|v| format!("{v:?}"))
                .unwrap_or_else(|| format!("head {:?}", t.head));
            let _ = writeln!(out, "  {verdict:<14} {}  ({}:{})", t.name, t.file, t.line);
        }
    }
    let notable: Vec<_> = report
        .mutants
        .iter()
        .filter(|m| {
            matches!(
                m.outcome,
                MutantOutcome::Survived | MutantOutcome::NotExecuted
            )
        })
        .collect();
    if !notable.is_empty() {
        let _ = writeln!(out, "\nsurvivors:");
        for m in notable {
            let _ = writeln!(
                out,
                "  {:<13} {}:{}  {} -> {}",
                format!("{:?}", m.outcome),
                m.file,
                m.line,
                m.original.lines().next().unwrap_or_default().trim(),
                m.replacement.lines().next().unwrap_or_default().trim()
            );
        }
    }
    if !report.findings.is_empty() {
        let _ = writeln!(out, "\nscan findings:");
        for f in &report.findings {
            let _ = writeln!(out, "  {:?} {}:{}  {}", f.kind, f.file, f.line, f.message);
        }
    }
    for c in report.crap.iter().filter(|c| c.flagged) {
        let _ = writeln!(
            out,
            "crap {:.0}: {} ({}:{})",
            c.score.unwrap_or_default(),
            c.function,
            c.file,
            c.line
        );
    }
    for warning in &report.warnings {
        let _ = writeln!(out, "warning: {warning}");
    }
    out
}
