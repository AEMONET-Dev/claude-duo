//! Keeps a run alive without spending tokens: a plain loop that revives dead
//! sessions, nudges idle ones, frees abandoned work and enforces the limits.
//!
//! It holds no state the run depends on. If it dies, the agents carry on by
//! themselves, and `claude-duo watch` picks the supervision up again.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;

use super::engine::{self, Duty};
use super::project::Project;
use super::store::*;
use super::{ops, session};
use crate::db::{HcomDb, InstanceRow};
use crate::shared::{ST_ACTIVE, ST_BLOCKED, ST_INACTIVE, ST_LISTENING};

/// Seconds idle with pending work before each successive nudge.
const NUDGE_AFTER: [f64; 5] = [20.0, 60.0, 180.0, 600.0, 1800.0];
/// Nudges ignored before the session is reopened, and before giving up.
const NUDGES_BEFORE_RESTART: usize = 3;
const NUDGES_BEFORE_PAUSE: usize = 6;
/// Same, while Claude reports a usage limit or an outage: only time helps.
const RETRY_AFTER: [f64; 4] = [60.0, 300.0, 900.0, 1800.0];
const RESTART_AFTER: [f64; 5] = [0.0, 15.0, 60.0, 300.0, 900.0];
/// Restarts in a row without progress before the run is paused.
const MAX_RESTARTS: usize = 6;
/// A session in one single tool call for this long, beyond the time the
/// checks may take, is considered hung.
const HUNG_SECS: f64 = 1800.0;
const USAGE_EVERY: f64 = 60.0;

/// How a session looks from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Health {
    Busy,
    Idle,
    /// Turn ended by an API error such as a usage limit.
    Failing,
    /// Waiting for a person to answer a permission prompt.
    Blocked,
    Gone,
}

fn health(row: Option<&InstanceRow>) -> Health {
    match row {
        None => Health::Gone,
        // Just launched and not connected yet.
        Some(row) if row.status_context == "new" && now() - row.created_at < 120.0 => Health::Busy,
        Some(row) => match row.status.as_str() {
            ST_ACTIVE => Health::Busy,
            ST_LISTENING => Health::Idle,
            // A denied call is not a prompt: the agent goes on by itself.
            ST_BLOCKED if row.status_context.starts_with("denied:") => Health::Busy,
            ST_BLOCKED => Health::Blocked,
            ST_INACTIVE if row.status_context.starts_with("failure:") => Health::Failing,
            ST_INACTIVE => Health::Gone,
            _ => Health::Busy,
        },
    }
}

#[derive(Default)]
struct Watch {
    /// Duty and progress mark the counters below refer to.
    episode: (String, i64),
    nudges: usize,
    restarts: usize,
    last_action: f64,
    /// Since when the session has been unusable.
    down_since: Option<f64>,
    told_blocked: bool,
}

fn step(delays: &[f64], count: usize) -> f64 {
    delays[count.min(delays.len() - 1)]
}

pub struct Supervisor<'a> {
    project: &'a Project,
    store: Store,
    run_id: String,
    watch: [Watch; 2],
    usage_at: f64,
    printed: i64,
    quiet: bool,
}

impl<'a> Supervisor<'a> {
    pub fn new(project: &'a Project, run_id: &str, from_log: i64, quiet: bool) -> Result<Self> {
        Ok(Self {
            project,
            store: project.store()?,
            run_id: run_id.into(),
            watch: Default::default(),
            usage_at: now(),
            printed: from_log,
            quiet,
        })
    }

    fn say(&self, text: &str) -> Result<()> {
        self.store.log(&self.run_id, "duo", "session", text)
    }

    /// Print what happened since the last tick.
    fn print_log(&mut self) -> Result<()> {
        for entry in self.store.log_since(&self.run_id, self.printed)? {
            self.printed = entry.id;
            if !self.quiet {
                println!("{}", super::view::log_line(&entry));
            }
        }
        Ok(())
    }

    /// Supervise until the run stops being active or the user interrupts.
    pub fn run(&mut self) -> Result<RunStatus> {
        let stop = Arc::new(AtomicBool::new(false));
        crate::sys::signal::register_int(&stop);
        crate::sys::signal::register_term(&stop);
        let mut failures = 0;
        loop {
            // A busy database or a slow disk must not end the supervision.
            match self.tick() {
                Ok(status) if status != RunStatus::Active => {
                    self.print_log()?;
                    return Ok(status);
                }
                Ok(_) => failures = 0,
                Err(error) if failures < 20 => {
                    failures += 1;
                    crate::log::log_warn("duo", "supervisor.tick", &format!("{error:#}"));
                }
                Err(error) => return Err(error),
            }
            self.print_log()?;
            for _ in 0..20 {
                if stop.load(Ordering::Relaxed) {
                    return Ok(RunStatus::Active);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    fn tick(&mut self) -> Result<RunStatus> {
        let run = self.store.run(&self.run_id)?;
        if run.status != RunStatus::Active {
            return Ok(run.status);
        }
        if let Some(reason) = self.over_limit(&run)? {
            super::pause(self.project, &self.store, &run, &reason)?;
            return Ok(RunStatus::Paused);
        }
        let db = self.project.hcom_db()?;
        crate::instance_lifecycle::reap_dead_processes_throttled(&db);
        for slot in Slot::BOTH {
            if let Some(reason) = self.tend(&db, &run, slot)? {
                super::pause(self.project, &self.store, &run, &reason)?;
                return Ok(RunStatus::Paused);
            }
        }
        Ok(RunStatus::Active)
    }

    /// Look after one agent. `Some(reason)` when the run cannot go on.
    fn tend(&mut self, db: &HcomDb, run: &Run, slot: Slot) -> Result<Option<String>> {
        let agent = self.store.agent(&run.id, slot)?;
        let row = db.get_instance_full(&agent.instance)?;
        let duty = engine::duty(&self.store, run, slot)?;
        let (progress, _) = self.store.last_progress(&run.id)?;
        let now = now();
        let index = slot as usize;

        let episode = (duty.key(), progress);
        if self.watch[index].episode != episode {
            self.watch[index].episode = episode;
            self.watch[index].nudges = 0;
            self.watch[index].restarts = 0;
        }

        let state = health(row.as_ref());
        if !matches!(state, Health::Gone | Health::Blocked | Health::Failing) {
            self.watch[index].down_since = None;
            self.watch[index].told_blocked = false;
        } else {
            let since = *self.watch[index].down_since.get_or_insert(now);
            if now - since > run.config.lease_secs as f64 {
                ops::release_agent(self.project, run, slot)?;
            }
        }
        // A row starts without a status time.
        let since_status = row
            .as_ref()
            .map_or(0.0, |r| now - r.created_at.max(r.status_time as f64));

        match state {
            Health::Busy => {
                let limit = HUNG_SECS + 2.0 * run.config.check_timeout_secs as f64;
                if since_status > limit && now - self.watch[index].last_action > limit {
                    self.say(&format!("agent {slot} looks hung; reopening its session"))?;
                    self.reopen(run, slot, &agent.instance, now)?;
                }
            }
            Health::Blocked => {
                if !self.watch[index].told_blocked {
                    self.watch[index].told_blocked = true;
                    let (context, detail) = row
                        .map(|r| (r.status_context, r.status_detail))
                        .unwrap_or_default();
                    let what = if context == "launch_blocked" {
                        "is stopped at a startup screen".to_string()
                    } else {
                        format!("waits for a permission: {detail}")
                    };
                    self.say(&format!(
                        "agent {slot} {what}. See it with `claude-duo screen {}`",
                        slot.key()
                    ))?;
                }
            }
            Health::Gone => {
                let watch = &self.watch[index];
                if watch.restarts >= MAX_RESTARTS {
                    return Ok(Some(format!(
                        "agent {slot} dies on every start; check `claude-duo doctor`"
                    )));
                }
                if now - watch.last_action >= step(&RESTART_AFTER, watch.restarts) {
                    self.say(&format!("agent {slot} is gone; bringing it back"))?;
                    // Its session is over, but its process may still be dying.
                    self.reopen(run, slot, &agent.instance, now)?;
                }
            }
            Health::Idle | Health::Failing if duty.is_actionable() => {
                let failing = state == Health::Failing;
                let watch = &self.watch[index];
                let nudges = watch.nudges;
                let delay = step(if failing { &RETRY_AFTER } else { &NUDGE_AFTER }, nudges);
                // `since_status` counts whole seconds; `last_action` covers
                // nudges that did not even change the status.
                if since_status < delay || now - watch.last_action < delay {
                    return Ok(None);
                }
                if !failing && nudges >= NUDGES_BEFORE_PAUSE {
                    return Ok(Some(format!(
                        "agent {slot} does not react to: {}",
                        duty.key()
                    )));
                }
                if !failing && nudges == NUDGES_BEFORE_RESTART {
                    self.say(&format!(
                        "agent {slot} ignores its work; reopening its session"
                    ))?;
                    self.reopen(run, slot, &agent.instance, now)?;
                } else {
                    if failing && nudges == 0 {
                        let what = row.map(|r| r.status_detail).unwrap_or_default();
                        self.say(&format!(
                            "agent {slot} hit an API error ({what}); retrying later"
                        ))?;
                    }
                    self.nudge(db, &agent.instance, &duty)?;
                }
                self.watch[index].nudges += 1;
                self.watch[index].last_action = now;
            }
            Health::Idle | Health::Failing => {}
        }
        Ok(None)
    }

    fn nudge(&self, db: &HcomDb, instance: &str, duty: &Duty) -> Result<()> {
        session::message(
            db,
            "duo",
            crate::shared::SenderKind::System,
            instance,
            &super::prompts::wake_text(duty),
        )
    }

    fn reopen(&mut self, run: &Run, slot: Slot, kill: &str, now: f64) -> Result<()> {
        let watch = &mut self.watch[slot as usize];
        watch.restarts += 1;
        watch.last_action = now;
        super::view::record_usage(self.project, &self.store, run);
        session::kill(self.project, kill)?;
        if let Err(error) = session::revive(self.project, &self.store, run, slot) {
            self.say(&format!("could not start agent {slot}: {error:#}"))?;
        }
        Ok(())
    }

    fn over_limit(&mut self, run: &Run) -> Result<Option<String>> {
        let spent = self
            .store
            .kv_get(&format!("active_secs:{}", run.id))?
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0);
        let resumed = self
            .store
            .kv_get(&format!("active_since:{}", run.id))?
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(run.created_at);
        let hours = (spent + now() - resumed) / 3600.0;
        if run.config.max_hours > 0.0 && hours > run.config.max_hours {
            return Ok(Some(format!(
                "time limit of {} h reached (raise it with `claude-duo resume --max-hours N`)",
                run.config.max_hours
            )));
        }
        if run.config.max_output_tokens > 0 && now() - self.usage_at >= USAGE_EVERY {
            self.usage_at = now();
            let used: u64 = super::view::usage(self.project, &self.store, run)?
                .iter()
                .map(|u| u.output)
                .sum();
            if used > run.config.max_output_tokens {
                return Ok(Some(format!(
                    "output token limit of {} reached (raise it with `claude-duo resume --max-output-tokens N`)",
                    run.config.max_output_tokens
                )));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_grow_and_then_hold() {
        assert_eq!(step(&NUDGE_AFTER, 0), 20.0);
        assert_eq!(step(&NUDGE_AFTER, 99), 1800.0);
    }
}
