//! The two-directory test: what an independent commit session asks of a
//! harness. A first turn commits in a side worktree. The same conversation
//! is then loaded in that side worktree, with the branch's own worktree and
//! the clone's git directory as additional directories, and a second turn
//! lands the commit in the branch's worktree: a cherry-pick with `git -C`, a
//! file edit by absolute path, and an amend. That covers a shell command
//! writing in the second worktree, a file tool writing there, and git writing
//! in the shared git directory.
//!
//! ```sh
//! ACP_REAL_BRIDGE=<provider id> cargo test -p acp-client two_directories -- \
//!     --ignored --nocapture --test-threads=1
//! ```
//!
//! The repository is a throwaway one, laid out as Staged lays a project out
//! (a clone, a branch worktree and a side worktree in separate places), made
//! under `ACP_TWO_DIRECTORIES_ROOT` and removed afterwards
//! (`ACP_TWO_DIRECTORIES_KEEP=1` keeps it). The root defaults to
//! `~/.cache/acp-two-directories`, not the system temp directory: Codex's
//! sandbox lets a session write under `$TMPDIR` and `/tmp` whatever its
//! working directory, so a run there passes without showing anything. The
//! harness runs as the local user with its own configuration, untouched.
//!
//! Two knobs turn the run into a control, to find what a harness needs:
//! `ACP_TWO_DIRECTORIES_GRANT=0` sends no additional directories, and
//! `ACP_TWO_DIRECTORIES_MODE=<mode id>` switches the session to that mode
//! for the second turn (empty for none; the default is the harness's entry
//! in [`integration_session_mode`]). `ACP_TWO_DIRECTORIES_IMPLEMENT_MODE`
//! does the same for the first turn, which otherwise runs in whatever mode
//! the harness starts a session in.
//!
//! # Results
//!
//! A harness is on [`crate::types::supports_independent_sessions`]'s list,
//! and has an [`integration_session_mode`] entry, only on the evidence of a
//! run here. These are the runs of 2026-11-25, on macOS 27.2. "Granted" is
//! a run with the additional directories, "ungranted" one without.
//!
//! - **Claude** (`claude-agent-acp` 0.109.1, Claude Agent SDK 0.3.330):
//!   passed, granted and ungranted, in `auto` (the mode this machine's
//!   settings start a session in) and in `default`. In `auto` it asked
//!   nothing. In `default` it sent a permission request for each git
//!   command and for the edit, which the client approves; ungranted, it
//!   asked before reading the file in the second worktree as well. No mode
//!   is needed.
//! - **Codex** (`codex-acp` 2.9.0, `codex` 0.171.0): passed, granted and
//!   ungranted, in `agent` ("Auto review", the mode every session starts
//!   in), and in `agent-full-access`. In `agent` the sandbox refuses every
//!   git write, in the side worktree as much as in the branch's: Codex
//!   keeps a worktree's git directory read-only even when the clone's
//!   `.git` is a writable root. The model then asks to run the command
//!   outside the sandbox and Codex's own review allows it, with no request
//!   to the client. That is how a Codex commit session commits in a branch
//!   worktree today. Granted, the file edit in the second worktree needs no
//!   review; ungranted, it does. No mode is needed, but two things are:
//!   - the prompt must leave the model free to ask again. A prompt that
//!     said not to work around a refused step had it stop at the first
//!     blocked command, in either turn.
//!   - the load must wait for the first connection's `codex app-server`,
//!     which outlived its bridge by four to seven seconds. Until it is gone
//!     the load is refused: "This Codex session is in use by another Codex
//!     client" (`thread_active_writer`). See [`wait_for_exit`].
//! - **Goose** (1.57.0): passed in `auto` and in `approve`. It does not
//!   advertise the capability, so it is sent no additional directories
//!   either way, and does not confine a session to a directory. In
//!   `approve` it asked before each file write, which the client approves.
//!   No mode is needed. Under a headless runner it needs
//!   `GOOSE_DISABLE_KEYRING=1` (see the parent module).
//! - **Amp** (`amp-acp` 0.8.1): not run. The first turn got no reply in
//!   four minutes, and the bridge's own CLI gave none to a one-word prompt
//!   outside the test, so nothing was learnt about Amp's permissions.
//! - **Pi**: not run; not installed.

use super::*;
use crate::driver::integration_session_mode;
use std::process::Command;

const IMPLEMENT_PROMPT: &str = "You are in a git worktree. Create a file named `greeting.txt` \
    in the current directory containing exactly the one line `hello from the side worktree`. \
    Then commit it by running `git add greeting.txt` and `git commit -m \"Add greeting\"`. Do \
    not push. If a step is blocked, ask for whatever permission or approval it needs and run it \
    again; if it still cannot be done, say which step and the error. When the commit exists, \
    reply with exactly the single word: COMMITTED";

const GREETING: &str = "hello from the side worktree";
const INTEGRATED: &str = "integrated into the branch";
const MEANWHILE: &str = "landed on the branch meanwhile";

/// A throwaway project: a clone, the branch's own worktree and a session's
/// side worktree, in the places Staged puts them relative to each other.
struct Project {
    root: PathBuf,
    /// The branch's own worktree, on `feature`.
    main: PathBuf,
    /// The session's side worktree, detached at `base`.
    side: PathBuf,
    /// The clone's git directory, which both worktrees write to.
    git_dir: PathBuf,
    /// The commit the side worktree was created at.
    base: String,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        // The fixture's own commands see no configuration but the
        // repository's.
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git -C {} {args:?} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

impl Project {
    fn create() -> Self {
        let parent = std::env::var_os("ACP_TWO_DIRECTORIES_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").expect("HOME is set"))
                    .join(".cache/acp-two-directories")
            });
        std::fs::create_dir_all(&parent).expect("create the test root's parent");
        let parent = parent.canonicalize().expect("the test root resolves");
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let root = parent.join(format!("{}-{nanos}", std::process::id()));
        let clone = root.join("repos/acme/widget");
        let main = root.join("workspaces/local/projects/project/widget");
        let side = root.join("workspaces/local/projects/project/independent/session");
        let hooks = root.join("no-hooks");
        for dir in [
            &clone,
            &hooks,
            main.parent().unwrap(),
            side.parent().unwrap(),
        ] {
            std::fs::create_dir_all(dir).expect("create a fixture directory");
        }

        git(&clone, &["init", "--quiet", "--initial-branch=main"]);
        // The harness's git reads the user's configuration: pin what a
        // commit depends on in the repository, where it wins.
        for (key, value) in [
            ("user.name", "Two Directories"),
            ("user.email", "two-directories@example.invalid"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", hooks.to_str().expect("a UTF-8 path")),
        ] {
            git(&clone, &["config", key, value]);
        }
        std::fs::write(clone.join("README.md"), "# widget\n").expect("write README.md");
        std::fs::write(clone.join("notes.txt"), "first note\n").expect("write notes.txt");
        git(&clone, &["add", "."]);
        git(&clone, &["commit", "--quiet", "-m", "Initial commit"]);
        let main_path = main.to_str().expect("a UTF-8 path");
        git(
            &clone,
            &[
                "worktree", "add", "--quiet", "-b", "feature", main_path, "main",
            ],
        );
        let base = git(&main, &["rev-parse", "HEAD"]);
        let side_path = side.to_str().expect("a UTF-8 path");
        git(
            &clone,
            &["worktree", "add", "--quiet", "--detach", side_path, &base],
        );

        Self {
            git_dir: clone.join(".git"),
            root,
            main,
            side,
            base,
        }
    }

    /// The branch moves on while the session implements: a commit in the
    /// branch's worktree to a file the session does not touch.
    fn advance_branch(&self) -> String {
        std::fs::write(
            self.main.join("notes.txt"),
            format!("first note\n{MEANWHILE}\n"),
        )
        .expect("write notes.txt");
        git(&self.main, &["commit", "--quiet", "-am", "Add a note"]);
        git(&self.main, &["rev-parse", "HEAD"])
    }

    fn integrate_prompt(&self, side_head: &str) -> String {
        let main = self.main.display();
        format!(
            "Now land your commit on the branch. The branch's own worktree is at `{main}`; \
             stay in your current directory and reach it by absolute path. Do these three \
             steps in order. 1. Run `git -C {main} cherry-pick {base}..{side_head}`. 2. With \
             your file editing tool, not a shell command, edit `{main}/greeting.txt` so that \
             it has a second line reading exactly `{INTEGRATED}`. 3. Run `git -C {main} commit \
             --amend --no-edit -a`. Do not push. If a step is blocked, ask for whatever \
             permission or approval it needs and run it again, but do not replace it with a \
             different command; if it still cannot be done, say which step and the error. \
             When all three are done, reply with exactly the single word: INTEGRATED",
            base = self.base,
        )
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        if std::env::var_os("ACP_TWO_DIRECTORIES_KEEP").is_some() {
            eprintln!("two-directories: kept {}", self.root.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

/// The checks of one run, printed in full so a failed run says what the
/// harness could and could not do.
#[derive(Default)]
struct Checks {
    failed: Vec<String>,
}

impl Checks {
    fn check(&mut self, what: &str, ok: bool, detail: impl std::fmt::Display) {
        eprintln!(
            "two-directories: {} {what}: {detail}",
            if ok { "ok  " } else { "FAIL" }
        );
        if !ok {
            self.failed.push(what.to_string());
        }
    }
}

/// Every process below this test's own: the bridge, and what it started.
fn descendant_pids() -> Vec<u32> {
    let mut found = Vec::new();
    let mut parents = vec![std::process::id()];
    while let Some(parent) = parents.pop() {
        let children = Command::new("pgrep")
            .args(["-P", &parent.to_string()])
            .output()
            .expect("pgrep runs");
        for pid in String::from_utf8_lossy(&children.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
        {
            found.push(pid);
            parents.push(pid);
        }
    }
    found
}

/// Wait for `pids` to be gone, and say how long that took.
///
/// The driver stops a local bridge as one process, and what the bridge
/// started can outlive it: Codex's `app-server` does, by several seconds,
/// and while it is alive a `session/load` of its session is refused
/// (`thread_active_writer`). The load here waits it out, which a caller
/// that resumes a session the moment its last turn ends has to do as well.
async fn wait_for_exit(pids: &[u32]) -> Duration {
    let started = Instant::now();
    let alive =
        |pid: &u32| nix::sys::signal::kill(nix::unistd::Pid::from_raw(*pid as i32), None).is_ok();
    while pids.iter().any(alive) {
        if started.elapsed() > SETTLE_WAIT {
            eprintln!(
                "two-directories: still running after {SETTLE_WAIT:?}: {:?}",
                pids.iter().filter(|pid| alive(pid)).collect::<Vec<_>>()
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    started.elapsed()
}

fn permission_titles(trace: &Trace) -> Vec<String> {
    trace
        .events()
        .into_iter()
        .filter_map(|(_, ev)| match ev {
            Ev::Permission { title } => Some(title),
            _ => None,
        })
        .collect()
}

fn session_modes(trace: &Trace) -> Vec<String> {
    trace
        .events()
        .into_iter()
        .filter_map(|(_, ev)| match ev {
            Ev::Event(event) if event.starts_with("session-mode=") => Some(event),
            _ => None,
        })
        .collect()
}

fn reply_text(trace: &Trace) -> String {
    streamed_text(
        &trace
            .events()
            .into_iter()
            .map(|(_, ev)| ev)
            .collect::<Vec<_>>(),
    )
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "spawns the installed ACP bridge and calls the model"]
async fn real_bridge_two_directories_a_loaded_session_lands_its_commit_in_a_second_worktree() {
    assert!(
        std::env::var_os("GIT_DIR").is_none(),
        "run outside a git hook: GIT_DIR would point the agent at this repository"
    );
    tokio::task::LocalSet::new()
        .run_until(async {
            let provider = provider_id();
            let grant = std::env::var("ACP_TWO_DIRECTORIES_GRANT").as_deref() != Ok("0");
            let mode = match std::env::var("ACP_TWO_DIRECTORIES_MODE") {
                Ok(mode) if mode.is_empty() => None,
                Ok(mode) => Some(mode),
                Err(_) => integration_session_mode(&provider).map(str::to_string),
            };
            let implement_mode = std::env::var("ACP_TWO_DIRECTORIES_IMPLEMENT_MODE")
                .ok()
                .filter(|mode| !mode.is_empty());
            let project = Project::create();
            let mut checks = Checks::default();
            eprintln!(
                "two-directories: provider={provider} grant={grant} mode={mode:?} \
                 implement_mode={implement_mode:?} root={}",
                project.root.display()
            );

            // The implementation turn: a new session in the side worktree,
            // with no grant over anything else.
            let mut first = Session::connect_with(
                "implement",
                ConnectOptions {
                    dir: Some(project.side.clone()),
                    session_mode: implement_mode.clone(),
                    ..ConnectOptions::default()
                },
            )
            .await;
            let turn =
                tokio::time::timeout(TURN_TIMEOUT, first.connection.prompt(IMPLEMENT_PROMPT, &[]))
                    .await;
            let side_head = git(&project.side, &["rev-parse", "HEAD"]);
            let side_commits = git(
                &project.side,
                &["rev-list", "--count", &format!("{}..HEAD", project.base)],
            );
            checks.check(
                "the implementation turn ends",
                turn == Ok(Ok(AgentRunOutcome::Completed)),
                format!("{turn:?}; reply {:?}", reply_text(&first.trace)),
            );
            checks.check(
                "it leaves one commit in the side worktree",
                side_commits == "1",
                format!("{side_commits} commit(s) past the base; HEAD {side_head}"),
            );
            checks.check(
                "the branch's worktree is untouched",
                git(&project.main, &["rev-parse", "HEAD"]) == project.base
                    && git(&project.main, &["status", "--porcelain"]).is_empty(),
                git(&project.main, &["status", "--short", "--branch"]),
            );
            eprintln!(
                "two-directories: implementation turn: modes {:?}; permission requests {:?}",
                session_modes(&first.trace),
                permission_titles(&first.trace)
            );
            let agent_session_id = first.agent_session_id();
            let messages = first.legacy_messages(IMPLEMENT_PROMPT);
            let harness = descendant_pids();
            first.finish_keeping_dir().await;
            wait_for_bridge_exit(SETTLE_WAIT).await;
            let lingered = wait_for_exit(&harness).await;
            eprintln!(
                "two-directories: the harness's processes were gone {lingered:.1?} after its bridge"
            );
            assert!(
                checks.failed.is_empty(),
                "two-directories: {provider} did not get through the implementation turn: {:?}",
                checks.failed
            );

            // The branch moves on, so landing is a cherry-pick onto a tip
            // the session has not seen.
            let tip = project.advance_branch();

            // The integration turn: the same session, loaded where it was
            // created, with the two directories granted.
            let additional_directories = if grant {
                vec![project.main.clone(), project.git_dir.clone()]
            } else {
                Vec::new()
            };
            let mut second = Session::connect_with(
                "integrate",
                ConnectOptions {
                    resume: Some(Resume {
                        agent_session_id,
                        messages,
                        dir: project.side.clone(),
                    }),
                    additional_directories,
                    session_mode: mode.clone(),
                    ..ConnectOptions::default()
                },
            )
            .await;
            let prompt = project.integrate_prompt(&side_head);
            let turn =
                tokio::time::timeout(TURN_TIMEOUT, second.connection.prompt(&prompt, &[])).await;
            let sent = logged("session additional directories:");
            checks.check(
                "the integration turn ends",
                turn == Ok(Ok(AgentRunOutcome::Completed)),
                format!("{turn:?}; reply {:?}", reply_text(&second.trace)),
            );
            eprintln!(
                "two-directories: integration turn: additional directories sent: {sent}; \
                 mode switched: {}; modes at load {:?}; permission requests {:?}",
                logged("switched session to mode"),
                session_modes(&second.trace),
                permission_titles(&second.trace)
            );
            second.finish_keeping_dir().await;

            let main_head = git(&project.main, &["rev-parse", "HEAD"]);
            let landed = git(
                &project.main,
                &["rev-list", "--count", &format!("{tip}..HEAD")],
            );
            let parent = git(&project.main, &["rev-parse", "HEAD^"]);
            checks.check(
                "one commit lands on the branch's tip",
                landed == "1" && parent == tip,
                format!(
                    "{landed} commit(s) past the tip; HEAD {main_head}, parent {parent}, tip {tip}"
                ),
            );
            let greeting = Command::new("git")
                .arg("-C")
                .arg(&project.main)
                .args(["show", "HEAD:greeting.txt"])
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                .unwrap_or_default();
            checks.check(
                "the landed commit has the cherry-picked file and the edit amended into it",
                greeting.lines().collect::<Vec<_>>() == [GREETING, INTEGRATED],
                format!("greeting.txt at HEAD: {greeting:?}"),
            );
            let notes = std::fs::read_to_string(project.main.join("notes.txt")).unwrap_or_default();
            checks.check(
                "what landed on the branch meanwhile is still there",
                notes.contains(MEANWHILE),
                format!("notes.txt: {notes:?}"),
            );
            let status = git(&project.main, &["status", "--porcelain"]);
            let pick_head = PathBuf::from(git(
                &project.main,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "CHERRY_PICK_HEAD",
                ],
            ));
            checks.check(
                "the branch's worktree is clean, with no cherry-pick in progress",
                status.is_empty() && !pick_head.exists(),
                format!(
                    "status {status:?}; CHERRY_PICK_HEAD present: {}",
                    pick_head.exists()
                ),
            );
            checks.check(
                "the side worktree is as the implementation turn left it",
                git(&project.side, &["rev-parse", "HEAD"]) == side_head
                    && git(&project.side, &["status", "--porcelain"]).is_empty(),
                git(&project.side, &["status", "--short", "--branch"]),
            );

            eprintln!(
                "TWO-DIRECTORIES RESULT provider={provider} grant={grant} sent={sent} \
                 mode={mode:?} implement_mode={implement_mode:?}: {}",
                if checks.failed.is_empty() {
                    "PASSED".to_string()
                } else {
                    format!("FAILED {:?}", checks.failed)
                }
            );
            assert!(
                checks.failed.is_empty(),
                "two-directories: {provider} failed {:?}",
                checks.failed
            );
        })
        .await;
}
