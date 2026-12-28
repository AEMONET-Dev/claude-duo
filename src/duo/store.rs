//! Persistent state of a duo project: one SQLite file (`duo.db`) kept apart
//! from hcom's own database, which `hcom reset` and schema upgrades archive.
//!
//! Every mutation runs inside [`Store::tx`] (`BEGIN IMMEDIATE`), so the two
//! agents, the supervisor and the user's shell can write concurrently.

use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE runs (
    id TEXT PRIMARY KEY,
    objective TEXT NOT NULL,
    phase TEXT NOT NULL,
    status TEXT NOT NULL,
    status_note TEXT NOT NULL DEFAULT '',
    base_branch TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    head_sha TEXT NOT NULL,
    config TEXT NOT NULL,
    verify_rounds INTEGER NOT NULL DEFAULT 0,
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL
);
CREATE TABLE agents (
    run TEXT NOT NULL, slot TEXT NOT NULL,
    instance TEXT NOT NULL DEFAULT '',
    seen_log INTEGER NOT NULL DEFAULT 0,
    analysis TEXT,
    finish_sha TEXT, finish_note TEXT NOT NULL DEFAULT '',
    restarts INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (run, slot)
);
CREATE TABLE proposals (
    run TEXT NOT NULL, version INTEGER NOT NULL, author TEXT NOT NULL,
    body TEXT NOT NULL, verdict TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (run, version)
);
CREATE TABLE tasks (
    run TEXT NOT NULL, id TEXT NOT NULL, seq INTEGER NOT NULL,
    title TEXT NOT NULL, description TEXT NOT NULL, acceptance TEXT NOT NULL DEFAULT '',
    difficulty INTEGER NOT NULL, deps TEXT NOT NULL, files TEXT NOT NULL,
    prefer TEXT NOT NULL DEFAULT '', created_by TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'todo', owner TEXT NOT NULL DEFAULT '',
    sha TEXT NOT NULL DEFAULT '', tested_tree TEXT NOT NULL DEFAULT '',
    summary TEXT NOT NULL DEFAULT '', feedback TEXT NOT NULL DEFAULT '',
    rounds INTEGER NOT NULL DEFAULT 0, handoffs INTEGER NOT NULL DEFAULT 0,
    restored INTEGER NOT NULL DEFAULT 0, note TEXT NOT NULL DEFAULT '',
    reviewed_by TEXT NOT NULL DEFAULT '', refused_by TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (run, id)
);
CREATE TABLE reservations (
    run TEXT NOT NULL, pattern TEXT NOT NULL, slot TEXT NOT NULL, task TEXT NOT NULL,
    PRIMARY KEY (run, pattern, task)
);
CREATE TABLE notes (
    id INTEGER PRIMARY KEY AUTOINCREMENT, run TEXT NOT NULL,
    author TEXT NOT NULL, text TEXT NOT NULL, at REAL NOT NULL
);
CREATE TABLE log (
    id INTEGER PRIMARY KEY AUTOINCREMENT, run TEXT NOT NULL,
    at REAL NOT NULL, author TEXT NOT NULL, kind TEXT NOT NULL, text TEXT NOT NULL
);
CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE INDEX log_run ON log (run, id);
";

/// One of the two peers. Neither outranks the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Slot {
    A,
    B,
}

impl Slot {
    pub const BOTH: [Slot; 2] = [Slot::A, Slot::B];

    pub fn other(self) -> Slot {
        match self {
            Slot::A => Slot::B,
            Slot::B => Slot::A,
        }
    }

    /// Lower-case key used in the database, paths and commands.
    pub fn key(self) -> &'static str {
        match self {
            Slot::A => "a",
            Slot::B => "b",
        }
    }

    pub fn parse(value: &str) -> Option<Slot> {
        match value.trim().to_ascii_lowercase().as_str() {
            "a" => Some(Slot::A),
            "b" => Some(Slot::B),
            _ => None,
        }
    }
}

impl std::fmt::Display for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Slot::A => "A",
            Slot::B => "B",
        })
    }
}

macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name { $($variant),+ }
        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
            pub fn parse(value: &str) -> Result<Self> {
                match value {
                    $($text => Ok(Self::$variant),)+
                    other => bail!(concat!("unknown ", stringify!($name), " '{}'"), other),
                }
            }
        }
    };
}

text_enum!(
    /// Where the run is in the protocol.
    Phase { Analysis => "analysis", Debate => "debate", Work => "work", Verify => "verify", Done => "done" }
);
text_enum!(
    /// Whether the run is moving.
    RunStatus { Active => "active", Paused => "paused", Done => "done", Stopped => "stopped" }
);
text_enum!(
    /// Life of a task on the board.
    TaskStatus {
        Todo => "todo", Doing => "doing", Review => "review", Changes => "changes",
        Merged => "merged", Blocked => "blocked", Dropped => "dropped",
    }
);

impl TaskStatus {
    /// Claimed and not merged yet: it holds file reservations.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Doing | Self::Review | Self::Changes)
    }
}

/// Limits and settings fixed when a run starts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RunConfig {
    /// Commands that must pass before review and after merge.
    pub checks: Vec<String>,
    /// Why there are none, when the plan justified it.
    pub no_checks_reason: String,
    /// Commands that prepare a worktree (install dependencies).
    pub setup: Vec<String>,
    pub check_timeout_secs: u64,
    pub max_debate_rounds: i64,
    pub max_review_rounds: i64,
    pub max_verify_rounds: i64,
    pub max_tasks: usize,
    /// Chat messages one agent may send while the board does not move.
    pub chat_budget: i64,
    /// Seconds an unreachable agent keeps its tasks.
    pub lease_secs: u64,
    pub max_hours: f64,
    /// Output tokens for both agents together; 0 means no limit.
    pub max_output_tokens: u64,
    pub permission_mode: String,
    pub terminal: String,
    pub claude_args: Vec<String>,
    pub model_a: String,
    pub model_b: String,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            checks: Vec::new(),
            no_checks_reason: String::new(),
            setup: Vec::new(),
            check_timeout_secs: 1200,
            max_debate_rounds: 4,
            max_review_rounds: 3,
            max_verify_rounds: 3,
            max_tasks: 40,
            chat_budget: 6,
            lease_secs: 900,
            max_hours: 8.0,
            max_output_tokens: 0,
            permission_mode: "auto".into(),
            terminal: String::new(),
            claude_args: Vec::new(),
            model_a: String::new(),
            model_b: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Run {
    pub id: String,
    pub objective: String,
    pub phase: Phase,
    pub status: RunStatus,
    pub status_note: String,
    pub base_branch: String,
    pub base_sha: String,
    /// Commit the integration branch must be at; only an approved merge moves it.
    pub head_sha: String,
    pub config: RunConfig,
    pub verify_rounds: i64,
    pub created_at: f64,
}

impl Run {
    pub fn branch(&self) -> String {
        format!("duo/{}/main", self.id)
    }

    pub fn task_branch(&self, task: &str) -> String {
        format!("duo/{}/{}", self.id, task.to_ascii_lowercase())
    }
}

#[derive(Debug, Clone)]
pub struct Agent {
    /// hcom instance name; empty until launched.
    pub instance: String,
    pub seen_log: i64,
    pub analysis: Option<String>,
    pub finish_sha: Option<String>,
    pub finish_note: String,
    pub restarts: i64,
}

#[derive(Debug, Clone)]
pub struct Proposal {
    pub version: i64,
    pub author: Slot,
    pub body: String,
    /// "", "approved", "countered" or "adopted" (deadlock rule).
    pub verdict: String,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub description: String,
    pub acceptance: String,
    pub difficulty: i64,
    pub deps: Vec<String>,
    pub files: Vec<String>,
    pub prefer: Option<Slot>,
    pub status: TaskStatus,
    pub owner: Option<Slot>,
    pub sha: String,
    pub tested_tree: String,
    pub summary: String,
    pub feedback: String,
    pub rounds: i64,
    pub handoffs: i64,
    pub restored: bool,
    pub note: String,
    pub reviewed_by: Option<Slot>,
    /// Peer that handed the task back; it will not be offered it again.
    pub refused_by: Option<Slot>,
}

#[derive(Debug, Clone)]
pub struct Reservation {
    pub pattern: String,
    pub slot: Slot,
    pub task: String,
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub id: i64,
    pub at: f64,
    pub author: String,
    pub kind: String,
    pub text: String,
}

/// A task as written in a plan or in `task add`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    #[serde(default)]
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub acceptance: String,
    #[serde(default = "default_difficulty")]
    pub difficulty: i64,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub prefer: String,
}

fn default_difficulty() -> i64 {
    2
}

pub fn now() -> f64 {
    crate::shared::time::now_epoch_f64()
}

pub struct Store {
    pub conn: Connection,
}

fn bad_column(error: anyhow::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        error.to_string().into(),
    )
}

fn json_list(text: &str) -> rusqlite::Result<Vec<String>> {
    serde_json::from_str(text).map_err(|e| bad_column(e.into()))
}

fn slot_column(text: &str) -> rusqlite::Result<Slot> {
    Slot::parse(text).ok_or_else(|| bad_column(anyhow::anyhow!("unknown slot '{text}'")))
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("cannot open duo state at {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(15))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        let store = Store { conn };
        store.tx(|| {
            let version: i64 = store
                .conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))?;
            match version {
                0 => {
                    store.conn.execute_batch(SCHEMA)?;
                    store
                        .conn
                        .execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
                }
                SCHEMA_VERSION => {}
                newer => bail!(
                    "duo state uses schema {newer}; this Claude Duo supports {SCHEMA_VERSION}. Update Claude Duo."
                ),
            }
            Ok(())
        })?;
        Ok(store)
    }

    /// Run `f` in one write transaction. Nested calls join the outer one.
    pub fn tx<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if !self.conn.is_autocommit() {
            return f();
        }
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match f() {
            Ok(value) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(value)
            }
            Err(error) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    // ── runs ────────────────────────────────────────────────────────────

    pub fn create_run(&self, run: &Run) -> Result<()> {
        self.tx(|| {
            self.conn.execute(
                "INSERT INTO runs (id, objective, phase, status, base_branch, base_sha, head_sha, config, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                params![
                    run.id, run.objective, run.phase.as_str(), run.status.as_str(),
                    run.base_branch, run.base_sha, run.head_sha,
                    serde_json::to_string(&run.config)?, run.created_at
                ],
            )?;
            for slot in Slot::BOTH {
                self.conn.execute(
                    "INSERT INTO agents (run, slot) VALUES (?1, ?2)",
                    params![run.id, slot.key()],
                )?;
            }
            Ok(())
        })
    }

    fn run_from_row(row: &Row<'_>) -> rusqlite::Result<Run> {
        let config: String = row.get("config")?;
        Ok(Run {
            id: row.get("id")?,
            objective: row.get("objective")?,
            phase: Phase::parse(&row.get::<_, String>("phase")?).map_err(bad_column)?,
            status: RunStatus::parse(&row.get::<_, String>("status")?).map_err(bad_column)?,
            status_note: row.get("status_note")?,
            base_branch: row.get("base_branch")?,
            base_sha: row.get("base_sha")?,
            head_sha: row.get("head_sha")?,
            config: serde_json::from_str(&config).map_err(|e| bad_column(e.into()))?,
            verify_rounds: row.get("verify_rounds")?,
            created_at: row.get("created_at")?,
        })
    }

    /// Newest run of the project, whatever its status.
    pub fn latest_run(&self) -> Result<Option<Run>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM runs ORDER BY created_at DESC, rowid DESC LIMIT 1",
                [],
                Self::run_from_row,
            )
            .optional()?)
    }

    pub fn run(&self, id: &str) -> Result<Run> {
        self.conn
            .query_row("SELECT * FROM runs WHERE id = ?1", [id], Self::run_from_row)
            .optional()?
            .with_context(|| format!("run {id} not found"))
    }

    pub fn set_phase(&self, run: &str, phase: Phase) -> Result<()> {
        self.touch_run(run, "phase", phase.as_str())
    }

    pub fn set_status(&self, run: &str, status: RunStatus, note: &str) -> Result<()> {
        self.touch_run(run, "status", status.as_str())?;
        self.touch_run(run, "status_note", note)
    }

    pub fn set_head(&self, run: &str, sha: &str) -> Result<()> {
        self.touch_run(run, "head_sha", sha)
    }

    pub fn set_config(&self, run: &str, config: &RunConfig) -> Result<()> {
        self.touch_run(run, "config", &serde_json::to_string(config)?)
    }

    pub fn bump_verify_rounds(&self, run: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE runs SET verify_rounds = verify_rounds + 1 WHERE id = ?1",
            [run],
        )?;
        Ok(())
    }

    fn touch_run(&self, run: &str, column: &'static str, value: &str) -> Result<()> {
        self.conn.execute(
            &format!("UPDATE runs SET {column} = ?2, updated_at = ?3 WHERE id = ?1"),
            params![run, value, now()],
        )?;
        Ok(())
    }

    // ── agents ──────────────────────────────────────────────────────────

    pub fn agent(&self, run: &str, slot: Slot) -> Result<Agent> {
        Ok(self.conn.query_row(
            "SELECT * FROM agents WHERE run = ?1 AND slot = ?2",
            params![run, slot.key()],
            |row| {
                Ok(Agent {
                    instance: row.get("instance")?,
                    seen_log: row.get("seen_log")?,
                    analysis: row.get("analysis")?,
                    finish_sha: row.get("finish_sha")?,
                    finish_note: row.get("finish_note")?,
                    restarts: row.get("restarts")?,
                })
            },
        )?)
    }

    pub fn slot_of_instance(&self, run: &str, instance: &str) -> Result<Option<Slot>> {
        if instance.is_empty() {
            return Ok(None);
        }
        let key: Option<String> = self
            .conn
            .query_row(
                "SELECT slot FROM agents WHERE run = ?1 AND instance = ?2",
                params![run, instance],
                |r| r.get(0),
            )
            .optional()?;
        Ok(key.as_deref().and_then(Slot::parse))
    }

    fn set_agent(
        &self,
        run: &str,
        slot: Slot,
        column: &'static str,
        value: impl rusqlite::ToSql,
    ) -> Result<()> {
        self.conn.execute(
            &format!("UPDATE agents SET {column} = ?3 WHERE run = ?1 AND slot = ?2"),
            params![run, slot.key(), value],
        )?;
        Ok(())
    }

    pub fn set_instance(&self, run: &str, slot: Slot, instance: &str) -> Result<()> {
        self.set_agent(run, slot, "instance", instance)
    }

    pub fn set_analysis(&self, run: &str, slot: Slot, text: &str) -> Result<()> {
        self.set_agent(run, slot, "analysis", text)
    }

    pub fn set_seen_log(&self, run: &str, slot: Slot, id: i64) -> Result<()> {
        self.set_agent(run, slot, "seen_log", id)
    }

    pub fn set_finish(&self, run: &str, slot: Slot, sha: Option<&str>, note: &str) -> Result<()> {
        self.set_agent(run, slot, "finish_sha", sha)?;
        self.set_agent(run, slot, "finish_note", note)
    }

    pub fn bump_restarts(&self, run: &str, slot: Slot) -> Result<()> {
        self.conn.execute(
            "UPDATE agents SET restarts = restarts + 1 WHERE run = ?1 AND slot = ?2",
            params![run, slot.key()],
        )?;
        Ok(())
    }

    // ── proposals ───────────────────────────────────────────────────────

    pub fn proposals(&self, run: &str) -> Result<Vec<Proposal>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM proposals WHERE run = ?1 ORDER BY version")?;
        let rows = stmt.query_map([run], |row| {
            Ok(Proposal {
                version: row.get("version")?,
                author: slot_column(&row.get::<_, String>("author")?)?,
                body: row.get("body")?,
                verdict: row.get("verdict")?,
                note: row.get("note")?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_proposal(&self, run: &str, version: i64, author: Slot, body: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO proposals (run, version, author, body) VALUES (?1, ?2, ?3, ?4)",
            params![run, version, author.key(), body],
        )?;
        Ok(())
    }

    pub fn set_verdict(&self, run: &str, version: i64, verdict: &str, note: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE proposals SET verdict = ?3, note = ?4 WHERE run = ?1 AND version = ?2",
            params![run, version, verdict, note],
        )?;
        Ok(())
    }

    // ── tasks ───────────────────────────────────────────────────────────

    pub fn insert_task(&self, run: &str, spec: &TaskSpec, by: Slot) -> Result<()> {
        self.conn.execute(
            "INSERT INTO tasks (run, id, seq, title, description, acceptance, difficulty, deps, files, prefer, created_by)
             VALUES (?1, ?2, (SELECT COALESCE(MAX(seq), 0) + 1 FROM tasks WHERE run = ?1), ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                run, spec.id, spec.title, spec.description, spec.acceptance, spec.difficulty,
                serde_json::to_string(&spec.deps)?, serde_json::to_string(&spec.files)?,
                Slot::parse(&spec.prefer).map_or("", Slot::key), by.key()
            ],
        )?;
        Ok(())
    }

    pub fn tasks(&self, run: &str) -> Result<Vec<Task>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM tasks WHERE run = ?1 ORDER BY seq")?;
        let rows = stmt.query_map([run], |row| {
            Ok(Task {
                id: row.get("id")?,
                title: row.get("title")?,
                description: row.get("description")?,
                acceptance: row.get("acceptance")?,
                difficulty: row.get("difficulty")?,
                deps: json_list(&row.get::<_, String>("deps")?)?,
                files: json_list(&row.get::<_, String>("files")?)?,
                prefer: Slot::parse(&row.get::<_, String>("prefer")?),
                status: TaskStatus::parse(&row.get::<_, String>("status")?).map_err(bad_column)?,
                owner: Slot::parse(&row.get::<_, String>("owner")?),
                sha: row.get("sha")?,
                tested_tree: row.get("tested_tree")?,
                summary: row.get("summary")?,
                feedback: row.get("feedback")?,
                rounds: row.get("rounds")?,
                handoffs: row.get("handoffs")?,
                restored: row.get::<_, i64>("restored")? != 0,
                note: row.get("note")?,
                reviewed_by: Slot::parse(&row.get::<_, String>("reviewed_by")?),
                refused_by: Slot::parse(&row.get::<_, String>("refused_by")?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn task(&self, run: &str, id: &str) -> Result<Task> {
        self.tasks(run)?
            .into_iter()
            .find(|t| t.id.eq_ignore_ascii_case(id))
            .with_context(|| format!("no task '{id}' on the board"))
    }

    /// Write back every mutable column of `task`.
    pub fn save_task(&self, run: &str, task: &Task) -> Result<()> {
        self.conn.execute(
            "UPDATE tasks SET status=?3, owner=?4, sha=?5, tested_tree=?6, summary=?7, feedback=?8,
                rounds=?9, handoffs=?10, restored=?11, note=?12, deps=?13, reviewed_by=?14, refused_by=?15
             WHERE run=?1 AND id=?2",
            params![
                run,
                task.id,
                task.status.as_str(),
                task.owner.map_or("", Slot::key),
                task.sha,
                task.tested_tree,
                task.summary,
                task.feedback,
                task.rounds,
                task.handoffs,
                task.restored as i64,
                task.note,
                serde_json::to_string(&task.deps)?,
                task.reviewed_by.map_or("", Slot::key),
                task.refused_by.map_or("", Slot::key),
            ],
        )?;
        Ok(())
    }

    // ── reservations ────────────────────────────────────────────────────

    pub fn reservations(&self, run: &str) -> Result<Vec<Reservation>> {
        let mut stmt = self.conn.prepare(
            "SELECT pattern, slot, task FROM reservations WHERE run = ?1 ORDER BY rowid",
        )?;
        let rows = stmt.query_map([run], |row| {
            Ok(Reservation {
                pattern: row.get(0)?,
                slot: slot_column(&row.get::<_, String>(1)?)?,
                task: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn reserve(&self, run: &str, slot: Slot, task: &str, pattern: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO reservations (run, pattern, slot, task) VALUES (?1, ?2, ?3, ?4)",
            params![run, pattern, slot.key(), task],
        )?;
        Ok(())
    }

    pub fn release(&self, run: &str, task: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM reservations WHERE run = ?1 AND task = ?2",
            params![run, task],
        )?;
        Ok(())
    }

    // ── shared memory and log ───────────────────────────────────────────

    pub fn add_note(&self, run: &str, author: &str, text: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO notes (run, author, text, at) VALUES (?1, ?2, ?3, ?4)",
            params![run, author, text, now()],
        )?;
        Ok(())
    }

    pub fn notes(&self, run: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT author, text FROM notes WHERE run = ?1 ORDER BY id")?;
        let rows = stmt.query_map([run], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn log(&self, run: &str, author: &str, kind: &str, text: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO log (run, at, author, kind, text) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![run, now(), author, kind, text],
        )?;
        Ok(())
    }

    pub fn log_since(&self, run: &str, after: i64) -> Result<Vec<LogEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, at, author, kind, text FROM log WHERE run = ?1 AND id > ?2 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![run, after], |r| {
            Ok(LogEntry {
                id: r.get(0)?,
                at: r.get(1)?,
                author: r.get(2)?,
                kind: r.get(3)?,
                text: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Id and time of the last entry that moved the work forward.
    pub fn last_progress(&self, run: &str) -> Result<(i64, f64)> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, at FROM log WHERE run = ?1 AND kind = 'progress' ORDER BY id DESC LIMIT 1",
                [run],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or((0, 0.0)))
    }

    pub fn kv_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM kv WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    /// Values of the keys that start with `prefix`.
    pub fn kv_with_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        let mut query = self
            .conn
            .prepare("SELECT value FROM kv WHERE substr(key, 1, length(?1)) = ?1")?;
        let rows = query.query_map([prefix], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn kv_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}
