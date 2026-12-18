//! `ccc` — resolves an agent type to a harness, model, effort and account, and
//! runs it as a one-shot subprocess.

mod agents;
mod audit;
mod audit_view;
mod budget;
mod bus;
mod config;
mod exec;
mod fsutil;
mod glob;
mod goose_policy;
mod goose_tools;
mod harness;
mod limits;
mod output;
mod procs;
mod resolve;
mod select;
mod session;
mod status;
mod supervise;
#[cfg(test)]
mod testutil;
mod tuning;
mod usage;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use jiff::Timestamp;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::agents::AgentDef;
use crate::config::{CacheTtl, Config, Effort, Harness, ProcessEnv};
use crate::harness::claude::{cache_ttls, CacheTtls};
use crate::select::Choice;

/// Exit code for usage, config and agent-definition errors, raised before any
/// harness is spawned.
const EXIT_USAGE: i32 = 2;

#[derive(Debug, Parser)]
#[command(
    name = "ccc",
    about = "Run an agent type on Claude Code or Codex",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show invocation audit logs.
    Log(LogArgs),
    /// Show live and completed invocation status.
    Status(StatusArgs),
    Kill(KillArgs),
    /// Run an agent type as a one-shot subagent.
    Run(RunArgs),
    /// Continue a previous session by its id, or by a trace, invocation or
    /// session id prefix from `ccc log`.
    Resume(ResumeArgs),
    /// Print the resolution for an agent type without running anything.
    Which(WhichArgs),
    /// Start an interactive session as an agent type.
    Launch(LaunchArgs),
    /// Show, reconcile or clear the month's spend on each API key account.
    Budget(BudgetArgs),
    #[command(hide = true)]
    Hook(HookArgs),
    /// The MCP tool servers a Goose run uses as its extensions.
    #[command(hide = true)]
    GooseTools(GooseToolsArgs),
}

#[derive(Debug, Args)]
struct StatusArgs {
    /// A unique trace-id prefix.
    #[arg(long)]
    trace: Option<String>,
    /// Emit the machine-readable status projection.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct KillArgs {
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    targets: Vec<String>,
    #[arg(long, conflicts_with = "targets", required_unless_present = "targets")]
    all: bool,
    #[arg(long)]
    trace: Option<String>,
    #[arg(long)]
    now: bool,
    #[arg(long, value_parser = parse_grace)]
    grace: Option<f64>,
    #[arg(long)]
    no_wait: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct LogArgs {
    /// A unique trace-id prefix.
    #[arg(group = "selector")]
    trace: Option<String>,
    /// Select the newest trace.
    #[arg(long, conflicts_with = "trace", group = "selector")]
    latest: bool,
    #[arg(long, requires = "selector", conflicts_with = "json")]
    flat: bool,
    #[arg(long)]
    verbose: bool,
    #[arg(long, requires = "selector", conflicts_with_all = ["flat", "verbose"])]
    json: bool,
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Agent type, i.e. the stem of a `<type>.md` definition.
    agent: String,
    /// Working directory for the subagent.
    #[arg(long)]
    cwd: Option<String>,
    /// Read the prompt from this file, or from stdin when it is `-`.
    #[arg(long)]
    prompt_file: Option<String>,
    /// Claude account to use, bypassing usage-driven selection.
    #[arg(long)]
    profile: Option<String>,
    /// Force a harness.
    #[arg(long, value_parser = parse_harness)]
    harness: Option<Harness>,
    /// Claude only: the prompt-cache TTL for this invocation, over every
    /// other setting.
    #[arg(long, value_name = "5m|1h", value_parser = parse_cache_ttl)]
    cache_ttl: Option<CacheTtl>,
    /// Goose only: a directory the agent may also read. Repeatable.
    #[arg(long, value_name = "DIR")]
    allow_read: Vec<PathBuf>,
    /// Goose only: a directory the agent may also write; needs `write` in
    /// `goose_tools`. Repeatable.
    #[arg(long, value_name = "DIR")]
    allow_write: Vec<PathBuf>,
    /// Goose only: a directory the agent's `ccc_run` may use as a child's
    /// working directory; needs `ccc` in `goose_tools`. Repeatable.
    #[arg(long, value_name = "DIR")]
    allow_exec: Vec<PathBuf>,
    /// Set by `ccc goose-tools` on the runs it starts: write and exec roots
    /// come from `--allow-write`/`--allow-exec` only, and paths must already
    /// be canonical.
    #[arg(long, hide = true)]
    goose_nested: bool,
    /// Emit a JSON object instead of text plus a trailer line.
    #[arg(long)]
    json: bool,
    /// The prompt; `-` reads it from stdin, as does omitting it.
    prompt: Option<String>,
}

#[derive(Debug, Args)]
struct ResumeArgs {
    /// A session id, or a unique prefix of a trace, invocation or session id
    /// shown by `ccc log`; a trace prefix continues that trace's root session,
    /// an invocation prefix the session that invocation held.
    #[arg(value_name = "ID")]
    session_id: String,
    /// Read the prompt from this file, or from stdin when it is `-`.
    #[arg(long)]
    prompt_file: Option<String>,
    /// Start a new session from this one, leaving the original untouched.
    #[arg(long)]
    fork: bool,
    /// Claude account for this turn, bypassing usage-driven selection; without
    /// it the account is selected anew from current usage.
    #[arg(long)]
    profile: Option<String>,
    /// Claude only: the prompt-cache TTL for this turn, over the recorded one.
    #[arg(long, value_name = "5m|1h", value_parser = parse_cache_ttl)]
    cache_ttl: Option<CacheTtl>,
    #[arg(long)]
    json: bool,
    /// The prompt; `-` reads it from stdin, as does omitting it.
    prompt: Option<String>,
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
struct BudgetArgs {
    #[command(subcommand)]
    action: Option<BudgetAction>,
    /// Emit the machine-readable report.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum BudgetAction {
    /// Correct the month's spend from a figure the Platform showed: the total
    /// for NAME as of --at (default now), plus this host's charges since.
    #[command(group(
        clap::ArgGroup::new("figure")
            .required(true)
            .args(["spent", "remaining"])
    ))]
    Set {
        name: String,
        /// The month's spend the Platform showed.
        #[arg(long, value_name = "USD", allow_negative_numbers = true)]
        spent: Option<f64>,
        /// What the Platform showed left of the key's budget_usd.
        #[arg(long, value_name = "USD", allow_negative_numbers = true)]
        remaining: Option<f64>,
        /// When the Platform showed the figure, as an RFC 3339 date-time with
        /// an offset; default now.
        #[arg(long, value_name = "TIME", value_parser = parse_at)]
        at: Option<Timestamp>,
    },
    /// Clear NAME's exhausted flags: an API key's, or every bucket of a
    /// profile's.
    Clear { name: String },
}

#[derive(Debug, Args)]
struct WhichArgs {
    agent: String,
    #[arg(long, value_parser = parse_harness)]
    harness: Option<Harness>,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct LaunchArgs {
    /// Agent type; omitted when resuming, the record names it. With neither an
    /// agent type nor --resume, a plain Claude session with no agent type.
    #[arg(conflicts_with = "resume")]
    agent: Option<String>,
    /// A session id, or a unique prefix of a trace, invocation or session id
    /// shown by `ccc log`, to continue interactively; harness, agent, model
    /// and cwd come from the record.
    #[arg(long, value_name = "ID")]
    resume: Option<String>,
    /// With --resume: start a new session from the recorded one, leaving it untouched.
    #[arg(long, requires = "resume")]
    fork: bool,
    #[arg(long, conflicts_with = "resume")]
    cwd: Option<String>,
    /// Account to run on: a profile, or with --force-unbudgeted an API key
    /// account; never chosen by selection.
    #[arg(long)]
    profile: Option<String>,
    /// Launch on the API key account --profile names although the session's
    /// spend is not charged to the key's budget.
    #[arg(long, requires = "profile")]
    force_unbudgeted: bool,
    #[arg(long, value_parser = parse_harness, conflicts_with = "resume", requires = "agent")]
    harness: Option<Harness>,
    /// Without an agent type: model, as an alias from `[launch.aliases]` or a full model string.
    #[arg(long, value_parser = parse_model, conflicts_with_all = ["agent", "resume"])]
    model: Option<String>,
    /// Without an agent type: Claude effort.
    #[arg(long, value_parser = parse_claude_effort, conflicts_with_all = ["agent", "resume"])]
    effort: Option<Effort>,
    /// Claude only: the prompt-cache TTL for this session. A launch takes it
    /// from this flag alone; without it, Claude Code's own default.
    #[arg(long, value_name = "5m|1h", value_parser = parse_cache_ttl)]
    cache_ttl: Option<CacheTtl>,
    /// Goose only: a directory the agent may also read. Repeatable.
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with = "resume",
        requires = "agent"
    )]
    allow_read: Vec<PathBuf>,
    /// Goose only: a directory the agent may also write; needs `write` in
    /// `goose_tools`. Repeatable.
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with = "resume",
        requires = "agent"
    )]
    allow_write: Vec<PathBuf>,
    /// Goose only: a directory the agent's `ccc_run` may use as a child's
    /// working directory; needs `ccc` in `goose_tools`. Repeatable.
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with = "resume",
        requires = "agent"
    )]
    allow_exec: Vec<PathBuf>,
    /// Arguments passed through to the harness verbatim; everything after `--`.
    #[arg(last = true, allow_hyphen_values = true)]
    passthrough: Vec<String>,
}

#[derive(Debug, Args)]
struct GooseToolsArgs {
    #[arg(long, value_enum)]
    role: goose_tools::Role,
    /// The hex-encoded confinement policy.
    #[arg(long)]
    policy: String,
    /// The longest a `shell` call may run, in seconds; `box-inner` only.
    #[arg(long)]
    tool_wait_s: Option<u64>,
}

#[derive(Debug, Args)]
struct HookArgs {
    kind: audit::HookKind,
    payload: Option<String>,
}

fn parse_harness(s: &str) -> Result<Harness, String> {
    Harness::parse(s).map_err(|e| e.to_string())
}

fn parse_at(s: &str) -> Result<Timestamp, String> {
    s.parse::<Timestamp>().map_err(|e| {
        format!("must be a date and time with an offset, such as 2026-12-09T21:30:00Z ({e})")
    })
}

fn parse_model(s: &str) -> Result<String, String> {
    if s.trim().is_empty() {
        Err("model must not be blank".into())
    } else {
        Ok(s.to_string())
    }
}

fn parse_claude_effort(s: &str) -> Result<Effort, String> {
    Effort::parse_for(s, Harness::Claude).map_err(|e| e.to_string())
}

fn parse_cache_ttl(s: &str) -> Result<CacheTtl, String> {
    CacheTtl::parse(s).map_err(|e| e.to_string())
}

fn parse_grace(s: &str) -> Result<f64, String> {
    let value = s
        .parse::<f64>()
        .map_err(|_| "grace must be a finite number greater than 0".to_string())?;
    if value.is_finite() && value > 0.0 {
        Ok(value)
    } else {
        Err("grace must be a finite number greater than 0".into())
    }
}

fn main() {
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            harness::diag(format_args!("{err:#}"));
            std::process::exit(EXIT_USAGE);
        }
    }
}

/// What `ccc launch` opens for the parsed flags: `--resume` wins, then an
/// agent type, then a roleless session.
fn launch_target(args: &LaunchArgs) -> exec::LaunchTarget<'_> {
    match args.resume.as_deref() {
        Some(id) => exec::LaunchTarget::Resume {
            id,
            fork: args.fork,
        },
        None => match args.agent.as_deref() {
            Some(agent) => exec::LaunchTarget::Fresh {
                agent,
                cwd: args.cwd.as_deref(),
                cli_harness: args.harness,
                allow_read: &args.allow_read,
                allow_write: &args.allow_write,
                allow_exec: &args.allow_exec,
            },
            None => exec::LaunchTarget::Roleless {
                cwd: args.cwd.as_deref(),
                model: args.model.as_deref(),
                effort: args.effort,
            },
        },
    }
}

fn dispatch(cli: Cli) -> Result<i32> {
    match cli.command {
        Command::Log(args) => log(args),
        Command::Status(args) => status(args),
        Command::Kill(args) => kill(args),
        Command::Which(args) => which(args),
        Command::Budget(args) => budget(args),
        Command::Run(args) => exec::run(
            &args.agent,
            args.cwd.as_deref(),
            args.prompt.as_deref(),
            args.prompt_file.as_deref(),
            args.profile.as_deref(),
            args.harness,
            args.cache_ttl,
            &exec::GooseFlags {
                allow_read: args.allow_read,
                allow_write: args.allow_write,
                allow_exec: args.allow_exec,
                nested: args.goose_nested,
            },
            args.json,
        ),
        Command::Resume(args) => exec::resume(
            &args.session_id,
            args.fork,
            args.profile.as_deref(),
            args.cache_ttl,
            args.prompt.as_deref(),
            args.prompt_file.as_deref(),
            args.json,
        ),
        Command::Launch(mut args) => {
            let passthrough = std::mem::take(&mut args.passthrough);
            exec::launch(
                launch_target(&args),
                args.profile.as_deref(),
                args.force_unbudgeted,
                args.cache_ttl,
                passthrough,
            )
        }
        Command::GooseTools(args) => goose_tools::run(args.role, &args.policy, args.tool_wait_s),
        Command::Hook(args) => {
            let mut stdin = std::io::stdin();
            let mut stdout = std::io::stdout();
            let mut stderr = std::io::stderr();
            if !restore_for_hook(args.kind, args.payload.is_some(), &mut stdin, &mut stderr) {
                return Ok(0);
            }
            Ok(dispatch_hook(
                args.kind,
                args.payload,
                &mut stdin,
                &audit::Recorder::dir_in(&ProcessEnv),
                &ProcessEnv,
                &mut stderr,
                &mut stdout,
            ))
        }
    }
}

fn status(args: StatusArgs) -> Result<i32> {
    let cfg = Config::load()?;
    status::status_with(
        status::StatusContext {
            dir: &audit::Recorder::dir_in(&ProcessEnv),
            cfg: &cfg,
            env: &ProcessEnv,
            now: Timestamp::now(),
            width: audit_view::terminal_width(),
            trace: args.trace,
            json: args.json,
        },
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

fn budget(args: BudgetArgs) -> Result<i32> {
    let cfg = Config::load()?;
    let cmd = match args.action {
        None => budget::BudgetCommand::Show { json: args.json },
        Some(BudgetAction::Set {
            name,
            spent,
            remaining,
            at,
        }) => {
            let figure = match (spent, remaining) {
                (Some(spent), _) => budget::Figure::Spent(spent),
                (None, Some(left)) => budget::Figure::Remaining(left),
                (None, None) => anyhow::bail!("ccc budget set needs --spent or --remaining"),
            };
            budget::BudgetCommand::Set {
                name,
                reading: budget::Reading { figure, at },
            }
        }
        Some(BudgetAction::Clear { name }) => budget::BudgetCommand::Clear { name },
    };
    let open_bus = || bus::open(&cfg, &ProcessEnv, bus_client_id());
    budget::budget_with(
        &budget::BudgetCtx {
            cfg: &cfg,
            ledgers: &budget::Ledgers::in_env(&ProcessEnv),
            limits: &limits::Limits::in_env(&ProcessEnv),
            now: Timestamp::now(),
            open_bus: &open_bus,
        },
        &cmd,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

/// A broker client id for a `ccc` process that is not an invocation.
fn bus_client_id() -> String {
    format!("ccc-{}", uuid::Uuid::new_v4())
}

fn kill(args: KillArgs) -> Result<i32> {
    let cfg = Config::load()?;
    status::kill_with(
        status::KillContext {
            dir: &audit::Recorder::dir_in(&ProcessEnv),
            cfg: &cfg,
            env: &ProcessEnv,
            now: Timestamp::now(),
            trace: args.trace,
            targets: args.targets,
            all: args.all,
            immediate: args.now,
            grace: args.grace,
            no_wait: args.no_wait,
            json: args.json,
            ops: &status::SystemProcessOps,
            scope_root: None,
        },
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

/// For a Goose hook, puts back the host's environment Goose's empty home and
/// HTTPS sink replaced, before the audit directory is read. On a failure it
/// says so, drains an unread payload and returns false: the hook records
/// nothing and still allows, since a non-zero exit is a Goose deny verdict.
fn restore_for_hook(
    kind: audit::HookKind,
    payload_given: bool,
    input: &mut dyn Read,
    diagnostic: &mut dyn Write,
) -> bool {
    if !matches!(
        kind,
        audit::HookKind::GooseSessionStart | audit::HookKind::GooseStop
    ) {
        return true;
    }
    match harness::goose::restore_host_env() {
        Ok(()) => true,
        Err(e) => {
            let _ = writeln!(diagnostic, "ccc: {e:#}");
            if !payload_given {
                let _ = std::io::copy(input, &mut std::io::sink());
            }
            false
        }
    }
}

fn dispatch_hook(
    kind: audit::HookKind,
    argv_payload: Option<String>,
    input: &mut dyn Read,
    dir: &Path,
    env: &dyn config::EnvSource,
    diagnostic: &mut dyn Write,
    _stdout: &mut dyn Write,
) -> i32 {
    let payload = match argv_payload {
        Some(payload) => payload,
        None => {
            let mut bytes = Vec::new();
            if let Err(e) = input.read_to_end(&mut bytes) {
                let _ = writeln!(diagnostic, "ccc: reading hook payload: {e}");
                return 0;
            }
            match String::from_utf8(bytes) {
                Ok(payload) => payload,
                Err(_) => {
                    let _ = writeln!(diagnostic, "ccc: hook payload was not UTF-8");
                    return 0;
                }
            }
        }
    };
    if let Err(e) = audit::ingest_hook(dir, kind, &payload, env) {
        let _ = writeln!(diagnostic, "ccc: {e}");
    }
    0
}

fn log(args: LogArgs) -> Result<i32> {
    audit_view::log_with(
        &audit::Recorder::dir_in(&ProcessEnv),
        &audit_view::LogOptions {
            trace: args.trace,
            latest: args.latest,
            flat: args.flat,
            verbose: args.verbose,
            json: args.json,
        },
        Timestamp::now(),
        audit_view::terminal_width(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

fn which(args: WhichArgs) -> Result<i32> {
    let (cfg, sources) = Config::load_with_sources_in(&ProcessEnv)?;
    // The process's one broker connection; its notes go to stderr.
    let bus = bus::open(&cfg, &ProcessEnv, bus_client_id());
    let usage = || bus.usage();
    let accounts = || budget::bus_accounts(&cfg, &ProcessEnv, Timestamp::now(), bus.as_ref());
    let code = which_with(
        &WhichCtx {
            cfg: &cfg,
            sources: &sources,
            env: &ProcessEnv,
            now: Timestamp::now(),
            usage: &usage,
            accounts: &accounts,
        },
        &args.agent,
        args.harness,
        args.json,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    for note in bus.close() {
        harness::diag(format_args!("note: {note}"));
    }
    code
}

struct WhichCtx<'a> {
    cfg: &'a Config,
    /// The files `cfg` was loaded from.
    sources: &'a config::ConfigSources,
    env: &'a dyn config::EnvSource,
    now: Timestamp,
    usage: &'a dyn Fn() -> usage::UsageSource,
    accounts: &'a dyn Fn() -> budget::Accounts,
}

/// [`which`] against an explicit context and output sinks. `err` receives the
/// two config paths and the routing notes.
fn which_with(
    ctx: &WhichCtx<'_>,
    agent: &str,
    cli_harness: Option<Harness>,
    as_json: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<i32> {
    writeln!(err, "config: {}", config_path_text(&ctx.sources.site))?;
    writeln!(
        err,
        "agents config: {}",
        config_path_text(&ctx.sources.agents)
    )?;
    let def = AgentDef::load(&ctx.cfg.agents_dir_in(ctx.env), agent)?;
    let (mut r, notes) = resolve::resolve(ctx.cfg, ctx.env, &def, cli_harness, None)?;
    for note in &notes {
        writeln!(err, "note: {note}")?;
    }
    if r.harness == Harness::Goose {
        let cwd = std::env::current_dir()?;
        match exec::goose_policy(ctx.cfg, ctx.env, &def, &cwd, &exec::GooseFlags::default()) {
            Ok(policy) => r.goose = Some(policy),
            Err(e) => writeln!(
                err,
                "note: a run in {} with no --allow-* flags would be refused: {e:#}",
                cwd.display()
            )?,
        }
    }
    let prompt = if def.overlays.contains_key(&r.harness) {
        format!("{}.{}.md", agent, r.harness)
    } else {
        format!("{agent}.md")
    };

    // Only a Claude resolution with configured profiles has an account to
    // choose, so only that one reads usage. The accounts are read once,
    // whether selection needed them or not, so the key rows can show the key
    // views of the same read the profiles were scored from.
    let read = std::cell::OnceCell::new();
    let accounts = || read.get_or_init(|| (ctx.accounts)()).clone();
    let choice = match r.harness {
        Harness::Claude if ctx.cfg.claude.ambient() => None,
        Harness::Claude => {
            let source = (ctx.usage)();
            Some(select::choose(
                &ctx.cfg.claude,
                &ctx.cfg.tuning,
                ctx.env,
                &r.model,
                ctx.now,
                &source,
                &[],
                select::Keys { eligible: true },
                &accounts,
            )?)
        }
        Harness::Codex | Harness::Goose => None,
    };
    if let Some(c) = &choice {
        c.report();
    }
    let keys = match &choice {
        Some(c) if !ctx.cfg.claude.api_keys.is_empty() => select::key_rows(
            &ctx.cfg.claude,
            &ctx.cfg.tuning,
            &r.model,
            c,
            &accounts().keys,
        ),
        _ => Vec::new(),
    };

    writeln!(
        out,
        "{}",
        which_output(
            &r,
            choice.as_ref(),
            &keys,
            &prompt,
            ctx.sources,
            cache_ttls(
                &r,
                choice.as_ref().map(|c| &c.account),
                ctx.cfg.claude.force_1h_cache_on_subscription,
            ),
            as_json
        )?
    )?;
    Ok(0)
}

/// `<path> (<VAR>|default)`, plus ` (missing, defaults)` when the file was not
/// read.
fn config_path_text(s: &config::ConfigSource) -> String {
    let missing = if s.read { "" } else { " (missing, defaults)" };
    format!("{}{missing}", s.path)
}

/// What `ccc which` prints in place of the candidate table when Claude runs
/// under the caller's own login.
const AMBIENT_LINE: &str = "ambient login ([claude] profiles is empty)";

/// The rendered resolution: a line plus the candidate table (or, for a Claude
/// run under the ambient login, [`AMBIENT_LINE`]), or a JSON object that also
/// names the two config paths. A Claude resolution without a `choice` is the
/// ambient login: every other Claude resolution chooses a profile or fails.
/// The cache TTLs shown, `ttls`, are the ones a one-shot run on the chosen
/// account would be built with.
fn which_output(
    r: &resolve::Resolved,
    choice: Option<&Choice>,
    keys: &[select::KeyRow],
    prompt: &str,
    sources: &config::ConfigSources,
    ttls: CacheTtls,
    as_json: bool,
) -> Result<String> {
    if as_json {
        let candidates: Vec<serde_json::Value> = choice
            .map(|c| c.scored.iter().map(scored_json).collect())
            .unwrap_or_default();
        let out = serde_json::json!({
            "agent": r.agent,
            "harness": r.harness.as_str(),
            "model": r.model,
            "effort": r.effort.map(config::Effort::as_str),
            "cache_ttl": ttls.main.map(CacheTtl::as_str),
            "subagent_cache_ttl": ttls.subagent.map(CacheTtl::as_str),
            "sandbox": r.sandbox.as_str(),
            "prompt": prompt,
            "tools": r.tools,
            "disallowed_tools": r.disallowed_tools,
            "allowed_mcp_servers": r.allowed_mcp_servers,
            "profile": choice.map(|c| c.account.profile.clone()),
            "degraded": choice.and_then(|c| c.degraded.clone()),
            "stage": choice.and_then(|c| c.stage).map(config::Stage::as_str),
            "candidates": candidates,
            "interactive_reserve": choice
                .and_then(|c| c.holds.as_deref())
                .map_or_else(Vec::new, |h| h.iter().map(hold_json).collect()),
            "api_keys": keys.iter().map(key_json).collect::<Vec<_>>(),
            "goose_policy": r.goose,
            "config": sources.site.path.path.to_string_lossy(),
            "agents_config": sources.agents.path.path.to_string_lossy(),
        });
        Ok(serde_json::to_string_pretty(&out)?)
    } else {
        let mut out = format!(
            "agent={} harness={} model={} effort={} sandbox={} prompt={} profile={} cache_ttl={} subagent_cache_ttl={}",
            r.label(),
            r.harness,
            r.model,
            r.effort.map(config::Effort::as_str).unwrap_or("-"),
            r.sandbox.as_str(),
            prompt,
            choice.map(|c| c.account.profile.as_str()).unwrap_or("-"),
            ttls.main.map(CacheTtl::as_str).unwrap_or("-"),
            ttls.subagent.map(CacheTtl::as_str).unwrap_or("-"),
        );
        if r.harness == Harness::Claude && choice.is_none() {
            out.push('\n');
            out.push_str(AMBIENT_LINE);
        }
        if let Some(p) = &r.goose {
            out.push('\n');
            out.push_str(&goose_policy_line(p));
        }
        if let Some(c) = choice {
            out.push_str(&format!(
                "\n{:<10} {:>6} {:>6} {:>6} {:>7} {:>6} {:>4} {:>8} {:>6}  {}",
                "profile",
                "util5",
                "util_g",
                "util_f",
                "hours_g",
                "gate5",
                "tier",
                "score",
                "usable",
                "reason/note"
            ));
            for s in &c.scored {
                out.push_str(&format!(
                    "\n{:<10} {:>6.1} {:>6} {:>6} {:>7} {:>6.2} {:>4} {:>8.3} {:>6}  {}",
                    s.profile,
                    s.util5,
                    cell(s.general.map(|b| b.util), 1),
                    cell(s.fable.map(|b| b.util), 1),
                    cell(s.general.map(|b| b.hours), 1),
                    s.gate5,
                    s.tier().map_or("-".to_string(), |t| t.to_string()),
                    s.score,
                    if s.usable { "yes" } else { "no" },
                    s.reason
                        .clone()
                        .or_else(|| s.note())
                        .as_deref()
                        .unwrap_or("-")
                ));
            }
            if let Some(holds) = &c.holds {
                out.push('\n');
                out.push_str(&reserve_line(holds));
            }
        }
        for k in keys {
            out.push('\n');
            out.push_str(&key_line(k));
        }
        Ok(out)
    }
}

/// One configured API key under the candidate table.
fn key_line(k: &select::KeyRow) -> String {
    let budget = match &k.view {
        Some(v) => format!(
            "month {} spent ${:.2} of ${:.2} reserve ${:.2} pace ${:.2} (line ends {:.0}) exhausted {}{}",
            v.month,
            v.spent_usd,
            v.budget_usd,
            v.reserve_usd,
            v.pace_usd,
            v.pace_end,
            v.exhausted
                .as_ref()
                .map_or("-".to_string(), |e| format!("since {}", e.at)),
            v.this_host_suffix(),
        ),
        None => "no budget view".to_string(),
    };
    let used = match &k.why_not {
        None => "yes".to_string(),
        Some(why) => format!("no ({why})"),
    };
    let ahead = match &k.ahead_why_not {
        _ if !k.ahead_set => "-".to_string(),
        None => "yes".to_string(),
        Some(why) => format!("no ({why})"),
    };
    let weight = tuning::weight_note(k.weight, k.weight_rule)
        .map_or(String::new(), |note| format!(" {note}"));
    format!(
        "api-key {}{weight}: {budget}; models match: {}; ahead: {ahead}; would be used: {used}",
        k.name,
        if k.models_match { "yes" } else { "no" },
    )
}

/// What the interactive reserve holds, in fill order, under the candidate
/// table.
fn reserve_line(holds: &[select::ReserveHold]) -> String {
    if holds.is_empty() {
        return "interactive reserve: nothing held".to_string();
    }
    let held: Vec<String> = holds
        .iter()
        .map(|h| {
            let reset = h.real_reset.map_or_else(
                || "no published general reset".to_string(),
                |t| format!("real general reset {t}"),
            );
            format!(
                "{} holds {:.1} % of general ({reset})",
                h.profile, h.held_pct
            )
        })
        .collect();
    format!("interactive reserve: {}", held.join("; "))
}

fn hold_json(h: &select::ReserveHold) -> serde_json::Value {
    serde_json::json!({
        "profile": h.profile,
        "held_pct": h.held_pct,
        "real_resets_g": h.real_reset.map(|t| t.to_string()),
    })
}

fn key_json(k: &select::KeyRow) -> serde_json::Value {
    serde_json::json!({
        "name": k.name,
        "month": k.view.as_ref().map(|v| v.month.clone()),
        "spent_usd": k.view.as_ref().map(|v| v.spent_usd),
        "budget_usd": k.view.as_ref().map(|v| v.budget_usd),
        "reserve_usd": k.view.as_ref().map(|v| v.reserve_usd),
        "exhausted": k.view.as_ref().and_then(|v| v.exhausted.clone()),
        "remote": k.view.as_ref().map(|v| v.remote),
        "broker_unreadable": k.view.as_ref().map(|v| v.broker_unreadable),
        "pace_usd": k.view.as_ref().map(|v| v.pace_usd),
        "pace_end": k.view.as_ref().map(|v| v.pace_end.to_string()),
        "month_end": k.view.as_ref().map(|v| v.month_end.to_string()),
        "models_match": k.models_match,
        "ahead_models_match": k.ahead_match,
        "ahead": k.ahead_why_not.is_none(),
        "ahead_reason": k.ahead_why_not,
        "would_be_used": k.used,
        "reason": k.why_not,
        "weight": k.weight,
    })
}

/// The Goose policy as one line: tools, allowlisted agents and each root set,
/// `-` for an empty list.
fn goose_policy_line(p: &goose_policy::GoosePolicy) -> String {
    fn list<T: AsRef<str>>(items: impl IntoIterator<Item = T>) -> String {
        let joined: Vec<String> = items.into_iter().map(|i| i.as_ref().to_string()).collect();
        if joined.is_empty() {
            "-".into()
        } else {
            joined.join(",")
        }
    }
    let roots = |rs: &[std::path::PathBuf]| list(rs.iter().map(|r| r.display().to_string()));
    format!(
        "goose_tools={} goose_agents={} read_roots={} write_roots={} exec_roots={}",
        list(p.tools.iter().map(|t| t.as_str())),
        list(&p.agents),
        roots(&p.read_roots),
        roots(&p.write_roots),
        roots(&p.exec_roots),
    )
}

/// One table cell for a number a profile may not have: a bucket the account
/// does not have prints `-` rather than a zero it would be read as.
fn cell(value: Option<f64>, precision: usize) -> String {
    match value {
        Some(v) => format!("{v:.precision$}"),
        None => "-".to_string(),
    }
}

fn scored_json(s: &select::Scored) -> serde_json::Value {
    serde_json::json!({
        "profile": s.profile,
        "util5": s.util5,
        "util_g": s.general.map(|b| b.util),
        "util_f": s.fable.map(|b| b.util),
        "hours_g": s.general.map(|b| b.hours),
        "hours_f": s.fable.map(|b| b.hours),
        "resets_g": s.general.map(|b| b.resets_at.to_string()),
        "resets_f": s.fable.map(|b| b.resets_at.to_string()),
        "weight": s.weight,
        "five_hour_floor_pct": s.five_hour_floor_pct,
        "five_hour_knee_pct": s.five_hour_knee_pct,
        "gate5": s.gate5,
        "tier": s.tier(),
        "score": s.score,
        "usable": s.usable,
        "reason": s.reason,
        "out": s.out,
        "note": s.note(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_accounts() -> budget::Accounts {
        budget::Accounts::default()
    }
    use crate::agents::Sandbox;
    use crate::config::Effort;
    use crate::testutil::TempDir;
    use clap::CommandFactory;
    use std::collections::BTreeMap;

    fn resolved() -> resolve::Resolved {
        resolve::Resolved {
            cache_ttl: None,
            agent: Some("explorer".into()),
            description: "Investigates".into(),
            harness: Harness::Claude,
            model: "claude-opus-5[1M]".into(),
            effort: Some(Effort::Low),
            tools: Some(vec!["Read".into(), "Grep".into()]),
            disallowed_tools: None,
            allowed_mcp_servers: None,
            sandbox: Sandbox::ReadOnly,
            body: "body".into(),
            goose: None,
        }
    }

    #[test]
    fn the_clap_definition_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn launch_passes_trailing_arguments_through_verbatim() {
        let cli =
            Cli::try_parse_from(["ccc", "launch", "orchestrator", "--", "--foo", "-x"]).unwrap();
        match cli.command {
            Command::Launch(a) => {
                assert_eq!(a.agent.as_deref(), Some("orchestrator"));
                assert_eq!(a.passthrough, vec!["--foo", "-x"]);
            }
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn launch_resume_form_takes_no_agent_and_routes_passthrough() {
        let launch = |argv: &[&str]| match Cli::try_parse_from(argv).unwrap().command {
            Command::Launch(a) => a,
            other => panic!("parsed as {other:?}"),
        };

        let a = launch(&["ccc", "launch", "--resume", "ID"]);
        assert_eq!(a.agent, None);
        assert_eq!(a.resume.as_deref(), Some("ID"));
        assert!(!a.fork);
        assert!(a.passthrough.is_empty());

        let a = launch(&[
            "ccc",
            "launch",
            "--resume",
            "ID",
            "--fork",
            "--",
            "--verbose",
        ]);
        assert!(a.fork);
        assert_eq!(a.passthrough, vec!["--verbose"]);

        let a = launch(&[
            "ccc",
            "launch",
            "--resume",
            "ID",
            "--profile",
            "p",
            "--",
            "--settings",
            "x",
        ]);
        assert_eq!(a.profile.as_deref(), Some("p"));
        assert_eq!(a.passthrough, vec!["--settings", "x"]);

        let a = launch(&["ccc", "launch", "explorer"]);
        assert_eq!(a.agent.as_deref(), Some("explorer"));
        assert!(a.passthrough.is_empty());

        for argv in [
            ["ccc", "launch", "--fork"].as_slice(),
            ["ccc", "launch", "--resume", "ID", "--cwd", "/srv"].as_slice(),
            ["ccc", "launch", "--resume", "ID", "--harness", "codex"].as_slice(),
            ["ccc", "launch", "--resume", "ID", "explorer"].as_slice(),
            ["ccc", "launch", "explorer", "--verbose"].as_slice(),
        ] {
            assert!(
                Cli::try_parse_from(argv).is_err(),
                "rejected form: {argv:?}"
            );
        }
    }

    #[test]
    fn cache_ttl_is_accepted_on_run_resume_and_every_launch_shape() {
        let ttl = |argv: &[&str]| match Cli::try_parse_from(argv).unwrap().command {
            Command::Run(a) => a.cache_ttl,
            Command::Resume(a) => a.cache_ttl,
            Command::Launch(a) => a.cache_ttl,
            other => panic!("parsed as {other:?}"),
        };
        assert_eq!(
            ttl(&["ccc", "run", "explorer", "--cache-ttl", "5m", "go"]),
            Some(CacheTtl::FiveMinutes)
        );
        assert_eq!(ttl(&["ccc", "run", "explorer", "go"]), None);
        assert_eq!(
            ttl(&["ccc", "resume", "ID", "--cache-ttl", "1H", "again"]),
            Some(CacheTtl::OneHour)
        );
        assert_eq!(
            ttl(&["ccc", "launch", "explorer", "--cache-ttl", "5m"]),
            Some(CacheTtl::FiveMinutes)
        );
        assert_eq!(
            ttl(&[
                "ccc",
                "launch",
                "--resume",
                "ID",
                "--fork",
                "--cache-ttl",
                "1h"
            ]),
            Some(CacheTtl::OneHour)
        );
        assert_eq!(
            ttl(&["ccc", "launch", "--cache-ttl", "5m"]),
            Some(CacheTtl::FiveMinutes)
        );
        for argv in [
            ["ccc", "run", "explorer", "--cache-ttl", "10m", "go"].as_slice(),
            ["ccc", "resume", "ID", "--cache-ttl", "", "again"].as_slice(),
            ["ccc", "launch", "--cache-ttl", "1hour"].as_slice(),
            ["ccc", "which", "explorer", "--cache-ttl", "5m"].as_slice(),
        ] {
            assert!(
                Cli::try_parse_from(argv).is_err(),
                "rejected form: {argv:?}"
            );
        }
    }

    #[test]
    fn launch_without_an_agent_is_roleless_and_takes_model_and_effort() {
        let launch = |argv: &[&str]| match Cli::try_parse_from(argv).unwrap().command {
            Command::Launch(a) => a,
            other => panic!("parsed as {other:?}"),
        };

        let a = launch(&["ccc", "launch"]);
        assert_eq!(a.agent, None);
        assert_eq!(a.resume, None);
        assert_eq!(a.model, None);
        assert_eq!(a.effort, None);

        let a = launch(&[
            "ccc",
            "launch",
            "--cwd",
            "/srv",
            "--profile",
            "p",
            "--model",
            "fable",
            "--effort",
            "high",
            "--",
            "--verbose",
        ]);
        assert_eq!(a.agent, None);
        assert_eq!(a.cwd.as_deref(), Some("/srv"));
        assert_eq!(a.profile.as_deref(), Some("p"));
        assert_eq!(a.model.as_deref(), Some("fable"));
        assert_eq!(a.effort, Some(Effort::High));
        assert_eq!(a.passthrough, vec!["--verbose"]);

        for argv in [
            ["ccc", "launch", "explorer", "--model", "opus"].as_slice(),
            ["ccc", "launch", "explorer", "--effort", "high"].as_slice(),
            ["ccc", "launch", "--resume", "ID", "--model", "opus"].as_slice(),
            ["ccc", "launch", "--resume", "ID", "--effort", "high"].as_slice(),
            ["ccc", "launch", "--harness", "codex"].as_slice(),
            ["ccc", "launch", "--effort", "minimal"].as_slice(),
            ["ccc", "launch", "--effort", "bogus"].as_slice(),
            ["ccc", "launch", "--model", ""].as_slice(),
            ["ccc", "launch", "--model", "  "].as_slice(),
        ] {
            assert!(
                Cli::try_parse_from(argv).is_err(),
                "rejected form: {argv:?}"
            );
        }
    }

    #[test]
    fn launch_flags_map_to_the_launch_target() {
        let target = |argv: &[&str], want: exec::LaunchTarget| {
            let Command::Launch(a) = Cli::try_parse_from(argv).unwrap().command else {
                panic!("{argv:?} is not a launch");
            };
            assert_eq!(launch_target(&a), want, "{argv:?}");
        };
        target(
            &["ccc", "launch"],
            exec::LaunchTarget::Roleless {
                cwd: None,
                model: None,
                effort: None,
            },
        );
        target(
            &[
                "ccc", "launch", "--cwd", "/srv", "--model", "fable", "--effort", "high",
            ],
            exec::LaunchTarget::Roleless {
                cwd: Some("/srv"),
                model: Some("fable"),
                effort: Some(Effort::High),
            },
        );
        target(
            &[
                "ccc",
                "launch",
                "explorer",
                "--cwd",
                "/srv",
                "--harness",
                "codex",
            ],
            exec::LaunchTarget::Fresh {
                agent: "explorer",
                cwd: Some("/srv"),
                cli_harness: Some(Harness::Codex),
                allow_read: &[],
                allow_write: &[],
                allow_exec: &[],
            },
        );
        target(
            &["ccc", "launch", "--resume", "ID", "--fork"],
            exec::LaunchTarget::Resume {
                id: "ID",
                fork: true,
            },
        );
        target(
            &[
                "ccc",
                "launch",
                "gexplorer",
                "--allow-read",
                "/r",
                "--allow-write",
                "/w",
                "--allow-exec",
                "/e",
                "--allow-read",
                "/r2",
            ],
            exec::LaunchTarget::Fresh {
                agent: "gexplorer",
                cwd: None,
                cli_harness: None,
                allow_read: &[PathBuf::from("/r"), PathBuf::from("/r2")],
                allow_write: &[PathBuf::from("/w")],
                allow_exec: &[PathBuf::from("/e")],
            },
        );
    }

    #[test]
    fn launch_allow_flags_need_an_agent_type_and_no_resume() {
        for flag in ["--allow-read", "--allow-write", "--allow-exec"] {
            for argv in [
                vec!["ccc", "launch", "--resume", "ID", flag, "/d"],
                vec!["ccc", "launch", flag, "/d"],
            ] {
                let err = Cli::try_parse_from(&argv).unwrap_err();
                assert_eq!(err.exit_code(), 2, "{argv:?}");
            }
        }
        assert!(Cli::try_parse_from(["ccc", "launch", "--goose-nested", "gexplorer"]).is_err());
    }

    #[test]
    fn status_is_public_and_accepts_only_trace_and_json() {
        let parsed = Cli::try_parse_from(["ccc", "status", "--trace", "abcd", "--json"]).unwrap();
        match parsed.command {
            Command::Status(args) => {
                assert_eq!(args.trace.as_deref(), Some("abcd"));
                assert!(args.json);
            }
            other => panic!("parsed as {other:?}"),
        }
        assert!(Cli::try_parse_from(["ccc", "status", "--latest"]).is_err());
        assert!(Cli::command().render_help().to_string().contains("status"));
    }

    #[test]
    fn budget_parses_its_three_forms() {
        match Cli::try_parse_from(["ccc", "budget", "--json"])
            .unwrap()
            .command
        {
            Command::Budget(a) => assert!(a.json && a.action.is_none()),
            other => panic!("parsed as {other:?}"),
        }
        let set = |args: &[&str]| {
            let argv = ["ccc", "budget", "set", "team"].iter().chain(args);
            match Cli::try_parse_from(argv).map(|c| c.command) {
                Ok(Command::Budget(BudgetArgs {
                    action:
                        Some(BudgetAction::Set {
                            name,
                            spent,
                            remaining,
                            at,
                        }),
                    ..
                })) => Ok((name, spent, remaining, at)),
                Ok(other) => panic!("parsed as {other:?}"),
                Err(e) => Err(e.to_string()),
            }
        };
        assert_eq!(
            set(&["--spent", "-1.5"]).unwrap(),
            ("team".into(), Some(-1.5), None, None)
        );
        let at: Timestamp = "2026-12-09T21:30:00Z".parse().unwrap();
        assert_eq!(
            set(&["--spent", "168.08", "--at", "2026-12-09T21:30:00Z"]).unwrap(),
            ("team".into(), Some(168.08), None, Some(at))
        );
        assert_eq!(
            set(&["--remaining", "-3", "--at", "2026-12-09T16:30:00-05:00"]).unwrap(),
            ("team".into(), None, Some(-3.0), Some(at))
        );
        assert_eq!(
            set(&["--remaining", "386.92"]).unwrap(),
            ("team".into(), None, Some(386.92), None)
        );
        assert!(set(&["--spent", "1", "--remaining", "2"]).is_err());
        assert!(set(&["--at", "2026-12-09T21:30:00Z"]).is_err());
        let err = set(&["--spent", "1", "--at", "2026-12-09T21:30:00"]).unwrap_err();
        assert!(err.contains("with an offset"), "{err}");
        match Cli::try_parse_from(["ccc", "budget", "clear", "team"])
            .unwrap()
            .command
        {
            Command::Budget(BudgetArgs {
                action: Some(BudgetAction::Clear { name }),
                ..
            }) => assert_eq!(name, "team"),
            other => panic!("parsed as {other:?}"),
        }
        assert!(Cli::try_parse_from(["ccc", "budget", "set", "team"]).is_err());
    }

    #[test]
    fn kill_is_public() {
        let parsed = Cli::try_parse_from([
            "ccc",
            "kill",
            "abc",
            "def",
            "--trace",
            "1234",
            "--now",
            "--grace",
            "0.5",
            "--no-wait",
            "--json",
        ])
        .unwrap();
        match parsed.command {
            Command::Kill(args) => {
                assert!(args.now && args.no_wait && args.json);
                assert_eq!(args.targets.len(), 2);
            }
            other => panic!("parsed as {other:?}"),
        }
        assert!(Cli::try_parse_from(["ccc", "kill"]).is_err());
        assert!(Cli::try_parse_from(["ccc", "kill", "abc", "--all"]).is_err());
        assert!(Cli::try_parse_from(["ccc", "kill", "abc", "--grace", "0"]).is_err());
        assert!(Cli::try_parse_from(["ccc", "kill", "abc", "--grace", "-1"]).is_err());
        assert!(Cli::try_parse_from(["ccc", "kill", "abc", "--grace", "NaN"]).is_err());
        assert!(Cli::try_parse_from(["ccc", "kill", "--all", "--trace", "1234"]).is_ok());
        assert!(Cli::command().render_help().to_string().contains("kill"));
    }

    #[test]
    fn hook_is_hidden_but_accepts_codex_payload_as_one_argument() {
        let parsed = Cli::try_parse_from([
            "ccc",
            "hook",
            "codex-notify",
            r#"{"type":"agent-turn-complete"}"#,
        ])
        .unwrap();
        match parsed.command {
            Command::Hook(args) => assert_eq!(
                args.payload.as_deref(),
                Some(r#"{"type":"agent-turn-complete"}"#)
            ),
            other => panic!("parsed as {other:?}"),
        }
        let rendered = Cli::command().render_help().to_string();
        assert!(!rendered.contains("hook"));
    }

    #[test]
    fn goose_tools_parses_each_role_and_stays_hidden() {
        for (word, role) in [
            ("host", goose_tools::Role::Host),
            ("box", goose_tools::Role::Boxed),
            ("box-inner", goose_tools::Role::BoxInner),
        ] {
            let parsed =
                Cli::try_parse_from(["ccc", "goose-tools", "--role", word, "--policy", "7b7d"])
                    .unwrap();
            match parsed.command {
                Command::GooseTools(args) => {
                    assert_eq!(args.role, role);
                    assert_eq!(args.policy, "7b7d");
                    assert_eq!(args.tool_wait_s, None);
                }
                other => panic!("parsed as {other:?}"),
            }
        }
        assert!(Cli::try_parse_from(["ccc", "goose-tools", "--policy", "7b7d"]).is_err());
        assert!(
            Cli::try_parse_from(["ccc", "goose-tools", "--role", "nope", "--policy", "7b7d"])
                .is_err()
        );
        assert!(!Cli::command()
            .render_help()
            .to_string()
            .contains("goose-tools"));
    }

    #[test]
    fn both_resume_forms_advertise_a_session_id_or_log_id_prefix() {
        let mut command = Cli::command();
        for name in ["resume", "launch"] {
            let help = command
                .find_subcommand_mut(name)
                .unwrap()
                .render_help()
                .to_string();
            assert!(help.contains("<ID>"), "{name}: {help}");
            assert!(!help.contains("TRACE-PREFIX"), "{name}: {help}");
            assert!(
                help.contains("a unique prefix of a trace, invocation or session id"),
                "{name}: {help}"
            );
        }
    }

    #[test]
    fn resume_takes_a_profile_alongside_every_other_flag() {
        let cases: [&[&str]; 5] = [
            &["ccc", "resume", "9f22dd1b", "--profile", "team03"],
            &[
                "ccc",
                "resume",
                "9f22dd1b",
                "--profile",
                "team03",
                "--fork",
                "go",
            ],
            &[
                "ccc",
                "resume",
                "9f22dd1b",
                "--json",
                "--profile",
                "team03",
                "go",
            ],
            &[
                "ccc",
                "resume",
                "9f22dd1b",
                "--profile",
                "team03",
                "--prompt-file",
                "p.md",
            ],
            &["ccc", "resume", "20260924", "--profile", "team03", "-"],
        ];
        for argv in cases {
            match Cli::try_parse_from(argv).unwrap().command {
                Command::Resume(a) => {
                    assert_eq!(a.profile.as_deref(), Some("team03"), "{argv:?}");
                    assert_eq!(a.session_id, argv[2], "{argv:?}");
                    assert_eq!(a.fork, argv.contains(&"--fork"), "{argv:?}");
                    assert_eq!(a.json, argv.contains(&"--json"), "{argv:?}");
                    let file = argv.contains(&"--prompt-file").then_some("p.md");
                    assert_eq!(a.prompt_file.as_deref(), file, "{argv:?}");
                }
                other => panic!("parsed as {other:?}"),
            }
        }
        match Cli::try_parse_from(["ccc", "resume", "9f22dd1b", "go"])
            .unwrap()
            .command
        {
            Command::Resume(a) => assert_eq!(a.profile, None),
            other => panic!("parsed as {other:?}"),
        }
        let help = Cli::command()
            .find_subcommand_mut("resume")
            .unwrap()
            .render_help()
            .to_string();
        assert!(help.contains("--profile"), "{help}");
        assert!(help.contains("bypassing usage-driven selection"), "{help}");
    }

    #[test]
    fn an_unknown_hook_kind_is_rejected_at_parse_time() {
        let err = Cli::try_parse_from(["ccc", "hook", "unknown"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown hook kind"), "{err}");
    }

    struct FailingReader;
    impl Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("test read"))
        }
    }

    /// `ccc hook goose-stop` run as Goose runs it: an empty `HOME`,
    /// `CCC_GOOSE_HOST_ENV` set to `host_env`, and `payload` on stdin.
    fn goose_stop_hook(
        empty_home: &Path,
        host_env: &str,
        trace: &str,
        payload: &[u8],
    ) -> std::process::Output {
        let mut child = std::process::Command::new(crate::testutil::ccc_binary())
            .args(["hook", "goose-stop"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", empty_home)
            .env(harness::goose::HOST_ENV_VAR, host_env)
            .env("CCC_TRACE_ID", trace)
            .env("CCC_PARENT_INVOCATION_ID", uuid::Uuid::new_v4().to_string())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(payload).unwrap();
        child.wait_with_output().unwrap()
    }

    #[test]
    fn a_goose_hook_writes_under_the_restored_home() {
        let dir = TempDir::new("hook-goose-home");
        let empty = dir.path().join("empty");
        let real = dir.path().join("real");
        std::fs::create_dir_all(&empty).unwrap();
        // The launching ccc creates the audit directory.
        std::fs::create_dir_all(real.join(".local/state/ccc/audit")).unwrap();
        let trace = uuid::Uuid::new_v4().to_string();
        let carried = crate::goose_policy::hex_encode(
            serde_json::json!({"HOME": real, "HTTPS_PROXY": null})
                .to_string()
                .as_bytes(),
        );
        let out = goose_stop_hook(
            &empty,
            &carried,
            &trace,
            br#"{"session_id":"g1","last_assistant_message":"done"}"#,
        );
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
        let records = audit::read_trace(&real.join(".local/state/ccc/audit"), &trace).unwrap();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 0);
    }

    #[test]
    fn a_goose_hook_with_an_undecodable_host_env_records_nothing_and_allows() {
        let dir = TempDir::new("hook-goose-bad-env");
        let empty = dir.path().join("empty");
        // Where a hook that went on under the unrestored home would record.
        let audit_dir = empty.join(".local/state/ccc/audit");
        std::fs::create_dir_all(&audit_dir).unwrap();
        let trace = uuid::Uuid::new_v4().to_string();
        // Over a pipe buffer: the write fails unless the hook drains it.
        let payload = serde_json::json!({
            "session_id": "g1",
            "last_assistant_message": "x".repeat(256 * 1024),
        })
        .to_string();
        let out = goose_stop_hook(&empty, "not hex", &trace, payload.as_bytes());
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains(harness::goose::HOST_ENV_VAR), "{stderr}");
        assert_eq!(std::fs::read_dir(&audit_dir).unwrap().count(), 0);
        let others: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(others, ["empty"]);
    }

    #[test]
    fn test_missing_hook_dispatch_exit_zero() {
        let dir = TempDir::new("hook-dispatch");
        let trace = uuid::Uuid::new_v4().to_string();
        let inv = uuid::Uuid::new_v4().to_string();
        let env: BTreeMap<String, String> = [
            ("CCC_TRACE_ID".into(), trace.clone()),
            ("CCC_PARENT_INVOCATION_ID".into(), inv),
        ]
        .into_iter()
        .collect();
        let payload = r#"{"type":"agent-turn-complete","thread-id":"thread","turn-id":"turn","last-assistant-message":null}"#;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = payload.as_bytes();
        assert_eq!(
            dispatch_hook(
                audit::HookKind::CodexNotify,
                None,
                &mut input,
                dir.path(),
                &env,
                &mut err,
                &mut out
            ),
            0
        );
        assert!(out.is_empty() && err.is_empty());
        assert_eq!(audit::read_trace(dir.path(), &trace).unwrap().len(), 1);

        let before = audit::read_trace(dir.path(), &trace).unwrap().len();
        out.clear();
        err.clear();
        let mut non_utf8 = &b"\xff"[..];
        assert_eq!(
            dispatch_hook(
                audit::HookKind::ClaudeStop,
                None,
                &mut non_utf8,
                dir.path(),
                &env,
                &mut err,
                &mut out,
            ),
            0
        );
        assert!(out.is_empty());
        assert_eq!(err.iter().filter(|b| **b == b'\n').count(), 1);
        assert_eq!(audit::read_trace(dir.path(), &trace).unwrap().len(), before);

        for (kind, body) in [
            (audit::HookKind::ClaudeStop, Some("{")),
            (audit::HookKind::ClaudeStop, None),
        ] {
            out.clear();
            err.clear();
            let mut input: Box<dyn Read> = if body.is_some() {
                Box::new(&b"\xff"[..])
            } else {
                Box::new(&b"{}"[..])
            };
            assert_eq!(
                dispatch_hook(
                    kind,
                    body.map(str::to_owned),
                    &mut input,
                    dir.path(),
                    &BTreeMap::new(),
                    &mut err,
                    &mut out
                ),
                0
            );
            assert!(out.is_empty());
            assert_eq!(err.iter().filter(|b| **b == b'\n').count(), 1);
        }
        out.clear();
        err.clear();
        let mut bad = FailingReader;
        assert_eq!(
            dispatch_hook(
                audit::HookKind::ClaudeStop,
                None,
                &mut bad,
                dir.path(),
                &env,
                &mut err,
                &mut out
            ),
            0
        );
        assert!(out.is_empty() && String::from_utf8_lossy(&err).starts_with("ccc:"));
    }

    #[test]
    fn an_unknown_harness_is_rejected_at_parse_time() {
        let err = Cli::try_parse_from(["ccc", "which", "explorer", "--harness", "gemini"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("gemini"), "{err}");
        let cli = Cli::try_parse_from(["ccc", "which", "explorer", "--harness", "codex"]).unwrap();
        match cli.command {
            Command::Which(a) => assert_eq!(a.harness, Some(Harness::Codex)),
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn run_takes_its_prompt_from_the_flags_or_the_positional() {
        let cli = Cli::try_parse_from([
            "ccc",
            "run",
            "explorer",
            "--cwd",
            "/srv",
            "--profile",
            "team03",
            "--json",
            "go",
        ])
        .unwrap();
        match cli.command {
            Command::Run(a) => {
                assert_eq!(a.cwd.as_deref(), Some("/srv"));
                assert_eq!(a.profile.as_deref(), Some("team03"));
                assert!(a.json);
                assert_eq!(a.prompt.as_deref(), Some("go"));
            }
            other => panic!("parsed as {other:?}"),
        }
        let cli = Cli::try_parse_from(["ccc", "resume", "9f22dd1b", "--prompt-file", "-"]).unwrap();
        match cli.command {
            Command::Resume(a) => {
                assert_eq!(a.session_id, "9f22dd1b");
                assert_eq!(a.prompt_file.as_deref(), Some("-"));
                assert!(!a.fork);
            }
            other => panic!("parsed as {other:?}"),
        }
        let cli = Cli::try_parse_from(["ccc", "resume", "9f22dd1b", "--fork", "go"]).unwrap();
        match cli.command {
            Command::Resume(a) => {
                assert_eq!(a.session_id, "9f22dd1b");
                assert!(a.fork);
                assert_eq!(a.prompt.as_deref(), Some("go"));
            }
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn a_bare_dash_parses_as_the_positional_prompt() {
        let cli = Cli::try_parse_from(["ccc", "run", "explorer", "--cwd", "/srv", "-"]).unwrap();
        match cli.command {
            Command::Run(a) => {
                assert_eq!(a.prompt.as_deref(), Some("-"));
                assert_eq!(a.prompt_file, None);
            }
            other => panic!("parsed as {other:?}"),
        }
        let cli = Cli::try_parse_from(["ccc", "resume", "9f22dd1b", "-"]).unwrap();
        match cli.command {
            Command::Resume(a) => {
                assert_eq!(a.prompt.as_deref(), Some("-"));
                assert_eq!(a.prompt_file, None);
            }
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn launch_takes_the_same_account_and_harness_overrides_as_run() {
        let cli = Cli::try_parse_from([
            "ccc",
            "launch",
            "orchestrator",
            "--cwd",
            "/srv",
            "--profile",
            "team01",
            "--harness",
            "codex",
        ])
        .unwrap();
        match cli.command {
            Command::Launch(a) => {
                assert_eq!(a.cwd.as_deref(), Some("/srv"));
                assert_eq!(a.profile.as_deref(), Some("team01"));
                assert_eq!(a.harness, Some(Harness::Codex));
                assert!(a.passthrough.is_empty());
                assert!(a.resume.is_none());
                assert!(!a.fork);
            }
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn force_unbudgeted_needs_a_profile_and_reaches_every_launch_form() {
        for argv in [
            vec!["ccc", "launch", "--force-unbudgeted"],
            vec!["ccc", "launch", "explorer", "--force-unbudgeted"],
            vec!["ccc", "launch", "--resume", "ID", "--force-unbudgeted"],
        ] {
            let err = Cli::try_parse_from(&argv).unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{argv:?}"
            );
        }
        let forced = |argv: &[&str], want: exec::LaunchTarget| {
            let Command::Launch(a) = Cli::try_parse_from(argv).unwrap().command else {
                panic!("{argv:?} is not a launch");
            };
            assert!(a.force_unbudgeted, "{argv:?}");
            assert_eq!(a.profile.as_deref(), Some("team"), "{argv:?}");
            assert_eq!(launch_target(&a), want, "{argv:?}");
        };
        forced(
            &["ccc", "launch", "--profile", "team", "--force-unbudgeted"],
            exec::LaunchTarget::Roleless {
                cwd: None,
                model: None,
                effort: None,
            },
        );
        forced(
            &[
                "ccc",
                "launch",
                "explorer",
                "--profile",
                "team",
                "--force-unbudgeted",
            ],
            exec::LaunchTarget::Fresh {
                agent: "explorer",
                cwd: None,
                cli_harness: None,
                allow_read: &[],
                allow_write: &[],
                allow_exec: &[],
            },
        );
        for fork in [false, true] {
            let mut argv = vec![
                "ccc",
                "launch",
                "--resume",
                "ID",
                "--profile",
                "team",
                "--force-unbudgeted",
            ];
            if fork {
                argv.push("--fork");
            }
            forced(&argv, exec::LaunchTarget::Resume { id: "ID", fork });
        }
        let Command::Launch(a) = Cli::try_parse_from(["ccc", "launch", "--profile", "team"])
            .unwrap()
            .command
        else {
            panic!("not a launch");
        };
        assert!(!a.force_unbudgeted);
    }

    #[test]
    fn log_selector_and_presentation_matrix_is_enforced_by_clap() {
        for argv in [
            ["ccc", "log"].as_slice(),
            ["ccc", "log", "--verbose"].as_slice(),
            ["ccc", "log", "abc"].as_slice(),
            ["ccc", "log", "--latest"].as_slice(),
            ["ccc", "log", "abc", "--flat"].as_slice(),
            ["ccc", "log", "--latest", "--json"].as_slice(),
        ] {
            assert!(Cli::try_parse_from(argv).is_ok(), "accepted form: {argv:?}");
        }
        for argv in [
            ["ccc", "log", "abc", "--latest"].as_slice(),
            ["ccc", "log", "--flat"].as_slice(),
            ["ccc", "log", "--json"].as_slice(),
            ["ccc", "log", "abc", "--json", "--flat"].as_slice(),
            ["ccc", "log", "abc", "--json", "--verbose"].as_slice(),
        ] {
            assert!(
                Cli::try_parse_from(argv).is_err(),
                "rejected form: {argv:?}"
            );
        }
    }

    /// Both files read from the paths `env` names.
    fn sources_in(env: &std::collections::BTreeMap<String, String>) -> config::ConfigSources {
        let paths = config::ConfigPaths::in_env(env);
        config::ConfigSources {
            site: config::ConfigSource {
                path: paths.site,
                read: true,
            },
            agents: config::ConfigSource {
                path: paths.agents,
                read: true,
            },
        }
    }

    fn test_sources() -> config::ConfigSources {
        sources_in(&std::collections::BTreeMap::from([
            ("CCC_CONFIG".to_string(), "/site.toml".to_string()),
            ("CCC_AGENTS_CONFIG".to_string(), "/agents.toml".to_string()),
        ]))
    }

    #[test]
    fn which_renders_both_ways() {
        let text = which_output(
            &resolved(),
            None,
            &[],
            "explorer.md",
            &test_sources(),
            cache_ttls(&resolved(), None, true),
            false,
        )
        .unwrap();
        assert_eq!(
            text,
            "agent=explorer harness=claude model=claude-opus-5[1M] effort=low sandbox=read-only prompt=explorer.md profile=- cache_ttl=- subagent_cache_ttl=1h\nambient login ([claude] profiles is empty)"
        );

        let v: serde_json::Value = serde_json::from_str(
            &which_output(
                &resolved(),
                None,
                &[],
                "explorer.md",
                &test_sources(),
                cache_ttls(&resolved(), None, true),
                true,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(v["agent"], "explorer");
        assert_eq!(v["harness"], "claude");
        assert_eq!(v["model"], "claude-opus-5[1M]");
        assert_eq!(v["effort"], "low");
        assert_eq!(v["prompt"], "explorer.md");
        assert_eq!(v["sandbox"], "read-only");
        assert_eq!(v["cache_ttl"], serde_json::Value::Null);
        assert_eq!(v["subagent_cache_ttl"], "1h");
        let mut five = resolved();
        five.cache_ttl = Some(CacheTtl::FiveMinutes);
        let text = which_output(
            &five,
            None,
            &[],
            "explorer.md",
            &test_sources(),
            cache_ttls(&five, None, false),
            false,
        )
        .unwrap();
        assert!(
            text.lines()
                .next()
                .unwrap()
                .ends_with(" profile=- cache_ttl=5m subagent_cache_ttl=-"),
            "{text}"
        );
        let v: serde_json::Value = serde_json::from_str(
            &which_output(
                &five,
                None,
                &[],
                "explorer.md",
                &test_sources(),
                cache_ttls(&five, None, false),
                true,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(v["cache_ttl"], "5m");
        assert!(v["subagent_cache_ttl"].is_null());
        assert_eq!(v["tools"], serde_json::json!(["Read", "Grep"]));
        assert!(v["profile"].is_null());
        assert_eq!(v["candidates"], serde_json::json!([]));
        assert_eq!(v["config"], "/site.toml");
        assert_eq!(v["agents_config"], "/agents.toml");

        let mut r = resolved();
        r.effort = None;
        r.tools = None;
        assert!(which_output(
            &r,
            None,
            &[],
            "explorer.md",
            &test_sources(),
            cache_ttls(&r, None, true),
            false
        )
        .unwrap()
        .contains("effort=-"));
        let v: serde_json::Value = serde_json::from_str(
            &which_output(
                &r,
                None,
                &[],
                "explorer.md",
                &test_sources(),
                cache_ttls(&r, None, true),
                true,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(v["effort"].is_null());
        assert!(v["tools"].is_null());
        assert!(v["disallowed_tools"].is_null());
        assert!(v["allowed_mcp_servers"].is_null());

        r.disallowed_tools = Some(vec!["Agent".into(), "mcp__forgejo".into()]);
        r.allowed_mcp_servers = Some(vec![]);
        let v: serde_json::Value = serde_json::from_str(
            &which_output(
                &r,
                None,
                &[],
                "explorer.md",
                &test_sources(),
                cache_ttls(&r, None, true),
                true,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            v["disallowed_tools"],
            serde_json::json!(["Agent", "mcp__forgejo"])
        );
        assert_eq!(v["allowed_mcp_servers"], serde_json::json!([]));
        r.allowed_mcp_servers = Some(vec!["forgejo".into()]);
        let v: serde_json::Value = serde_json::from_str(
            &which_output(
                &r,
                None,
                &[],
                "explorer.md",
                &test_sources(),
                cache_ttls(&r, None, true),
                true,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(v["allowed_mcp_servers"], serde_json::json!(["forgejo"]));
    }

    #[test]
    fn which_shows_the_cache_ttls_of_the_account_it_picked() {
        let mut five = resolved();
        five.cache_ttl = Some(CacheTtl::FiveMinutes);
        let login = crate::harness::claude::Account::from_config(
            &crate::config::ClaudeConfig::default(),
            "team03",
            &std::collections::BTreeMap::new(),
        );
        let key_cfg: crate::config::ClaudeConfig = toml::from_str(
            "[api_keys.team]\nkey_file = \"/k/team.key\"\nbudget_usd = 10.0\nmodels = [\"*\"]\n",
        )
        .unwrap();
        let key = crate::harness::claude::Account::for_key(
            &key_cfg,
            "team",
            &std::collections::BTreeMap::new(),
        )
        .unwrap();
        let pick = |account: crate::harness::claude::Account| Choice {
            account,
            scored: Vec::new(),
            degraded: None,
            warnings: Vec::new(),
            keys: select::KeyDecision::Paced,
            paced: select::PacedDecision::Looked {
                took: None,
                passed: Vec::new(),
            },
            key_notes: Vec::new(),
            stage: None,
            holds: None,
        };
        let login = pick(login);
        let key = pick(key);
        for (choice, force, main, subagent) in [
            (None, true, None, Some("1h")),
            (Some(&login), true, None, Some("1h")),
            (Some(&key), true, Some("5m"), None),
            (None, false, Some("5m"), None),
            (Some(&login), false, Some("5m"), None),
        ] {
            let label = format!("{:?} force={force}", choice.map(|c| &c.account.profile));
            let text = which_output(
                &five,
                choice,
                &[],
                "explorer.md",
                &test_sources(),
                cache_ttls(&five, choice.map(|c| &c.account), force),
                false,
            )
            .unwrap();
            let tail = format!(
                " cache_ttl={} subagent_cache_ttl={}",
                main.unwrap_or("-"),
                subagent.unwrap_or("-")
            );
            assert!(
                text.lines().next().unwrap().ends_with(&tail),
                "{label}: {text}"
            );
            let v: serde_json::Value = serde_json::from_str(
                &which_output(
                    &five,
                    choice,
                    &[],
                    "explorer.md",
                    &test_sources(),
                    cache_ttls(&five, choice.map(|c| &c.account), force),
                    true,
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(v["cache_ttl"], serde_json::json!(main), "{label}");
            assert_eq!(
                v["subagent_cache_ttl"],
                serde_json::json!(subagent),
                "{label}"
            );
        }
    }

    #[test]
    fn which_takes_its_cache_ttls_from_the_configured_knob_and_its_pick() {
        let fx = which_fixture("which-ttl-wiring", &["team03"]);
        let dir = fx._dir.path();
        std::fs::write(
            dir.join("agents/explorer.md"),
            "---\nname: explorer\ndescription: Investigates\nharness: claude\nmodel: claude-haiku-4-5\ncache_ttl: 5m\n---\nbody\n",
        )
        .unwrap();
        let key = fx._dir.write_file("tokens/team.key", "sk-ant-api\n", 0o600);
        let mut on = fx.cfg.clone();
        on.claude.api_keys.insert(
            "team".into(),
            config::ApiKeyConfig::new(&key.display().to_string(), 420.0, &["*"]),
        );
        let mut off = on.clone();
        off.claude.force_1h_cache_on_subscription = false;
        let now = Timestamp::now();
        let resets = now
            .checked_add(jiff::SignedDuration::from_hours(100))
            .unwrap();
        let usage = || general_report(now, &[("team03", 40.0, resets)]);
        // team03 flagged exhausted: no profile can take the work, so the key does.
        let mut flag = claude_usage_mqtt_core::Exhausted::new(now, None, None);
        flag.until = Some(resets);
        let key_pick = || budget::Accounts {
            keys: [(
                "team".to_string(),
                budget::BudgetView {
                    month: "2026-12".into(),
                    spent_usd: 0.0,
                    local_usd: 0.0,
                    budget_usd: 420.0,
                    reserve_usd: 0.0,
                    turns: 0,
                    unmeasured_turns: 0,
                    exhausted: None,
                    remote: false,
                    broker_unreadable: false,
                    month_end: resets,
                    pace_end: resets,
                    pace_usd: 400.0,
                    corrections: Vec::new(),
                    ledger_error: None,
                    ignored: Vec::new(),
                },
            )]
            .into(),
            flags: [(
                "team03".to_string(),
                [(crate::limits::FIVE_HOUR.to_string(), flag.clone())].into(),
            )]
            .into(),
        };

        for (label, cfg, accounts, profile, main, subagent) in [
            (
                "login, on",
                &on,
                &no_accounts as &dyn Fn() -> _,
                "team03",
                "-",
                "1h",
            ),
            ("login, off", &off, &no_accounts, "team03", "5m", "-"),
            ("key, on", &on, &key_pick, "team", "5m", "-"),
        ] {
            let text = fx.run_read(cfg, now, &usage, accounts, false);
            let first = text.lines().next().unwrap();
            assert!(
                first.ends_with(&format!(
                    " profile={profile} cache_ttl={main} subagent_cache_ttl={subagent}"
                )),
                "{label}: {text}"
            );
            let v: serde_json::Value =
                serde_json::from_str(&fx.run_read(cfg, now, &usage, accounts, true)).unwrap();
            let json = |s: &str| (s != "-").then(|| s.to_string());
            assert_eq!(v["cache_ttl"], serde_json::json!(json(main)), "{label}");
            assert_eq!(
                v["subagent_cache_ttl"],
                serde_json::json!(json(subagent)),
                "{label}"
            );
        }
    }

    #[test]
    fn which_shows_the_goose_policy_both_ways() {
        use std::collections::BTreeSet;
        let mut r = resolved();
        r.harness = Harness::Goose;
        r.effort = None;
        r.tools = None;
        r.goose = Some(goose_policy::GoosePolicy {
            tools: BTreeSet::from([goose_policy::GooseTool::Read, goose_policy::GooseTool::Ccc]),
            agents: vec!["explorer".into(), "reviewer".into()],
            read_roots: vec!["/w".into(), "/r".into()],
            write_roots: vec![],
            exec_roots: vec!["/e".into()],
        });
        let text = which_output(
            &r,
            None,
            &[],
            "explorer.md",
            &test_sources(),
            cache_ttls(&r, None, true),
            false,
        )
        .unwrap();
        assert_eq!(
            text.lines().nth(1),
            Some("goose_tools=read,ccc goose_agents=explorer,reviewer read_roots=/w,/r write_roots=- exec_roots=/e")
        );
        let v: serde_json::Value = serde_json::from_str(
            &which_output(
                &r,
                None,
                &[],
                "explorer.md",
                &test_sources(),
                cache_ttls(&r, None, true),
                true,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            v["goose_policy"]["agents"],
            serde_json::json!(["explorer", "reviewer"])
        );
        assert_eq!(v["goose_policy"]["exec_roots"], serde_json::json!(["/e"]));
        assert_eq!(
            v["goose_policy"]["tools"],
            serde_json::json!(["read", "ccc"])
        );
        assert!(serde_json::from_str::<serde_json::Value>(
            &which_output(
                &resolved(),
                None,
                &[],
                "explorer.md",
                &test_sources(),
                cache_ttls(&resolved(), None, true),
                true
            )
            .unwrap()
        )
        .unwrap()["goose_policy"]
            .is_null());
    }

    #[test]
    fn which_computes_the_goose_policy_or_notes_its_refusal() {
        use crate::usage::{UsageReport, UsageSource};
        let dir = TempDir::new("which-goose");
        std::fs::create_dir_all(dir.path().join("agents")).unwrap();
        std::fs::write(
            dir.path().join("agents/greader.md"),
            "---\nname: greader\ndescription: Reads\nharness: goose\ngoose_model: qwen3\ngoose_tools: read\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("agents/gwriter.md"),
            "---\nname: gwriter\ndescription: Writes\nharness: goose\ngoose_model: qwen3\ngoose_tools: write\n---\nbody\n",
        )
        .unwrap();
        let cfg = Config {
            agents_dir: Some(dir.path().join("agents").display().to_string()),
            ..Config::default()
        };
        // A relative PATH entry refuses every write-capable run, whatever the cwd.
        let env: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::from([
            (
                "XDG_CONFIG_HOME".to_string(),
                dir.path().join("xdg").display().to_string(),
            ),
            ("PATH".to_string(), "relative/bin:/usr/bin".to_string()),
        ]);
        let mut sources = sources_in(&env);
        sources.site.read = false;
        let usage = || {
            UsageSource::Report(UsageReport {
                profiles: vec![],
                daemon_status: None,
            })
        };
        let ctx = WhichCtx {
            cfg: &cfg,
            sources: &sources,
            env: &env,
            now: Timestamp::now(),
            usage: &usage,
            accounts: &no_accounts,
        };
        let given = std::env::current_dir().unwrap();
        let cwd = std::fs::canonicalize(&given).unwrap();

        let (mut out, mut err) = (Vec::new(), Vec::new());
        which_with(&ctx, "greader", None, false, &mut out, &mut err).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text.lines().nth(1),
            Some(
                format!(
                    "goose_tools=read goose_agents=- read_roots={} write_roots=- exec_roots=-",
                    cwd.display()
                )
                .as_str()
            ),
            "{text}"
        );

        let (mut out, mut err) = (Vec::new(), Vec::new());
        which_with(&ctx, "gwriter", None, false, &mut out, &mut err).unwrap();
        let text = String::from_utf8(out).unwrap();
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.contains(&format!(
                "note: a run in {} with no --allow-* flags would be refused",
                given.display()
            )),
            "{err}"
        );
        assert!(!text.contains("goose_tools="), "{text}");
    }

    #[test]
    fn run_takes_the_goose_flags_and_resume_refuses_them() {
        let cli = Cli::try_parse_from([
            "ccc",
            "run",
            "g",
            "--allow-read",
            "/r",
            "--allow-read",
            "/r2",
            "--allow-write",
            "/w",
            "--allow-exec",
            "/e",
            "--goose-nested",
            "p",
        ])
        .unwrap();
        match cli.command {
            Command::Run(a) => {
                assert_eq!(
                    a.allow_read,
                    vec![PathBuf::from("/r"), PathBuf::from("/r2")]
                );
                assert_eq!(a.allow_write, vec![PathBuf::from("/w")]);
                assert_eq!(a.allow_exec, vec![PathBuf::from("/e")]);
                assert!(a.goose_nested);
            }
            other => panic!("{other:?}"),
        }
        for flag in ["--allow-read", "--allow-write", "--allow-exec"] {
            let err = Cli::try_parse_from(["ccc", "resume", "s", flag, "/d"]).unwrap_err();
            assert_eq!(err.exit_code(), EXIT_USAGE, "{flag}");
        }
        assert!(Cli::try_parse_from(["ccc", "resume", "s", "--goose-nested"]).is_err());
        let help = Cli::try_parse_from(["ccc", "run", "--help"])
            .unwrap_err()
            .to_string();
        assert!(help.contains("--allow-exec"), "{help}");
        assert!(!help.contains("--goose-nested"), "{help}");
    }

    #[test]
    fn which_scores_an_account_for_claude_and_none_for_codex() {
        use crate::testutil::TempDir;
        use crate::usage::{ProfileUsage, UsageReport, UsageSource, UsageWindow};
        use claude_usage_mqtt_core::{AuthState, FIVE_HOUR};

        let dir = TempDir::new("which");
        std::fs::create_dir_all(dir.path().join("agents")).unwrap();
        std::fs::create_dir_all(dir.path().join("tokens")).unwrap();
        std::fs::write(
            dir.path().join("agents/explorer.md"),
            "---\nname: explorer\ndescription: Investigates\nmodel: claude-haiku-4-5\ncodex_model: gpt-5.6-luna\n---\nbody\n",
        )
        .unwrap();
        let token = dir.path().join("tokens/team03.token");
        std::fs::write(&token, "sk-ant-oat-x\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let mut cfg = Config {
            agents_dir: Some(dir.path().join("agents").display().to_string()),
            ..Config::default()
        };
        cfg.claude.auth = config::ClaudeAuth::Token;
        cfg.claude.token_dir = dir.path().join("tokens").display().to_string();
        cfg.claude.profiles = vec!["team03".into()];
        let xdg = dir.path().join("xdg");
        let env: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::from([(
            "XDG_CONFIG_HOME".to_string(),
            xdg.display().to_string(),
        )]);
        let mut sources = sources_in(&env);
        sources.site.read = false;
        let now = Timestamp::now();

        let usage = || {
            UsageSource::Report(UsageReport {
                profiles: vec![ProfileUsage {
                    profile: "team03".into(),
                    auth: AuthState::Ok,
                    stale_reason: None,
                    updated_at: Timestamp::now(),
                    windows: vec![UsageWindow {
                        key: FIVE_HOUR.to_string(),
                        utilization: 10.0,
                        resets_at: None,
                    }],
                }],
                daemon_status: Some("online".into()),
            })
        };
        let ctx = WhichCtx {
            cfg: &cfg,
            sources: &sources,
            env: &env,
            now,
            usage: &usage,
            accounts: &no_accounts,
        };
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        assert_eq!(
            which_with(&ctx, "explorer", None, false, &mut out, &mut err).unwrap(),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("agent=explorer "), "{text}");
        assert_eq!(
            String::from_utf8(err).unwrap(),
            format!(
                "config: {} (default) (missing, defaults)\nagents config: {} (default)\n",
                xdg.join("ccc/config.toml").display(),
                xdg.join("ccc/agents.toml").display()
            )
        );
        assert!(text.contains("harness=claude"), "{text}");
        assert!(text.contains("profile=team03"), "{text}");
        assert!(text.contains("util5"), "{text}");

        // A flag from the account read shows as the profile's reason, and as
        // its `out` in JSON.
        let mut flag = claude_usage_mqtt_core::Exhausted::new(
            "2026-11-11T13:46:07Z".parse().unwrap(),
            None,
            None,
        );
        flag.until = Some("2026-11-11T18:00:00Z".parse().unwrap());
        let flagged = || budget::Accounts {
            keys: Default::default(),
            flags: [(
                "team03".to_string(),
                [(crate::limits::FIVE_HOUR.to_string(), flag.clone())].into(),
            )]
            .into(),
        };
        let flagged_ctx = WhichCtx {
            accounts: &flagged,
            ..ctx
        };
        let reason =
            "five_hour exhausted until 2026-11-11T18:00:00Z (flagged 2026-11-11T13:46:07Z)";
        let mut out: Vec<u8> = Vec::new();
        which_with(
            &flagged_ctx,
            "explorer",
            None,
            false,
            &mut out,
            &mut std::io::sink(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(reason), "{text}");
        let mut out: Vec<u8> = Vec::new();
        which_with(
            &flagged_ctx,
            "explorer",
            None,
            true,
            &mut out,
            &mut std::io::sink(),
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["candidates"][0]["out"], "five-hour-exhausted");
        assert_eq!(json["candidates"][0]["reason"], reason);

        // A Codex resolution has no account to pick, so it never reads usage.
        let boom = || panic!("codex resolution must not read usage");
        let ctx = WhichCtx {
            cfg: &cfg,
            sources: &sources,
            env: &env,
            now,
            usage: &boom,
            accounts: &no_accounts,
        };
        let mut out: Vec<u8> = Vec::new();
        which_with(
            &ctx,
            "explorer",
            Some(Harness::Codex),
            false,
            &mut out,
            &mut std::io::sink(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("harness=codex"), "{text}");
        assert!(text.contains("profile=-"), "{text}");

        std::fs::write(
            dir.path().join("agents/explorer.codex.md"),
            "codex overlay\n",
        )
        .unwrap();
        let mut out = Vec::new();
        which_with(
            &ctx,
            "explorer",
            Some(Harness::Codex),
            false,
            &mut out,
            &mut std::io::sink(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("prompt=explorer.codex.md"), "{text}");
        let mut out = Vec::new();
        which_with(
            &ctx,
            "explorer",
            Some(Harness::Codex),
            true,
            &mut out,
            &mut std::io::sink(),
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["prompt"], "explorer.codex.md");
        assert_eq!(
            json["config"],
            xdg.join("ccc/config.toml").display().to_string()
        );
        assert_eq!(
            json["agents_config"],
            xdg.join("ccc/agents.toml").display().to_string()
        );

        std::fs::write(
            dir.path().join("agents/explorer.md"),
            "---\nname: explorer\ndescription: Investigates\nharness: claude\nmodel: claude-haiku-4-5\n---\nbody\n",
        )
        .unwrap();
        let mut env = std::collections::BTreeMap::new();
        env.insert("CCC_CONFIG".into(), "/site.toml".into());
        env.insert("CCC_AGENTS_CONFIG".into(), "/agents.toml".into());
        env.insert("CCC_HARNESS_ALL".into(), "codex".into());
        let skipped_sources = sources_in(&env);
        {
            let skipped_ctx = WhichCtx {
                cfg: &cfg,
                sources: &skipped_sources,
                env: &env,
                now,
                usage: &usage,
                accounts: &no_accounts,
            };
            let mut out = Vec::new();
            let mut err = Vec::new();
            which_with(&skipped_ctx, "explorer", None, true, &mut out, &mut err).unwrap();
            assert_eq!(
                String::from_utf8(err).unwrap(),
                "config: /site.toml (CCC_CONFIG)\n\
                 agents config: /agents.toml (CCC_AGENTS_CONFIG)\n\
                 note: CCC_HARNESS_ALL selected codex for agent \"explorer\", \
                 but allowed harnesses are: claude; skipped\n"
            );
            let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(json["config"], "/site.toml");
            assert_eq!(json["agents_config"], "/agents.toml");
            assert_eq!(json["prompt"], "explorer.md");
            assert!(!String::from_utf8(out).unwrap().contains("skipped"));
        }

        env.insert("CCC_HARNESS_EXPLORER".into(), "codex".into());
        let skipped_ctx = WhichCtx {
            cfg: &cfg,
            sources: &skipped_sources,
            env: &env,
            now,
            usage: &usage,
            accounts: &no_accounts,
        };
        let err = which_with(
            &skipped_ctx,
            "explorer",
            None,
            true,
            &mut Vec::new(),
            &mut std::io::sink(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("explorer") && err.contains("codex"), "{err}");
        assert!(err.contains("CCC_HARNESS_EXPLORER"), "{err}");
    }

    /// A `ccc which` setup: an `explorer` agent on `claude-haiku-4-5`, a token
    /// for each of `profiles` under token auth, an API key `team` with no key
    /// file (listed, never taken), and `XDG_CONFIG_HOME` in the temp dir.
    struct WhichFixture {
        _dir: TempDir,
        cfg: Config,
        env: BTreeMap<String, String>,
        sources: config::ConfigSources,
    }

    fn which_fixture(tag: &str, profiles: &[&str]) -> WhichFixture {
        let dir = TempDir::new(tag);
        std::fs::create_dir_all(dir.path().join("agents")).unwrap();
        std::fs::create_dir_all(dir.path().join("tokens")).unwrap();
        std::fs::write(
            dir.path().join("agents/explorer.md"),
            "---\nname: explorer\ndescription: Investigates\nharness: claude\nmodel: claude-haiku-4-5\n---\nbody\n",
        )
        .unwrap();
        for name in profiles {
            let token = dir.path().join(format!("tokens/{name}.token"));
            std::fs::write(&token, "sk-ant-oat-x\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
        }
        let mut cfg = Config {
            agents_dir: Some(dir.path().join("agents").display().to_string()),
            ..Config::default()
        };
        cfg.claude.auth = config::ClaudeAuth::Token;
        cfg.claude.token_dir = dir.path().join("tokens").display().to_string();
        cfg.claude.profiles = profiles.iter().map(|p| p.to_string()).collect();
        cfg.claude.api_keys.insert(
            "team".into(),
            config::ApiKeyConfig::new("/nonexistent/team.key", 100.0, &["*"]),
        );
        let env = BTreeMap::from([(
            "XDG_CONFIG_HOME".to_string(),
            dir.path().join("xdg").display().to_string(),
        )]);
        let sources = sources_in(&env);
        WhichFixture {
            _dir: dir,
            cfg,
            env,
            sources,
        }
    }

    impl WhichFixture {
        /// `ccc which explorer` (text, or `--json`) under `cfg`.
        fn run(
            &self,
            cfg: &Config,
            now: Timestamp,
            usage: &dyn Fn() -> usage::UsageSource,
            as_json: bool,
        ) -> String {
            self.run_read(cfg, now, usage, &no_accounts, as_json)
        }

        /// [`WhichFixture::run`] with `accounts` as the account read.
        fn run_read(
            &self,
            cfg: &Config,
            now: Timestamp,
            usage: &dyn Fn() -> usage::UsageSource,
            accounts: &dyn Fn() -> budget::Accounts,
            as_json: bool,
        ) -> String {
            let ctx = WhichCtx {
                cfg,
                sources: &self.sources,
                env: &self.env,
                now,
                usage,
                accounts,
            };
            let mut out = Vec::new();
            which_with(
                &ctx,
                "explorer",
                None,
                as_json,
                &mut out,
                &mut std::io::sink(),
            )
            .unwrap();
            String::from_utf8(out).unwrap()
        }
    }

    /// A fresh, online report: per `(profile, util_g, resets_at)` row, a
    /// 5-hour window at 10 % and a `seven_day` window at `util_g`.
    fn general_report(now: Timestamp, rows: &[(&str, f64, Timestamp)]) -> usage::UsageSource {
        use claude_usage_mqtt_core::{AuthState, FIVE_HOUR};
        use usage::{ProfileUsage, UsageReport, UsageWindow};
        usage::UsageSource::Report(UsageReport {
            profiles: rows
                .iter()
                .map(|&(name, util_g, resets)| ProfileUsage {
                    profile: name.into(),
                    auth: AuthState::Ok,
                    stale_reason: None,
                    updated_at: now,
                    windows: vec![
                        UsageWindow {
                            key: FIVE_HOUR.to_string(),
                            utilization: 10.0,
                            resets_at: None,
                        },
                        UsageWindow {
                            key: "seven_day".to_string(),
                            utilization: util_g,
                            resets_at: Some(resets),
                        },
                    ],
                })
                .collect(),
            daemon_status: Some("online".into()),
        })
    }

    #[test]
    fn which_picks_and_lists_keys_with_the_configured_tuning() {
        use crate::tuning::{AccountLayer, Priority, Tuning, TuningLayer};

        let fx = which_fixture("which-tuning", &["team03", "team04"]);
        let mut cfg = fx.cfg.clone();
        let now = Timestamp::now();
        let resets = now
            .checked_add(jiff::SignedDuration::from_hours(100))
            .unwrap();
        // team03 has more weekly headroom, so it wins unweighted.
        let usage = || general_report(now, &[("team03", 40.0, resets), ("team04", 50.0, resets)]);
        let run = |cfg: &Config| fx.run(cfg, now, &usage, false);

        let text = run(&cfg);
        assert!(text.contains("profile=team03"), "{text}");
        assert!(!text.contains("weight"), "{text}");

        let weighted = |w: f64| AccountLayer {
            priority: Priority {
                weight: Some(w),
                weekly_reset: None,
            },
            ..AccountLayer::default()
        };
        cfg.tuning = Tuning::default().overlay(&TuningLayer {
            accounts: BTreeMap::from([
                ("team04".to_string(), weighted(2.0)),
                ("team".to_string(), weighted(3.0)),
            ]),
            ..TuningLayer::default()
        });
        let text = run(&cfg);
        assert!(text.contains("profile=team04"), "{text}");
        assert!(text.contains("weight 2"), "{text}");
        assert!(text.contains("api-key team weight 3: "), "{text}");
    }

    #[test]
    fn which_says_what_the_interactive_reserve_holds() {
        use crate::tuning::{AccountLayer, Priority, Tuning, TuningLayer, WeeklyReset};

        let fx = which_fixture("which-interactive-reserve", &["a", "h"]);
        let base = fx.cfg.clone();
        let listing = |list: &[&str]| {
            let mut cfg = base.clone();
            cfg.claude.selection.interactive_reserve_profiles =
                list.iter().map(|s| s.to_string()).collect();
            cfg
        };
        let now = Timestamp::now();
        let in_h = |h: i64| {
            now.checked_add(jiff::SignedDuration::from_hours(h))
                .unwrap()
        };
        let run = |cfg: &Config, rows: [(&str, f64, i64); 2], as_json: bool| {
            let rows = rows.map(|(name, util_g, reset_h)| (name, util_g, in_h(reset_h)));
            fx.run(cfg, now, &|| general_report(now, &rows), as_json)
        };
        let json = |cfg: &Config, rows| -> serde_json::Value {
            serde_json::from_str(&run(cfg, rows, true)).unwrap()
        };
        let header =
            "profile     util5 util_g util_f hours_g  gate5 tier    score usable  reason/note";
        let roomy = [("a", 40.0, 100), ("h", 40.0, 150)];

        // Off: no line, an empty array.
        let text = run(&base, roomy, false);
        assert!(!text.contains("interactive reserve"), "{text}");
        assert!(text.contains(header), "{text}");
        assert_eq!(
            json(&base, roomy)["interactive_reserve"],
            serde_json::json!([])
        );

        // One holder: the line sits between the table and the key lines.
        let one = listing(&["a", "h"]);
        let text = run(&one, roomy, false);
        let line = format!(
            "interactive reserve: h holds 15.0 % of general (real general reset {})",
            in_h(150)
        );
        let lines: Vec<&str> = text.lines().collect();
        let at = lines.iter().position(|l| *l == line).expect(&text);
        assert!(lines[at - 1].starts_with("h "), "{text}");
        assert!(lines[at + 1].starts_with("api-key team"), "{text}");
        assert!(text.contains(header), "{text}");
        let v = json(&one, roomy);
        assert_eq!(
            v["interactive_reserve"],
            serde_json::json!([{"profile": "h", "held_pct": 15.0, "real_resets_g": in_h(150).to_string()}])
        );

        // Two holders, in fill order.
        let short = [("a", 40.0, 100), ("h", 95.0, 150)];
        let text = run(&one, short, false);
        assert!(
            text.contains(&format!(
                "interactive reserve: h holds 5.0 % of general (real general reset {}); \
                 a holds 10.0 % of general (real general reset {})",
                in_h(150),
                in_h(100)
            )),
            "{text}"
        );
        let holds = &json(&one, short)["interactive_reserve"];
        assert_eq!(holds[0]["profile"], "h");
        assert_eq!(holds[1]["profile"], "a");
        assert_eq!(holds[1]["held_pct"], 10.0);

        let only_h = listing(&["h"]);
        let nothing = "interactive reserve: nothing held";
        // A holder read at 100 % holds the 0.1 points it counts as left.
        let text = run(&only_h, [("a", 40.0, 100), ("h", 100.0, 150)], false);
        let line = format!(
            "interactive reserve: h holds 0.1 % of general (real general reset {})",
            in_h(150)
        );
        assert!(text.lines().any(|l| l == line), "{text}");

        let down = || usage::UsageSource::Unavailable("broker unreachable".into());
        let text = fx.run(&only_h, now, &down, false);
        assert!(text.lines().any(|l| l == nothing), "{text}");
        let h_row = text.lines().find(|l| l.starts_with("h ")).expect(&text);
        assert!(h_row.contains("usage data unavailable:"), "{text}");
        let v: serde_json::Value =
            serde_json::from_str(&fx.run(&only_h, now, &down, true)).unwrap();
        assert_eq!(v["interactive_reserve"], serde_json::json!([]));

        // The stage that won, when nothing but the reserve can take the turn:
        // `a` is flagged exhausted.
        let mut flag = claude_usage_mqtt_core::Exhausted::new(now, None, None);
        flag.until = Some(in_h(24));
        let a_flagged = || budget::Accounts {
            keys: Default::default(),
            flags: [(
                "a".to_string(),
                [(crate::limits::GENERAL.to_string(), flag.clone())].into(),
            )]
            .into(),
        };
        let held_rows = general_report(now, &[("a", 40.0, in_h(100)), ("h", 90.0, in_h(150))]);
        let held_usage = || held_rows.clone();
        let v: serde_json::Value =
            serde_json::from_str(&fx.run_read(&only_h, now, &held_usage, &a_flagged, true))
                .unwrap();
        assert_eq!(v["stage"], "interactive-reserve");
        assert_eq!(v["profile"], "h");
        let text = fx.run_read(&only_h, now, &held_usage, &a_flagged, false);
        assert!(
            text.contains("h         ") && text.contains("scored without the interactive reserve"),
            "{text}"
        );

        // A weekly-reset override on the holder moves its candidate reset,
        // not the reset the hold reports.
        let mut moved = only_h.clone();
        moved.tuning = Tuning::default().overlay(&TuningLayer {
            accounts: BTreeMap::from([(
                "h".to_string(),
                AccountLayer {
                    priority: Priority {
                        weight: None,
                        weekly_reset: Some(WeeklyReset::EarlierBy(
                            jiff::SignedDuration::from_hours(100),
                        )),
                    },
                    ..AccountLayer::default()
                },
            )]),
            ..TuningLayer::default()
        });
        let v = json(&moved, roomy);
        assert_eq!(v["candidates"][1]["profile"], "h");
        assert_eq!(v["candidates"][1]["resets_g"], in_h(50).to_string());
        assert_eq!(
            v["interactive_reserve"][0]["real_resets_g"],
            in_h(150).to_string()
        );
        let text = run(&moved, roomy, false);
        assert!(
            text.contains(&format!("(real general reset {})", in_h(150))),
            "{text}"
        );

        // A holder whose weekly window was published without a reset.
        let unpublished =
            || match general_report(now, &[("a", 40.0, in_h(100)), ("h", 40.0, in_h(150))]) {
                usage::UsageSource::Report(mut r) => {
                    r.profiles[1].windows[1].resets_at = None;
                    usage::UsageSource::Report(r)
                }
                other => other,
            };
        let text = fx.run(&one, now, &unpublished, false);
        assert!(
            text.lines().any(|l| l
                == "interactive reserve: h holds 15.0 % of general (no published general reset)"),
            "{text}"
        );
        let v: serde_json::Value =
            serde_json::from_str(&fx.run(&one, now, &unpublished, true)).unwrap();
        assert_eq!(
            v["interactive_reserve"],
            serde_json::json!([{"profile": "h", "held_pct": 15.0, "real_resets_g": null}])
        );
    }

    #[test]
    fn which_under_the_ambient_login_prints_the_ambient_line_and_reads_no_usage() {
        use crate::testutil::TempDir;

        let dir = TempDir::new("which-ambient");
        std::fs::create_dir_all(dir.path().join("agents")).unwrap();
        std::fs::write(
            dir.path().join("agents/explorer.md"),
            "---\nname: explorer\ndescription: Investigates\nmodel: claude-haiku-4-5\ncodex_model: gpt-5.6-luna\n---\nbody\n",
        )
        .unwrap();
        let cfg = Config {
            agents_dir: Some(dir.path().join("agents").display().to_string()),
            ..Config::default()
        };
        let env: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::from([(
            "XDG_CONFIG_HOME".to_string(),
            dir.path().join("xdg").display().to_string(),
        )]);
        let sources = sources_in(&env);
        let boom = || panic!("the ambient login must not read usage");
        let ctx = WhichCtx {
            cfg: &cfg,
            sources: &sources,
            env: &env,
            now: Timestamp::now(),
            usage: &boom,
            accounts: &no_accounts,
        };

        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        which_with(&ctx, "explorer", None, false, &mut out, &mut err).unwrap();
        let text = String::from_utf8(out).unwrap();
        let mut lines = text.lines();
        assert!(
            lines
                .next()
                .unwrap()
                .ends_with(" profile=- cache_ttl=- subagent_cache_ttl=1h"),
            "{text}"
        );
        assert_eq!(
            lines.next(),
            Some("ambient login ([claude] profiles is empty)"),
            "{text}"
        );
        assert_eq!(lines.next(), None, "{text}");
        let err = String::from_utf8(err).unwrap();
        assert!(!err.contains("usage data unavailable"), "{err}");
        assert!(!err.contains("falling back"), "{err}");

        let mut out: Vec<u8> = Vec::new();
        which_with(&ctx, "explorer", None, true, &mut out, &mut std::io::sink()).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["harness"], "claude");
        assert!(v["profile"].is_null());
        assert_eq!(v["candidates"], serde_json::json!([]));

        // A Codex resolution is not the ambient login: it has no Claude login.
        let mut out: Vec<u8> = Vec::new();
        which_with(
            &ctx,
            "explorer",
            Some(Harness::Codex),
            false,
            &mut out,
            &mut std::io::sink(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("ambient"), "{text}");
    }

    #[test]
    fn which_prints_the_candidate_table_when_an_account_was_chosen() {
        let reset: jiff::Timestamp = "2026-11-14T08:00:00Z".parse().unwrap();
        let choice = Choice {
            account: crate::harness::claude::Account::from_config(
                &crate::config::ClaudeConfig {
                    auth: crate::config::ClaudeAuth::Token,
                    token_dir: "/t".into(),
                    profiles_dir: "/p".into(),
                    ..crate::config::ClaudeConfig::default()
                },
                "team03",
                &std::collections::BTreeMap::new(),
            ),
            scored: vec![
                select::Scored {
                    profile: "team03".into(),
                    util5: 31.0,
                    general: Some(select::Bucket {
                        util: 86.0,
                        hours: 84.0,
                        resets_at: reset,
                    }),
                    fable: Some(select::Bucket {
                        util: 77.0,
                        hours: 84.0,
                        resets_at: reset,
                    }),
                    five_hour_floor_pct: 1.0,
                    five_hour_knee_pct: 15.0,
                    weight: 2.0,
                    gate5: 1.0,
                    score: 0.03,
                    held: None,
                    usable: true,
                    reason: None,
                    out: None,
                    notes: vec!["scored without the Fable reserve".into()],
                },
                select::Scored {
                    profile: "team04".into(),
                    util5: 99.9,
                    general: Some(select::Bucket {
                        util: 90.0,
                        hours: 84.0,
                        resets_at: reset,
                    }),
                    fable: Some(select::Bucket {
                        util: 83.0,
                        hours: 84.0,
                        resets_at: reset,
                    }),
                    five_hour_floor_pct: 1.0,
                    five_hour_knee_pct: 15.0,
                    weight: 1.0,
                    gate5: 0.0,
                    score: 0.0,
                    held: None,
                    usable: false,
                    reason: Some(
                        "the 5-hour window is at or below its floor (0.1 % left, floor 1 %)".into(),
                    ),
                    out: Some(select::Out::FiveHourFloor),
                    notes: Vec::new(),
                },
                select::Scored {
                    profile: "nofable".into(),
                    util5: 0.0,
                    general: Some(select::Bucket {
                        util: 7.0,
                        hours: 84.0,
                        resets_at: reset,
                    }),
                    fable: None,
                    five_hour_floor_pct: 1.0,
                    five_hour_knee_pct: 15.0,
                    weight: 1.0,
                    gate5: 1.0,
                    score: 0.0,
                    held: None,
                    usable: false,
                    reason: Some("no Fable weekly window in the snapshot".into()),
                    out: Some(select::Out::NoFableWindow),
                    notes: Vec::new(),
                },
                select::Scored {
                    profile: "ramped".into(),
                    util5: 50.0,
                    general: Some(select::Bucket {
                        util: 10.0,
                        hours: 84.0,
                        resets_at: reset,
                    }),
                    fable: None,
                    five_hour_floor_pct: 20.0,
                    five_hour_knee_pct: 60.0,
                    weight: 1.0,
                    gate5: 0.75,
                    score: 0.8,
                    held: None,
                    usable: true,
                    reason: None,
                    out: None,
                    notes: vec!["in the 5-hour ramp".into()],
                },
                select::Scored {
                    profile: "spent".into(),
                    util5: 0.0,
                    general: Some(select::Bucket {
                        util: 100.0,
                        hours: 84.0,
                        resets_at: reset,
                    }),
                    fable: None,
                    five_hour_floor_pct: 1.0,
                    five_hour_knee_pct: 15.0,
                    weight: 1.0,
                    gate5: 1.0,
                    score: 0.0,
                    held: Some(select::Hold::Interactive),
                    usable: true,
                    reason: None,
                    out: None,
                    notes: vec![
                        "scored without the Fable reserve".into(),
                        "general quota is held for interactive sessions".into(),
                    ],
                },
            ],
            degraded: None,
            warnings: vec!["profile personal has no credential".into()],
            keys: select::KeyDecision::ProfileWon,
            paced: select::PacedDecision::NotApplicable,
            key_notes: Vec::new(),
            stage: Some(crate::config::Stage::FableReserve),
            holds: None,
        };
        let keys = vec![
            select::KeyRow {
                name: "team".into(),
                view: Some(budget::BudgetView {
                    month: "2026-11".into(),
                    spent_usd: 137.42,
                    local_usd: 137.42,
                    budget_usd: 420.0,
                    reserve_usd: 20.0,
                    turns: 3,
                    unmeasured_turns: 0,
                    exhausted: None,
                    remote: false,
                    broker_unreadable: false,
                    month_end: "2026-12-01T00:00:00Z".parse().unwrap(),
                    pace_end: "2026-12-01T00:00:00Z".parse().unwrap(),
                    pace_usd: 400.0,
                    corrections: Vec::new(),
                    ledger_error: None,
                    ignored: Vec::new(),
                }),
                models_match: true,
                used: false,
                why_not: Some("a profile can take the work".into()),
                weight: 1.0,
                weight_rule: None,
                ahead_set: false,
                ahead_match: false,
                ahead_why_not: Some("ahead_models do not match".into()),
            },
            select::KeyRow {
                name: "other".into(),
                view: None,
                models_match: false,
                used: false,
                why_not: Some("models do not match".into()),
                weight: 0.5,
                weight_rule: Some(0),
                ahead_set: true,
                ahead_match: true,
                ahead_why_not: Some("models do not match".into()),
            },
            select::KeyRow {
                name: "zulu".into(),
                view: None,
                models_match: true,
                used: false,
                why_not: Some("a profile can take the work".into()),
                weight: 2.0,
                weight_rule: None,
                ahead_set: true,
                ahead_match: true,
                ahead_why_not: Some("no budget view".into()),
            },
        ];

        let text = which_output(
            &resolved(),
            Some(&choice),
            &keys,
            "explorer.md",
            &test_sources(),
            cache_ttls(&resolved(), Some(&choice.account), true),
            false,
        )
        .unwrap();
        assert!(text.contains("profile=team03"), "{text}");
        assert!(text.contains("util5"), "{text}");
        assert!(text.contains("team04"), "{text}");
        assert!(
            text.contains("5-hour window is at or below its floor"),
            "{text}"
        );
        assert!(text.contains("scored without the Fable reserve"), "{text}");
        assert!(text.contains("usable"), "{text}");
        // The profile with no Fable bucket shows `-` in the util_f cell.
        let row = text.lines().find(|l| l.starts_with("nofable")).unwrap();
        let cells: Vec<&str> = row.split_whitespace().collect();
        assert_eq!(cells[2], "7.0", "{row}");
        assert_eq!(cells[3], "-", "{row}");
        // The tier column sits between gate5 and score; `-` for an unusable row.
        let header = text.lines().nth(1).unwrap();
        let heads: Vec<&str> = header.split_whitespace().collect();
        assert_eq!(&heads[5..8], &["gate5", "tier", "score"], "{header}");
        assert_eq!(cells[6], "-", "{row}");
        let row = text.lines().find(|l| l.starts_with("team03")).unwrap();
        assert_eq!(row.split_whitespace().nth(6), Some("1"), "{row}");
        let row = text.lines().find(|l| l.starts_with("ramped")).unwrap();
        assert_eq!(row.split_whitespace().nth(6), Some("2"), "{row}");
        assert!(row.ends_with("in the 5-hour ramp"), "{row}");
        let row = text.lines().find(|l| l.starts_with("spent")).unwrap();
        assert!(
            row.ends_with(
                "scored without the Fable reserve; general quota is held for interactive sessions"
            ),
            "{row}"
        );
        // The warning is a stderr diagnostic, never part of the table.
        assert!(!text.contains("personal"), "{text}");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            &lines[lines.len() - 3..],
            &[
                "api-key team: month 2026-11 spent $137.42 of $420.00 reserve $20.00 pace $400.00 \
                 (line ends 2026-12-01T00:00:00Z) exhausted - (spend: this host only); models match: yes; \
                 ahead: -; would be used: no (a profile can take the work)",
                "api-key other weight 0.5 (by_model rule 1): no budget view; models match: no; \
                 ahead: no (models do not match); would be used: no (models do not match)",
                "api-key zulu weight 2: no budget view; models match: yes; \
                 ahead: no (no budget view); would be used: no (a profile can take the work)",
            ]
        );

        let v: serde_json::Value = serde_json::from_str(
            &which_output(
                &resolved(),
                Some(&choice),
                &keys,
                "explorer.md",
                &test_sources(),
                cache_ttls(&resolved(), Some(&choice.account), true),
                true,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(v["profile"], "team03");
        assert!(v["degraded"].is_null());
        assert_eq!(v["stage"], "fable-reserve");
        assert_eq!(v["candidates"].as_array().unwrap().len(), 5);
        assert_eq!(v["candidates"][0]["tier"], 1);
        assert!(v["candidates"][1]["tier"].is_null());
        assert_eq!(v["candidates"][3]["tier"], 2);
        assert_eq!(v["candidates"][3]["five_hour_floor_pct"], 20.0);
        assert_eq!(v["candidates"][3]["five_hour_knee_pct"], 60.0);
        assert_eq!(v["candidates"][0]["five_hour_knee_pct"], 15.0);
        assert_eq!(
            v["candidates"][4]["note"],
            "scored without the Fable reserve; general quota is held for interactive sessions"
        );
        assert_eq!(v["candidates"][0]["score"], 0.03);
        assert_eq!(v["candidates"][1]["usable"], false);
        assert!(v["candidates"][0]["reason"].is_null());
        assert!(v["candidates"][1]["note"].is_null());
        // A bucket the account does not have is null, never a zero.
        assert_eq!(v["candidates"][0]["util_f"], 77.0);
        assert!(v["candidates"][2]["util_f"].is_null());
        assert!(v["candidates"][2]["hours_f"].is_null());
        assert_eq!(v["candidates"][2]["util_g"], 7.0);
        assert_eq!(v["candidates"][1]["out"], "five-hour-floor");
        assert!(v["candidates"][0]["out"].is_null());
        assert_eq!(v["api_keys"][0]["name"], "team");
        assert_eq!(v["api_keys"][0]["spent_usd"], 137.42);
        assert_eq!(v["api_keys"][0]["remote"], false);
        assert_eq!(v["api_keys"][0]["would_be_used"], false);
        assert_eq!(v["api_keys"][0]["reason"], "a profile can take the work");
        assert_eq!(v["api_keys"][0]["pace_usd"], 400.0);
        assert_eq!(v["api_keys"][0]["pace_end"], "2026-12-01T00:00:00Z");
        assert_eq!(v["api_keys"][0]["month_end"], "2026-12-01T00:00:00Z");
        assert_eq!(v["api_keys"][0]["broker_unreadable"], false);
        assert_eq!(v["api_keys"][0]["ahead_models_match"], false);
        assert_eq!(v["api_keys"][0]["ahead"], false);
        assert_eq!(
            v["api_keys"][0]["ahead_reason"],
            "ahead_models do not match"
        );
        assert_eq!(v["api_keys"][2]["ahead_models_match"], true);
        assert_eq!(v["api_keys"][2]["ahead_reason"], "no budget view");
        assert!(v["api_keys"][1]["pace_usd"].is_null());
        assert!(v["api_keys"][1]["month"].is_null());
        assert_eq!(v["api_keys"][1]["models_match"], false);
        assert_eq!(v["api_keys"][0]["weight"], 1.0);
        assert_eq!(v["api_keys"][1]["weight"], 0.5);
        assert_eq!(v["api_keys"][2]["weight"], 2.0);
        assert_eq!(v["candidates"][0]["weight"], 2.0);
        assert_eq!(v["candidates"][1]["weight"], 1.0);
        assert_eq!(v["candidates"][0]["resets_g"], "2026-11-14T08:00:00Z");
        assert_eq!(v["candidates"][0]["resets_f"], "2026-11-14T08:00:00Z");
        assert!(v["candidates"][2]["resets_f"].is_null());

        // The `api-key-paced` stage took `team`.
        let paced = Choice {
            stage: Some(crate::config::Stage::ApiKeyPaced),
            keys: select::KeyDecision::Paced,
            paced: select::PacedDecision::Looked {
                took: Some("team".into()),
                passed: Vec::new(),
            },
            ..choice.clone()
        };
        let mut row = keys[0].clone();
        row.used = true;
        row.why_not = None;
        row.ahead_set = true;
        row.ahead_match = true;
        row.ahead_why_not = None;
        if let Some(v) = &mut row.view {
            v.spent_usd = 168.08;
            v.pace_usd = 164.71;
            v.remote = true;
            v.pace_end = "2026-12-31T00:00:00Z".parse().unwrap();
        }
        let rows = [row];
        let text = which_output(
            &resolved(),
            Some(&paced),
            &rows,
            "explorer.md",
            &test_sources(),
            cache_ttls(&resolved(), Some(&paced.account), true),
            false,
        )
        .unwrap();
        assert_eq!(
            text.lines().last(),
            Some(
                "api-key team: month 2026-11 spent $168.08 of $420.00 reserve $20.00 pace $164.71 \
                 (line ends 2026-12-31T00:00:00Z) exhausted -; models match: yes; ahead: yes; \
                 would be used: yes"
            ),
            "{text}"
        );
        let v: serde_json::Value = serde_json::from_str(
            &which_output(
                &resolved(),
                Some(&paced),
                &rows,
                "explorer.md",
                &test_sources(),
                cache_ttls(&resolved(), Some(&paced.account), true),
                true,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(v["stage"], "api-key-paced");
        assert_eq!(v["api_keys"][0]["ahead"], true);
        assert!(v["api_keys"][0]["ahead_reason"].is_null());
        assert_eq!(v["api_keys"][0]["ahead_models_match"], true);
        assert_eq!(v["api_keys"][0]["pace_usd"], 164.71);
        assert_eq!(v["api_keys"][0]["pace_end"], "2026-12-31T00:00:00Z");
    }
}
