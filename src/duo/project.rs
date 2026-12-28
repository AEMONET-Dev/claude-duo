//! Where a duo project keeps its state, and the link to hcom's own state.
//!
//! ```text
//! ~/.claude-duo/                 (CLAUDE_DUO_HOME)
//!   accounts/{a,b}/              one CLAUDE_CONFIG_DIR per account
//!   projects/<name>-<hash>/
//!     duo.db                     board, plan, notes, log
//!     hcom/                      HCOM_DIR: messages and sessions
//!     wt/{a,b}                   where each peer works
//!     wt/{a,b}-review            where each peer inspects the other's work
//!     wt/main                    integration; only approved merges land here
//!     logs/                      full output of checks
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use sha2::{Digest, Sha256};

use super::git;
use super::store::{Slot, Store};

const DB_FILE: &str = "duo.db";
const HCOM_SUBDIR: &str = "hcom";

pub fn duo_home() -> PathBuf {
    match std::env::var_os("CLAUDE_DUO_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => std::path::absolute(&dir).unwrap_or_else(|_| PathBuf::from(dir)),
        None => crate::runtime_env::tool_home().join(".claude-duo"),
    }
}

/// Drop Windows' `\\?\` prefix, which git and Claude do not expect.
pub fn plain(path: &Path) -> PathBuf {
    crate::shared::platform::child_process_path(path)
}

pub fn canonical(path: &Path) -> PathBuf {
    plain(&path.canonicalize().unwrap_or_else(|_| path.to_path_buf()))
}

#[derive(Debug, Clone)]
pub struct Project {
    /// Any checkout of the user's repository; git commands about refs run here.
    pub repo: PathBuf,
    pub dir: PathBuf,
}

impl Project {
    /// The project of the repository that contains `cwd`.
    pub fn locate(cwd: &Path) -> Result<Project> {
        let common = git::run(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .map_err(|error| {
            if format!("{error:#}").contains("not a git repository") {
                anyhow::anyhow!("{} is not inside a git repository", cwd.display())
            } else {
                error
            }
        })?;
        let common = canonical(Path::new(&common));
        let bare = git::run(&common, &["rev-parse", "--is-bare-repository"])? == "true";
        let repo = if bare {
            common.clone()
        } else {
            common.parent().unwrap_or(&common).to_path_buf()
        };
        let name: String = repo
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .take(32)
            .collect();
        let hash = Sha256::digest(common.to_string_lossy().as_bytes());
        let hash: String = hash.iter().take(4).map(|b| format!("{b:02x}")).collect();
        Ok(Project {
            repo,
            dir: duo_home().join("projects").join(format!("{name}-{hash}")),
        })
    }

    /// The project this process works for, when hcom's state dir belongs to
    /// one. This is how hooks and agent commands find it, with no extra env.
    pub fn from_hcom_dir() -> Option<Project> {
        Self::owning(&crate::paths::hcom_dir())
    }

    /// The project whose hcom state lives in `hcom`.
    pub fn owning(hcom: &Path) -> Option<Project> {
        if hcom.file_name()? != HCOM_SUBDIR {
            return None;
        }
        let dir = hcom.parent()?.to_path_buf();
        if !dir.join(DB_FILE).is_file() {
            return None;
        }
        let repo = Store::open(&dir.join(DB_FILE))
            .ok()?
            .kv_get("repo")
            .ok()??;
        Some(Project {
            repo: repo.into(),
            dir,
        })
    }

    pub fn exists(&self) -> bool {
        self.dir.join(DB_FILE).is_file()
    }

    pub fn store(&self) -> Result<Store> {
        Store::open(&self.dir.join(DB_FILE))
    }

    pub fn existing_store(&self) -> Result<Store> {
        if !self.exists() {
            bail!(
                "no Claude Duo run for {}. Start one: claude-duo start \"<objective>\"",
                self.repo.display()
            );
        }
        self.store()
    }

    pub fn hcom_dir(&self) -> PathBuf {
        self.dir.join(HCOM_SUBDIR)
    }

    pub fn hcom_db(&self) -> Result<crate::db::HcomDb> {
        crate::db::HcomDb::open_at(&self.hcom_dir().join("hcom.db"))
    }

    pub fn worktree(&self, slot: Slot) -> PathBuf {
        self.dir.join("wt").join(slot.key())
    }

    pub fn review_tree(&self, slot: Slot) -> PathBuf {
        self.dir.join("wt").join(format!("{}-review", slot.key()))
    }

    pub fn main_tree(&self) -> PathBuf {
        self.dir.join("wt").join("main")
    }

    pub fn log_file(&self, name: &str) -> PathBuf {
        self.dir.join("logs").join(name)
    }

    /// Serialize a section across processes; released when dropped.
    pub fn lock(&self, name: &str) -> Result<std::fs::File> {
        std::fs::create_dir_all(&self.dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(format!("{name}.lock")))?;
        crate::sys::fs::lock_exclusive(&file)?;
        Ok(file)
    }

    /// Like [`Self::lock`], but `None` when another process holds it.
    pub fn try_lock(&self, name: &str) -> Result<Option<std::fs::File>> {
        std::fs::create_dir_all(&self.dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(format!("{name}.lock")))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
}
