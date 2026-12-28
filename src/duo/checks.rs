//! Runs the project's automated checks and keeps their output off the
//! agents' context: the full log goes to a file, only the tail comes back.

use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use super::project::Project;
use super::store::{RunConfig, Store};

const TAIL_LINES: usize = 40;
const TAIL_CHARS: usize = 4000;

/// Files that decide what an install step would do.
const MANIFESTS: &[&str] = &[
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "requirements.txt",
    "pyproject.toml",
    "poetry.lock",
    "uv.lock",
    "Gemfile.lock",
    "composer.lock",
];

pub enum Outcome {
    Passed,
    Failed { command: String, tail: String },
}

fn shell(command: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut shell = Command::new("cmd.exe");
        // cmd parses its own command line: pass it verbatim.
        shell.raw_arg(format!("/D /S /C \"{command}\""));
        shell
    }
    #[cfg(not(windows))]
    {
        let mut shell = Command::new("sh");
        shell.args(["-c", command]);
        shell
    }
}

fn tail(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let text = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    let skip = text.chars().count().saturating_sub(TAIL_CHARS);
    text.chars().skip(skip).collect()
}

/// Run `commands` in order in `dir`, stopping at the first failure.
pub fn run_all(commands: &[String], dir: &Path, timeout: Duration, log: &Path) -> Result<Outcome> {
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    for command in commands {
        let file = File::create(log).with_context(|| format!("cannot write {}", log.display()))?;
        let mut process = shell(command);
        process
            .current_dir(dir)
            .env("CI", "1")
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file);
        // The project's own tests must not see, or act as, this agent.
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("HCOM_") || name.starts_with("GIT_") {
                process.env_remove(&key);
            }
        }
        crate::sys::process::detach_session(&mut process);
        let mut child = process
            .spawn()
            .with_context(|| format!("cannot run '{command}'"))?;
        let deadline = Instant::now() + timeout;
        let failure = loop {
            if let Some(status) = child.try_wait()? {
                break (!status.success()).then(|| status.to_string());
            }
            if Instant::now() >= deadline {
                crate::sys::process::kill_child_group(&mut child);
                let _ = child.wait();
                break Some(format!("timed out after {}s", timeout.as_secs()));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if let Some(reason) = failure {
            return Ok(Outcome::Failed {
                command: format!("{command} ({reason})"),
                tail: tail(log),
            });
        }
    }
    Ok(Outcome::Passed)
}

/// Fingerprint of what the setup commands would install in `dir`.
fn setup_key(config: &RunConfig, dir: &Path) -> String {
    let mut hash = Sha256::new();
    for command in &config.setup {
        hash.update(command.as_bytes());
        hash.update([0]);
    }
    for name in MANIFESTS {
        hash.update(std::fs::read(dir.join(name)).unwrap_or_default());
        hash.update([0]);
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Prepare `dir` if its dependencies changed since last time, then run the
/// checks. `name` labels the log file.
pub fn verify(
    project: &Project,
    store: &Store,
    config: &RunConfig,
    dir: &Path,
    name: &str,
) -> Result<Outcome> {
    let timeout = Duration::from_secs(config.check_timeout_secs);
    let log = project.log_file(&format!("{name}.log"));
    if !config.setup.is_empty() {
        let slot = format!("setup:{}", dir.display());
        let key = setup_key(config, dir);
        if store.kv_get(&slot)?.as_deref() != Some(&key) {
            if let failed @ Outcome::Failed { .. } = run_all(&config.setup, dir, timeout, &log)? {
                return Ok(failed);
            }
            store.kv_set(&slot, &setup_key(config, dir))?;
        }
    }
    run_all(&config.checks, dir, timeout, &log)
}

/// Guess the test command of a repository from its files.
pub fn detect(repo: &Path) -> (Vec<String>, Vec<String>) {
    let has = |name: &str| repo.join(name).is_file();
    let mut setup = Vec::new();
    let mut checks = Vec::new();
    if has("Cargo.toml") {
        checks.push("cargo test".to_string());
    }
    if let Ok(text) = std::fs::read_to_string(repo.join("package.json"))
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
    {
        let (install, runner) = if has("pnpm-lock.yaml") {
            ("pnpm install --frozen-lockfile", "pnpm")
        } else if has("yarn.lock") {
            ("yarn install --frozen-lockfile", "yarn")
        } else if has("package-lock.json") {
            ("npm ci", "npm")
        } else {
            ("npm install --no-package-lock", "npm")
        };
        let count = |key: &str| json[key].as_object().map_or(0, |deps| deps.len());
        if count("dependencies") + count("devDependencies") > 0 {
            setup.push(install.to_string());
        }
        let test = json["scripts"]["test"].as_str().unwrap_or_default();
        if !test.is_empty() && !test.contains("no test specified") {
            checks.push(format!("{runner} test"));
        }
    }
    if has("go.mod") {
        checks.push("go test ./...".to_string());
    }
    if has("pytest.ini") || has("conftest.py") || repo.join("tests/conftest.py").is_file() {
        checks.push(
            if cfg!(windows) {
                "python -m pytest -q"
            } else {
                "python3 -m pytest -q"
            }
            .into(),
        );
    }
    (setup, checks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(commands: &[&str], timeout: Duration) -> Outcome {
        let dir = tempfile::tempdir().unwrap();
        let commands: Vec<String> = commands.iter().map(|s| s.to_string()).collect();
        run_all(
            &commands,
            dir.path(),
            timeout,
            &dir.path().join("logs/x.log"),
        )
        .unwrap()
    }

    #[test]
    fn stops_at_the_first_failure_and_returns_its_tail() {
        let minute = Duration::from_secs(60);
        assert!(matches!(
            check(&["exit 0", "echo ok"], minute),
            Outcome::Passed
        ));
        let Outcome::Failed { command, tail } = check(&["echo boom&& exit 3", "echo no"], minute)
        else {
            panic!("must fail");
        };
        assert!(
            command.contains("boom") && command.contains('3'),
            "{command}"
        );
        assert_eq!(tail.trim(), "boom");
    }

    #[test]
    fn a_hung_check_is_killed() {
        let hang = if cfg!(windows) {
            "ping -n 60 127.0.0.1"
        } else {
            "sleep 60"
        };
        let start = Instant::now();
        let Outcome::Failed { command, .. } = check(&[hang], Duration::from_millis(300)) else {
            panic!("must time out");
        };
        assert!(command.contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn detects_common_projects() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        assert_eq!(detect(dir.path()), (vec![], vec![]));
        write(
            "package.json",
            r#"{"scripts":{"test":"jest"},"devDependencies":{"jest":"1"}}"#,
        );
        write("package-lock.json", "{}");
        assert_eq!(
            detect(dir.path()),
            (vec!["npm ci".into()], vec!["npm test".into()])
        );
    }
}
