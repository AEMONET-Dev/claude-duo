//! Launching, resuming, waking and stopping the two agents through hcom.

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::project::Project;
use super::store::*;
use super::{accounts, checks, git, prompts};
use crate::db::HcomDb;
use crate::messages::{MessageEnvelope, MessageIntent};
use crate::shared::{SenderIdentity, SenderKind};

/// This executable: the hcom engine that carries the `duo` command.
pub fn engine_binary() -> Result<PathBuf> {
    Ok(super::project::canonical(&std::env::current_exe()?))
}

/// An hcom command scoped to the project's own hcom state.
pub fn hcom(project: &Project, args: &[&str]) -> Result<Command> {
    let mut command = Command::new(engine_binary()?);
    command
        .args(args)
        .env("HCOM_DIR", project.hcom_dir())
        .current_dir(&project.dir);
    // The caller may itself be an agent of another hcom network.
    for var in crate::shared::constants::HCOM_IDENTITY_VARS {
        command.env_remove(var);
    }
    Ok(command)
}

/// Configure the project's hcom once: Claude Duo brings its own instructions,
/// and hcom's (~700 tokens per session) would only compete with them.
pub fn configure_hcom(project: &Project) -> Result<()> {
    std::fs::create_dir_all(project.hcom_dir())?;
    for (key, value) in [("bootstrap_exclude", "all"), ("auto_subscribe", "")] {
        let out = hcom(project, &["config", key, value])?.output()?;
        ensure!(
            out.status.success(),
            "cannot configure hcom ({key}): {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Bring every worktree to `sha`, parking leftovers of earlier runs.
pub fn prepare_worktrees(project: &Project, run: &Run) -> Result<()> {
    let main = project.main_tree();
    git::ensure_worktree(&project.repo, &main, &run.head_sha)?;
    git::reset_branch(&main, &run.branch(), &run.head_sha)?;
    for slot in Slot::BOTH {
        let tree = project.worktree(slot);
        git::ensure_worktree(&project.repo, &tree, &run.head_sha)?;
        git::park(&tree, &format!("duo/{}/wip-{}", run.id, slot.key()))?;
        git::detach_at(&tree, &run.head_sha)?;
        accounts::prepare_unattended(slot, &[tree])?;
    }
    Ok(())
}

fn settings(config: &RunConfig) -> Value {
    // `submit` and `approve` run the checks inside one tool call.
    let timeout = (config.check_timeout_secs * 2 + 120) * 1000;
    let mut settings = json!({
        "env": {
            "BASH_DEFAULT_TIMEOUT_MS": timeout.to_string(),
            "BASH_MAX_TIMEOUT_MS": timeout.to_string(),
        },
        "permissions": {"allow": ["Bash(claude-duo:*)", "PowerShell(claude-duo:*)"]},
    });
    // The user gave this consent to `start --accept-risk`; nobody is there to
    // give it again in each session.
    if config.permission_mode == "bypassPermissions" {
        settings["skipDangerousModePermissionPrompt"] = json!(true);
    }
    settings
}

fn claude_args(project: &Project, run: &Run, slot: Slot) -> Result<Vec<String>> {
    // In a file, because npm's launcher on Windows is a batch script, and
    // those cut the command line at the first line break.
    let prompt = project.dir.join(format!("prompt-{}.md", slot.key()));
    std::fs::write(&prompt, prompts::system_prompt(project, slot))?;
    let config = &run.config;
    let mut args = vec![
        "--append-system-prompt-file".to_string(),
        prompt.to_string_lossy().into_owned(),
        "--settings".to_string(),
        settings(config).to_string(),
        "--permission-mode".to_string(),
        config.permission_mode.clone(),
    ];
    let model = match slot {
        Slot::A => &config.model_a,
        Slot::B => &config.model_b,
    };
    if !model.is_empty() {
        args.extend(["--model".to_string(), model.clone()]);
    }
    args.extend(config.claude_args.iter().cloned());
    Ok(args)
}

fn run_json(mut command: Command, what: &str) -> Result<Value> {
    let out = command.output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let value = text
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .or_else(|| serde_json::from_str(&text).ok());
    match value {
        Some(value) if out.status.success() => Ok(value),
        _ => bail!(
            "{what} failed: {}{}",
            String::from_utf8_lossy(&out.stderr).trim(),
            text.trim()
        ),
    }
}

/// Start a new session for `slot`. All context comes from the shared state.
pub fn launch(project: &Project, store: &Store, run: &Run, slot: Slot) -> Result<String> {
    let tree = project.worktree(slot);
    let tree = tree.to_string_lossy();
    let mut args = vec!["claude", "--json", "--tag", slot.key(), "--dir", &tree];
    if run.config.terminal.is_empty() {
        args.push("--headless");
    } else {
        args.extend(["--terminal", &run.config.terminal]);
    }
    args.extend(["--hcom-prompt", prompts::FIRST_PROMPT]);
    let extra = claude_args(project, run, slot)?;
    args.extend(extra.iter().map(String::as_str));
    let mut command = hcom(project, &args)?;
    accounts::apply_env(&mut command, slot)?;
    let result = run_json(command, &format!("starting agent {slot}"))?;
    let name = result["names"][0]
        .as_str()
        .with_context(|| format!("hcom did not report the new agent: {result}"))?
        .to_string();
    store.set_instance(&run.id, slot, &name)?;
    store.log(
        &run.id,
        "duo",
        "session",
        &format!("started agent {slot} ({name})"),
    )?;
    Ok(name)
}

/// Reopen the agent's conversation, or start afresh if that is not possible.
pub fn revive(project: &Project, store: &Store, run: &Run, slot: Slot) -> Result<()> {
    store.bump_restarts(&run.id, slot)?;
    let name = store.agent(&run.id, slot)?.instance;
    if !name.is_empty() {
        let mut args = vec![
            "r",
            name.as_str(),
            "--json",
            "--hcom-prompt",
            prompts::FIRST_PROMPT,
        ];
        if run.config.terminal.is_empty() {
            args.push("--headless");
        }
        let mut command = hcom(project, &args)?;
        accounts::apply_env(&mut command, slot)?;
        match run_json(command, "resuming") {
            Ok(_) => {
                return store.log(&run.id, "duo", "session", &format!("resumed agent {slot}"));
            }
            Err(error) => store.log(
                &run.id,
                "duo",
                "session",
                &format!("could not resume {slot}, starting a new session: {error:#}"),
            )?,
        }
        // Never two sessions for one agent.
        kill(project, &name)?;
    }
    launch(project, store, run, slot).map(|_| ())
}

pub fn kill(project: &Project, name: &str) -> Result<()> {
    if !name.is_empty() {
        hcom(project, &["kill", name, "--json"])?.output()?;
    }
    Ok(())
}

/// Deliver a message to one agent's session, waking it if idle.
pub fn message(db: &HcomDb, from: &str, kind: SenderKind, to: &str, text: &str) -> Result<()> {
    let sender = SenderIdentity {
        kind,
        name: from.into(),
        instance_data: None,
        session_id: None,
    };
    let envelope = MessageEnvelope {
        intent: Some(MessageIntent::Inform),
        ..Default::default()
    };
    crate::commands::send::send_message(
        db,
        &sender,
        text,
        Some(&envelope),
        Some(&[to.to_string()]),
    )
    .map_err(anyhow::Error::msg)?;
    Ok(())
}

fn waiting_key(run: &str, slot: Slot) -> String {
    format!("waiting:{run}:{}", slot.key())
}

/// Remember whether `next` told the agent to wait. Set before its duty is
/// worked out, so that a peer moving at the same moment never misses it.
pub fn set_waiting(store: &Store, run_id: &str, slot: Slot, waiting: bool) -> Result<()> {
    store.kv_set(&waiting_key(run_id, slot), if waiting { "1" } else { "" })
}

/// If `slot` sits idle, or is about to, while the board has work for it, tell
/// it. A busy agent is left alone: it finds out when it calls `next`.
pub fn wake_if_idle(project: &Project, store: &Store, run_id: &str, slot: Slot) -> Result<bool> {
    let run = store.run(run_id)?;
    let duty = super::engine::duty(store, &run, slot)?;
    let name = store.agent(run_id, slot)?.instance;
    if name.is_empty() || !duty.is_actionable() {
        return Ok(false);
    }
    let db = project.hcom_db()?;
    let waiting = store
        .kv_get(&waiting_key(run_id, slot))?
        .is_some_and(|v| !v.is_empty());
    if !(waiting || db.is_idle(&name)) || db.has_pending(&name) {
        return Ok(false);
    }
    message(
        &db,
        "duo",
        SenderKind::System,
        &name,
        &prompts::wake_text(&duty),
    )?;
    Ok(true)
}

/// Settings a run gets when the user gives none.
pub fn default_checks(project: &Project, config: &mut RunConfig) {
    if config.checks.is_empty() {
        let (setup, found) = checks::detect(&project.repo);
        config.checks = found;
        if config.setup.is_empty() {
            config.setup = setup;
        }
    }
}
