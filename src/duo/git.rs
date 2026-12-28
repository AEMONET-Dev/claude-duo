//! The few git operations the protocol needs. The CLI runs them, not the
//! agents, so branches and worktrees are always where the board says.

use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context, Result, bail};

fn output(dir: &Path, args: &[&str]) -> Result<Output> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.longpaths=true",
            "-c",
            "advice.detachedHead=false",
        ])
        // Nobody is there to type a passphrase.
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        // An agent or a hook may run inside another repository's git command.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .stdin(std::process::Stdio::null());
    command.output().context("cannot run git; is it installed?")
}

/// Run git in `dir` and return its trimmed stdout.
pub fn run(dir: &Path, args: &[&str]) -> Result<String> {
    let out = output(dir, args)?;
    if !out.status.success() {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        bail!("git {} failed: {}", args.join(" "), text.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn succeeds(dir: &Path, args: &[&str]) -> bool {
    output(dir, args).is_ok_and(|out| out.status.success())
}

pub fn head(dir: &Path) -> Result<String> {
    run(dir, &["rev-parse", "HEAD"])
}

pub fn tree(dir: &Path) -> Result<String> {
    run(dir, &["rev-parse", "HEAD^{tree}"])
}

/// Uncommitted paths, untracked ones included, ignored ones not.
pub fn dirty(dir: &Path) -> Result<Vec<String>> {
    Ok(run(dir, &["status", "--porcelain"])?
        .lines()
        .map(|line| line.trim().to_string())
        .collect())
}

pub fn branch_exists(dir: &Path, branch: &str) -> bool {
    succeeds(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
}

/// Files that differ between `base` and `tip` since they diverged.
pub fn changed_files(dir: &Path, base: &str, tip: &str) -> Result<Vec<String>> {
    let range = format!("{base}...{tip}");
    let out = run(dir, &["diff", "--name-only", "--no-renames", "-z", &range])?;
    Ok(out
        .split('\0')
        .filter(|f| !f.is_empty())
        .map(str::to_string)
        .collect())
}

/// Make `path` a worktree of `repo` detached at `sha`, reusing it if present.
pub fn ensure_worktree(repo: &Path, path: &Path, sha: &str) -> Result<()> {
    if path.join(".git").exists() && succeeds(path, &["rev-parse", "--git-dir"]) {
        return Ok(());
    }
    if path.exists() && std::fs::read_dir(path)?.next().is_some() {
        bail!(
            "{} exists but is not a worktree; move it away and try again",
            path.display()
        );
    }
    run(repo, &["worktree", "prune"])?;
    let path = path.to_string_lossy();
    run(repo, &["worktree", "add", "--detach", &path, sha])?;
    Ok(())
}

/// Commit whatever is lying around so that switching away loses nothing.
/// Detached leftovers go to `fallback`.
pub fn park(dir: &Path, fallback: &str) -> Result<bool> {
    if succeeds(dir, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]) {
        run(dir, &["merge", "--abort"])?;
    }
    if dirty(dir)?.is_empty() {
        return Ok(false);
    }
    if !succeeds(dir, &["symbolic-ref", "--quiet", "HEAD"]) {
        run(dir, &["switch", "-C", fallback])?;
    }
    run(dir, &["add", "--all"])?;
    run(
        dir,
        &["commit", "--no-verify", "-m", "wip: parked by Claude Duo"],
    )?;
    Ok(true)
}

/// Put the worktree on `branch`, creating it at `start` if it is new.
pub fn switch_to(dir: &Path, branch: &str, start: &str) -> Result<()> {
    if branch_exists(dir, branch) {
        run(dir, &["switch", branch])?;
    } else {
        run(dir, &["switch", "-c", branch, start])?;
    }
    Ok(())
}

pub fn detach_at(dir: &Path, sha: &str) -> Result<()> {
    run(dir, &["switch", "--detach", sha])?;
    Ok(())
}

pub fn contains(dir: &Path, ancestor: &str, tip: &str) -> bool {
    succeeds(dir, &["merge-base", "--is-ancestor", ancestor, tip])
}

pub enum Merge {
    Clean,
    Conflict(Vec<String>),
}

/// Merge `what` into the current branch; a conflict is undone and reported.
pub fn merge(dir: &Path, what: &str, message: &str, no_ff: bool) -> Result<Merge> {
    let mut args = vec!["merge", "--no-edit", "--no-verify", "-m", message];
    if no_ff {
        args.push("--no-ff");
    }
    args.push(what);
    let result = run(dir, &args);
    let Err(error) = result else {
        return Ok(Merge::Clean);
    };
    let files = run(dir, &["diff", "--name-only", "--diff-filter=U"])?;
    if files.is_empty() {
        let _ = run(dir, &["merge", "--abort"]);
        return Err(error);
    }
    run(dir, &["merge", "--abort"])?;
    Ok(Merge::Conflict(files.lines().map(str::to_string).collect()))
}

/// Force the integration worktree to `branch` at exactly `sha`.
pub fn reset_branch(dir: &Path, branch: &str, sha: &str) -> Result<()> {
    if succeeds(dir, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]) {
        run(dir, &["merge", "--abort"])?;
    }
    run(dir, &["reset", "--hard", "--quiet"])?;
    run(dir, &["clean", "-fdq"])?;
    run(dir, &["switch", "-C", branch, sha])?;
    Ok(())
}
