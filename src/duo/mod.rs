//! Claude Duo: two independent Claude Code accounts that build one objective
//! together, on top of hcom's messaging and session control.
//!
//! * [`store`] persists the board; [`engine`] is the protocol over it.
//! * [`git`] and [`checks`] act on the repository; [`ops`] ties them to moves.
//! * [`guard`] refuses edits that break the agreement, from hcom's own hooks.
//! * [`session`] starts and wakes agents; [`supervisor`] keeps them going.
//! * [`accounts`] gives each agent its own sign-in.
//!
//! hcom itself is touched only where it calls into this module.

mod accounts;
mod checks;
mod cli;
mod engine;
mod git;
mod guard;
mod ops;
mod project;
mod prompts;
mod session;
mod stdio;
mod store;
mod supervisor;
mod view;

pub use cli::main;

use anyhow::Result;
use project::Project;
use store::{Run, RunStatus, Store};

/// Whether this process belongs to a duo project.
pub fn is_managed() -> bool {
    Project::from_hcom_dir().is_some()
}

/// Scope this process to the state of the repository it is run in, before
/// anything reads the environment. Agents already carry theirs.
pub fn enter() {
    stdio::keep_private();
    if std::env::var_os("HCOM_DIR").is_some_and(|dir| Project::owning(dir.as_ref()).is_some()) {
        return;
    }
    let project = std::env::current_dir()
        .map_err(Into::into)
        .and_then(|cwd| Project::locate(&cwd));
    if let Ok(project) = project {
        // SAFETY: first thing in main(), before any thread exists.
        unsafe { std::env::set_var("HCOM_DIR", project.hcom_dir()) };
    }
}

/// A login shell's profile can bring back the credentials that Claude Duo
/// kept from the launch; drop them again right before the agent starts.
pub fn scrub_shared_auth() {
    if std::env::var_os("HCOM_DIR").is_some_and(|dir| Project::owning(dir.as_ref()).is_some()) {
        for var in accounts::SHARED_AUTH_VARS {
            // SAFETY: first thing in main(), before any thread exists.
            unsafe { std::env::remove_var(var) };
        }
    }
}

/// How agents' hooks call hcom in a duo project: this very executable, so
/// that another hcom on the user's PATH cannot answer for it.
pub fn engine_command() -> Option<String> {
    if !is_managed() {
        return None;
    }
    let path = session::engine_binary()
        .ok()?
        .to_string_lossy()
        .into_owned();
    Some(if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path
    })
}

/// Folder with `claude-duo`, to put on the agents' PATH in a duo project.
pub fn bin_dir() -> Option<String> {
    if !is_managed() {
        return None;
    }
    let engine = session::engine_binary().ok()?;
    Some(engine.parent()?.to_string_lossy().into_owned())
}

/// Why a tool call must not run, if so. Subagents act for the agent that
/// spawned them.
pub fn guard_tool(
    db: &crate::db::HcomDb,
    instance: &str,
    payload: &crate::hooks::HookPayload,
) -> Option<String> {
    if !is_managed() {
        return None;
    }
    let row = db.get_instance_full(instance).ok()??;
    let actor = row.parent_name.filter(|p| !p.is_empty());
    guard::check(
        actor.as_deref().unwrap_or(instance),
        &payload.tool_name,
        &payload.tool_input,
        payload.raw.get("cwd").and_then(|v| v.as_str()),
    )
}

/// Whether this executable was installed as part of Claude Duo.
pub fn is_bundled() -> bool {
    let name = format!("claude-duo{}", std::env::consts::EXE_SUFFIX);
    session::engine_binary().is_ok_and(|engine| engine.with_file_name(name).is_file())
}

/// Shared context to add when an agent's session starts or is compacted.
pub fn session_context(instance: &str) -> Option<String> {
    let project = Project::from_hcom_dir()?;
    let store = project.store().ok()?;
    let run = store.latest_run().ok()??;
    let slot = store.slot_of_instance(&run.id, instance).ok()??;
    prompts::session_context(&store, &run, slot).ok()
}

/// `hcom send` would sidestep the message budget.
pub fn refuse_send() -> Option<&'static str> {
    (std::env::var_os("HCOM_PROCESS_ID").is_some() && is_managed())
        .then_some("in Claude Duo, talk to your peer with: claude-duo say -- 'text'")
}

/// Stop the clock and the sessions; the conversations can be reopened.
fn pause(project: &Project, store: &Store, run: &Run, reason: &str) -> Result<()> {
    halt(project, store, run, RunStatus::Paused, reason)
}

fn halt(
    project: &Project,
    store: &Store,
    run: &Run,
    status: RunStatus,
    reason: &str,
) -> Result<()> {
    store.tx(|| {
        let secs = |key: &str| -> Result<f64> {
            Ok(store
                .kv_get(&format!("{key}:{}", run.id))?
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0))
        };
        if store.run(&run.id)?.status == RunStatus::Active {
            let spent = secs("active_secs")? + store::now() - secs("active_since")?;
            store.kv_set(&format!("active_secs:{}", run.id), &spent.to_string())?;
        }
        store.set_status(&run.id, status, reason)?;
        store.log(
            &run.id,
            "duo",
            "session",
            &format!("run {}: {reason}", status.as_str()),
        )
    })?;
    view::record_usage(project, store, run);
    session::kill(project, "all")
}

/// Start (or restart) counting active time.
fn start_clock(store: &Store, run: &Run) -> Result<()> {
    store.kv_set(
        &format!("active_since:{}", run.id),
        &store::now().to_string(),
    )
}
