//! The two Claude Code accounts. Each one lives in its own
//! `CLAUDE_CONFIG_DIR`, which Claude Code keys its credentials by, so both
//! stay signed in at once. Claude Duo never reads or copies credentials.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::project::{duo_home, plain};
use super::store::Slot;

/// Stands for Claude Code's normal sign-in, used with no `CLAUDE_CONFIG_DIR`.
pub const DEFAULT_DIR: &str = "default";

/// Variables that would sign both agents in as the same account.
pub const SHARED_AUTH_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

#[derive(Debug, Default, Serialize, Deserialize)]
struct Accounts {
    #[serde(default)]
    dirs: BTreeMap<String, String>,
}

fn file() -> PathBuf {
    duo_home().join("accounts.json")
}

fn load() -> Result<Accounts> {
    match std::fs::read_to_string(file()) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("{} is not valid JSON", file().display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Accounts::default()),
        Err(e) => Err(e.into()),
    }
}

/// `CLAUDE_CONFIG_DIR` of the account, or `None` for the default sign-in.
pub fn config_dir(slot: Slot) -> Result<Option<PathBuf>> {
    Ok(match load()?.dirs.get(slot.key()).map(String::as_str) {
        Some(DEFAULT_DIR) => None,
        Some(dir) => Some(PathBuf::from(dir)),
        None => Some(duo_home().join("accounts").join(slot.key())),
    })
}

/// Point an account at an existing config dir.
pub fn set_dir(slot: Slot, dir: &str) -> Result<()> {
    let value = if dir == DEFAULT_DIR {
        dir.to_string()
    } else {
        let path = std::path::absolute(dir)?;
        if !path.is_dir() {
            bail!("{} is not a directory", path.display());
        }
        path.to_string_lossy().into_owned()
    };
    let mut accounts = load()?;
    accounts.dirs.insert(slot.key().into(), value);
    std::fs::create_dir_all(duo_home())?;
    crate::paths::atomic_write_io(&file(), &serde_json::to_string_pretty(&accounts)?)?;
    Ok(())
}

/// Give `command` this account's environment and nothing of the other's.
pub fn apply_env(command: &mut Command, slot: Slot) -> Result<()> {
    match config_dir(slot)? {
        Some(dir) => {
            std::fs::create_dir_all(&dir)?;
            crate::sys::fs::set_private_dir(&dir)?;
            command.env("CLAUDE_CONFIG_DIR", dir);
        }
        None => {
            command.env_remove("CLAUDE_CONFIG_DIR");
        }
    }
    for var in SHARED_AUTH_VARS {
        command.env_remove(var);
    }
    Ok(())
}

/// Path of the `claude` executable, as hcom resolves it.
pub fn claude_binary() -> Result<String> {
    crate::terminal::which_bin("claude").context(
        "Claude Code is not installed or not on PATH. See https://code.claude.com/docs/en/setup",
    )
}

fn claude(slot: Slot, args: &[&str]) -> Result<Command> {
    let mut command = Command::new(claude_binary()?);
    command.args(args);
    apply_env(&mut command, slot)?;
    Ok(command)
}

pub fn login(slot: Slot, extra: &[String]) -> Result<()> {
    let mut command = claude(slot, &["auth", "login"])?;
    command.args(extra);
    if !command.status()?.success() {
        bail!("sign-in for account {slot} did not finish");
    }
    Ok(())
}

pub fn logout(slot: Slot) -> Result<()> {
    if !claude(slot, &["auth", "logout"])?.status()?.success() {
        bail!("sign-out for account {slot} failed");
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Identity {
    pub signed_in: bool,
    /// E-mail when known, else the sign-in method.
    pub label: String,
    /// Comparable identity, when Claude Code reports one.
    pub key: Option<String>,
}

pub fn identity(slot: Slot) -> Result<Identity> {
    let out = claude(slot, &["auth", "status", "--json"])?.output()?;
    let status: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    let text = |key: &str| {
        status[key]
            .as_str()
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    Ok(Identity {
        signed_in: status["loggedIn"].as_bool().unwrap_or(false),
        label: text("email")
            .or_else(|| text("authMethod"))
            .unwrap_or_else(|| "unknown".into()),
        // One person can belong to two organizations with the same e-mail.
        key: text("email").map(|e| format!("{e}|{}", text("orgId").unwrap_or_default())),
    })
}

/// Both accounts must be signed in, and be two different ones.
pub fn check_pair(allow_same: bool) -> Result<[Identity; 2]> {
    if config_dir(Slot::A)? == config_dir(Slot::B)? {
        bail!("accounts A and B share one config dir; give each its own (claude-duo accounts)");
    }
    let pair = [identity(Slot::A)?, identity(Slot::B)?];
    for (slot, id) in Slot::BOTH.iter().zip(&pair) {
        if !id.signed_in {
            bail!(
                "account {slot} is not signed in. Run: claude-duo login {}",
                slot.key()
            );
        }
    }
    if !allow_same && pair[0].key.is_some() && pair[0].key == pair[1].key {
        bail!(
            "A and B are the same account ({}). Sign in to another one with `claude-duo login b`, or pass --same-account.",
            pair[0].label
        );
    }
    Ok(pair)
}

/// Accept first-run screens nobody will see in a background session:
/// onboarding, and trust for Claude Duo's own worktrees of the user's repo.
pub fn prepare_unattended(slot: Slot, worktrees: &[PathBuf]) -> Result<()> {
    let path = match config_dir(slot)? {
        Some(dir) => dir.join(".claude.json"),
        None => crate::runtime_env::tool_home().join(".claude.json"),
    };
    let mut state: Value = match std::fs::read_to_string(&path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)
            .with_context(|| format!("{} is not valid JSON", path.display()))?,
        _ => json!({}),
    };
    if !merge_trust(&mut state, worktrees)? {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::paths::atomic_write_io(&path, &serde_json::to_string_pretty(&state)?)?;
    crate::sys::fs::set_private(&path)?;
    Ok(())
}

/// Returns whether anything changed; every other field is left alone.
fn merge_trust(state: &mut Value, worktrees: &[PathBuf]) -> Result<bool> {
    let before = state.clone();
    let root = state
        .as_object_mut()
        .context("Claude Code's state file is not a JSON object")?;
    root.insert("hasCompletedOnboarding".into(), json!(true));
    let projects = root
        .entry("projects")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("'projects' in Claude Code's state file is not an object")?;
    for tree in worktrees {
        let entry = projects
            .entry(trust_key(tree))
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("a project in Claude Code's state file is not an object")?;
        entry.insert("hasTrustDialogAccepted".into(), json!(true));
    }
    Ok(before != *state)
}

/// Claude Code keys projects by their resolved path with forward slashes.
fn trust_key(path: &Path) -> String {
    let path = path
        .canonicalize()
        .map(|p| plain(&p))
        .unwrap_or_else(|_| path.to_path_buf());
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_only_adds_our_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().to_path_buf();
        let mut state = json!({
            "userID": "u",
            "projects": {"/other": {"hasTrustDialogAccepted": false, "x": 1}}
        });
        assert!(merge_trust(&mut state, std::slice::from_ref(&tree)).unwrap());
        assert_eq!(state["userID"], "u");
        assert_eq!(state["projects"]["/other"]["hasTrustDialogAccepted"], false);
        assert_eq!(
            state["projects"][trust_key(&tree)]["hasTrustDialogAccepted"],
            true
        );
        assert!(
            !merge_trust(&mut state, &[tree]).unwrap(),
            "second time is a no-op"
        );
        assert!(merge_trust(&mut json!([]), &[]).is_err());
    }
}
