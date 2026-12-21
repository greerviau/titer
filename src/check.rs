//! `titer check`: compose the tiers into one report.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::deadline::Deadline;
use crate::detect::{self, Detection};
use crate::gate;
use crate::merge;
use crate::mutate;
use crate::process;
use crate::prove::{self, HeadRun};
use crate::report::{Gate, Partial, Report, Stop, Tier};
use crate::runner::Runner;
use crate::scan;
use crate::session::Session;
use crate::worktree::Worktree;

#[derive(Debug, Clone, Default)]
pub struct CheckOptions {
    pub base: Option<String>,
    pub tiers: Vec<Tier>,
    pub budget: Option<Duration>,
    pub workers: Option<u32>,
    pub mutants: Option<PathBuf>,
    pub coverage: Option<PathBuf>,
    /// Check only these runners and return a partial report. Empty checks every runner.
    pub runners: Vec<String>,
}

/// Everything the tiers share during one check.
pub struct Context {
    pub session: Session,
    pub runners: Vec<Runner>,
    pub detection: Detection,
    pub options: CheckOptions,
    pub started: Instant,
    pub budget: Duration,
    /// Per runner, whether this check covers it.
    pub covered: Vec<bool>,
}

impl Context {
    pub fn covers(&self, runner: usize) -> bool {
        self.covered[runner]
    }

    pub fn wants(&self, tier: Tier) -> bool {
        self.options.tiers.contains(&tier)
    }

    /// The budget as a hard limit: every run that mutation starts ends by this instant.
    pub fn deadline(&self) -> Deadline {
        Deadline::at(self.started + self.budget)
    }
}

/// Runs a check from `cwd`. A check that cannot run gives a report whose gate is error.
pub fn report(cwd: &Path, options: &CheckOptions) -> Report {
    run(cwd, options).unwrap_or_else(|e| Report::error(format!("{e:#}")))
}

/// Runs a check from `cwd`, which must be inside a git checkout that has opted in. With
/// `options.runners`, it returns the partial report for those runners, which `merge`
/// combines with the others; otherwise the full report with its gate.
pub fn run(cwd: &Path, options: &CheckOptions) -> anyhow::Result<Report> {
    process::install_signal_handlers()?;
    let session = Session::open(cwd, options.base.as_deref())?;
    let runners: Vec<Runner> = session
        .config
        .runners
        .iter()
        .cloned()
        .map(Runner::new)
        .collect();
    for name in &options.runners {
        if !runners.iter().any(|r| r.name() == name) {
            anyhow::bail!(
                "invalid --runner {name:?}: titer.toml has no runner by that name; its runners are {}",
                runners
                    .iter()
                    .map(|r| format!("{:?}", r.name()))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    // Detection classifies with every runner, since the deepest runner dir owns a file.
    let detection = detect::detect(&session, &runners)?;
    // Each runner gets its own pass, with its own budget and workers, whether a full check or
    // `--runner` runs it, so that merging per-runner reports gives the full check's result.
    let mut passes = Vec::new();
    for i in 0..runners.len() {
        let selected =
            options.runners.is_empty() || options.runners.iter().any(|n| n == runners[i].name());
        if !selected {
            continue;
        }
        let covered = (0..runners.len()).map(|j| j == i).collect();
        passes.push(run_pass(
            session.fork()?,
            runners.clone(),
            detection.clone(),
            options,
            covered,
        )?);
    }
    if passes.is_empty() {
        passes.push(run_pass(session, runners, detection, options, Vec::new())?);
    }
    if options.runners.is_empty() {
        merge::merge(passes)
    } else {
        merge::combine(passes)
    }
}

/// Checks the covered runners and returns their partial report.
fn run_pass(
    session: Session,
    runners: Vec<Runner>,
    mut detection: Detection,
    options: &CheckOptions,
    covered: Vec<bool>,
) -> anyhow::Result<Report> {
    let started = Instant::now();
    detection.retain_runners(&runners, |r| covered[r]);
    let budget = options.budget.unwrap_or(session.config.mutate.budget);
    let ctx = Context {
        session,
        runners,
        detection,
        options: options.clone(),
        started,
        budget,
        covered,
    };
    let mut report = Report::new();
    report.base_ref = Some(ctx.session.base_ref.clone());
    report.base_sha = Some(ctx.session.base_sha.clone());
    report.head_tree = Some(ctx.session.head_tree.clone());
    report.tiers = options.tiers.clone();
    report.not_analyzed = ctx.detection.not_analyzed.clone();
    report.partial = Some(Partial {
        runners: ctx
            .runners
            .iter()
            .enumerate()
            .filter(|(i, _)| ctx.covers(*i))
            .map(|(_, r)| r.name().to_string())
            .collect(),
        touches_source: !ctx.detection.sources.is_empty(),
        gate: ctx.session.config.gate.clone(),
        stopped: None,
        warnings_before_head: 0,
        head_errors: Vec::new(),
        canaries: 0,
        unloaded: Vec::new(),
    });
    // The warnings are about how tests are selected, which only prove and mutate do.
    if ctx.wants(Tier::Prove) || ctx.wants(Tier::Mutate) {
        report
            .warnings
            .extend(ctx.detection.warnings.iter().map(|(_, w)| w.clone()));
    }
    // Only prove runs base, and base's worktree links head's dependency dirs.
    if ctx.wants(Tier::Prove) && !ctx.detection.lockfiles.is_empty() {
        report.warnings.push(format!(
            "the change edits {}, but base runs with head's dependencies, so verdicts on base may be wrong",
            ctx.detection.lockfiles.join(", ")
        ));
    }
    report
        .warnings
        .extend(crate::init::stamp_warning(ctx.session.git.root()));
    let agent = match &ctx.options.mutants {
        Some(path) if ctx.wants(Tier::Mutate) => mutate::agent::load(&ctx, path)?,
        _ => mutate::agent::Loaded {
            mutants: Vec::new(),
            warnings: Vec::new(),
        },
    };
    report.warnings.extend(agent.warnings);
    let before_head = report.warnings.len();
    report
        .partial
        .as_mut()
        .expect("set above")
        .warnings_before_head = before_head;

    if ctx.wants(Tier::Scan) {
        let tier_started = Instant::now();
        report.findings = scan::scan(&ctx.session, &ctx.runners, |r| ctx.covers(r))?;
        report.timing.scan_ms = Some(elapsed_ms(tier_started));
    }
    if ctx.wants(Tier::Prove) || ctx.wants(Tier::Mutate) {
        // Mutants come first, so the head run records coverage only of files that have them.
        let generated = if ctx.wants(Tier::Mutate) {
            mutate::generate(&ctx)
        } else {
            Ok(Vec::new())
        };
        let coverage = generated
            .as_deref()
            .map(mutate::coverage_files)
            .unwrap_or_default();
        let Some((heads, head)) = head_tier(&ctx, &mut report, &coverage)? else {
            stop(&mut report, Stop::Head);
            report.timing.total_ms = elapsed_ms(started);
            return Ok(report);
        };
        if ctx.wants(Tier::Prove) {
            let tier_started = Instant::now();
            let base = Worktree::create(
                &ctx.session.git,
                &ctx.session.base_sha,
                &ctx.session.run_dir.join("base"),
                &ctx.session.config.runners,
            )?;
            let paths: Vec<&str> = ctx
                .detection
                .test_paths
                .iter()
                .map(|(_, p)| p.as_str())
                .collect();
            base.overlay(&ctx.session.git, &ctx.session.head_tree, &paths)?;
            prove::splice_rust_sources(&ctx.session, &ctx.detection, &base)?;
            report.tests = prove::prove(&ctx.session, &ctx.runners, &ctx.detection, &heads, &base)?;
            report.timing.prove_ms = Some(elapsed_ms(tier_started));
        }
        if ctx.wants(Tier::Mutate) {
            let tier_started = Instant::now();
            match mutate::run(&ctx, &heads, head, generated, agent.mutants) {
                Ok(mutation) => {
                    report.mutants = mutation.mutants;
                    report.warnings.extend(mutation.warnings);
                    report.timing.workers = Some(mutation.workers);
                    let partial = report.partial.as_mut().expect("set above");
                    partial.canaries = mutation.canaries;
                    partial.unloaded = mutation.unloaded;
                }
                Err(e) => {
                    report.gate = Gate::error(format!("{e:#}"));
                    stop(&mut report, Stop::Mutate);
                }
            }
            report.timing.mutate_ms = Some(elapsed_ms(tier_started));
        }
    }
    if ctx.wants(Tier::Crap) && report.gate.status != crate::report::GateStatus::Error {
        let tier_started = Instant::now();
        crap_tier(&ctx, &mut report)?;
        report.timing.crap_ms = Some(elapsed_ms(tier_started));
    }
    report.timing.total_ms = elapsed_ms(started);
    Ok(report)
}

fn stop(report: &mut Report, at: Stop) {
    report.partial.as_mut().expect("set above").stopped = Some(at);
}

/// Runs the changed tests on head, recording their coverage of the `(runner, file)` pairs
/// in `coverage`, and reports their head results, which prove replaces with verdicts.
/// Returns None, with the gate set to error, when a changed test fails on head or a runner
/// reports no test results there.
fn head_tier(
    ctx: &Context,
    report: &mut Report,
    coverage: &[(usize, String)],
) -> anyhow::Result<Option<(Vec<HeadRun>, Worktree)>> {
    let head = Worktree::create(
        &ctx.session.git,
        &ctx.session.head_tree,
        &ctx.session.run_dir.join("head"),
        &ctx.session.config.runners,
    )?;
    // The budget limits mutants, not the head run that everything else needs.
    let head_timeout = ctx.budget.max(Duration::from_secs(300));
    let heads = prove::run_head(
        &ctx.session,
        &ctx.runners,
        &ctx.detection,
        &head,
        head_timeout,
        coverage,
    )?;
    report.tests = heads
        .iter()
        .flat_map(|h| {
            h.cases.iter().enumerate().map(|(i, c)| {
                let (exception_type, message) = match &h.results[i] {
                    crate::runner::CaseResult::Failed(f) => {
                        (f.exception_type.clone(), Some(f.message.clone()))
                    }
                    _ => (None, None),
                };
                crate::report::TestResult {
                    id: c.id.clone(),
                    runner: c.runner.clone(),
                    file: c.file.clone(),
                    line: c.line,
                    name: c.display_name(),
                    head: h.status(i),
                    verdict: None,
                    exception_type,
                    message,
                }
            })
        })
        .collect();
    let errors: Vec<String> = heads.iter().filter_map(|h| h.error.clone()).collect();
    let stopped = gate::head_stopped(&errors, &report.tests);
    report
        .partial
        .as_mut()
        .expect("set by run_pass")
        .head_errors = errors;
    match stopped {
        Some(gate) => {
            report.gate = gate;
            Ok(None)
        }
        None => Ok(Some((heads, head))),
    }
}

/// Scores changed functions from `--coverage`, or from the configured coverage command run
/// in a head worktree.
fn crap_tier(ctx: &Context, report: &mut Report) -> anyhow::Result<()> {
    if ctx.detection.functions.is_empty() {
        return Ok(());
    }
    let config = &ctx.session.config.crap;
    let text = if let Some(path) = &ctx.options.coverage {
        Some(
            std::fs::read_to_string(path)
                .map_err(|e| anyhow::anyhow!("cannot read --coverage {}: {e}", path.display()))?,
        )
    } else if let (Some(command), Some(file)) = (&config.coverage_command, &config.coverage_file) {
        let worktree = Worktree::create(
            &ctx.session.git,
            &ctx.session.head_tree,
            &ctx.session.run_dir.join("coverage"),
            &ctx.session.config.runners,
        )?;
        let mut cmd = Command::new(&command[0]);
        cmd.args(&command[1..])
            .current_dir(&worktree.path)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("NO_COLOR", "1");
        // CRAP is informational, so a coverage command that cannot run is a warning.
        match process::run(
            cmd,
            Some(ctx.budget.max(Duration::from_secs(300))),
            &ctx.session.run_dir.join("logs"),
        ) {
            Ok(out) if out.success() => {}
            Ok(out) => report.warnings.push(format!(
                "the coverage command exited with {:?}; CRAP scores may lack coverage",
                out.exit_code
            )),
            Err(e) => report
                .warnings
                .push(format!("cannot run the coverage command: {e:#}")),
        }
        std::fs::read_to_string(worktree.path.join(file)).ok()
    } else {
        None
    };
    let coverage = match text.as_deref().map(crate::coverage::Coverage::parse) {
        Some(Ok(c)) => Some(c),
        Some(Err(e)) => {
            report.warnings.push(format!("cannot read coverage: {e:#}"));
            None
        }
        // Without configured coverage, CRAP reports complexity alone; a null score says why.
        None => None,
    };
    let read = |p: &str| crate::detect::read_head(&ctx.session, p).ok();
    report.crap = crate::crap::scores(
        &ctx.detection.functions,
        &read,
        coverage.as_ref(),
        config.threshold,
    );
    Ok(())
}

fn elapsed_ms(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}

/// Runs `argv` in a head worktree, the way titer runs tests. A debugging aid.
pub fn exec(cwd: &Path, base: Option<&str>, argv: &[String]) -> anyhow::Result<i32> {
    process::install_signal_handlers()?;
    let session = Session::open(cwd, base)?;
    let head = Worktree::create(
        &session.git,
        &session.head_tree,
        &session.run_dir.join("head"),
        &session.config.runners,
    )?;
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).current_dir(&head.path);
    let out = process::run(cmd, None, &session.run_dir.join("logs"))?;
    print!("{}", out.stdout);
    eprint!("{}", out.stderr);
    Ok(out.exit_code.unwrap_or(128 + out.signal.unwrap_or(0)))
}
