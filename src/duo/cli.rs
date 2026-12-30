//! The `claude-duo` command line, shared by the user and the agents.

use std::io::{IsTerminal, Read};
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};

use super::engine::{self, Plan};
use super::ops::Ctx;
use super::project::Project;
use super::store::*;
use super::supervisor::Supervisor;
use super::{accounts, git, prompts, session, view};
use crate::shared::SenderKind;

/// Bump the second number when merging a new hcom from upstream.
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (engine: hcom 0.7.32)");

const HELP: &str = "Claude Duo: two Claude Code accounts, one objective.

Set up once:
  claude-duo login a            Sign in to the first account
  claude-duo login b            Sign in to the second account
  claude-duo accounts           Show both (or point them at existing config dirs)
  claude-duo doctor             Check that everything is ready

Work (inside a git repository):
  claude-duo start \"objective\"  Give the objective and watch them work
  claude-duo status [--json]    Phase, agents and task board
  claude-duo watch              Follow the run and keep it alive
  claude-duo tell -- text       Say something to both agents
  claude-duo pause | resume     Stop the sessions; carry on later, even after a reboot
  claude-duo stop               End the run
  claude-duo report             Plans, tasks, decisions and sign-off
  claude-duo merge              Bring the result into your current branch
  claude-duo clean              Remove the worktrees of a finished run
  claude-duo screen a|b         See an agent's terminal (--type TEXT, --enter to answer)
  claude-duo tui                hcom's dashboard for this project

claude-duo <command> --help shows the options. Agents: claude-duo help agent";

const AGENT_HELP: &str = "Commands for the two agents. Long text: after --, --file PATH, or stdin.

  next                          What to do now (also sets up your worktree)
  brief                         Objective, decisions and board in one page
  analysis                      Submit your independent analysis
  propose                       Submit a plan or counter-plan (JSON)
  approve -- why                Approve the pending plan
  object -- why                 Last round only: adopt it with your dissent recorded
  submit T1 [--dispute] -- what Run the checks and hand a task to your peer
  approve T1 -- what            Approve and merge the task you reviewed
  changes T1 -- what            Send it back
  reserve PATH                  Reserve another file for your current task
  defer T1 --until T2           Postpone your task until T2 is merged
  giveup T1 -- why              Hand it to your peer
  task add                      Add tasks (JSON object or array)
  task show|drop|restore T1     Inspect, drop (-- why) or restore a task
  board                         The task board
  say -- text                   Message your peer
  note -- text                  Record a decision or discovery
  finish -- how                 Sign off the final result";

#[derive(Parser)]
#[command(name = "claude-duo", version = VERSION, disable_help_subcommand = true, override_help = HELP)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

/// Free text: after `--`, from a file, or from stdin.
#[derive(Args)]
struct Text {
    /// Read the text from a file ('-' for stdin)
    #[arg(long)]
    file: Option<PathBuf>,
    /// The text, after --
    #[arg(last = true)]
    words: Vec<String>,
}

impl Text {
    fn read(self) -> Result<String> {
        let stdin = || -> Result<String> {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            Ok(text)
        };
        let text = match self.file {
            Some(path) if path.as_os_str() == "-" => stdin()?,
            Some(path) => std::fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))?,
            None if !self.words.is_empty() => self.words.join(" "),
            None if !std::io::stdin().is_terminal() => stdin()?,
            None => String::new(),
        };
        ensure!(
            !text.trim().is_empty(),
            "missing text: put it after --, or use --file or stdin"
        );
        Ok(text)
    }
}

fn parse_max_hours(value: &str) -> std::result::Result<f64, String> {
    value
        .parse::<f64>()
        .ok()
        .filter(|hours| hours.is_finite() && *hours >= 0.0)
        .ok_or_else(|| "must be 0 (no limit) or a positive number of hours".to_string())
}

#[derive(Args)]
struct Limits {
    /// Pause after this many hours of work (0 = no limit) [default: 8]
    #[arg(long, value_parser = parse_max_hours)]
    max_hours: Option<f64>,
    /// Pause after this many output tokens, both agents together (0 = no limit) [default: 0]
    #[arg(long)]
    max_output_tokens: Option<u64>,
    /// Leave the supervisor in the background and return
    #[arg(long)]
    detach: bool,
}

#[derive(Args)]
struct Start {
    /// What they have to achieve
    objective: Vec<String>,
    /// Read the objective from a file
    #[arg(long)]
    file: Option<PathBuf>,
    /// Command that must pass on every task (repeatable; detected if omitted)
    #[arg(long = "check")]
    checks: Vec<String>,
    /// Command that installs dependencies in a fresh checkout (repeatable)
    #[arg(long)]
    setup: Vec<String>,
    /// Seconds each check may take
    #[arg(long, default_value_t = 1200)]
    check_timeout: u64,
    /// Claude Code permission mode
    #[arg(long, default_value = "auto",
          value_parser = ["auto", "acceptEdits", "dontAsk", "manual", "bypassPermissions"])]
    permission_mode: String,
    /// Needed with bypassPermissions: the agents will run any command, with your user's access, unasked
    #[arg(long)]
    accept_risk: bool,
    /// Model for both agents
    #[arg(long)]
    model: Option<String>,
    /// Model for agent A
    #[arg(long)]
    model_a: Option<String>,
    /// Model for agent B
    #[arg(long)]
    model_b: Option<String>,
    /// Open the agents in windows of this terminal instead of the background
    #[arg(long)]
    terminal: Option<String>,
    /// Most tasks a run may have
    #[arg(long, default_value_t = 40)]
    max_tasks: usize,
    /// Create the git repository if there is none
    #[arg(long)]
    init: bool,
    /// Allow both agents to use the same account
    #[arg(long)]
    same_account: bool,
    #[command(flatten)]
    limits: Limits,
    /// More arguments for Claude Code
    #[arg(last = true)]
    claude_args: Vec<String>,
}

#[derive(Subcommand)]
enum TaskCommand {
    /// Add tasks from JSON
    Add(Text),
    Show {
        id: String,
    },
    Drop {
        id: String,
        #[command(flatten)]
        why: Text,
    },
    Restore {
        id: String,
    },
}

#[derive(Subcommand)]
enum Command {
    Help {
        topic: Option<String>,
    },
    // ── user ──
    Login {
        account: String,
        /// Passed to `claude auth login`
        #[arg(last = true)]
        args: Vec<String>,
    },
    Logout {
        account: String,
    },
    /// Show the accounts, or set one: accounts a <dir|default>
    Accounts {
        account: Option<String>,
        dir: Option<String>,
    },
    Doctor,
    Start(Box<Start>),
    Status {
        #[arg(long)]
        json: bool,
    },
    Watch {
        #[arg(long, hide = true)]
        quiet: bool,
    },
    Tell(Text),
    Pause,
    Resume(Limits),
    Stop,
    Report,
    Merge {
        /// Merge an unfinished run too
        #[arg(long)]
        partial: bool,
    },
    Clean,
    Screen {
        account: String,
        /// Type this into the agent's terminal
        #[arg(long = "type", allow_hyphen_values = true)]
        text: Option<String>,
        /// Press Enter (after the text, if any)
        #[arg(long)]
        enter: bool,
    },
    Tui,
    // ── agents ──
    Next,
    Brief,
    Board,
    Analysis(Text),
    Propose(Text),
    Approve {
        task: Option<String>,
        #[command(flatten)]
        why: Text,
    },
    Object(Text),
    Submit {
        task: String,
        #[arg(long)]
        dispute: bool,
        #[command(flatten)]
        what: Text,
    },
    Changes {
        task: String,
        #[command(flatten)]
        what: Text,
    },
    Reserve {
        path: String,
    },
    Defer {
        task: String,
        #[arg(long)]
        until: String,
    },
    Giveup {
        task: String,
        #[command(flatten)]
        why: Text,
    },
    #[command(subcommand)]
    Task(TaskCommand),
    Say(Text),
    Note(Text),
    Finish(Text),
}

/// Entry point for `claude-duo …` (and `hcom duo …`). Returns the exit code.
pub fn main(args: &[String]) -> i32 {
    let argv = std::iter::once("claude-duo".to_string()).chain(args.iter().cloned());
    let cli = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return if error.use_stderr() { 2 } else { 0 };
        }
    };
    match dispatch(cli.command.unwrap_or(Command::Help { topic: None })) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Error: {error:#}");
            1
        }
    }
}

fn slot(text: &str) -> Result<Slot> {
    Slot::parse(text).with_context(|| format!("'{text}' is not an account: use a or b"))
}

fn here() -> Result<Project> {
    match Project::from_hcom_dir() {
        Some(project) => Ok(project),
        None => Project::locate(&std::env::current_dir()?),
    }
}

/// The agent running this command, resolved from its hcom process binding.
fn caller() -> Result<Option<Ctx>> {
    let Some(process) = std::env::var("HCOM_PROCESS_ID")
        .ok()
        .filter(|p| !p.is_empty())
    else {
        return Ok(None);
    };
    let Some(project) = Project::from_hcom_dir() else {
        return Ok(None);
    };
    let store = project.store()?;
    let Some(run) = store.latest_run()? else {
        return Ok(None);
    };
    let Some(instance) = project.hcom_db()?.get_process_binding(&process)? else {
        return Ok(None);
    };
    let Some(slot) = store.slot_of_instance(&run.id, &instance)? else {
        return Ok(None);
    };
    Ok(Some(Ctx {
        project,
        store,
        run_id: run.id,
        slot,
    }))
}

fn current(project: &Project) -> Result<(Store, Run)> {
    let store = project.existing_store()?;
    let run = store.latest_run()?.context("no run yet")?;
    Ok((store, run))
}

fn dispatch(command: Command) -> Result<i32> {
    use Command::*;
    if let Help { topic } = &command {
        println!(
            "{}",
            if topic.as_deref() == Some("agent") {
                AGENT_HELP
            } else {
                HELP
            }
        );
        return Ok(0);
    }
    let agent = caller()?;
    match command {
        // Read-only commands serve both.
        Status { json } => {
            let project = here()?;
            let (store, run) = current(&project)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&view::status_json(&project, &store, &run)?)?
                );
            } else {
                print!("{}", view::status_text(&project, &store, &run)?);
            }
            Ok(0)
        }
        Board => {
            let (store, run) = current(&here()?)?;
            print!("{}", prompts::board(&store, &run)?);
            Ok(0)
        }
        Report => {
            let (store, run) = current(&here()?)?;
            print!("{}", prompts::report(&store, &run)?);
            Ok(0)
        }
        Task(TaskCommand::Show { id }) => {
            let (store, run) = current(&here()?)?;
            let t = store.task(&run.id, &id)?;
            println!(
                "{} {} [{}]\n{}\nAccept when: {}\nFiles: {}\nDepends on: {}\nSummary: {}\nReview: {}\nNote: {}",
                t.id,
                t.title,
                t.status.as_str(),
                t.description,
                t.acceptance,
                t.files.join(", "),
                t.deps.join(", "),
                t.summary,
                t.feedback,
                t.note
            );
            Ok(0)
        }
        Next
        | Brief
        | Analysis(_)
        | Propose(_)
        | Approve { .. }
        | Object(_)
        | Submit { .. }
        | Changes { .. }
        | Reserve { .. }
        | Defer { .. }
        | Giveup { .. }
        | Task(_)
        | Say(_)
        | Note(_)
        | Finish(_) => {
            let ctx = agent.context(
                "this command is for the two agents of a run. To talk to them: claude-duo tell -- 'text'",
            )?;
            let out = agent_command(&ctx, command)?;
            println!("{}", out.trim_end());
            // The move may have given the peer something to do.
            let peer = ctx.slot.other();
            if let Err(e) = session::wake_if_idle(&ctx.project, &ctx.store, &ctx.run_id, peer) {
                crate::log::log_warn("duo", "wake", &format!("{e:#}"));
            }
            Ok(0)
        }
        _ if agent.is_some() => bail!("that command belongs to the user, not to the agents"),
        other => user_command(other),
    }
}

fn agent_command(ctx: &Ctx, command: Command) -> Result<String> {
    let (store, id, slot) = (&ctx.store, ctx.run_id.as_str(), ctx.slot);
    Ok(match command {
        Command::Next => ctx.next()?,
        Command::Brief => prompts::brief(store, &ctx.run()?, slot)?,
        Command::Analysis(text) => {
            engine::submit_analysis(store, id, slot, &text.read()?)?;
            "Analysis in. Run `claude-duo next`.".into()
        }
        Command::Propose(text) => {
            let plan: Plan = serde_json::from_str(strip_fence(&text.read()?))
                .context("the plan is not valid JSON in the expected format")?;
            let version = engine::propose(store, id, slot, plan)?;
            format!(
                "Plan v{version} sent to {}. Run `claude-duo next`.",
                slot.other()
            )
        }
        Command::Approve { task: None, why } => {
            engine::accept_plan(store, id, slot, &why.read()?, false)?;
            "Plan agreed; the board is ready. Run `claude-duo next`.".into()
        }
        Command::Object(why) => {
            engine::accept_plan(store, id, slot, &why.read()?, true)?;
            "Dissent recorded; the plan is adopted. Run `claude-duo next`.".into()
        }
        Command::Approve {
            task: Some(task),
            why,
        } => ctx.approve_task(&task, &why.read()?)?,
        Command::Submit {
            task,
            dispute,
            what,
        } => ctx.submit(&task, &what.read()?, dispute)?,
        Command::Changes { task, what } => ctx.request_changes(&task, &what.read()?)?,
        Command::Reserve { path } => {
            let task = engine::reserve(store, id, slot, &path)?;
            format!("{path} reserved for {task}.")
        }
        Command::Defer { task, until } => ctx.defer(&task, &until)?,
        Command::Giveup { task, why } => ctx.give_up(&task, &why.read()?)?,
        Command::Task(TaskCommand::Add(text)) => {
            let text = text.read()?;
            let text = strip_fence(&text);
            let specs: Vec<TaskSpec> = if text.starts_with('[') {
                serde_json::from_str(text)
            } else {
                serde_json::from_str(text).map(|one| vec![one])
            }
            .context("the task is not valid JSON in the expected format")?;
            let ids = engine::add_tasks(store, id, slot, specs)?;
            format!("Added {}. Run `claude-duo next`.", ids.join(", "))
        }
        Command::Task(TaskCommand::Drop { id: task, why }) => {
            engine::drop_task(store, id, slot, &task, &why.read()?)?;
            format!("{task} dropped.")
        }
        Command::Task(TaskCommand::Restore { id: task }) => {
            engine::restore_task(store, id, slot, &task)?;
            format!("{task} restored.")
        }
        Command::Say(text) => {
            let text = text.read()?;
            engine::spend_chat(store, id, slot, &text)?;
            let peer = store.agent(id, slot.other())?.instance;
            let me = store.agent(id, slot)?.instance;
            let db = ctx.project.hcom_db()?;
            session::message(&db, &me, SenderKind::Instance, &peer, text.trim())?;
            format!("Sent to {}. Do not wait for an answer.", slot.other())
        }
        Command::Note(text) => {
            let text = text.read()?;
            store.add_note(id, slot.key(), text.trim())?;
            store.log(id, slot.key(), "note", text.trim())?;
            "Noted for both of you.".into()
        }
        Command::Finish(text) => {
            if engine::finish(store, id, slot, &text.read()?)? {
                "Both signed: the run is DONE. End your turn.".into()
            } else {
                "Signed. Run `claude-duo next`.".into()
            }
        }
        _ => unreachable!("not an agent command"),
    })
}

/// Models like to wrap JSON in a Markdown fence.
fn strip_fence(text: &str) -> &str {
    let text = text.trim();
    let Some(body) = text.strip_prefix("```") else {
        return text;
    };
    let body = body.split_once('\n').map_or(body, |(_, rest)| rest);
    body.trim_end().trim_end_matches("```").trim()
}

fn user_command(command: Command) -> Result<i32> {
    match command {
        Command::Login { account, args } => {
            let slot = slot(&account)?;
            accounts::login(slot, &args)?;
            show_accounts()?;
        }
        Command::Logout { account } => accounts::logout(slot(&account)?)?,
        Command::Accounts {
            account: Some(account),
            dir: Some(dir),
        } => {
            accounts::set_dir(slot(&account)?, &dir)?;
            show_accounts()?;
        }
        Command::Accounts { .. } => show_accounts()?,
        Command::Doctor => {
            let project = Project::locate(&std::env::current_dir()?).ok();
            return Ok(if view::doctor(project.as_ref()) { 0 } else { 1 });
        }
        Command::Start(options) => return start(*options),
        Command::Watch { quiet } => {
            let project = here()?;
            let (store, run) = current(&project)?;
            return supervise(&project, &store, &run, quiet);
        }
        Command::Tell(text) => {
            let project = here()?;
            let (store, run) = current(&project)?;
            ensure!(
                matches!(run.status, RunStatus::Active | RunStatus::Paused),
                "the run is {}",
                run.status.as_str()
            );
            let text = text.read()?;
            store.add_note(&run.id, "user", text.trim())?;
            store.log(&run.id, "user", "note", text.trim())?;
            let db = project.hcom_db()?;
            for slot in Slot::BOTH {
                let name = store.agent(&run.id, slot)?.instance;
                if db.get_instance_full(&name)?.is_some() {
                    session::message(&db, "user", SenderKind::External, &name, text.trim())?;
                }
            }
            println!("Told both agents, and kept as a note.");
        }
        Command::Pause => {
            let project = here()?;
            let (store, run) = current(&project)?;
            ensure!(
                run.status == RunStatus::Active,
                "the run is {}",
                run.status.as_str()
            );
            super::pause(&project, &store, &run, "paused by the user")?;
            println!("Paused. Carry on with: claude-duo resume");
        }
        Command::Stop => {
            let project = here()?;
            let (store, run) = current(&project)?;
            if run.status == RunStatus::Done {
                session::kill(&project, "all")?;
                println!("The run was already done; its sessions are closed.");
                return Ok(0);
            }
            super::halt(
                &project,
                &store,
                &run,
                RunStatus::Stopped,
                "stopped by the user",
            )?;
            println!("Stopped. What was merged is on {}.", run.branch());
        }
        Command::Resume(limits) => return resume(limits),
        Command::Merge { partial } => merge(partial)?,
        Command::Clean => clean()?,
        Command::Screen {
            account,
            text,
            enter,
        } => {
            let project = here()?;
            let (store, run) = current(&project)?;
            let name = store.agent(&run.id, slot(&account)?)?.instance;
            ensure!(!name.is_empty(), "that agent has not started yet");
            let mut command = if text.is_some() || enter {
                let text = text.unwrap_or_default();
                let mut command = session::hcom(&project, &["term", "inject", &name, &text])?;
                if enter {
                    command.arg("--enter");
                }
                command
            } else {
                session::hcom(&project, &["term", &name])?
            };
            return Ok(command.status()?.code().unwrap_or(1));
        }
        Command::Tui => {
            let project = here()?;
            current(&project)?;
            return Ok(session::hcom(&project, &[])?.status()?.code().unwrap_or(1));
        }
        _ => unreachable!("not a user command"),
    }
    Ok(0)
}

fn show_accounts() -> Result<()> {
    for slot in Slot::BOTH {
        let dir = accounts::config_dir(slot)?.map_or("Claude Code's default sign-in".into(), |d| {
            d.display().to_string()
        });
        let id = accounts::identity(slot)?;
        let state = if id.signed_in {
            id.label
        } else {
            format!("not signed in (claude-duo login {})", slot.key())
        };
        println!("{slot}  {state}\n   {dir}");
    }
    Ok(())
}

fn start(options: Start) -> Result<i32> {
    let objective = match &options.file {
        Some(path) => std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?,
        None => options.objective.join(" "),
    };
    let objective = objective.trim().to_string();
    ensure!(
        !objective.is_empty(),
        "say what they have to achieve: claude-duo start \"...\""
    );
    ensure!(
        options.permission_mode != "bypassPermissions" || options.accept_risk,
        "with bypassPermissions both agents run any command without asking, unattended and with your user's access. Use it only in a container or VM you can throw away, and confirm with --accept-risk"
    );
    let cwd = std::env::current_dir()?;
    let mut created = false;
    if !git::succeeds(&cwd, &["rev-parse", "--git-dir"]) {
        ensure!(
            options.init,
            "this is not a git repository. Create one here with: claude-duo start --init \"...\""
        );
        git::run(&cwd, &["init"])?;
        created = true;
    }
    for key in ["user.name", "user.email"] {
        ensure!(
            git::succeeds(&cwd, &["config", key]),
            "git needs your identity to commit: git config --global {key} \"...\""
        );
    }
    if !git::succeeds(&cwd, &["rev-parse", "--verify", "HEAD"]) {
        ensure!(
            options.init,
            "the repository has no commits. Commit something, or pass --init for an empty first commit"
        );
        git::run(&cwd, &["commit", "--allow-empty", "-m", "Initial commit"])?;
    }
    if created {
        // This process settled its state folder before there was a repository.
        let mut again = std::process::Command::new(session::engine_binary()?);
        again
            .args(std::env::args_os().skip(1))
            .env_remove("HCOM_DIR");
        return Ok(again.status()?.code().unwrap_or(1));
    }
    let project = Project::locate(&cwd)?;
    let pair = accounts::check_pair(options.same_account)?;
    let store = project.store()?;
    let Some(lock) = supervisor_lock(&project, &store)? else {
        bail!("another Claude Duo is supervising this repository; see `claude-duo status`");
    };
    if let Some(run) = store.latest_run()?
        && matches!(run.status, RunStatus::Active | RunStatus::Paused)
    {
        bail!(
            "run {} is {}. Carry on with `claude-duo resume`, or end it with `claude-duo stop`.",
            run.id,
            run.status.as_str()
        );
    }
    store.kv_set("repo", &project.repo.to_string_lossy())?;

    let defaults = RunConfig::default();
    let model = options.model.unwrap_or_default();
    let mut config = RunConfig {
        checks: options.checks,
        setup: options.setup,
        check_timeout_secs: options.check_timeout.max(1),
        max_tasks: options.max_tasks.max(1),
        max_hours: options.limits.max_hours.unwrap_or(defaults.max_hours),
        max_output_tokens: options.limits.max_output_tokens.unwrap_or(0),
        permission_mode: options.permission_mode,
        terminal: options.terminal.unwrap_or_default(),
        claude_args: options.claude_args,
        model_a: options.model_a.unwrap_or_else(|| model.clone()),
        model_b: options.model_b.unwrap_or(model),
        ..defaults
    };
    session::default_checks(&project, &mut config);

    let base = git::head(&cwd)?;
    let uncommitted = git::dirty(&cwd)?.len();
    let run = Run {
        id: format!(
            "{}-{:04x}",
            chrono::Local::now().format("%m%d"),
            rand::random::<u16>()
        ),
        objective,
        phase: Phase::Analysis,
        status: RunStatus::Active,
        status_note: String::new(),
        base_branch: git::run(&cwd, &["branch", "--show-current"])?,
        base_sha: base.clone(),
        head_sha: base,
        config,
        verify_rounds: 0,
        created_at: now(),
    };
    println!("Claude Duo run {}", run.id);
    println!("  A: {}\n  B: {}", pair[0].label, pair[1].label);
    println!(
        "  checks: {}",
        if run.config.checks.is_empty() {
            "none found; the agents will agree on them".into()
        } else {
            run.config.checks.join(" ; ")
        }
    );
    if uncommitted > 0 {
        println!("  note: {uncommitted} uncommitted change(s) here are not part of the run");
    }
    session::configure_hcom(&project)?;
    session::prepare_worktrees(&project, &run)?;
    store.create_run(&run)?;
    super::start_clock(&store, &run)?;
    for slot in Slot::BOTH {
        if let Err(error) = session::launch(&project, &store, &run, slot) {
            super::halt(
                &project,
                &store,
                &run,
                RunStatus::Stopped,
                "an agent could not start",
            )?;
            return Err(error);
        }
    }
    println!(
        "Both agents are running. Ctrl-C leaves them working; `claude-duo watch` comes back.\n"
    );
    drop(lock);
    go(&project, &store, &run, options.limits.detach)
}

/// The right to supervise. A supervisor whose run was just paused or stopped
/// takes a moment to notice and leave; wait for that one only.
fn supervisor_lock(project: &Project, store: &Store) -> Result<Option<std::fs::File>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let lock = project.try_lock("supervisor")?;
        let working = store
            .latest_run()?
            .is_some_and(|run| run.status == RunStatus::Active);
        if lock.is_some() || working || std::time::Instant::now() >= deadline {
            return Ok(lock);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn go(project: &Project, store: &Store, run: &Run, detach: bool) -> Result<i32> {
    if !detach {
        return supervise(project, store, run, false);
    }
    let log = project.log_file("supervisor.log");
    std::fs::create_dir_all(log.parent().context("log folder")?)?;
    let file = std::fs::File::create(&log)?;
    let mut command = session::hcom(project, &["duo", "watch", "--quiet"])?;
    command
        .stdin(std::process::Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    crate::sys::process::spawn_detached(&mut command)?;
    println!("Supervisor in the background. See `claude-duo status` or `claude-duo watch`.");
    Ok(0)
}

/// Supervise if nobody does, otherwise just follow the log.
fn supervise(project: &Project, store: &Store, run: &Run, quiet: bool) -> Result<i32> {
    let from = store.log_since(&run.id, 0)?.last().map_or(0, |e| e.id);
    let status = match project.try_lock("supervisor")? {
        Some(_lock) => Supervisor::new(project, &run.id, from, quiet)?.run()?,
        None => {
            println!("(already supervised in the background; following)");
            follow(store, &run.id, from)?
        }
    };
    let run = store.run(&run.id)?;
    match status {
        RunStatus::Done => {
            view::record_usage(project, store, &run);
            session::kill(project, "all")?;
            println!(
                "\nDone. The result is on {}.\n  claude-duo report   what they decided and did\n  claude-duo merge    bring it into your current branch",
                run.branch()
            );
        }
        RunStatus::Active => {
            println!(
                "\nThe agents keep working. `claude-duo watch` comes back; `claude-duo pause` stops them."
            )
        }
        RunStatus::Paused => {
            println!(
                "\nPaused: {}. Carry on with: claude-duo resume",
                run.status_note
            );
            return Ok(3);
        }
        RunStatus::Stopped => println!("\nStopped."),
    }
    Ok(0)
}

fn follow(store: &Store, run: &str, mut from: i64) -> Result<RunStatus> {
    loop {
        for entry in store.log_since(run, from)? {
            from = entry.id;
            println!("{}", view::log_line(&entry));
        }
        let status = store.run(run)?.status;
        if status != RunStatus::Active {
            return Ok(status);
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn resume(limits: Limits) -> Result<i32> {
    let project = here()?;
    let (store, run) = current(&project)?;
    ensure!(run.status != RunStatus::Done, "the run is already done");
    let Some(lock) = supervisor_lock(&project, &store)? else {
        bail!("the run is already supervised; see `claude-duo watch`");
    };
    let run = store.run(&run.id)?;
    let mut config = run.config.clone();
    if let Some(hours) = limits.max_hours {
        config.max_hours = hours;
    }
    if let Some(tokens) = limits.max_output_tokens {
        config.max_output_tokens = tokens;
    }
    store.set_config(&run.id, &config)?;
    if run.status != RunStatus::Active {
        super::start_clock(&store, &run)?;
    }
    store.set_status(&run.id, RunStatus::Active, "")?;
    let run = store.run(&run.id)?;
    let db = project.hcom_db()?;
    crate::instance_lifecycle::reap_dead_processes_throttled(&db);
    for slot in Slot::BOTH {
        let tree = project.worktree(slot);
        git::ensure_worktree(&project.repo, &tree, &run.head_sha)?;
        accounts::prepare_unattended(slot, &[tree])?;
        let name = store.agent(&run.id, slot)?.instance;
        let alive = db
            .get_instance_full(&name)?
            .and_then(|row| row.pid)
            .and_then(|pid| u32::try_from(pid).ok())
            .is_some_and(crate::sys::process::is_alive);
        if !alive {
            session::revive(&project, &store, &run, slot)?;
        }
    }
    println!("Run {} resumed.\n", run.id);
    drop(lock);
    go(&project, &store, &run, limits.detach)
}

fn merge(partial: bool) -> Result<()> {
    let project = here()?;
    let (_, run) = current(&project)?;
    ensure!(
        run.status == RunStatus::Done || partial,
        "the run is {}, not done. Take what is merged so far with --partial.",
        run.status.as_str()
    );
    let cwd = std::env::current_dir()?;
    ensure!(
        !super::project::canonical(&cwd).starts_with(super::project::canonical(&project.dir)),
        "run this in your own checkout"
    );
    let changed: Vec<String> = git::dirty(&cwd)?
        .into_iter()
        .filter(|line| !line.starts_with("??"))
        .collect();
    ensure!(changed.is_empty(), "commit or set aside your changes first");
    let message = format!("Merge Claude Duo run {}\n\n{}", run.id, run.objective);
    match git::merge(&cwd, &run.head_sha, &message, false)? {
        git::Merge::Clean => println!("Merged {} into your branch.", run.branch()),
        git::Merge::Conflict(files) => bail!(
            "your branch changed the same places: {}. Nothing was touched; merge by hand with: git merge {}",
            files.join(", "),
            run.branch()
        ),
    }
    Ok(())
}

fn clean() -> Result<()> {
    let project = here()?;
    let (_, run) = current(&project)?;
    ensure!(
        matches!(run.status, RunStatus::Done | RunStatus::Stopped),
        "the run is {}; stop it first",
        run.status.as_str()
    );
    session::kill(&project, "all")?;
    let mut trees = vec![project.main_tree()];
    for slot in Slot::BOTH {
        let tree = project.worktree(slot);
        if tree.exists() {
            // Unfinished work goes to a branch before its folder goes away.
            git::park(&tree, &format!("duo/{}/wip-{}", run.id, slot.key()))?;
        }
        trees.extend([tree, project.review_tree(slot)]);
    }
    for tree in trees.iter().filter(|t| t.exists()) {
        git::run(
            &project.repo,
            &["worktree", "remove", "--force", &tree.to_string_lossy()],
        )?;
    }
    let prefix = format!("refs/heads/duo/{}/", run.id);
    let list = git::run(
        &project.repo,
        &["for-each-ref", "--format=%(refname:short)", &prefix],
    )?;
    let mut kept = vec![run.branch()];
    for branch in list.lines().filter(|b| *b != run.branch()) {
        if git::contains(&project.repo, branch, &run.head_sha) {
            git::run(&project.repo, &["branch", "-D", branch])?;
        } else {
            kept.push(branch.to_string());
        }
    }
    println!("Worktrees removed. Branches kept: {}", kept.join(", "));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn command_line_is_consistent() {
        Cli::command().debug_assert();
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("claude-duo").chain(args.iter().copied()))
        };
        assert!(parse(&["approve", "--", "why not"]).is_ok());
        assert!(parse(&["approve", "T1", "--", "--looks", "fine"]).is_ok());
        assert!(parse(&["submit", "T1", "--dispute", "--", "proof"]).is_ok());
        assert!(parse(&["start", "build", "it", "--check", "make test"]).is_ok());
        assert!(parse(&["screen", "a", "--type", "1", "--enter"]).is_ok());
        assert!(parse(&["nonsense"]).is_err());
    }

    #[test]
    fn max_hours_rejects_values_that_would_disable_the_limit() {
        for command in ["start", "resume"] {
            for value in ["-1", "NaN", "inf", "-inf"] {
                let flag = format!("--max-hours={value}");
                let mut args = vec!["claude-duo", command];
                if command == "start" {
                    args.push("objective");
                }
                args.push(&flag);
                match Cli::try_parse_from(args) {
                    Err(error) => {
                        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
                        assert!(
                            error
                                .to_string()
                                .contains("0 (no limit) or a positive number")
                        );
                    }
                    Ok(_) => panic!("{command} accepted {flag}"),
                }
            }
        }
    }

    #[test]
    fn max_hours_accepts_zero_and_finite_positive_values() {
        for command in ["start", "resume"] {
            for (value, expected) in [
                (None, None),
                (Some("0"), Some(0.0)),
                (Some("0.5"), Some(0.5)),
                (Some("8"), Some(8.0)),
            ] {
                let mut args = vec!["claude-duo", command];
                if command == "start" {
                    args.push("objective");
                }
                if let Some(value) = value {
                    args.extend(["--max-hours", value]);
                }
                let cli = Cli::try_parse_from(args).expect("valid limit");
                let actual = match cli.command {
                    Some(Command::Start(options)) => options.limits.max_hours,
                    Some(Command::Resume(limits)) => limits.max_hours,
                    _ => panic!("unexpected command"),
                };
                assert_eq!(actual, expected);
            }
        }
        assert_eq!(RunConfig::default().max_hours, 8.0);
    }

    #[test]
    fn json_may_come_fenced() {
        assert_eq!(strip_fence("```json\n{\"a\":1}\n```\n"), "{\"a\":1}");
        assert_eq!(strip_fence(" [1] "), "[1]");
    }
}
