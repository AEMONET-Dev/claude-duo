//! PreToolUse guard for duo agents: no edits before there is a plan, none
//! outside the agent's own worktree, none on files the peer has reserved.
//!
//! It is the early warning, with an answer the agent can act on. The hard
//! line is `claude-duo submit`, which checks the real diff again, so edits
//! made through the shell do not slip past.

use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::engine;
use super::project::{Project, canonical};
use super::store::*;

/// Git commands that reach beyond the agent's own branch: worktrees and the
/// stash are shared between checkouts, and publishing is the user's call.
static SHARED_GIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)(?:^|[\s;&|(])git(?:\s+-{1,2}\S+(?:\s+[^-\s]\S*)?)*\s+(push|worktree|stash|update-ref)\b")
        .unwrap()
});

fn is_edit(tool: &str) -> bool {
    matches!(tool, "Edit" | "Write" | "MultiEdit" | "NotebookEdit")
}

/// Resolve `.`/`..` and symlinks of the part that exists.
fn resolve(path: &Path, cwd: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for part in cwd.join(path).components() {
        match part {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            other => clean.push(other),
        }
    }
    let mut missing = Vec::new();
    let mut existing = clean.as_path();
    while !existing.exists() {
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            break;
        };
        missing.push(name.to_os_string());
        existing = parent;
    }
    let mut full = canonical(existing);
    full.extend(missing.into_iter().rev());
    full
}

/// `Some(reason)` when the tool call must not run.
pub fn check(instance: &str, tool: &str, input: &Value, cwd: Option<&str>) -> Option<String> {
    let edit = is_edit(tool);
    if !edit && !matches!(tool, "Bash" | "PowerShell") {
        return None;
    }
    let project = Project::from_hcom_dir()?;
    let store = project.store().ok()?;
    let run = store.latest_run().ok()??;
    let slot = store.slot_of_instance(&run.id, instance).ok()??;
    let verdict = if edit {
        let path = ["file_path", "notebook_path"]
            .iter()
            .find_map(|key| input.get(key).and_then(Value::as_str))?;
        check_edit(&project, &store, &run, slot, path, cwd)
    } else {
        check_shell(input.get("command").and_then(Value::as_str)?)
    };
    verdict.err().map(|e| format!("[duo] {e:#}"))
}

fn check_shell(command: &str) -> anyhow::Result<()> {
    if let Some(found) = SHARED_GIT.captures(command) {
        anyhow::bail!(
            "`git {}` is off limits: it affects your peer or the user. Commit on your task branch; `claude-duo submit` does the rest.",
            &found[1]
        );
    }
    Ok(())
}

fn check_edit(
    project: &Project,
    store: &Store,
    run: &Run,
    slot: Slot,
    path: &str,
    cwd: Option<&str>,
) -> anyhow::Result<()> {
    let tree = canonical(&project.worktree(slot));
    let path = resolve(Path::new(path), Path::new(cwd.unwrap_or(".")));
    let Ok(relative) = path.strip_prefix(&tree) else {
        let foreign = [canonical(&project.dir), canonical(&project.repo)];
        anyhow::ensure!(
            !foreign.iter().any(|root| path.starts_with(root)),
            "{} is not in your worktree. Edit only under {}.",
            path.display(),
            tree.display()
        );
        // Scratch files elsewhere are the agent's own business.
        return Ok(());
    };
    anyhow::ensure!(
        run.status == RunStatus::Active,
        "the run is {}. End your turn.",
        run.status.as_str()
    );
    anyhow::ensure!(
        run.phase == Phase::Work,
        "no edits in the {} phase: implementation starts once both of you agree on a plan and you hold a task. Run `claude-duo next`.",
        run.phase.as_str()
    );
    engine::reserve(store, &run.id, slot, &relative.to_string_lossy()).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_guard_blocks_only_shared_git_commands() {
        for bad in [
            "git push",
            "cd x && git push origin main",
            "git -C /tmp/x stash pop",
            "git --no-pager -c a=b worktree add y",
            "(git update-ref HEAD x)",
        ] {
            assert!(check_shell(bad).is_err(), "{bad}");
        }
        for fine in [
            "git commit -m 'push button'",
            "git log --oneline",
            "git merge duo/x/main",
            "grep push file",
            "npm run git-push-docs",
            "git add src/stash.rs",
        ] {
            assert!(check_shell(fine).is_ok(), "{fine}");
        }
    }

    #[test]
    fn resolve_handles_dots_and_files_that_do_not_exist_yet() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical(dir.path());
        assert_eq!(
            resolve(Path::new("a/../b/new.txt"), dir.path()),
            root.join("b").join("new.txt")
        );
        assert_eq!(
            resolve(Path::new("../x"), &root.join("sub")),
            root.join("x")
        );
    }
}
