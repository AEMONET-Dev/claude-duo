//! Claude Duo end to end: the real `claude` binary, twice, each signed in from
//! its own `CLAUDE_CONFIG_DIR`, against a scripted localhost model.
//!
//! The scripted model only reacts to what the agents are shown, so hooks,
//! message delivery, wake-ups, worktrees, checks, reviews and recovery are all
//! the real thing.

mod support;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::Hcom;
use support::claude_mock::{MODEL, claude_text, claude_tool_use};
use support::mock_http::{MockHttp, RecordedRequest, Reply};

const POISON: &str = "token-of-the-shell";
const REVIEW: &str = "read the diff and ran the checks myself";

#[derive(Default)]
struct Script {
    /// One-off things already done, e.g. "a:write".
    done: Mutex<HashSet<String>>,
    /// Text of every tool result and prompt the model was shown.
    seen: Mutex<Vec<(char, String)>>,
    turns: Mutex<u64>,
    /// B's turns on its task hang until the test has killed B. If the revived
    /// B is quick enough to get here again, it then drops the ball, and the
    /// supervisor has to remind it.
    hold_b: AtomicBool,
    b_is_held: AtomicBool,
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| match b["type"].as_str() {
                Some("tool_result") => text_of(&b["content"]),
                _ => b["text"].as_str().unwrap_or_default().to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

impl Script {
    fn once(&self, what: &str) -> bool {
        self.done.lock().unwrap().insert(what.into())
    }

    fn last_shown(&self) -> String {
        let seen = self.seen.lock().unwrap();
        let tail = seen.iter().skip(seen.len().saturating_sub(30));
        tail.map(|(slot, text)| {
            let skip = text.chars().count().saturating_sub(700);
            format!(
                "[{slot}] …{}\n",
                text.chars().skip(skip).collect::<String>()
            )
        })
        .collect()
    }

    fn respond(&self, request: &RecordedRequest) -> Reply {
        if request.method.eq_ignore_ascii_case("HEAD") {
            return Reply::Empty(200);
        }
        if request.path.contains("count_tokens") {
            return Reply::Json(json!({"input_tokens": 1}).to_string());
        }
        let Some(body) = request
            .json()
            .filter(|_| request.path.contains("/v1/messages"))
        else {
            return Reply::Status(404);
        };
        let system = text_of(&body["system"]);
        let slot = if system.contains("You are peer A") {
            'a'
        } else if system.contains("You are peer B") {
            'b'
        } else {
            // Session titles and the like.
            return Reply::Sse(claude_text("msg_aux", "ok"));
        };
        let shown = body["messages"]
            .as_array()
            .and_then(|m| m.iter().rev().find(|m| m["role"] == "user"))
            .map(|m| text_of(&m["content"]))
            .unwrap_or_default();
        self.seen.lock().unwrap().push((slot, shown.clone()));
        let turn = {
            let mut turns = self.turns.lock().unwrap();
            *turns += 1;
            *turns
        };
        let tree = system
            .split_once("Edit only inside ")
            .and_then(|(_, rest)| rest.split_once(", on the branch"))
            .map(|(tree, _)| tree.to_string())
            .expect("the worktree is in the system prompt");
        let (tool, input) = match self.decide(slot, &shown, &tree) {
            Some(Act::Run(command)) => ("Bash", json!({"command": command, "description": "step"})),
            Some(Act::Write(path)) => ("Write", json!({"file_path": path, "content": "x"})),
            None => return Reply::Sse(claude_text(&format!("msg_{turn}"), "Waiting.")),
        };
        Reply::Sse(claude_tool_use(
            &format!("msg_{turn}"),
            &format!("toolu_{turn}"),
            tool,
            &input,
        ))
    }

    fn decide(&self, slot: char, shown: &str, tree: &str) -> Option<Act> {
        let run = |command: &str| Some(Act::Run(command.to_string()));
        let line = |prefix: &str| {
            shown
                .lines()
                .find_map(|l| l.trim_start().strip_prefix(prefix))
        };
        let id = |rest: &str| {
            rest.chars()
                .take_while(|c| c.is_alphanumeric())
                .collect::<String>()
        };
        let analysis = "claude-duo analysis <<'EOF'\nTwo files, one task each. Risk: they collide. Test by reading them back. Split: T1 and T2.\nEOF";

        if line("WAIT:").is_some() || line("The run is").is_some() {
            return None;
        }
        if line("PHASE 1").is_some() {
            // Too eager: there is no plan yet.
            let own = Path::new(tree).join("early.txt");
            return Some(Act::Write(own.to_string_lossy().into_owned()));
        }
        if shown.contains("[duo] no edits in the analysis phase") {
            return run(analysis);
        }
        if shown.contains("intruder.txt") {
            return run("claude-duo next");
        }
        if shown.contains("you draft plan") {
            return Some(Act::Run(propose("[]")));
        }
        if let Some(rest) = shown.split("'s plan v").nth(1) {
            return if rest.starts_with('1') {
                Some(Act::Run(propose("[\"no decision on the file format\"]")))
            } else {
                run("claude-duo approve -- 'matches my analysis and the files do not overlap'")
            };
        }
        if let Some(rest) = line("WORK ON ").or(line("FIX ")) {
            let task = id(rest);
            if slot == 'b' && self.hold_b.load(Ordering::SeqCst) {
                self.b_is_held.store(true, Ordering::SeqCst);
                for _ in 0..600 {
                    if !self.hold_b.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                return None;
            }
            // Until refused, because the crash can swallow an attempt.
            let refused = self
                .seen
                .lock()
                .unwrap()
                .iter()
                .any(|(s, text)| *s == slot && text.contains("is not in your worktree"));
            if !refused {
                // The peer's worktree is next to one's own.
                let other = if slot == 'a' { "b" } else { "a" };
                let path = Path::new(tree).with_file_name(other).join("intruder.txt");
                return Some(Act::Write(path.to_string_lossy().into_owned()));
            }
            return Some(Act::Run(format!(
                "echo '{task} by {slot}' >> {task}.txt && git add -A && git commit -qm '{task}' && claude-duo submit {task} -- 'wrote the file and read it back'"
            )));
        }
        if let Some(rest) = line("REVIEW ") {
            let task = id(rest.split_once("'s ").map_or(rest, |(_, r)| r));
            return Some(Act::Run(if task == "T1" && self.once("sent back") {
                format!("claude-duo changes {task} -- '{task}.txt needs a second line; add it'")
            } else {
                format!("claude-duo approve {task} -- '{REVIEW}'")
            }));
        }
        if line("FINAL CHECK").is_some() {
            return run("claude-duo finish -- 'both files exist and say who wrote them'");
        }
        run("claude-duo next")
    }
}

enum Act {
    Run(String),
    Write(String),
}

fn propose(objections: &str) -> String {
    format!(
        r#"claude-duo propose <<'EOF'
{{"summary": "one file each", "objections": {objections}, "decisions": ["plain text files"],
 "tasks": [{{"id": "T1", "title": "first file", "files": ["T1.txt"], "difficulty": 2, "prefer": "a"}},
           {{"id": "T2", "title": "second file", "files": ["T2.txt"], "difficulty": 2, "prefer": "b"}}]}}
EOF"#
    )
}

fn mock(script: &Arc<Script>) -> MockHttp {
    let script = script.clone();
    MockHttp::start(move |request| script.respond(request)).unwrap()
}

/// Like `Command::output`, but a command that hangs, or that leaves its output
/// open in some background process, fails the test.
fn output(mut command: Command) -> std::process::Output {
    let what = format!("{:?}", command.get_args().collect::<Vec<_>>());
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(child.wait_with_output()));
    result
        .recv_timeout(Duration::from_secs(90))
        .unwrap_or_else(|_| panic!("claude-duo {what} did not return"))
        .unwrap()
}

struct Case {
    h: Hcom,
    repo: PathBuf,
    home: PathBuf,
    /// Run as if from inside another AI tool or CI.
    nested: bool,
}

impl Case {
    fn new(port: u16) -> Case {
        let h = Hcom::new();
        let home = h.root_path().join("duo home");
        let repo = h.root_path().join("my project");
        std::fs::create_dir_all(&repo).unwrap();
        // One config dir per account, signed in with its own token.
        for slot in ["a", "b"] {
            let dir = home.join("accounts").join(slot);
            std::fs::create_dir_all(&dir).unwrap();
            let settings = json!({"env": {
                "ANTHROPIC_BASE_URL": format!("http://127.0.0.1:{port}"),
                "ANTHROPIC_AUTH_TOKEN": format!("token-{slot}"),
                "DISABLE_UPDATES": "1",
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
                "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL": "1",
                "CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK": "1",
                "CLAUDE_CODE_DISABLE_THINKING": "1",
                "ENABLE_TOOL_SEARCH": "false",
            }});
            std::fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
        }
        let case = Case {
            h,
            repo,
            home,
            nested: false,
        };
        case.git(&["init", "-q", "-b", "trunk"]);
        case.git(&["config", "user.name", "Test"]);
        case.git(&["config", "user.email", "test@example.invalid"]);
        case.git(&["config", "core.autocrlf", "false"]);
        std::fs::write(case.repo.join("base.txt"), "base\n").unwrap();
        case.git(&["add", "."]);
        case.git(&["commit", "-qm", "base"]);
        case
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self
            .h
            .external_cmd("git")
            .args(args)
            .current_dir(&self.repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Wait until the run's status satisfies `ready`.
    fn wait_for(&self, what: &str, script: &Script, ready: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let status = self.status().unwrap_or_default();
            if ready(&status) {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}\n{status:#}\n{}{}",
                script.last_shown(),
                self.screens()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// What the agents' terminals show, for failures before the first turn.
    fn screens(&self) -> String {
        ["a", "b"]
            .iter()
            .map(|slot| {
                let out = output(self.duo(&["screen", slot]));
                format!(
                    "--- screen {slot}\n{}\n",
                    String::from_utf8_lossy(&out.stdout)
                )
            })
            .collect()
    }

    fn run(&self, args: &[&str]) -> String {
        let out = output(self.duo(args));
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "claude-duo {args:?}: {text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    fn duo(&self, args: &[&str]) -> Command {
        // Set to try an installed copy, e.g. a release build.
        let program = std::env::var_os("CLAUDE_DUO_TEST_BIN")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_claude-duo").into());
        let mut command = self.h.external_cmd(program);
        command
            .args(args)
            .current_dir(&self.repo)
            // What a user's terminal looks like, stray credentials included.
            .env_remove("CI")
            .env_remove("HCOM_DIR")
            .env_remove("HCOM_DEV_ROOT")
            .env("CLAUDE_DUO_HOME", &self.home)
            .env("ANTHROPIC_AUTH_TOKEN", POISON)
            .stdin(Stdio::null());
        if self.nested {
            command.env("CI", "1");
        }
        command
    }

    fn status(&self) -> Option<Value> {
        let out = output(self.duo(&["status", "--json"]));
        serde_json::from_slice(&out.stdout).ok()
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let mut stop = self.duo(&["stop"]);
        let _ = stop.stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

#[test]
#[ignore = "requires the pinned real Claude Code binary"]
fn two_accounts_build_an_objective_and_survive_a_crash() {
    let script = Arc::new(Script::default());
    script.hold_b.store(true, Ordering::SeqCst);
    let mock = mock(&script);
    let case = Case::new(mock.port());

    let ready = output(case.duo(&["doctor"]));
    let ready = String::from_utf8_lossy(&ready.stdout).into_owned();
    assert!(ready.contains("two separate sign-ins"), "{ready}");

    let log_path = case.h.root_path().join("start.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut start = case
        .duo(&[
            "start",
            "Create T1.txt and T2.txt",
            "--check",
            "git grep -q base -- base.txt",
            "--model",
            MODEL,
            "--permission-mode",
            "dontAsk",
            "--",
            "--allowedTools",
            "Bash,Write",
        ])
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let printed = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let explain = || {
        format!(
            "--- output\n{}\n--- status\n{:#}\n--- last shown\n{}{}",
            printed(),
            case.status().unwrap_or_default(),
            script.last_shown(),
            case.screens()
        )
    };

    let deadline = Instant::now() + Duration::from_secs(150);
    let mut killed = false;
    let exit = loop {
        if let Some(exit) = start.try_wait().unwrap() {
            break exit;
        }
        if Instant::now() > deadline {
            let why = explain();
            let _ = start.kill();
            panic!("the run did not finish\n{why}");
        }
        if !killed && script.b_is_held.load(Ordering::SeqCst) {
            // B dies in the middle of its task.
            let status = case.status().unwrap();
            let pid = status["agents"][1]["pid"]
                .as_i64()
                .expect("B has a process");
            assert!(case.h.terminate_process_group(pid), "could not kill B");
            killed = true;
            script.hold_b.store(false, Ordering::SeqCst);
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(exit.success(), "{}", explain());
    assert!(killed, "B was never interrupted");

    // The result: both files, integrated, every task reviewed by the other.
    let status = case.status().unwrap();
    assert_eq!(status["status"], "done", "{}", explain());
    let branch = status["branch"].as_str().unwrap();
    assert_eq!(
        case.git(&["show", &format!("{branch}:T1.txt")])
            .lines()
            .count(),
        2
    );
    assert_eq!(case.git(&["show", &format!("{branch}:T2.txt")]), "T2 by b");
    let merges = case.git(&["log", "--merges", "--format=%b", branch]);
    assert!(
        merges.contains("Implemented-by: A") && merges.contains("Implemented-by: B"),
        "{merges}"
    );
    assert!(
        merges.contains("Reviewed-by: B") && merges.contains("Reviewed-by: A"),
        "{merges}"
    );
    assert!(printed().contains("resumed agent B"), "{}", explain());

    // Each account spoke only for itself, and the shell's token for nobody.
    for request in mock.requests() {
        let auth = request
            .header("authorization")
            .unwrap_or_default()
            .to_string();
        assert!(!auth.contains(POISON) && request.header("x-api-key") != Some(POISON));
        for slot in ["A", "B"] {
            if request
                .body
                .contains(&format!("You are peer {slot}, another"))
                || request
                    .body
                    .contains(&format!("You are peer {slot}. You and"))
            {
                assert_eq!(auth, format!("Bearer token-{}", slot.to_lowercase()));
            }
        }
    }

    // The guards spoke up, and nothing slipped past them.
    let seen = script.seen.lock().unwrap().clone();
    for slot in ['a', 'b'] {
        let shown = |text: &str| seen.iter().any(|(s, t)| *s == slot && t.contains(text));
        assert!(
            shown("no edits in the analysis phase"),
            "{slot} was not stopped early"
        );
        assert!(
            shown("is not in your worktree"),
            "{slot} was not kept out of the peer's tree\n{}",
            explain()
        );
    }
    for (slot, text) in seen.iter().filter(|(_, t)| t.contains("intruder.txt")) {
        assert!(
            text.contains("is not in your worktree"),
            "{slot} got into the peer's tree: {text}"
        );
    }
    let files = case.git(&["ls-tree", "-r", "--name-only", branch]);
    assert_eq!(
        files.lines().collect::<Vec<_>>(),
        ["T1.txt", "T2.txt", "base.txt"]
    );

    // No polling: a handful of turns per agent, not a stream of them.
    assert!(seen.len() < 60, "{} model turns", seen.len());

    // The user's checkout changes only when the user says so.
    assert!(!case.repo.join("T1.txt").exists());
    let merge = output(case.duo(&["merge"]));
    assert!(
        merge.status.success(),
        "{}",
        String::from_utf8_lossy(&merge.stderr)
    );
    assert!(case.repo.join("T1.txt").exists());
    let report = output(case.duo(&["report"]));
    assert!(String::from_utf8_lossy(&report.stdout).contains("reviewed by"));
    let clean = output(case.duo(&["clean"]));
    assert!(
        clean.status.success(),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    assert_eq!(case.git(&["worktree", "list"]).lines().count(), 1);
    println!("{}", printed());
}

/// Started from inside another tool, where hcom rebuilds the environment from
/// the user's shell profile, and with the supervisor in the background.
#[test]
#[ignore = "requires the pinned real Claude Code binary"]
fn a_paused_run_carries_on_with_what_the_user_said_meanwhile() {
    let script = Arc::new(Script::default());
    script.hold_b.store(true, Ordering::SeqCst);
    let mock = mock(&script);
    let mut case = Case::new(mock.port());
    // The profile signs every shell in with one and the same token.
    let home = case.h.root_path().join("home");
    for profile in [".bashrc", ".bash_profile", ".profile"] {
        let line = format!("export ANTHROPIC_AUTH_TOKEN={POISON}\n");
        std::fs::write(home.join(profile), line).unwrap();
    }
    case.nested = true;
    // From nothing: not even a repository.
    case.repo = case.h.root_path().join("brand new");
    std::fs::create_dir_all(&case.repo).unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        "[user]\n\tname = Test\n\temail = test@example.invalid\n",
    )
    .unwrap();
    let refused = output(case.duo(&["start", "x"]));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--init"));
    case.run(&[
        "start",
        "Create T1.txt and T2.txt",
        "--init",
        "--detach",
        "--check",
        "git --version",
        "--model",
        MODEL,
        "--permission-mode",
        "dontAsk",
        "--",
        "--allowedTools",
        "Bash,Write",
    ]);

    // Pause in the middle of the work.
    let status = case.wait_for("B to start working", &script, |_| {
        script.b_is_held.load(Ordering::SeqCst)
    });
    let pids: Vec<i64> = (0..2)
        .filter_map(|i| status["agents"][i]["pid"].as_i64())
        .collect();
    assert_eq!(pids.len(), 2, "{status:#}");
    case.run(&["pause"]);
    script.hold_b.store(false, Ordering::SeqCst);
    assert_eq!(case.status().unwrap()["status"], "paused");
    let deadline = Instant::now() + Duration::from_secs(10);
    while pids.iter().any(|pid| case.h.process_group_alive(*pid)) {
        assert!(Instant::now() < deadline, "an agent outlived the pause");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!output(case.duo(&["start", "another"])).status.success());
    case.run(&["tell", "--", "Prefer plain ASCII."]);

    case.run(&["resume", "--detach"]);
    let status = case.wait_for("the end", &script, |s| s["status"] == "done");
    assert_eq!(status["tasks"].as_array().unwrap().len(), 2, "{status:#}");
    for agent in status["agents"].as_array().unwrap() {
        assert!(
            agent["tokens"]["output"].as_u64().unwrap() > 0,
            "{status:#}"
        );
    }
    // Nothing is left running, whether or not the supervisor got there first.
    case.run(&["stop"]);
    let deadline = Instant::now() + Duration::from_secs(10);
    let pids: Vec<i64> = (0..2)
        .filter_map(|i| status["agents"][i]["pid"].as_i64())
        .collect();
    while pids.iter().any(|pid| case.h.process_group_alive(*pid)) {
        assert!(Instant::now() < deadline, "an agent outlived the run");
        std::thread::sleep(Duration::from_millis(100));
    }
    let seen = script.seen.lock().unwrap().clone();
    for slot in ['a', 'b'] {
        assert!(
            seen.iter()
                .any(|(s, t)| *s == slot && t.contains("Prefer plain ASCII.")),
            "{slot} never heard the user"
        );
    }
    for request in mock.requests() {
        assert!(
            !request
                .header("authorization")
                .unwrap_or_default()
                .contains(POISON)
        );
    }
}
