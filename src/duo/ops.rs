//! The moves that touch git: starting a task, handing it in, merging it.

use anyhow::{Result, bail, ensure};

use super::checks::{self, Outcome};
use super::engine::{self, Duty};
use super::git::{self, Merge};
use super::project::Project;
use super::prompts;
use super::store::*;

pub struct Ctx {
    pub project: Project,
    pub store: Store,
    pub run_id: String,
    pub slot: Slot,
}

impl Ctx {
    pub fn run(&self) -> Result<Run> {
        self.store.run(&self.run_id)
    }

    fn wip_branch(&self) -> String {
        format!("duo/{}/wip-{}", self.run_id, self.slot.key())
    }

    /// Leave the agent's worktree clean and off any branch, so that the peer
    /// can check that branch out.
    fn leave_branch(&self) -> Result<()> {
        let tree = self.project.worktree(self.slot);
        git::park(&tree, &self.wip_branch())?;
        git::detach_at(&tree, "HEAD")
    }

    /// Everything `next` does: set the stage for the duty, then describe it.
    pub fn next(&self) -> Result<String> {
        super::session::set_waiting(&self.store, &self.run_id, self.slot, true)?;
        let run = self.run()?;
        let duty = engine::duty(&self.store, &run, self.slot)?;
        if duty.is_actionable() {
            super::session::set_waiting(&self.store, &run.id, self.slot, false)?;
        }
        let tree = self.project.worktree(self.slot);
        match &duty {
            Duty::Claim(id) => {
                let task = engine::claim(&self.store, &run.id, self.slot, id)?;
                let start = git::park(&tree, &self.wip_branch())
                    .and_then(|_| git::switch_to(&tree, &run.task_branch(&task.id), &run.head_sha));
                if let Err(error) = start {
                    engine::unclaim(&self.store, &run.id, &task.id)?;
                    return Err(error.context(format!("could not start {}", task.id)));
                }
            }
            Duty::Continue(id) | Duty::Fix(id) => {
                let branch = run.task_branch(id);
                let current = git::run(&tree, &["branch", "--show-current"])?;
                if current != branch {
                    git::park(&tree, &self.wip_branch())?;
                    git::switch_to(&tree, &branch, &run.head_sha)?;
                }
            }
            Duty::Review(id) => {
                let task = self.store.task(&run.id, id)?;
                let review = self.project.review_tree(self.slot);
                git::ensure_worktree(&self.project.repo, &review, &task.sha)?;
                git::run(&review, &["reset", "--hard", "--quiet"])?;
                git::detach_at(&review, &task.sha)?;
                // Approval is only accepted for a commit that was laid out here.
                self.store.kv_set(&self.seen_key(id), &task.sha)?;
            }
            Duty::Verify => {
                git::park(&tree, &self.wip_branch())?;
                git::detach_at(&tree, &run.head_sha)?;
            }
            _ => {}
        }
        // The claim changed the board; describe the state after it.
        let run = self.run()?;
        let mut out = self.updates(&run)?;
        out.push_str(&prompts::duty_text(
            &self.project,
            &self.store,
            &run,
            self.slot,
            &duty,
        )?);
        Ok(out)
    }

    fn seen_key(&self, task: &str) -> String {
        format!(
            "seen:{}:{}:{}",
            self.run_id,
            self.slot.key(),
            task.to_ascii_lowercase()
        )
    }

    /// What the peer did since this agent last looked, one line each.
    fn updates(&self, run: &Run) -> Result<String> {
        let seen = self.store.agent(&run.id, self.slot)?.seen_log;
        let entries = self.store.log_since(&run.id, seen)?;
        let Some(last) = entries.last() else {
            return Ok(String::new());
        };
        self.store.set_seen_log(&run.id, self.slot, last.id)?;
        let lines: Vec<String> = entries
            .iter()
            .filter(|e| {
                e.author != self.slot.key() && matches!(e.kind.as_str(), "progress" | "note")
            })
            .map(|e| format!("- {} {}", e.author.to_uppercase(), e.text))
            .collect();
        if lines.is_empty() {
            return Ok(String::new());
        }
        let skip = lines.len().saturating_sub(12);
        Ok(format!(
            "Since you last looked:\n{}\n\n",
            lines[skip..].join("\n")
        ))
    }

    /// Validate the branch, run the checks and hand the task to the peer.
    pub fn submit(&self, id: &str, summary: &str, dispute: bool) -> Result<String> {
        let run = self.run()?;
        let task = self.store.task(&run.id, id)?;
        ensure!(
            task.owner == Some(self.slot)
                && matches!(task.status, TaskStatus::Doing | TaskStatus::Changes),
            "{} is not in your hands (status {})",
            task.id,
            task.status.as_str()
        );
        ensure!(
            !summary.trim().is_empty(),
            "say what you did and how you tested it: claude-duo submit {} -- '...'",
            task.id
        );
        ensure!(
            !dispute || task.status == TaskStatus::Changes,
            "--dispute answers a review; {} has none pending",
            task.id
        );
        let tree = self.project.worktree(self.slot);
        let branch = run.task_branch(&task.id);
        ensure!(
            git::run(&tree, &["branch", "--show-current"])? == branch,
            "your worktree is not on {branch}. Run `claude-duo next`."
        );
        let dirty = git::dirty(&tree)?;
        ensure!(
            dirty.is_empty(),
            "uncommitted changes; commit them or add them to .gitignore:\n{}",
            dirty
                .iter()
                .take(15)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        let files = git::changed_files(&tree, &run.head_sha, "HEAD")?;
        ensure!(!files.is_empty(), "{branch} has no changes to review");
        let sha = git::head(&tree)?;
        ensure!(
            dispute || task.status != TaskStatus::Changes || sha != task.sha,
            "nothing changed since the last review. Fix it, or contest it with --dispute."
        );
        // The hard check behind the edit guard: the real diff, however made.
        for file in &files {
            engine::reserve(&self.store, &run.id, self.slot, file)?;
        }
        if !git::contains(&tree, &run.head_sha, "HEAD")
            && let Merge::Conflict(files) = git::merge(
                &tree,
                &run.head_sha,
                &format!("Merge integrated work into {}", task.id),
                false,
            )?
        {
            bail!(
                "conflicts with work merged meanwhile in {}. Run `git merge {}`, resolve, commit, and submit again.",
                files.join(", "),
                run.branch()
            );
        }
        let log = format!("{}-{}", run.id, task.id);
        if let Outcome::Failed { command, tail } =
            checks::verify(&self.project, &self.store, &run.config, &tree, &log)?
        {
            bail!(
                "checks failed, so {} stays with you.\n$ {command}\n{tail}\nFull log: {}",
                task.id,
                self.project.log_file(&format!("{log}.log")).display()
            );
        }
        let dirty = git::dirty(&tree)?;
        ensure!(
            dirty.is_empty(),
            "the checks changed or created files; commit or ignore them:\n{}",
            dirty
                .iter()
                .take(15)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        let summary = if dispute {
            format!("DISPUTES the review: {}", summary.trim())
        } else {
            summary.to_string()
        };
        let (sha, content) = (git::head(&tree)?, git::tree(&tree)?);
        // Off the branch first: once the board changes, the peer may need it.
        // If recording fails, `next` puts the agent back on it.
        self.leave_branch()?;
        engine::submitted(
            &self.store,
            &run.id,
            self.slot,
            &task.id,
            &sha,
            &content,
            &summary,
        )?;
        Ok(format!(
            "{} submitted; checks passed. {} reviews it. Run `claude-duo next`.",
            task.id,
            self.slot.other()
        ))
    }

    pub fn request_changes(&self, id: &str, feedback: &str) -> Result<String> {
        let task = engine::send_back(&self.store, &self.run_id, self.slot, id, feedback)?;
        Ok(match (task.status, task.owner) {
            (TaskStatus::Blocked, _) => {
                format!("{} is blocked: two owners, no agreement.", task.id)
            }
            (_, Some(owner)) if owner == self.slot => format!(
                "Review limit reached: {} is yours now. Make it right, starting from its branch.",
                task.id
            ),
            _ => format!("{} went back to {}.", task.id, self.slot.other()),
        } + " Run `claude-duo next`.")
    }

    /// Merge the reviewed commit into the integration branch, prove it there,
    /// and only then record it. The recorded head is the truth: whatever a
    /// crash or a stray commit left on the branch is reset first.
    pub fn approve_task(&self, id: &str, review: &str) -> Result<String> {
        ensure!(
            review.trim().chars().count() >= 15,
            "say what you verified: claude-duo approve {id} -- '...'"
        );
        let task = engine::reviewable(&self.store, &self.run_id, self.slot, id)?;
        ensure!(
            self.store.kv_get(&self.seen_key(&task.id))?.as_deref() == Some(&task.sha),
            "you have not looked at this version of {}. Run `claude-duo next` and review it first.",
            task.id
        );
        let _lock = self.project.lock("integrate")?;
        let run = self.run()?;
        let main = self.project.main_tree();
        git::ensure_worktree(&self.project.repo, &main, &run.head_sha)?;
        git::reset_branch(&main, &run.branch(), &run.head_sha)?;
        let author = task.owner.map_or("-".into(), |o| o.to_string());
        let message = format!(
            "{}: {}\n\n{}\n\nImplemented-by: {author}\nReviewed-by: {}",
            task.id, task.title, task.summary, self.slot
        );
        if let Merge::Conflict(files) = git::merge(&main, &task.sha, &message, true)? {
            let text = format!(
                "[merge] approved, but it conflicts with work merged meanwhile in {}. Run `git merge {}` on the task branch, resolve and submit again.",
                files.join(", "),
                run.branch()
            );
            return self.request_changes(&task.id, &text);
        }
        // Same content as the author's tested commit: no need to test twice.
        if git::tree(&main)? != task.tested_tree {
            let log = format!("{}-{}-merge", run.id, task.id);
            let outcome = checks::verify(&self.project, &self.store, &run.config, &main, &log);
            if !matches!(outcome, Ok(Outcome::Passed)) {
                git::reset_branch(&main, &run.branch(), &run.head_sha)?;
            }
            if let Outcome::Failed { command, tail } = outcome? {
                let text = format!(
                    "[merge] approved, but the checks fail once integrated.\n$ {command}\n{tail}"
                );
                return self.request_changes(&task.id, &text);
            }
        }
        let head = git::head(&main)?;
        if let Err(error) = engine::merged(&self.store, &run.id, self.slot, &task.id, &head, review)
        {
            git::reset_branch(&main, &run.branch(), &run.head_sha)?;
            return Err(error);
        }
        Ok(format!(
            "{} merged into {}. Run `claude-duo next`.",
            task.id,
            run.branch()
        ))
    }

    pub fn give_up(&self, id: &str, reason: &str) -> Result<String> {
        self.leave_task_branch(id)?;
        engine::give_up(&self.store, &self.run_id, self.slot, id, reason)?;
        Ok(format!("{id} handed back. Run `claude-duo next`."))
    }

    pub fn defer(&self, id: &str, until: &str) -> Result<String> {
        self.leave_task_branch(id)?;
        engine::defer(&self.store, &self.run_id, self.slot, id, until)?;
        Ok(format!("{id} waits for {until}. Run `claude-duo next`."))
    }

    /// Off the task's branch if that is where the worktree is.
    fn leave_task_branch(&self, id: &str) -> Result<()> {
        let tree = self.project.worktree(self.slot);
        let current = git::run(&tree, &["branch", "--show-current"])?;
        if current == self.run()?.task_branch(id) {
            self.leave_branch()?;
        }
        Ok(())
    }
}

/// Free an unreachable agent's tasks, keeping its uncommitted work.
pub fn release_agent(project: &Project, run: &Run, slot: Slot) -> Result<Vec<String>> {
    let ctx = Ctx {
        project: project.clone(),
        store: project.store()?,
        run_id: run.id.clone(),
        slot,
    };
    let holds_work = ctx.store.tasks(&run.id)?.iter().any(|t| {
        t.owner == Some(slot) && matches!(t.status, TaskStatus::Doing | TaskStatus::Changes)
    });
    if !holds_work {
        return Ok(Vec::new());
    }
    ctx.leave_branch()?;
    engine::release_agent(&ctx.store, &run.id, slot)
}

#[cfg(test)]
#[path = "ops_tests.rs"]
mod tests;
