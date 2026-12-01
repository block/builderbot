//! Tests for landing an independent commit session: what is checked and
//! done to the branch's worktree before a turn, what the turn is started
//! with, and what the end of the turn records or puts back.
//!
//! They run on a real clone with the two worktrees a session has, and a
//! store with the session's row claimed for its integration. The agent is
//! played by git commands run in the branch's worktree, as the prompt
//! tells an agent to run them. The harness side of the turn (the
//! conversation loaded in the side worktree with a second directory
//! granted on that load only) is tested against the fake ACP agent in
//! `acp-client`.
//!
//! `start_session` and `finish_session_run` need the app's own handle,
//! which no test can build. The ends of a turn are driven through
//! [`settle_turn`], and the part of `finish_session_run` that calls it,
//! from the run's decision to the write that takes the row out of
//! `running`, is run whole (`run_end::record_run_end`, which needs no
//! handle): those tests look at the row while the branch's worktree is
//! being put back, and at what is recorded afterwards.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use super::preflight::{self, Preflight, PreparedTurn};
use super::prompt::INTEGRATION_RESUME_PROMPT;
use super::*;
use crate::git;
use crate::git::independent_fixture::{read, try_git, write, Fixture as Repo, State};
use crate::session_runner::late_stop::TerminalDecision;
use crate::session_runner::run_end::{record_run_end, RecordedRunEnd};
use crate::session_runner::RateLimitRecovery;
use crate::store::{self, IndependentPhase, Session};

mod kept_work;

/// A session claimed for its integration, with its clone.
struct Lab {
    repo: Repo,
    store: Arc<Store>,
    branch: store::Branch,
    session_id: String,
}

fn lab() -> Lab {
    let repo = Repo::new();
    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let workdir = store::Workdir::new(&branch.project_id, repo.main.to_str().unwrap())
        .with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();

    let session = Session::new_running("parallel", &repo.side)
        .with_agent("conversation-1")
        .as_independent()
        .with_branch(&branch.id);
    store.create_session(&session).unwrap();
    let commit = store::Commit::new_pending(&branch.id).with_session(&session.id);
    store.create_commit(&commit).unwrap();
    assert!(store
        .set_session_independent_base_sha(&session.id, &repo.base)
        .unwrap());
    // Its implementation turn ended, and the queue has reached it.
    assert!(store
        .park_independent_session_for_integration(&session.id)
        .unwrap());
    assert!(store
        .claim_independent_session_for_integration(&session.id)
        .unwrap());

    Lab {
        repo,
        store,
        branch,
        session_id: session.id,
    }
}

impl Lab {
    fn config(&self) -> IntegrationConfig {
        IntegrationConfig {
            session_id: self.session_id.clone(),
            branch_id: self.branch.id.clone(),
            project_id: self.branch.project_id.clone(),
            branch_name: "feature".to_string(),
            working_dir: self.repo.side.clone(),
            main_worktree: self.repo.main.clone(),
            commit_dir: self.repo.main.clone(),
            base_sha: Some(self.repo.base.clone()),
            agent_session_id: "conversation-1".to_string(),
            provider: Some("claude".to_string()),
            extra_env: Vec::new(),
            acp_config_selection: None,
            queued_message: None,
            load_not_before: None,
        }
    }

    fn prepare(&self) -> Preflight {
        self.prepare_with(&self.config())
    }

    fn prepare_with(&self, config: &IntegrationConfig) -> Preflight {
        preflight::prepare(config, &self.store, &CancellationToken::new())
    }

    /// The preparation of a session that needs an agent turn.
    fn prepared_turn(&self) -> PreparedTurn {
        match self.prepare() {
            Preflight::Turn(prepared) => prepared,
            other => panic!("expected a turn, got {other:?}"),
        }
    }

    fn turn(&self, prepared: &PreparedTurn) -> IntegrationTurn {
        IntegrationTurn {
            main_worktree: self.repo.main.clone(),
            branch_name: "feature".to_string(),
            snapshot: prepared.snapshot.clone(),
            git_dir: prepared.git_dir.clone(),
            side_head: prepared.side_head.clone(),
            side_worktree: self.repo.side.clone(),
        }
    }

    fn settle(&self, prepared: &PreparedTurn, decided: TerminalDecision) -> TerminalDecision {
        settle_turn(&self.turn(prepared), &self.session_id, &self.store, decided).decision
    }

    fn row(&self) -> Session {
        self.store.get_session(&self.session_id).unwrap().unwrap()
    }

    fn phase(&self) -> Option<IndependentPhase> {
        self.row().independent_phase
    }

    fn pinned(&self) -> bool {
        git::pinned_integration_snapshot(&self.repo.main, &self.session_id)
            .unwrap()
            .is_some()
    }

    fn main_head(&self) -> String {
        git::get_head_sha(&self.repo.main).unwrap()
    }

    fn side_head(&self) -> String {
        git::get_head_sha(&self.repo.side).unwrap()
    }

    fn main_state(&self) -> State {
        State::of(&self.repo.main)
    }

    fn recorded_commit(&self) -> Option<String> {
        self.store
            .get_commit_by_session(&self.session_id)
            .unwrap()
            .unwrap()
            .sha
    }

    /// The commits the session has kept under refs of its own.
    fn kept(&self) -> Vec<String> {
        git::list_kept_changes(&self.repo.main, &self.session_id).unwrap()
    }

    /// The kept commit `text`, a row's, tells its reader work is in. The
    /// row has to name it, and so does the session's transcript: the row's
    /// text is cleared by the next thing that queues the session, read or
    /// not, and nothing else says the commit is there.
    fn kept_commit_named_in(&self, text: Option<&str>) -> String {
        let text = text.expect("the row says nothing of what was taken out of the worktree");
        let kept = self
            .kept()
            .into_iter()
            .find(|kept| text.contains(&format!("kept in the commit {kept}")))
            .unwrap_or_else(|| panic!("no kept commit is named in: {text}"));
        let notes = self.kept_work_notes();
        assert!(
            notes
                .iter()
                .any(|note| note.contains(&format!("kept in the commit {kept}"))),
            "the transcript does not say where {kept} is: {notes:?}"
        );
        // Nothing a row prints may be a command that can fail on the
        // worktree it is read over.
        assert!(!text.contains("git stash apply"), "{text}");
        kept
    }

    /// What Staged wrote in the session's transcript about work it kept,
    /// oldest first.
    fn kept_work_notes(&self) -> Vec<String> {
        self.store
            .get_session_messages(&self.session_id)
            .unwrap()
            .into_iter()
            .filter(|message| {
                message.acp.acp_event_kind.as_deref()
                    == Some(crate::agent::writer::KEPT_WORK_NOTE_EVENT)
            })
            .map(|message| message.content)
            .collect()
    }

    /// What `revision` of a kept commit has at `path`.
    fn held(&self, revision: &str, path: &str) -> String {
        try_git(&self.repo.main, &["show", &format!("{revision}:{path}")])
            .unwrap_or_else(|e| panic!("{path} is not in {revision}: {e}"))
    }

    /// A Retry that is refused, and why.
    fn retry_refused(&self) -> String {
        match self.prepare() {
            Preflight::Refused(refusal) => refusal,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// The agent's step 1: pick the session's commits onto the branch.
    fn agent_picks(&self) -> Result<String, String> {
        let range = format!("{}..{}", self.repo.base, self.side_head());
        try_git(&self.repo.main, &["cherry-pick", &range])
    }

    /// The agent's whole turn on a branch that moved under the session:
    /// pick, resolve the conflict keeping both changes, continue.
    fn agent_lands_over_the_conflict(&self) {
        self.agent_picks().unwrap_err();
        write(
            &self.repo.main,
            "shared.txt",
            "one\ntwo from the branch and the session\nthree\n",
        );
        try_git(&self.repo.main, &["add", "shared.txt"]).unwrap();
        try_git(
            &self.repo.main,
            &["-c", "core.editor=true", "cherry-pick", "--continue"],
        )
        .unwrap();
    }

    /// The refusal of a session that must end without a turn, having
    /// checked that it left nothing behind.
    fn refusal(&self, config: &IntegrationConfig) -> String {
        let before = self.main_state();
        let refusal = match self.prepare_with(config) {
            Preflight::Refused(refusal) => refusal,
            other => panic!("expected a refusal, got {other:?}"),
        };
        assert_eq!(self.main_state(), before, "a refusal changes nothing");
        assert!(!self.pinned(), "a refusal pins nothing");
        refusal
    }
}

/// The git commands `text` prints, in the order it prints them. A row's
/// text has each between backticks. A transcript's note is Markdown, and
/// has the ones to copy in a code block each, read here the way Markdown
/// reads one: from a line that is a fence to the next line that is the
/// same fence.
pub(super) fn printed_commands(text: &str) -> Vec<String> {
    let is_fence = |line: &str| line.len() >= 3 && line.chars().all(|c| c == '`');
    let mut commands = Vec::new();
    let mut lines = text.split('\n');
    while let Some(line) = lines.next() {
        if is_fence(line) {
            let block: Vec<&str> = lines
                .by_ref()
                .take_while(|within| *within != line)
                .collect();
            commands.push(block.join("\n"));
        } else {
            commands.extend(line.split('`').skip(1).step_by(2).map(str::to_string));
        }
    }
    commands.retain(|command| command.starts_with("git "));
    commands
}

/// The shells a printed command has to work in as it is printed: `sh`,
/// and zsh where the machine has it, as it starts with no configuration
/// and with `extendedglob` set, which reads `^`, `#` and `~` as patterns.
fn shells() -> Vec<Vec<&'static str>> {
    let mut shells = vec![vec!["sh", "-c"]];
    let has_zsh = std::process::Command::new("zsh")
        .args(["-f", "-c", "exit 0"])
        .output()
        .is_ok_and(|output| output.status.success());
    if has_zsh {
        shells.push(vec!["zsh", "-f", "-c"]);
        shells.push(vec!["zsh", "-f", "-o", "extendedglob", "-c"]);
    }
    shells
}

/// Run every command `text` prints, as it prints them, at the top of
/// `worktree`, in each of the [`shells`]. Each has to succeed in each, and
/// to write the same there. Returns what each wrote.
pub(super) fn run_as_printed(worktree: &Path, text: &str) -> Vec<(String, String)> {
    let commands = printed_commands(text);
    assert!(!commands.is_empty(), "no command is printed in: {text}");
    commands
        .into_iter()
        .map(|command| {
            let written: Vec<String> = shells()
                .into_iter()
                .map(|shell| {
                    let mut run = std::process::Command::new(shell[0]);
                    run.args(&shell[1..]).arg(&command).current_dir(worktree);
                    git::strip_git_env(&mut run);
                    let output = run.output().unwrap();
                    assert!(
                        output.status.success(),
                        "`{command}` failed under {shell:?} in {}: {}",
                        worktree.display(),
                        String::from_utf8_lossy(&output.stderr)
                    );
                    String::from_utf8_lossy(&output.stdout).into_owned()
                })
                .collect();
            assert!(
                written.iter().all(|wrote| *wrote == written[0]),
                "`{command}` wrote something else in another shell: {written:?}"
            );
            (command, written[0].clone())
        })
        .collect()
}

fn completed() -> TerminalDecision {
    ("completed", None, CompletionReason::TurnComplete, None)
}

fn stopped() -> TerminalDecision {
    ("cancelled", None, CompletionReason::Interrupted, None)
}

/// Uncommitted work of the user's in the branch's worktree that none of
/// the session's commits touch: staged, unstaged and untracked.
fn leave_unrelated_changes(main: &Path, staged: bool) {
    write(main, "keep.txt", "keep, edited\n");
    write(main, "notes.txt", "untracked\n");
    if staged {
        write(main, "other.txt", "other, staged\n");
        try_git(main, &["add", "other.txt"]).unwrap();
    }
}

// ---------------------------------------------------------------------------
// The fast path
// ---------------------------------------------------------------------------

/// A branch that has not moved since the session's base takes the commits
/// by fast-forward, with no agent turn, and the session's commit is the
/// branch's new `HEAD`.
#[test]
fn a_branch_that_has_not_moved_is_fast_forwarded_without_a_turn() {
    let lab = lab();
    let (_, second) = lab.repo.implement();

    let prepared = match lab.prepare() {
        Preflight::FastForwarded(prepared) => prepared,
        other => panic!("expected a fast-forward, got {other:?}"),
    };
    assert_eq!(prepared.tip, lab.repo.base);
    assert_eq!(lab.main_head(), second);
    assert_eq!(lab.row().pre_head_sha.as_deref(), Some(&*lab.repo.base));
    // Until the fast-forward is recorded it can still be taken back.
    assert!(lab.pinned());

    let ending = fast_forward_ending(&lab.config(), &lab.store, &lab.turn(&prepared), || {
        panic!("nothing stopped it")
    });
    assert_eq!(
        ending,
        Ending {
            status: SessionStatus::Completed,
            error: None,
            reason: CompletionReason::TurnComplete,
        }
    );
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));
    assert_eq!(lab.recorded_commit(), Some(second.clone()));
    assert_eq!(lab.main_head(), second);
    assert!(!lab.pinned());
    assert_eq!(read(&lab.repo.main, "feature.txt"), "feature\n");
}

/// The user's uncommitted work in the branch's worktree, staged included,
/// is carried across the fast-forward as it was.
#[test]
fn the_fast_path_leaves_unrelated_uncommitted_changes_as_they_were() {
    let lab = lab();
    lab.repo.implement();
    leave_unrelated_changes(&lab.repo.main, true);
    let status_before = try_git(&lab.repo.main, &["status", "--porcelain=1"]).unwrap();

    let prepared = match lab.prepare() {
        Preflight::FastForwarded(prepared) => prepared,
        other => panic!("expected a fast-forward, got {other:?}"),
    };
    let ending = fast_forward_ending(&lab.config(), &lab.store, &lab.turn(&prepared), || {
        panic!("nothing stopped it")
    });

    assert_eq!(ending.status, SessionStatus::Completed);
    assert_eq!(
        try_git(&lab.repo.main, &["status", "--porcelain=1"]).unwrap(),
        status_before
    );
    assert_eq!(read(&lab.repo.main, "keep.txt"), "keep, edited\n");
    assert_eq!(read(&lab.repo.main, "other.txt"), "other, staged\n");
    assert_eq!(read(&lab.repo.main, "notes.txt"), "untracked\n");
    assert!(!lab.pinned());
}

/// A Stop that ended the row while the branch was being fast-forwarded
/// wins: the commits come back off the branch and nothing is recorded.
#[test]
fn a_fast_forward_a_stop_beat_is_taken_back_off_the_branch() {
    let lab = lab();
    lab.repo.implement();
    leave_unrelated_changes(&lab.repo.main, true);
    let before = lab.main_state();
    let prepared = match lab.prepare() {
        Preflight::FastForwarded(prepared) => prepared,
        other => panic!("expected a fast-forward, got {other:?}"),
    };
    // The Stop's own write.
    assert!(lab
        .store
        .transition_from_running(
            &lab.session_id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap());

    let ending = fast_forward_ending(&lab.config(), &lab.store, &lab.turn(&prepared), || {
        CompletionReason::Interrupted
    });

    assert_eq!(
        ending,
        Ending {
            status: SessionStatus::Cancelled,
            error: None,
            reason: CompletionReason::Interrupted,
        }
    );
    assert_eq!(lab.main_state(), before);
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrating));
    assert_eq!(lab.recorded_commit(), None);
    assert!(!lab.pinned());
}

/// What is left uncommitted in the side worktree, and a message the user
/// queued for the turn, are an agent's to deal with: neither goes by
/// fast-forward.
#[test]
fn leftovers_and_a_follow_up_each_take_the_turn_over_the_fast_path() {
    let lab = lab();
    lab.repo.implement();
    write(&lab.repo.side, "scratch.txt", "left behind\n");
    let prepared = lab.prepared_turn();
    assert_eq!(lab.main_head(), lab.repo.base);
    assert!(prepared
        .prompt
        .contains("1. Your worktree has uncommitted changes:\n    scratch.txt\n"));
    assert!(prepared
        .prompt
        .contains("2. Apply your commits to the branch"));
    git::discard_integration_snapshot(&lab.repo.main, &lab.session_id).unwrap();

    std::fs::remove_file(lab.repo.side.join("scratch.txt")).unwrap();
    let mut config = lab.config();
    config.queued_message = Some(store::QueuedSessionMessage::new(
        &lab.session_id,
        Some(&lab.branch.id),
        "  also rename the flag to --dry-run  ",
        &[],
    ));
    let prepared = match lab.prepare_with(&config) {
        Preflight::Turn(prepared) => prepared,
        other => panic!("expected a turn, got {other:?}"),
    };
    assert_eq!(lab.main_head(), lab.repo.base);
    assert!(prepared
        .prompt
        .contains("1. Apply your commits to the branch"));
    assert!(prepared.prompt.ends_with(
        "The user sent this while you were waiting to land. Take it into account:\n\n\
         also rename the flag to --dry-run\n"
    ));
}

// ---------------------------------------------------------------------------
// Refusals before any turn
// ---------------------------------------------------------------------------

/// Uncommitted changes in the branch's worktree to a file the session's
/// commits change end the session up front, naming the files, whether the
/// branch moved or not.
#[test]
fn uncommitted_changes_to_the_sessions_files_refuse_before_any_turn() {
    for branch_moved in [false, true] {
        let lab = lab();
        lab.repo.implement();
        if branch_moved {
            lab.repo
                .commit_file(&lab.repo.main, "other.txt", "landed\n", "chore: landed");
        }
        write(&lab.repo.main, "shared.txt", "one\ntwo, mid-edit\nthree\n");
        write(&lab.repo.main, "feature.txt", "the user's own, untracked\n");
        write(&lab.repo.main, "keep.txt", "keep, edited\n");

        let refusal = lab.refusal(&lab.config());

        assert!(
            refusal.contains("uncommitted changes to files this session's commits also change"),
            "{refusal}"
        );
        assert!(refusal.contains("(feature.txt, shared.txt)"), "{refusal}");
        assert!(!refusal.contains("keep.txt"), "{refusal}");
        assert_eq!(lab.phase(), Some(IndependentPhase::Integrating));
    }
}

/// An operation someone else left in progress in the branch's worktree is
/// named and left exactly as it is: Staged does not abort it.
#[test]
fn an_operation_in_progress_in_the_branch_worktree_refuses_and_is_left_alone() {
    let lab = lab();
    lab.repo.implement();
    // The user's own cherry-pick, stopped on a conflict.
    let theirs = lab.repo.commit_file(
        lab.repo.clone.path(),
        "shared.txt",
        "one\ntwo from elsewhere\nthree\n",
        "fix: elsewhere",
    );
    lab.repo.land_a_conflicting_commit();
    try_git(&lab.repo.main, &["cherry-pick", &theirs]).unwrap_err();

    let refusal = lab.refusal(&lab.config());

    assert!(
        refusal.contains("has a cherry-pick in progress that this session did not start"),
        "{refusal}"
    );
    assert_eq!(
        git::operation_in_progress(&lab.repo.main).unwrap(),
        Some(git::GitOperation::CherryPick)
    );
}

/// `git cherry-pick` will not start with anything staged, so a turn is
/// refused for staged changes, and what was pinned for the fast-forward
/// that came first is let go.
#[test]
fn staged_changes_refuse_a_turn_and_name_what_is_staged() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, true);

    let refusal = lab.refusal(&lab.config());

    assert!(
        refusal.contains("has staged changes (other.txt)"),
        "{refusal}"
    );
    assert!(refusal.contains("Commit or unstage them"), "{refusal}");
}

/// A side worktree deleted by hand has nothing to load the conversation in
/// and nothing to read the commits from. The session says so, and the
/// branch's worktree is not looked at, let alone changed.
#[test]
fn a_missing_side_worktree_refuses_and_leaves_the_branch_worktree_untouched() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    std::fs::remove_dir_all(&lab.repo.side).unwrap();

    let refusal = lab.refusal(&lab.config());

    assert!(refusal.contains("private worktree at"), "{refusal}");
    assert!(refusal.contains("is gone"), "{refusal}");
    assert!(
        refusal.contains("Nothing was changed in the branch worktree"),
        "{refusal}"
    );
    assert_eq!(lab.row().pre_head_sha, None);
}

#[test]
fn a_session_with_no_base_or_no_commits_is_refused() {
    let lab = lab();
    let refusal = lab.refusal(&lab.config());
    assert!(
        refusal.contains("has no commits on top of its base"),
        "{refusal}"
    );

    lab.repo.implement();
    let mut config = lab.config();
    config.base_sha = None;
    let refusal = lab.refusal(&config);
    assert!(refusal.contains("has no base commit recorded"), "{refusal}");
}

/// The branch's worktree has to have the branch checked out: the commits
/// go where its `HEAD` is.
#[test]
fn a_branch_worktree_that_is_off_its_branch_refuses() {
    let lab = lab();
    lab.repo.implement();
    try_git(&lab.repo.main, &["checkout", "-q", "--detach"]).unwrap();
    let refusal = lab.refusal(&lab.config());
    assert!(
        refusal.contains("is on a detached HEAD, not on feature"),
        "{refusal}"
    );

    try_git(&lab.repo.main, &["checkout", "-q", "-b", "elsewhere"]).unwrap();
    let refusal = lab.refusal(&lab.config());
    assert!(
        refusal.contains("has elsewhere checked out, not feature"),
        "{refusal}"
    );
}

/// A Stop that lands before the preparation, or while it waits for the
/// harness, ends it with the branch's worktree untouched.
#[test]
fn a_stop_ends_the_preparation_with_nothing_touched() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let before = lab.main_state();

    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        preflight::prepare(&lab.config(), &lab.store, &cancel),
        Preflight::Cancelled
    ));

    // Mid-wait: the harness is not ready for a minute, and the Stop comes
    // long before.
    let mut config = lab.config();
    config.load_not_before = Some(Instant::now() + Duration::from_secs(60));
    let cancel = CancellationToken::new();
    let stopper = {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            cancel.cancel();
        })
    };
    let started = Instant::now();
    assert!(matches!(
        preflight::prepare(&config, &lab.store, &cancel),
        Preflight::Cancelled
    ));
    stopper.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(30));

    assert_eq!(lab.main_state(), before);
    assert!(!lab.pinned());
}

/// A harness that refuses to load a conversation straight after its last
/// turn is waited for before a turn, and not before a fast-forward, which
/// loads nothing.
#[test]
fn a_turn_waits_for_the_harness_and_a_fast_forward_does_not() {
    let wait = Duration::from_millis(400);

    let lab = lab();
    lab.repo.implement();
    let mut config = lab.config();
    config.load_not_before = Some(Instant::now() + Duration::from_secs(600));
    assert!(matches!(
        lab.prepare_with(&config),
        Preflight::FastForwarded(_)
    ));

    let lab = self::lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let mut config = lab.config();
    let not_before = Instant::now() + wait;
    config.load_not_before = Some(not_before);
    assert!(matches!(lab.prepare_with(&config), Preflight::Turn(_)));
    assert!(Instant::now() >= not_before);
}

// ---------------------------------------------------------------------------
// The turn
// ---------------------------------------------------------------------------

/// A branch that moved gets an agent turn. The tip is on the row, the
/// worktree's state is pinned, and the prompt carries what the agent needs
/// to land the commits from where it is.
#[test]
fn a_branch_that_moved_gets_a_turn_with_what_it_needs_in_the_prompt() {
    let lab = lab();
    let (first, second) = lab.repo.implement();
    let tip = lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();

    let prepared = lab.prepared_turn();

    assert_eq!(prepared.tip, tip);
    assert_eq!(lab.row().pre_head_sha.as_deref(), Some(&*tip));
    assert!(lab.pinned());
    assert_eq!(prepared.snapshot.tip, tip);
    assert_eq!(lab.main_state(), before, "preparing a turn changes nothing");
    // The clone's own git directory, which the worktrees share.
    assert_eq!(
        prepared.git_dir.canonicalize().unwrap(),
        lab.repo.clone.path().join(".git").canonicalize().unwrap()
    );

    let prompt = &prepared.prompt;
    let main = lab.repo.main.display();
    let base = &lab.repo.base;
    assert!(prompt.starts_with(INTEGRATION_RESUME_PROMPT), "{prompt}");
    assert!(prompt.contains("it has moved on while you worked"));
    assert!(prompt.contains(&format!("Branch worktree (integrate here):  {main}\n")));
    assert!(prompt.contains(&format!(
        "Your worktree (working directory):  {}\n",
        lab.repo.side.display()
    )));
    assert!(prompt.contains(&format!("{base}..{second}   (2 commits)\n")));
    assert!(prompt.contains(&format!("    {} fix: change shared\n", &second[..12])));
    assert!(prompt.contains(&format!("    {} feat: add feature\n", &first[..12])));
    assert!(prompt.contains(&format!("Branch tip now:                     {tip}\n")));
    assert!(prompt.contains(&format!("    {} fix: landed meanwhile\n", &tip[..12])));
    assert!(prompt.contains(&format!("git -C {main} cherry-pick {base}..{second}\n")));
    assert!(prompt.contains(
        "They are not yours.\nLeave them exactly as they are:\n    keep.txt\n    notes.txt\n"
    ));
    assert!(prompt.contains(&format!(
        "- HEAD descends from {tip} and contains your work."
    )));
    // A harness that refuses a write outside the working directory is to
    // be asked again, not given up on.
    assert!(prompt.contains(
        "If a command there is blocked or refused, ask for the\n\
         permission it needs and run the same command again."
    ));
    assert!(!prompt.contains("stop and"), "{prompt}");
}

/// The integration turn is the same session's conversation, still in its
/// side worktree, and the one run that names the branch's worktree and
/// the clone's git directory as additional directories. Its commit is read
/// from the branch's worktree.
#[test]
fn the_turn_is_the_sessions_own_run_with_the_two_directories_added() {
    let lab = lab();
    lab.repo.implement();
    let tip = lab.repo.land_a_conflicting_commit();
    let mut config = lab.config();
    let mut follow_up = store::QueuedSessionMessage::new(
        &lab.session_id,
        Some(&lab.branch.id),
        "and update the docs",
        &["image-1".to_string()],
    );
    follow_up.id = "follow-up-1".to_string();
    config.queued_message = Some(follow_up);
    let prepared = match lab.prepare_with(&config) {
        Preflight::Turn(prepared) => prepared,
        other => panic!("expected a turn, got {other:?}"),
    };
    let git_dir = prepared.git_dir.clone();
    let turn = lab.turn(&prepared);

    let run = turn_session_config(&config, prepared, turn);

    assert_eq!(run.session_id, lab.session_id);
    assert_eq!(run.working_dir, lab.repo.side);
    assert_eq!(run.agent_session_id.as_deref(), Some("conversation-1"));
    assert_eq!(run.pre_head_sha.as_deref(), Some(&*tip));
    assert_eq!(
        run.integration
            .as_ref()
            .expect("the run carries its integration turn")
            .additional_directories(),
        vec![lab.repo.main.clone(), git_dir.clone()]
    );
    assert_eq!(run.commit_dir.as_deref(), Some(&*lab.repo.main));
    assert_eq!(run.workspace_name, None);
    assert_eq!(run.queued_message_id.as_deref(), Some("follow-up-1"));
    assert_eq!(run.image_ids, vec!["image-1".to_string()]);
    assert!(run.prompt.starts_with(INTEGRATION_RESUME_PROMPT));

    // What the runner grants from it.
    let access = crate::session_runner::second_directory::access_for(&run, Some("claude"))
        .expect("the turn is given its second directory");
    assert_eq!(access.directories, vec![lab.repo.main.clone(), git_dir]);
}

// ---------------------------------------------------------------------------
// The end of the turn
// ---------------------------------------------------------------------------

/// A turn that landed the commits is recorded: the phase moves on, the
/// snapshot is let go, the decision stands, and the hooks link the
/// branch's `HEAD`, not the side worktree's, to the session's commit.
#[test]
fn a_turn_that_landed_is_recorded_and_its_commit_is_the_branchs_head() {
    let lab = lab();
    lab.repo.implement();
    let tip = lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let config = lab.config();
    let prepared = lab.prepared_turn();
    let turn = lab.turn(&prepared);
    lab.agent_lands_over_the_conflict();
    let landed = lab.main_head();
    assert_ne!(landed, tip);

    let decided = settle_turn(&turn, &lab.session_id, &lab.store, completed()).decision;

    assert_eq!(decided, completed());
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));
    assert_eq!(lab.row().status, SessionStatus::Running);
    assert!(!lab.pinned());
    assert_eq!(lab.main_head(), landed);
    assert_eq!(read(&lab.repo.main, "keep.txt"), "keep, edited\n");

    let run = turn_session_config(&config, prepared, turn);
    let implementing =
        crate::session_runner::independent::implementing_session(&lab.store, &lab.session_id);
    assert!(implementing.is_none());
    crate::session_runner::detect_turn_artifacts(
        &run,
        true,
        &CompletionReason::TurnComplete,
        false,
        &lab.store,
        0,
        None,
    );
    assert_eq!(lab.recorded_commit(), Some(landed.clone()));
    assert_ne!(Some(lab.side_head()), lab.recorded_commit());
}

/// The same run without a `commit_dir` is every other run: its commit is
/// read from its working directory.
#[test]
fn a_run_without_a_commit_dir_reads_its_commit_from_its_working_directory() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let config = lab.config();
    let prepared = lab.prepared_turn();
    let turn = lab.turn(&prepared);
    let mut run = turn_session_config(&config, prepared, turn);
    run.commit_dir = None;
    run.pre_head_sha = Some(lab.repo.base.clone());

    crate::session_runner::detect_turn_artifacts(
        &run,
        true,
        &CompletionReason::TurnComplete,
        false,
        &lab.store,
        0,
        None,
    );

    assert_eq!(lab.recorded_commit(), Some(lab.side_head()));
}

/// A turn that did not complete links nothing, wherever it left `HEAD`.
#[test]
fn a_turn_that_did_not_complete_links_no_commit() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let config = lab.config();
    let prepared = lab.prepared_turn();
    let turn = lab.turn(&prepared);
    lab.agent_lands_over_the_conflict();
    let run = turn_session_config(&config, prepared, turn);

    for reason in [CompletionReason::Interrupted, CompletionReason::Crashed] {
        let hooks = crate::session_runner::detect_turn_artifacts(
            &run, false, &reason, false, &lab.store, 0, None,
        );
        assert!(hooks.is_none());
        assert_eq!(lab.recorded_commit(), None);
    }
}

/// A Stop mid-pick: the pick is aborted, the branch is back at its tip
/// with the user's uncommitted work as it was, and the session stays in
/// the integrating phase for Retry.
#[test]
fn a_stop_puts_the_branch_worktree_back() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let prepared = lab.prepared_turn();
    // Stopped on the conflict, with the first commit already applied.
    lab.agent_picks().unwrap_err();
    assert_ne!(lab.main_state(), before);

    let (status, error, reason, recovery) = lab.settle(&prepared, stopped());

    assert_eq!(
        (status, &reason, &recovery),
        ("cancelled", &CompletionReason::Interrupted, &None)
    );
    // Ending the pick took the conflict out of the worktree. It is in a
    // commit, and the stopped row says which.
    let kept = lab.kept_commit_named_in(error.as_deref());
    assert!(lab.held(&kept, "shared.txt").contains("<<<<<<<"));
    assert_eq!(lab.main_state(), before);
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrating));
    assert_eq!(lab.recorded_commit(), None);
    assert!(!lab.pinned());
}

/// A turn that failed after it had landed commits and left a mess: all of
/// it comes back off, and the row's error says what was done.
#[test]
fn an_error_puts_the_branch_worktree_back_and_says_so() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    let landed = lab.main_head();
    write(&lab.repo.main, "keep.txt", "keep, edited by the agent\n");
    write(&lab.repo.main, "debug.log", "left behind\n");

    let (status, error, reason, recovery) = lab.settle(
        &prepared,
        (
            "error",
            Some("The agent process exited.".to_string()),
            CompletionReason::Crashed,
            None,
        ),
    );

    assert_eq!(status, "error");
    assert_eq!(reason, CompletionReason::Crashed);
    assert_eq!(recovery, None);
    let error = error.unwrap();
    assert!(error.starts_with("The agent process exited. The branch worktree was put back to"));
    // What was left is in a commit made on where the branch was, so the
    // commits that came off it are held too.
    let kept = lab.kept_commit_named_in(Some(&error));
    assert_eq!(lab.held(&kept, "keep.txt"), "keep, edited by the agent\n");
    assert_eq!(lab.held(&format!("{kept}^3"), "debug.log"), "left behind\n");
    assert_eq!(
        try_git(&lab.repo.main, &["rev-parse", &format!("{kept}^1")])
            .unwrap()
            .trim(),
        landed
    );
    assert_eq!(lab.main_state(), before);
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrating));
    assert!(!lab.pinned());
}

/// A provider limit or the network pausing the turn: the worktree is put
/// back like any turn that did not land, and the session goes back to
/// waiting for the branch, so the branch's next session can start and the
/// pause's end re-queues this one.
#[test]
fn a_pause_puts_the_branch_worktree_back_and_the_session_waits_again() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let prepared = lab.prepared_turn();
    lab.agent_picks().unwrap_err();
    let paused: TerminalDecision = (
        "paused",
        Some("You have hit your usage limit.".to_string()),
        CompletionReason::RateLimited,
        Some(RateLimitRecovery::default()),
    );

    let decided = lab.settle(&prepared, paused.clone());

    // The pause stands as decided, recovery details and all: they are what
    // makes the write that follows a pause. Its text gains where the
    // stopped pick went.
    assert_eq!(
        (decided.0, &decided.2, &decided.3),
        (paused.0, &paused.2, &paused.3)
    );
    let text = decided.1.as_deref().unwrap();
    assert!(
        text.starts_with("You have hit your usage limit. "),
        "{text}"
    );
    let kept = lab.kept_commit_named_in(Some(text));
    assert!(lab.held(&kept, "shared.txt").contains("<<<<<<<"));
    assert_eq!(lab.main_state(), before);
    assert!(!lab.pinned());

    // What `finish_session_run` does next for a paused integration.
    wait_again(&lab.store, &lab.session_id);
    assert!(lab
        .store
        .transition_running_to_rate_limited(&lab.session_id, decided.1.as_deref(), None, None)
        .unwrap());
    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Paused);
    assert_eq!(
        row.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    // And when the pause clears, the row is the queue's again.
    assert!(lab
        .store
        .requeue_paused_independent_session_for_integration(&lab.session_id)
        .unwrap());
    assert_eq!(lab.row().status, SessionStatus::Queued);
}

/// A turn that ended "completed" without the commits properly on the
/// branch fails, whatever it left, and the worktree is put back.
#[test]
fn a_completed_turn_that_did_not_land_fails_and_is_put_back() {
    type Agent = fn(&Lab);
    let cases: [(&str, Agent, &str); 5] = [
        ("did nothing", |_| {}, "no commit on the branch"),
        (
            "stopped on the conflict",
            |lab| {
                lab.agent_picks().unwrap_err();
            },
            "cherry-pick",
        ),
        (
            "left a new untracked file",
            |lab| {
                lab.agent_lands_over_the_conflict();
                write(&lab.repo.main, "debug.log", "left behind\n");
            },
            "debug.log",
        ),
        (
            "changed the user's uncommitted work",
            |lab| {
                lab.agent_lands_over_the_conflict();
                write(&lab.repo.main, "keep.txt", "keep, edited by the agent\n");
            },
            "keep.txt",
        ),
        (
            "left the branch",
            |lab| {
                lab.agent_lands_over_the_conflict();
                try_git(&lab.repo.main, &["checkout", "-q", "--detach"]).unwrap();
            },
            "detached",
        ),
    ];
    for (name, agent, why) in cases {
        let lab = lab();
        lab.repo.implement();
        lab.repo.land_a_conflicting_commit();
        leave_unrelated_changes(&lab.repo.main, false);
        let before = lab.main_state();
        let prepared = lab.prepared_turn();
        agent(&lab);

        let (status, error, reason, recovery) = lab.settle(&prepared, completed());

        let error = error.unwrap_or_default();
        assert_eq!(status, "error", "{name}");
        assert_eq!(reason, CompletionReason::TurnComplete, "{name}");
        assert_eq!(recovery, None, "{name}");
        assert!(
            error.starts_with("The integration did not land: "),
            "{name}: {error}"
        );
        assert!(error.contains(why), "{name}: {error}");
        assert_eq!(lab.phase(), Some(IndependentPhase::Integrating), "{name}");
        assert_eq!(lab.recorded_commit(), None, "{name}");
        if name == "left the branch" {
            // Not on the branch, so nothing there is the integration's to
            // reset: it is left, and the row says it needs attention.
            assert!(error.contains("needs attention"), "{name}: {error}");
            assert!(lab.pinned(), "{name}");
        } else {
            assert_eq!(lab.main_state(), before, "{name}");
            assert!(!lab.pinned(), "{name}");
        }
    }
}

/// The user reset the branch during the turn. Validation fails, because
/// `HEAD` no longer descends from the tip, and the restore leaves the
/// branch where the user put it.
#[test]
fn a_branch_reset_under_the_turn_is_left_where_it_was_put() {
    let lab = lab();
    lab.repo.implement();
    let tip = lab.repo.land_a_conflicting_commit();
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    try_git(&lab.repo.main, &["reset", "-q", "--hard", &lab.repo.base]).unwrap();

    let (status, error, ..) = lab.settle(&prepared, completed());

    let error = error.unwrap();
    assert_eq!(status, "error");
    assert!(error.contains("was moved to"), "{error}");
    assert!(error.contains("needs attention"), "{error}");
    assert!(
        error.contains(&format!("It was at {}", &tip[..12])),
        "{error}"
    );
    assert_eq!(lab.main_head(), lab.repo.base);
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrating));
}

/// A Stop whose own write ended the row after the turn completed and
/// before it was recorded wins: the commits come back off the branch.
#[test]
fn a_stop_that_ended_the_row_before_it_was_recorded_takes_the_commits_back() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let before = lab.main_state();
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    let landed = lab.main_head();
    assert!(lab
        .store
        .transition_from_running(
            &lab.session_id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap());

    let (status, error, reason, recovery) = lab.settle(&prepared, completed());

    assert_eq!(
        (status, &reason, &recovery),
        ("cancelled", &CompletionReason::Interrupted, &None)
    );
    // The commits hold a conflict resolved by hand, which the session's
    // own do not: they are under a ref, and the row says which.
    assert_eq!(lab.kept(), [landed.clone()]);
    let error = error.expect("where the commits went");
    assert!(error.contains(&landed), "{error}");
    assert!(
        error.contains(&git::kept_changes_namespace(&lab.session_id).unwrap()),
        "{error}"
    );
    assert_eq!(lab.main_state(), before);
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrating));
    assert!(!lab.pinned());
}

/// The snapshot goes before the landing is recorded, so no landed session
/// has one. A snapshot that cannot be deleted stops the landing: the row
/// is not `integrated`, and the commits come back off the branch.
#[test]
fn a_snapshot_that_cannot_be_let_go_of_stops_the_landing_from_being_recorded() {
    let lab = lab();
    lab.repo.implement();
    let tip = lab.repo.land_a_conflicting_commit();
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    // Something has the snapshot's ref locked.
    let namespace = git::integration_snapshot_namespace(&lab.session_id).unwrap();
    let lock = lab
        .repo
        .clone
        .path()
        .join(".git")
        .join(format!("{namespace}tip.lock"));
    std::fs::write(&lock, "").unwrap();

    let (status, error, ..) = lab.settle(&prepared, completed());

    let error = error.unwrap();
    assert_eq!(status, "error");
    assert!(error.contains("did not land"), "{error}");
    assert!(error.contains("could not be let go of"), "{error}");
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrating));
    assert_eq!(lab.recorded_commit(), None);
    assert_eq!(lab.main_head(), tip, "the commits were taken back");
    assert!(lab.pinned());

    // Once the lock is gone the next attempt starts over from the tip.
    std::fs::remove_file(&lock).unwrap();
    assert_eq!(lab.prepared_turn().tip, tip);
}

/// The order itself, on a row that lands: by the time the phase reads
/// `integrated` there is no snapshot.
#[test]
fn recording_a_landing_lets_the_snapshot_go_first() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    assert!(lab.pinned());

    assert_eq!(
        settle::record_landing(&lab.store, &lab.repo.main, &lab.session_id, None),
        LandingRecord::Recorded
    );

    assert!(!lab.pinned());
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));
    drop(prepared);
}

/// A Stop that lands after the run decided replaces the whole decision.
/// The text that says the branch's worktree was left needing attention
/// was only in that decision's error; the stopped row still carries it.
#[test]
fn a_late_stop_keeps_what_the_worktree_was_left_needing() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    // The restore will find a branch it must not reset.
    try_git(&lab.repo.main, &["reset", "-q", "--hard", &lab.repo.base]).unwrap();
    let settled = settle_turn(
        &lab.turn(&prepared),
        &lab.session_id,
        &lab.store,
        completed(),
    );
    assert_eq!(settled.decision.0, "error");

    let (status, error, reason, recovery) = decision_after_late_stop(
        settled.decision,
        settled.attention,
        Some(CompletionReason::Interrupted),
    );

    assert_eq!(status, "cancelled");
    assert_eq!(reason, CompletionReason::Interrupted);
    assert!(recovery.is_none());
    let error = error.expect("the stopped row says what is wrong");
    assert!(error.contains("needs attention"), "{error}");
    assert!(error.contains("was moved to"), "{error}");
}

/// A late Stop over a worktree that was put back says nothing, as before,
/// and with no late Stop the decision is the run's own.
#[test]
fn a_late_stop_over_a_restored_worktree_adds_nothing() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let prepared = lab.prepared_turn();
    // The agent failed before it had touched the worktree.
    let failed: TerminalDecision = (
        "error",
        Some("the agent failed".to_string()),
        CompletionReason::TurnComplete,
        None,
    );
    let settled = settle_turn(&lab.turn(&prepared), &lab.session_id, &lab.store, failed);
    assert_eq!(settled.attention, None);
    let decided_error = settled.decision.1.clone();
    assert!(decided_error.is_some());

    let unchanged = decision_after_late_stop(settled.decision.clone(), None, None);
    assert_eq!(unchanged.1, decided_error);
    let stopped_late = decision_after_late_stop(
        settled.decision,
        settled.attention,
        Some(CompletionReason::Interrupted),
    );
    assert_eq!(stopped_late, stopped());
}

/// A late Stop over a worktree the restore took something out of still
/// says where it went: the kept commit is named nowhere else.
#[test]
fn a_late_stop_keeps_where_the_restore_put_what_it_took_out() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let prepared = lab.prepared_turn();
    lab.agent_picks().unwrap_err();
    let failed: TerminalDecision = (
        "error",
        Some("the agent failed".to_string()),
        CompletionReason::TurnComplete,
        None,
    );
    let settled = settle_turn(&lab.turn(&prepared), &lab.session_id, &lab.store, failed);

    let (status, error, _, _) = decision_after_late_stop(
        settled.decision,
        settled.attention,
        Some(CompletionReason::Interrupted),
    );

    assert_eq!(status, "cancelled");
    let kept = lab.kept_commit_named_in(error.as_deref());
    assert!(lab.held(&kept, "shared.txt").contains("<<<<<<<"));
}

// ---------------------------------------------------------------------------
// Retry
// ---------------------------------------------------------------------------

/// A retry after a turn that failed starts from the branch as it is then:
/// nothing of the failed attempt is left, and the next preparation takes a
/// new snapshot at the tip it finds.
#[test]
fn a_retry_starts_again_from_the_tip_it_finds() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let prepared = lab.prepared_turn();
    lab.agent_picks().unwrap_err();
    lab.settle(&prepared, stopped());
    // More lands before the retry.
    let tip = lab.repo.commit_file(
        &lab.repo.main,
        "other.txt",
        "landed later\n",
        "chore: later",
    );

    let prepared = lab.prepared_turn();

    assert_eq!(prepared.tip, tip);
    assert_eq!(lab.row().pre_head_sha.as_deref(), Some(&*tip));
    assert!(prepared.prompt.contains("chore: later"));
}

/// A worktree an earlier attempt left owed a restore is restored before
/// anything else is looked at, when the branch is still where that attempt
/// began: nothing has landed on it since.
#[test]
fn an_earlier_attempts_unrestored_worktree_is_restored_first() {
    let lab = lab();
    let (_, conflicting) = lab.repo.implement();
    let tip = lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let abandoned = lab.prepared_turn();
    // The agent stopped in a conflict, with nothing committed yet.
    try_git(&lab.repo.main, &["cherry-pick", &conflicting]).unwrap_err();
    drop(abandoned);
    assert!(lab.pinned());
    assert_eq!(lab.main_head(), tip);

    // The restore ends the pick, which takes the conflict out of the
    // worktree, and nothing says the attempt left it and not someone
    // since. It is in a commit, and the Retry is refused once to say so.
    let refusal = lab.retry_refused();
    let kept = lab.kept_commit_named_in(Some(&refusal));
    assert!(lab.held(&kept, "shared.txt").contains("<<<<<<<"));
    assert_eq!(lab.main_state(), before);
    assert!(!lab.pinned());

    let prepared = lab.prepared_turn();

    assert_eq!(prepared.tip, tip);
    assert_eq!(lab.main_state(), before);
    assert!(lab.pinned(), "the new attempt's own snapshot");
    assert_eq!(read(&lab.repo.main, "keep.txt"), "keep, edited\n");
}

impl Lab {
    /// What a restore that could not be done leaves beside the snapshot:
    /// the commit the branch was at when it gave up.
    fn an_earlier_restore_gave_up(&self) {
        let namespace = git::integration_snapshot_namespace(&self.session_id).unwrap();
        try_git(
            &self.repo.main,
            &[
                "update-ref",
                &format!("{namespace}left-at"),
                &self.main_head(),
            ],
        )
        .unwrap();
    }
}

/// The same for an attempt whose turn had committed: its restore could not
/// be done then, and recorded where it left the branch. The branch is
/// still there, so the commit past the tip is the turn's and comes off.
#[test]
fn an_earlier_attempts_commits_are_taken_back_when_nothing_landed_since() {
    let lab = lab();
    lab.repo.implement();
    let tip = lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let abandoned = lab.prepared_turn();
    lab.agent_picks().unwrap_err();
    assert_ne!(lab.main_head(), tip, "the first pick is on the branch");
    let left_at = lab.main_head();
    lab.an_earlier_restore_gave_up();
    drop(abandoned);

    // Refused once, to say where the stopped pick went. The commit is
    // made on where the branch was, so it holds the turn's commit too.
    let refusal = lab.retry_refused();
    let kept = lab.kept_commit_named_in(Some(&refusal));
    assert_eq!(
        try_git(&lab.repo.main, &["rev-parse", &format!("{kept}^1")])
            .unwrap()
            .trim(),
        left_at
    );
    assert_eq!(lab.main_head(), tip);
    assert_eq!(lab.main_state(), before);

    let prepared = lab.prepared_turn();

    assert_eq!(prepared.tip, tip);
    assert_eq!(lab.main_state(), before);
}

/// A turn that left commits and nothing else has nothing uncommitted to
/// set aside. Its commits come off the branch, under a ref, and the Retry
/// goes ahead without a refusal: they are the attempt's own, and the
/// session's are still in its side worktree.
#[test]
fn an_earlier_attempts_commits_alone_do_not_refuse_the_retry() {
    let lab = lab();
    let (first, _) = lab.repo.implement();
    let tip = lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let abandoned = lab.prepared_turn();
    try_git(&lab.repo.main, &["cherry-pick", &first]).unwrap();
    let left_at = lab.main_head();
    lab.an_earlier_restore_gave_up();
    drop(abandoned);

    let prepared = lab.prepared_turn();

    assert_eq!(prepared.tip, tip);
    assert_eq!(lab.main_state(), before);
    assert_eq!(lab.kept(), [left_at]);
}

/// The reset a Retry must not make. The earlier attempt ended with its
/// snapshot pinned, the session gave the branch up, and other sessions
/// landed since. `HEAD` descends from the snapshot's tip, which is all the
/// restore used to ask, and every commit past it is someone else's. The
/// Retry leaves the branch where it is, lets the snapshot go, and lands
/// from the branch as it finds it.
#[test]
fn a_retry_does_not_reset_a_branch_others_have_landed_on() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let abandoned = lab.prepared_turn();
    drop(abandoned);
    assert!(lab.pinned());
    // The queue went on: two sessions landed.
    lab.repo.commit_file(
        &lab.repo.main,
        "landed-1.txt",
        "one\n",
        "feat: landed since, 1",
    );
    let landed = lab.repo.commit_file(
        &lab.repo.main,
        "landed-2.txt",
        "two\n",
        "feat: landed since, 2",
    );

    let prepared = lab.prepared_turn();

    assert_eq!(prepared.tip, landed, "it starts from the branch as it is");
    assert_eq!(lab.main_head(), landed);
    assert_eq!(read(&lab.repo.main, "landed-1.txt"), "one\n");
    assert_eq!(read(&lab.repo.main, "landed-2.txt"), "two\n");
    assert_eq!(
        prepared.snapshot.tip, landed,
        "the new attempt's own snapshot"
    );
}

/// The same with a commit of the earlier turn under what landed since, and
/// uncommitted changes of the user's in the old snapshot. Nothing is
/// reset. The first Retry is refused, to say where those changes are kept,
/// and the next one starts from the branch as it is.
#[test]
fn a_retry_over_a_moved_branch_says_where_the_old_snapshots_changes_are() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let abandoned = lab.prepared_turn();
    lab.agent_picks().unwrap_err();
    lab.an_earlier_restore_gave_up();
    drop(abandoned);
    let changes = git::pinned_integration_snapshot(&lab.repo.main, &lab.session_id)
        .unwrap()
        .unwrap()
        .changes
        .expect("the user's changes");
    // Someone ended the pick by hand, and a session landed.
    try_git(&lab.repo.main, &["cherry-pick", "--abort"]).unwrap();
    let landed = lab.repo.commit_file(
        &lab.repo.main,
        "landed.txt",
        "landed\n",
        "feat: landed since",
    );
    let before = lab.main_state();

    let refusal = match lab.prepare() {
        Preflight::Refused(refusal) => refusal,
        other => panic!("expected a refusal, got {other:?}"),
    };

    assert!(refusal.contains("has moved since"), "{refusal}");
    assert_eq!(lab.kept_commit_named_in(Some(&refusal)), changes);
    assert_eq!(lab.main_head(), landed);
    assert_eq!(lab.main_state(), before, "nothing was touched");
    assert!(!lab.pinned(), "the old snapshot is let go");
    // The commit is still in the clone for whoever needs it, and under a
    // ref of its own: the snapshot's refs were the only thing naming it,
    // the row's text is replaced by the next attempt, and `git gc` prunes
    // what nothing names.
    let kept = git::list_kept_changes(&lab.repo.main, &lab.session_id).unwrap();
    assert_eq!(kept, [changes.clone()]);
    let kept_ref = git::list_kept_refs(&lab.repo.main)
        .unwrap()
        .into_iter()
        .find(|kept| kept.commit == changes)
        .expect("the ref")
        .reference;
    assert!(
        kept_ref.starts_with(&git::kept_changes_namespace(&lab.session_id).unwrap()),
        "{kept_ref}"
    );
    // The row names the commit and the namespace, which stay. The ref's
    // own name does not: it is renamed when its time is counted again.
    assert!(
        refusal.contains(&git::kept_changes_namespace(&lab.session_id).unwrap()),
        "{refusal}"
    );
    try_git(&lab.repo.main, &["gc", "-q", "--prune=now"]).unwrap();
    try_git(&lab.repo.main, &["cat-file", "-e", &changes]).unwrap();
    // What the row prints works over the worktree as it was left, where
    // the changes still are and an apply of the whole commit would stop
    // on them, and brings them back to one that has lost them. They are
    // the changes to tracked files: a snapshot lists the untracked files
    // and does not hold them, and the row does not say it does.
    assert!(
        refusal.contains("The uncommitted changes to tracked files that the branch worktree had"),
        "{refusal}"
    );
    assert_eq!(
        printed_commands(&refusal),
        [format!(
            "git --literal-pathspecs restore --source={changes} --worktree -- keep.txt"
        )]
    );
    // The transcript has the same command, in a code block of its own.
    let notes = lab.kept_work_notes();
    let note = notes
        .iter()
        .find(|note| note.contains("The uncommitted changes to tracked files"))
        .expect("the transcript says it too");
    assert!(
        note.contains("\n\n```\ngit --literal-pathspecs restore "),
        "{note}"
    );
    assert_eq!(printed_commands(note), printed_commands(&refusal));
    run_as_printed(&lab.repo.main, &refusal);
    assert_eq!(lab.main_state(), before);
    try_git(&lab.repo.main, &["checkout", "--", "keep.txt"]).unwrap();
    assert_ne!(lab.main_state(), before);
    run_as_printed(&lab.repo.main, &refusal);
    assert_eq!(lab.main_state(), before);

    let prepared = lab.prepared_turn();
    assert_eq!(prepared.tip, landed);
    // The retry, and whatever drops a snapshot after it, leaves it there.
    lab.settle(&prepared, stopped());
    assert_eq!(
        git::list_kept_changes(&lab.repo.main, &lab.session_id).unwrap(),
        [changes]
    );
}

/// The Retry that must not throw another session's work away. A's turn
/// had picked one commit when it was stopped, and its restore could not
/// be done, so A's row ended with the snapshot pinned and the branch one
/// commit past the tip. The queue went on: B, a serial session, was
/// started in the branch's worktree and stopped before it committed, with
/// an edit to a tracked file and a new file there. Then A is retried.
///
/// The branch is where A left it, so A's restore resets it. B's edit and
/// B's new file are set aside in a commit, the worktree goes back to how
/// A's turn found it, and the Retry is refused once to say so. The next
/// Retry integrates.
#[test]
fn a_retrys_restore_sets_aside_the_work_another_session_left_in_the_worktree() {
    let lab = lab();
    let (first, _) = lab.repo.implement();
    let tip = lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let abandoned = lab.prepared_turn();
    try_git(&lab.repo.main, &["cherry-pick", &first]).unwrap();
    assert_ne!(lab.main_head(), tip, "A's pick is on the branch");
    lab.an_earlier_restore_gave_up();
    drop(abandoned);
    // B, in the worktree A gave up.
    write(
        &lab.repo.main,
        "other.txt",
        "half done by the next session\n",
    );
    write(&lab.repo.main, "b/new.txt", "new, not committed yet\n");

    let refusal = lab.retry_refused();

    // The row says where B's work went: the edit and the new file.
    let kept = lab.kept_commit_named_in(Some(&refusal));
    assert_eq!(lab.kept(), [kept.clone()], "one commit set aside");
    assert!(refusal.contains("other.txt"), "{refusal}");
    assert!(refusal.contains("b/new.txt"), "{refusal}");
    assert_eq!(
        lab.held(&kept, "other.txt"),
        "half done by the next session\n"
    );
    assert_eq!(
        lab.held(&format!("{kept}^3"), "b/new.txt"),
        "new, not committed yet\n"
    );
    // A's pick is off the branch and the worktree is as A's turn found it.
    assert_eq!(lab.main_head(), tip);
    assert!(!lab.pinned());
    assert_eq!(lab.main_state(), before);

    // The next Retry has nothing owed and integrates.
    let prepared = lab.prepared_turn();
    assert_eq!(prepared.tip, tip);
}

// ---------------------------------------------------------------------------
// Commits that are on the branch already
// ---------------------------------------------------------------------------

impl Lab {
    /// The preparation of a session whose commits are found on the branch.
    /// Returns the commit it is to be recorded at, having checked that
    /// nothing was touched.
    fn found_already_landed(&self) -> String {
        let before = self.main_state();
        let commit = match self.prepare() {
            Preflight::AlreadyLanded { commit } => commit,
            other => panic!("expected the commits to be found on the branch, got {other:?}"),
        };
        assert_eq!(self.main_state(), before, "nothing was touched");
        assert!(!self.pinned(), "nothing is pinned");
        commit
    }

    fn record_already_landed(&self, commit: &str) -> Ending {
        already_landed_ending(&self.config(), &self.store, commit, || {
            panic!("nothing stopped it")
        })
    }

    /// What is left when the record of a landing is cut short after the
    /// snapshot was let go and before the phase was written: the commits
    /// on the branch, nothing pinned, and the row never marked. The run's
    /// process is gone, its row was ended by the dead-owner recovery, and
    /// the queue has claimed the session again.
    fn the_landing_was_never_recorded(&self) {
        git::discard_integration_snapshot(&self.repo.main, &self.session_id).unwrap();
        assert!(self
            .store
            .transition_from_running(
                &self.session_id,
                SessionStatus::Error,
                None,
                Some(&CompletionReason::AppQuit),
            )
            .unwrap());
        assert!(self
            .store
            .requeue_independent_session_for_integration(&self.session_id)
            .unwrap());
        assert!(self
            .store
            .claim_independent_session_for_integration(&self.session_id)
            .unwrap());
        assert_eq!(self.phase(), Some(IndependentPhase::Integrating));
        assert_eq!(self.recorded_commit(), None);
    }
}

/// A fast-forward whose record was cut short: the session's own commits
/// are on the branch, the row is still integrating, and no snapshot is
/// left to take them back with. The next attempt finds them there and
/// records the landing, with no turn and nothing done to the worktree.
#[test]
fn a_fast_forward_that_was_never_recorded_is_recorded_by_the_next_attempt() {
    let lab = lab();
    let (_, second) = lab.repo.implement();
    match lab.prepare() {
        Preflight::FastForwarded(_) => {}
        other => panic!("expected a fast-forward, got {other:?}"),
    }
    assert_eq!(lab.main_head(), second);
    lab.the_landing_was_never_recorded();

    let commit = lab.found_already_landed();

    assert_eq!(commit, second);
    assert_eq!(
        lab.record_already_landed(&commit),
        Ending {
            status: SessionStatus::Completed,
            error: None,
            reason: CompletionReason::TurnComplete,
        }
    );
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));
    assert_eq!(lab.recorded_commit(), Some(second.clone()));
    assert_eq!(lab.main_head(), second);
}

/// The same for a turn's cherry-pick. Asked to pick again, an agent finds
/// every pick empty and leaves the branch where it is, and the check after
/// the turn fails a branch that did not move: without this the session
/// could never land. The landing is recorded at the copy of the session's
/// last commit, which is the branch's head here.
#[test]
fn a_cherry_pick_that_was_never_recorded_is_recorded_by_the_next_attempt() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.commit_file(
        &lab.repo.main,
        "landed.txt",
        "landed\n",
        "feat: landed meanwhile",
    );
    let prepared = lab.prepared_turn();
    lab.agent_picks().unwrap();
    let picked = lab.main_head();
    assert_ne!(picked, lab.side_head(), "copies, not the session's own");
    assert_ne!(picked, prepared.tip);
    lab.the_landing_was_never_recorded();

    let commit = lab.found_already_landed();

    assert_eq!(commit, picked);
    assert_eq!(
        lab.record_already_landed(&commit).status,
        SessionStatus::Completed
    );
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));
    assert_eq!(lab.recorded_commit(), Some(picked.clone()));
    assert_eq!(lab.main_head(), picked);
}

/// Other commits may have landed on top before the session is looked at
/// again. The session's commit is still the copy of its own last commit,
/// not the branch's head, which is someone else's.
#[test]
fn a_landing_found_under_later_commits_is_recorded_at_the_sessions_own_commit() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.commit_file(
        &lab.repo.main,
        "landed.txt",
        "landed\n",
        "feat: landed meanwhile",
    );
    lab.prepared_turn();
    lab.agent_picks().unwrap();
    let picked = lab.main_head();
    lab.the_landing_was_never_recorded();
    let later = lab.repo.commit_file(
        &lab.repo.main,
        "later.txt",
        "later\n",
        "feat: landed on top",
    );

    let commit = lab.found_already_landed();

    assert_eq!(commit, picked);
    lab.record_already_landed(&commit);
    assert_eq!(lab.recorded_commit(), Some(picked));
    assert_eq!(lab.main_head(), later);
}

impl Lab {
    /// A turn that resolved a conflict by hand, validated, and whose
    /// record was then cut short between letting the snapshot go and the
    /// phase write, by the code that records it. Returns the commit the
    /// branch was left at. The row is then as a dead owner's is once it
    /// has been recovered and claimed again.
    fn a_hand_resolved_landing_was_never_recorded(&self) -> String {
        self.repo.implement();
        self.repo.land_a_conflicting_commit();
        leave_unrelated_changes(&self.repo.main, false);
        let prepared = self.prepared_turn();
        self.agent_lands_over_the_conflict();
        let landed = self.main_head();
        settle::seams::cut_the_next_record_short();

        let (status, error, _, _) = self.settle(&prepared, completed());

        assert_eq!(status, "error");
        let error = error.unwrap();
        assert!(error.contains("could not be marked as landed"), "{error}");
        assert!(!self.pinned(), "the snapshot went before the write");
        assert_eq!(self.main_head(), landed, "the commits stay on the branch");
        self.the_landing_was_never_recorded();
        landed
    }

    fn landing_marks(&self) -> Vec<String> {
        git::list_landing_marks(&self.repo.main).unwrap()
    }
}

/// A landing whose pick was resolved by hand makes a different change
/// from the session's own commit, so git cannot find it on the branch by
/// what it changes. The run that validated it marked it in the clone
/// before it let the snapshot go, and the next attempt reads the mark:
/// the landing is recorded where it was made, with no turn.
#[test]
fn a_hand_resolved_landing_that_was_never_recorded_is_recorded_by_the_next_attempt() {
    let lab = lab();
    let landed = lab.a_hand_resolved_landing_was_never_recorded();
    assert_eq!(lab.landing_marks(), std::slice::from_ref(&lab.session_id));

    let commit = lab.found_already_landed();

    assert_eq!(commit, landed);
    assert_eq!(
        lab.record_already_landed(&commit),
        Ending {
            status: SessionStatus::Completed,
            error: None,
            reason: CompletionReason::TurnComplete,
        }
    );
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));
    assert_eq!(lab.recorded_commit(), Some(landed.clone()));
    assert_eq!(lab.main_head(), landed);
    assert_eq!(lab.landing_marks(), [""; 0], "the row says it now");
}

/// The same under commits that landed on top since: the mark names the
/// session's own landing, not the branch's head.
#[test]
fn a_marked_landing_is_found_under_later_commits() {
    let lab = lab();
    let landed = lab.a_hand_resolved_landing_was_never_recorded();
    let later = lab.repo.commit_file(
        &lab.repo.main,
        "later.txt",
        "later\n",
        "feat: landed on top",
    );

    let commit = lab.found_already_landed();

    assert_eq!(commit, landed);
    lab.record_already_landed(&commit);
    assert_eq!(lab.recorded_commit(), Some(landed));
    assert_eq!(lab.main_head(), later);
}

/// Without the mark the session could never land: git does not recognise
/// the resolved pick, so the attempt goes to a turn whose every pick
/// comes out empty.
#[test]
fn git_alone_does_not_find_a_hand_resolved_landing() {
    let lab = lab();
    let landed = lab.a_hand_resolved_landing_was_never_recorded();
    git::discard_landing_marks(&lab.repo.main, &lab.session_id).unwrap();

    let prepared = lab.prepared_turn();

    assert_eq!(prepared.tip, landed);
}

/// A mark counts only while the commit it names is on the branch, and
/// only for the commits it was written for. A branch that was reset to
/// before the landing has not got the session's commits, whatever the
/// mark says; and a mark left from an earlier landing says nothing of the
/// commits a continued session has made since.
#[test]
fn a_mark_speaks_only_for_its_own_commits_while_they_are_on_the_branch() {
    let lab = lab();
    lab.a_hand_resolved_landing_was_never_recorded();
    let tip_before = git::get_head_sha(&lab.repo.main).unwrap();
    // Taken back off the branch by hand.
    try_git(&lab.repo.main, &["reset", "-q", "--hard", "HEAD~2"]).unwrap();
    let reset_to = lab.main_head();
    assert_ne!(reset_to, tip_before);

    assert_eq!(lab.prepared_turn().tip, reset_to);

    // Back on the branch, and the session has a commit more.
    git::discard_integration_snapshot(&lab.repo.main, &lab.session_id).unwrap();
    try_git(&lab.repo.main, &["reset", "-q", "--hard", &tip_before]).unwrap();
    lab.repo
        .commit_file(&lab.repo.side, "more.txt", "more\n", "feat: one more");
    assert_eq!(lab.prepared_turn().tip, tip_before);
}

// ---------------------------------------------------------------------------
// Leftovers in the side worktree of a session found already landed
// ---------------------------------------------------------------------------

/// The session's commits got onto the branch with no turn of its own:
/// applied by hand. Recording that ends the run, and the end of the run
/// removes the side worktree, with files in it that no agent was ever
/// asked about. They are kept in a commit first, and the attempt is
/// refused once to say where. The retry records the landing.
#[test]
fn leftovers_in_the_side_worktree_are_kept_before_a_landing_found_by_git_is_recorded() {
    let lab = lab();
    let (_, second) = lab.repo.implement();
    try_git(&lab.repo.main, &["merge", "-q", "--ff-only", &second]).unwrap();
    write(
        &lab.repo.side,
        "feature.txt",
        "feature, edited after the commit\n",
    );
    write(&lab.repo.side, "scratch/notes.txt", "never committed\n");
    let side_before = State::of(&lab.repo.side);
    let main_before = lab.main_state();

    let refusal = lab.retry_refused();

    assert_eq!(
        lab.phase(),
        Some(IndependentPhase::Integrating),
        "not landed yet"
    );
    assert_eq!(
        State::of(&lab.repo.side),
        side_before,
        "the side worktree is untouched"
    );
    assert_eq!(lab.main_state(), main_before);
    let kept = lab.kept_commit_named_in(Some(&refusal));
    assert!(refusal.contains("feature.txt"), "{refusal}");
    assert!(refusal.contains("scratch/notes.txt"), "{refusal}");
    assert_eq!(
        lab.held(&kept, "feature.txt"),
        "feature, edited after the commit\n"
    );
    assert_eq!(
        lab.held(&format!("{kept}^3"), "scratch/notes.txt"),
        "never committed\n"
    );

    // The retry finds those very files held, and records the landing.
    let commit = lab.found_already_landed();
    assert_eq!(commit, second);
    assert_eq!(
        lab.record_already_landed(&commit).status,
        SessionStatus::Completed
    );
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));
    assert_eq!(lab.kept(), [kept.clone()], "and keeps nothing more");

    // The files come back from the commit as the row said: into the
    // branch worktree, which is the one that stays,
    run_as_printed(&lab.repo.main, &refusal);
    assert_eq!(
        read(&lab.repo.main, "feature.txt"),
        "feature, edited after the commit\n"
    );
    assert_eq!(
        read(&lab.repo.main, "scratch/notes.txt"),
        "never committed\n"
    );
    // and into the worktree they were in, with them still there, which is
    // where an apply of the whole commit stops, and without them.
    run_as_printed(&lab.repo.side, &refusal);
    assert_eq!(State::of(&lab.repo.side), side_before);
    std::fs::remove_dir_all(lab.repo.side.join("scratch")).unwrap();
    try_git(&lab.repo.side, &["checkout", "--", "feature.txt"]).unwrap();
    run_as_printed(&lab.repo.side, &refusal);
    assert_eq!(State::of(&lab.repo.side), side_before);
    // Nobody need have read the row: the retry cleared it, the landing
    // left it empty, and the transcript still says where the files are.
    let notes = lab.kept_work_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains(&format!("kept in the commit {kept}")),
        "{notes:?}"
    );
    // It is written for the chat pane: each name in a code span, each
    // command in a code block, and the commands are the row's.
    assert!(notes[0].contains("`feature.txt`"), "{notes:?}");
    assert!(notes[0].contains("`scratch/notes.txt`"), "{notes:?}");
    assert!(notes[0].contains("\n\n```\ngit "), "{notes:?}");
    assert_eq!(printed_commands(&notes[0]), printed_commands(&refusal));
}

/// Files that change between the refusal and the retry are not the ones
/// that were kept: they are kept in turn, and the attempt refused again.
#[test]
fn leftovers_that_changed_since_they_were_kept_are_kept_again() {
    let lab = lab();
    let (_, second) = lab.repo.implement();
    try_git(&lab.repo.main, &["merge", "-q", "--ff-only", &second]).unwrap();
    write(&lab.repo.side, "scratch.txt", "never committed\n");
    let first = lab.kept_commit_named_in(Some(&lab.retry_refused()));
    write(&lab.repo.side, "scratch.txt", "and edited since\n");

    let refusal = lab.retry_refused();

    let again = lab
        .kept()
        .into_iter()
        .find(|kept| *kept != first)
        .expect("a second commit");
    assert!(
        refusal.contains(&format!("kept in the commit {again}")),
        "{refusal}"
    );
    assert_eq!(
        lab.held(&format!("{again}^3"), "scratch.txt"),
        "and edited since\n"
    );
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrating));
}

/// A landing a turn of the session's made is another matter: the turn
/// was shown what was left in the side worktree and chose what to do
/// with it. Its record goes through without a refusal.
#[test]
fn a_landing_a_turn_made_is_recorded_over_leftovers_the_turn_was_shown() {
    let lab = lab();
    let landed = lab.a_hand_resolved_landing_was_never_recorded();
    write(
        &lab.repo.side,
        "scratch.txt",
        "left by the agent on purpose\n",
    );

    let commit = lab.found_already_landed();

    assert_eq!(commit, landed);
    assert_eq!(lab.kept(), [""; 0]);
}

/// A session with one of its commits still to come has not landed: the
/// attempt goes on to its turn.
#[test]
fn a_session_with_a_commit_still_to_land_gets_its_turn() {
    let lab = lab();
    let (first, _) = lab.repo.implement();
    lab.repo.commit_file(
        &lab.repo.main,
        "landed.txt",
        "landed\n",
        "feat: landed meanwhile",
    );
    try_git(&lab.repo.main, &["cherry-pick", &first]).unwrap();
    let tip = lab.main_head();

    let prepared = lab.prepared_turn();

    assert_eq!(prepared.tip, tip);
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrating));
}

/// A Stop that ended the row while the commits were being looked for is
/// not overridden: the session is not marked, and has nothing to be put
/// back, because nothing was done.
#[test]
fn a_stop_beats_the_record_of_a_landing_found_on_the_branch() {
    let lab = lab();
    let (_, second) = lab.repo.implement();
    try_git(&lab.repo.main, &["merge", "-q", "--ff-only", &second]).unwrap();
    let commit = lab.found_already_landed();
    assert!(lab
        .store
        .transition_from_running(
            &lab.session_id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap());

    let ending = already_landed_ending(&lab.config(), &lab.store, &commit, || {
        CompletionReason::Interrupted
    });

    assert_eq!(
        ending,
        Ending {
            status: SessionStatus::Cancelled,
            error: None,
            reason: CompletionReason::Interrupted,
        }
    );
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrating));
    assert_eq!(lab.recorded_commit(), None);
    assert_eq!(lab.main_head(), second);
}

/// An agent's `git add -A` stages what was untracked in the branch's
/// worktree before its turn. The Retry's restore reads which files those
/// were from the snapshot, like every restore: the user's file is still
/// there after the reset, and the file the turn made is gone.
#[test]
fn a_retrys_restore_keeps_a_file_that_was_untracked_before_the_turn() {
    let lab = lab();
    let (_, conflicting) = lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let abandoned = lab.prepared_turn();
    try_git(&lab.repo.main, &["cherry-pick", &conflicting]).unwrap_err();
    write(&lab.repo.main, "made-by-the-turn.txt", "the turn's\n");
    try_git(&lab.repo.main, &["add", "-A"]).unwrap();
    drop(abandoned);

    // Refused once: the file the turn made and its stopped pick are in a
    // commit, since nothing says they were the turn's.
    let refusal = lab.retry_refused();
    let kept = lab.kept_commit_named_in(Some(&refusal));
    assert_eq!(
        lab.held(&format!("{kept}^2"), "made-by-the-turn.txt"),
        "the turn's\n",
        "as it was staged"
    );

    assert_eq!(read(&lab.repo.main, "notes.txt"), "untracked\n");
    assert!(!lab.repo.main.join("made-by-the-turn.txt").exists());
    assert_eq!(lab.main_state(), before);
    lab.prepared_turn();
    assert_eq!(lab.main_state(), before);
}

/// A snapshot from an attempt the branch was since moved away from can
/// never be restored onto it. It is dropped, and the attempt starts from
/// the branch as it is.
#[test]
fn a_stale_snapshot_on_a_branch_that_was_moved_is_dropped() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let abandoned = lab.prepared_turn();
    drop(abandoned);
    // The user reset the branch to before the commit that had landed.
    try_git(&lab.repo.main, &["reset", "-q", "--hard", &lab.repo.base]).unwrap();

    let prepared = match lab.prepare() {
        Preflight::FastForwarded(prepared) => prepared,
        other => panic!("expected a fast-forward, got {other:?}"),
    };

    assert_eq!(prepared.tip, lab.repo.base);
    assert_eq!(prepared.snapshot.tip, lab.repo.base);
    assert_eq!(lab.main_head(), lab.side_head());
}

// ---------------------------------------------------------------------------
// The end of the run
// ---------------------------------------------------------------------------

/// A run at its end: the turn's config, and the registry entry the run has
/// held since it started.
struct RunEnd {
    run: SessionConfig,
    registry: SessionRegistry,
    token: CancellationToken,
    registration: crate::session_runner::RegistrationEpoch,
}

impl Lab {
    /// The run of the session's integration turn, registered as a run is.
    fn run_end(&self, prepared: PreparedTurn) -> RunEnd {
        let turn = self.turn(&prepared);
        let run = turn_session_config(&self.config(), prepared, turn);
        let registry = SessionRegistry::new();
        let (token, registration) = registry.register(&self.session_id);
        RunEnd {
            run,
            registry,
            token,
            registration,
        }
    }

    /// What the runner does with the run's decision: everything from there
    /// to the write that takes the row out of `running`.
    fn record(&self, end: &RunEnd, decided: TerminalDecision) -> RecordedRunEnd {
        record_run_end(
            &end.run,
            decided,
            0,
            end.token.is_cancelled(),
            &end.token,
            end.registration,
            &self.store,
            &end.registry,
            None,
            None,
        )
    }

    /// Whether the branch's worktree is taken, as a start on the branch
    /// asks it.
    fn branch_is_held(&self) -> bool {
        crate::prs::branch_work_in_flight(&self.store, &self.branch.id).unwrap()
            == crate::prs::BranchWorkInFlight::Running
    }
}

fn index_lock_of(worktree: &Path) -> PathBuf {
    let git_dir = try_git(worktree, &["rev-parse", "--absolute-git-dir"]).unwrap();
    PathBuf::from(git_dir.trim()).join("index.lock")
}

/// A Stop in the middle of the agent's pick. The run puts the branch's
/// worktree back, and its row stays `running` for as long as that takes:
/// here the index is locked, as it is for a moment after an agent is
/// killed, so the restore has to wait. The row is what keeps the branch's
/// next session out of a worktree that is still in the middle of a
/// cherry-pick, so it must not end first.
#[test]
fn a_stopped_turn_keeps_its_row_running_until_the_branch_worktree_is_back() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let end = lab.run_end(lab.prepared_turn());
    lab.agent_picks().unwrap_err();
    let mid_pick = lab.main_state();
    assert_ne!(mid_pick, before);
    let lock = index_lock_of(&lab.repo.main);
    std::fs::write(&lock, "").unwrap();
    end.token.cancel();

    let recorded = std::thread::scope(|scope| {
        let ending = scope.spawn(|| lab.record(&end, stopped()));
        // The restore cannot finish while the index is locked. For all of
        // that time the row is the running integration it was.
        let watched_until = Instant::now() + Duration::from_millis(600);
        while Instant::now() < watched_until {
            let row = lab.row();
            assert_eq!(
                row.status,
                SessionStatus::Running,
                "the row ended while its restore was still waiting for the index"
            );
            assert_eq!(row.independent_phase, Some(IndependentPhase::Integrating));
            assert!(lab.branch_is_held());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!ending.is_finished());
        assert_eq!(lab.main_state(), mid_pick, "nothing is put back yet");
        assert!(lab.pinned());

        std::fs::remove_file(&lock).unwrap();
        ending.join().unwrap()
    });

    assert_eq!(recorded.status, "cancelled");
    // The stopped pick is in a commit, and the row says which.
    let kept = lab.kept_commit_named_in(recorded.error.as_deref());
    assert!(lab.held(&kept, "shared.txt").contains("<<<<<<<"));
    assert!(recorded.transitioned);
    assert!(!recorded.completed_successfully);
    assert_eq!(lab.main_state(), before);
    assert!(!lab.pinned());
    let row = lab.row();
    assert_eq!(row.error_message, recorded.error);
    assert_eq!(row.status, SessionStatus::Cancelled);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Integrating));
    assert!(!lab.branch_is_held());
    assert_eq!(lab.recorded_commit(), None);
}

/// A turn that completed and failed its check is not a completed turn for
/// the hooks: the worktree is put back before they read the branch's
/// `HEAD`, so the commits the agent made there are not recorded as the
/// session's, and the row ends as a failure.
#[test]
fn a_turn_that_fails_its_check_is_put_back_before_anything_is_recorded() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let end = lab.run_end(lab.prepared_turn());
    lab.agent_lands_over_the_conflict();
    assert_ne!(lab.main_state(), before);
    write(&lab.repo.main, "keep.txt", "keep, edited by the agent\n");

    let recorded = lab.record(&end, completed());

    assert_eq!(recorded.status, "error");
    assert!(!recorded.completed_successfully);
    assert!(recorded.transitioned);
    let error = recorded.error.unwrap();
    assert!(
        error.starts_with("The integration did not land: "),
        "{error}"
    );
    assert_eq!(lab.main_state(), before);
    assert_eq!(lab.recorded_commit(), None);
    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Error);
    assert_eq!(row.error_message.as_deref(), Some(&*error));
    assert_eq!(row.independent_phase, Some(IndependentPhase::Integrating));
}

/// A turn that landed: the check passes, the phase moves on, and the hooks
/// then record the branch's new `HEAD` as the session's commit, all before
/// the row completes.
#[test]
fn a_turn_that_landed_is_checked_and_recorded_before_its_row_completes() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let end = lab.run_end(lab.prepared_turn());
    lab.agent_lands_over_the_conflict();
    let landed = lab.main_head();

    let recorded = lab.record(&end, completed());

    assert_eq!(recorded.status, "completed");
    assert!(recorded.completed_successfully);
    assert!(recorded.transitioned);
    assert!(!recorded.parks_for_integration);
    assert_eq!(lab.main_head(), landed);
    assert_eq!(lab.recorded_commit(), Some(landed));
    assert!(!lab.pinned());
    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Completed);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Integrated));
}

/// A turn paused for a provider limit: the worktree is put back, and the
/// row is paused in the phase that waits for the branch, so the branch's
/// next session can start and the pause's end sends this one back to the
/// queue.
#[test]
fn a_paused_turn_is_put_back_and_its_row_is_paused_waiting_for_the_branch() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let end = lab.run_end(lab.prepared_turn());
    lab.agent_picks().unwrap_err();

    let recorded = lab.record(
        &end,
        (
            "paused",
            Some("You have hit your usage limit.".to_string()),
            CompletionReason::RateLimited,
            Some(RateLimitRecovery::default()),
        ),
    );

    assert_eq!(recorded.status, "paused");
    assert!(recorded.rate_limit_recovery.is_some());
    assert!(recorded.transitioned);
    assert_eq!(lab.main_state(), before);
    assert!(!lab.pinned());
    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Paused);
    assert_eq!(
        row.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert!(!lab.branch_is_held());
}

/// A Stop that lands while the turn is being settled wins over the turn's
/// own ending, and the row it ends is one whose worktree is already back.
#[test]
fn a_stop_during_the_settling_ends_a_row_whose_worktree_is_back() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let before = lab.main_state();
    let end = lab.run_end(lab.prepared_turn());
    lab.agent_picks().unwrap_err();
    let lock = index_lock_of(&lab.repo.main);
    std::fs::write(&lock, "").unwrap();
    let failed: TerminalDecision = (
        "error",
        Some("The agent process exited.".to_string()),
        CompletionReason::Crashed,
        None,
    );

    let recorded = std::thread::scope(|scope| {
        let ending = scope.spawn(|| lab.record(&end, failed));
        std::thread::sleep(Duration::from_millis(200));
        // The Stop: the registry entry is still the run's, so it fires the
        // run's token and writes nothing itself.
        end.token.cancel();
        assert_eq!(lab.row().status, SessionStatus::Running);
        std::fs::remove_file(&lock).unwrap();
        ending.join().unwrap()
    });

    assert_eq!(recorded.status, "cancelled");
    // The worktree needs no attention. What the row says is where the
    // stopped pick went.
    let error = recorded.error.as_deref();
    lab.kept_commit_named_in(error);
    assert!(!error.unwrap().contains("needs attention"), "{error:?}");
    assert_eq!(lab.main_state(), before);
    assert_eq!(lab.row().status, SessionStatus::Cancelled);
}

// ---------------------------------------------------------------------------
// Someone else writing in the branch's worktree during the turn
// ---------------------------------------------------------------------------

/// The row that holds the branch's worktree keeps Staged's other sessions
/// out of it, and nobody else. An editor open on the branch saves an edit
/// to a file the session does not touch, and a new file, while the turn
/// runs.
fn an_editor_writes_during_the_turn(lab: &Lab) {
    write(
        &lab.repo.main,
        "other.txt",
        "edited in an editor during the turn\n",
    );
    write(
        &lab.repo.main,
        "editor/new.txt",
        "made in an editor during the turn\n",
    );
}

/// The turn did not land, so the worktree is back as the turn found it,
/// which is what the design asks. The editor's work is not there any
/// more, and it is not gone either: it is in a commit under a ref, the
/// row names the commit and the paths, and what the row says to run
/// brings both files back.
fn assert_the_editors_work_is_kept(lab: &Lab, row_text: Option<&str>, before: &State) {
    assert_eq!(
        &lab.main_state(),
        before,
        "the worktree as the turn found it"
    );
    let kept = lab.kept_commit_named_in(row_text);
    let text = row_text.unwrap();
    assert!(text.contains("other.txt"), "{text}");
    assert!(text.contains("editor/new.txt"), "{text}");
    assert_eq!(
        lab.held(&kept, "other.txt"),
        "edited in an editor during the turn\n"
    );
    assert_eq!(
        lab.held(&format!("{kept}^3"), "editor/new.txt"),
        "made in an editor during the turn\n"
    );
    let kept_ref = git::list_kept_refs(&lab.repo.main)
        .unwrap()
        .into_iter()
        .find(|reference| reference.commit == kept)
        .expect("a ref holds the commit");
    assert!(
        kept_ref.reference.starts_with(&kept_ref_namespace(lab)),
        "{kept_ref:?}"
    );
    assert!(text.contains(&kept_ref_namespace(lab)), "{text}");
    // A prune of what nothing names leaves it.
    try_git(&lab.repo.main, &["gc", "-q", "--prune=now"]).unwrap();
    // As the row says: every command it prints, run as it prints it, over
    // the worktree the restore left, which has the user's own uncommitted
    // change in it.
    run_as_printed(&lab.repo.main, text);
    assert_eq!(
        read(&lab.repo.main, "other.txt"),
        "edited in an editor during the turn\n"
    );
    assert_eq!(
        read(&lab.repo.main, "editor/new.txt"),
        "made in an editor during the turn\n"
    );
}

fn kept_ref_namespace(lab: &Lab) -> String {
    git::kept_changes_namespace(&lab.session_id).unwrap()
}

/// The agent landed its commits, and the check fails on what the editor
/// left: an uncommitted change that was not there before, and a new file.
#[test]
fn an_editors_work_survives_a_turn_that_fails_its_check() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let end = lab.run_end(lab.prepared_turn());
    lab.agent_lands_over_the_conflict();
    an_editor_writes_during_the_turn(&lab);

    let recorded = lab.record(&end, completed());

    assert_eq!(recorded.status, "error");
    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Error);
    assert_eq!(row.error_message, recorded.error);
    assert!(row
        .error_message
        .as_deref()
        .unwrap()
        .starts_with("The integration did not land: "));
    assert_the_editors_work_is_kept(&lab, row.error_message.as_deref(), &before);
}

/// The same with a Stop in the middle of the agent's pick.
#[test]
fn an_editors_work_survives_a_stop() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let end = lab.run_end(lab.prepared_turn());
    lab.agent_picks().unwrap_err();
    an_editor_writes_during_the_turn(&lab);
    end.token.cancel();

    let recorded = lab.record(&end, stopped());

    assert_eq!(recorded.status, "cancelled");
    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Cancelled);
    assert_eq!(row.error_message, recorded.error);
    assert_the_editors_work_is_kept(&lab, row.error_message.as_deref(), &before);
}

/// And with a pause for a provider limit, whose row goes back to waiting
/// for the branch with the limit's own text in front.
#[test]
fn an_editors_work_survives_a_pause() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let before = lab.main_state();
    let end = lab.run_end(lab.prepared_turn());
    lab.agent_picks().unwrap_err();
    an_editor_writes_during_the_turn(&lab);

    let recorded = lab.record(
        &end,
        (
            "paused",
            Some("You have hit your usage limit.".to_string()),
            CompletionReason::RateLimited,
            Some(RateLimitRecovery::default()),
        ),
    );

    assert_eq!(recorded.status, "paused");
    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Paused);
    assert_eq!(row.error_message, recorded.error);
    assert!(row
        .error_message
        .as_deref()
        .unwrap()
        .starts_with("You have hit your usage limit. "));
    assert_the_editors_work_is_kept(&lab, row.error_message.as_deref(), &before);
}

// ---------------------------------------------------------------------------
// Where the runner calls these
// ---------------------------------------------------------------------------

fn function_body<'a>(source: &'a str, start: &str) -> &'a str {
    let body = &source[source.find(start).unwrap_or_else(|| panic!("{start}"))..];
    &body[..body.find("\n}\n").expect("end of function")]
}

/// A paused integration is returned to the phase that waits for the branch
/// before its row is paused, so no paused row is ever read in the
/// integrating phase. Both writes end in the same row, so only their order
/// in the source tells them apart; what the end of a run does around them
/// is tested by running it (see "The end of the run" above).
#[test]
fn a_paused_integration_waits_again_before_its_row_is_paused() {
    let body = function_body(
        include_str!("../run_end.rs"),
        "pub(super) fn record_run_end(",
    );
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let wait_again = at("integration::wait_again(store, session_id);");
    let pause = at("crate::rate_limit_scheduler::pause_for_rate_limit(");
    assert!(wait_again < pause);
}

/// The mechanical steps run on a thread that owns the row from the moment
/// the caller hands it over: the registry entry is made before the thread
/// is spawned, under the caller's liveness hold, so the stranded-row sweep
/// never sees a `running` integration nobody owns. Every way the thread
/// can come out of the preparation ends the row or hands it on.
#[test]
fn the_integration_owns_its_row_before_its_thread_starts() {
    let body = function_body(
        include_str!("../integration.rs"),
        "pub fn start_integration_session(",
    );
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let registered = at("registry.register(&config.session_id)");
    let spawned = at("std::thread::spawn(");
    assert!(at("is_quitting(&app_handle)") < registered && registered < spawned);
    assert!(!body.contains(".await"));
    for outcome in [
        "Preflight::Refused(error) =>",
        "Preflight::Cancelled =>",
        "Preflight::FastForwarded(prepared) => run.finish_fast_forward(prepared)",
        "Preflight::Turn(prepared) => run.start_turn(prepared)",
    ] {
        assert!(at(outcome) > spawned, "{outcome}");
    }
    assert_eq!(body.matches("run.end(").count(), 2);
}

/// An integration that ends without an agent turn tells the rate-limit
/// scheduler's network gate so before it writes the row. A session the
/// scheduler put back on the queue after a network pause may be the gate's
/// probe, and a probe whose row reads `completed` is taken for a turn that
/// got through: written first, a fast-forward would open the gate on a
/// network nobody tried. The gate's side is tested in
/// `rate_limit_scheduler/network_gate/tests/independent.rs`.
#[test]
fn an_ending_without_a_turn_gives_up_the_network_probe_before_the_row_is_written() {
    let source = include_str!("../integration.rs");
    let body = &source[source
        .find("    fn end(self, status: SessionStatus,")
        .expect("IntegrationRun::end")..];
    let body = &body[..body.find("\n    }\n").expect("end of function")];
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));

    assert!(
        at("abandon_network_probe(&self.app_handle, &session_id);")
            < at(".transition_from_running(&session_id, status.clone(),")
    );

    let told = function_body(source, "fn abandon_network_probe(");
    assert!(told.contains("scheduler.abandon_network_probe(session_id,"));
}

/// A registered integration is not stranded, however long its mechanical
/// steps take; one whose entry is gone without a terminal write is.
#[test]
fn the_sweep_leaves_a_registered_integration_alone() {
    use crate::session_queue::sweep::reconcile_stranded_running_sessions;
    use tauri::Manager;

    let lab = lab();
    let registry = Arc::new(SessionRegistry::new());
    let kicker = Arc::new(crate::session_queue::kick::BranchQueueKicker::recording());
    let app = tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app");
    app.manage(Arc::clone(&kicker));

    let (_cancel, registration) = registry.register(&lab.session_id);
    assert!(reconcile_stranded_running_sessions(&lab.store, &registry, app.handle()).is_empty());
    assert_eq!(lab.row().status, SessionStatus::Running);

    registry.deregister(&lab.session_id, registration);
    assert_eq!(
        reconcile_stranded_running_sessions(&lab.store, &registry, app.handle()),
        vec![lab.session_id.clone()]
    );
}

#[test]
fn the_prompt_says_when_nothing_has_landed() {
    let prompt = super::prompt::IntegrationPrompt {
        main_worktree: Path::new("/projects/p/widget"),
        checks_dir: Path::new("/projects/p/widget/packages/api"),
        working_dir: &PathBuf::from("/projects/p/independent/s/packages/api"),
        base: "base",
        side_head: "side",
        tip: "base",
        commits: &[git::RangeCommit {
            sha: "0123456789abcdef0123".to_string(),
            subject: "feat: one".to_string(),
        }],
        landed: &[],
        uncommitted: &[],
        leftovers: &["scratch.txt".to_string()],
        follow_up: None,
    }
    .build();

    assert!(prompt.starts_with(INTEGRATION_RESUME_PROMPT));
    assert!(prompt.contains("nothing has landed on it since your base"));
    assert!(prompt.contains("base..side   (1 commit)\n    0123456789ab feat: one\n"));
    assert!(prompt.contains("Landed on the branch since your base: nothing\n"));
    assert!(prompt.contains("Uncommitted changes already in the branch worktree: none\n"));
    assert!(prompt.contains("from /projects/p/widget/packages/api."));
    assert!(!prompt.contains("The user sent this"));
}

// ---------------------------------------------------------------------------
// A session that lands a second time
// ---------------------------------------------------------------------------

impl Lab {
    /// The fast path from start to end, for a branch that has not moved
    /// since `config`'s base. The row is left `running`, as the run's
    /// terminal write finds it.
    fn fast_forward(&self, config: &IntegrationConfig) {
        let prepared = match self.prepare_with(config) {
            Preflight::FastForwarded(prepared) => prepared,
            other => panic!("expected a fast-forward, got {other:?}"),
        };
        let ending = fast_forward_ending(config, &self.store, &self.turn(&prepared), || {
            panic!("nothing stopped it")
        });
        assert_eq!(ending.status, SessionStatus::Completed);
        assert_eq!(self.phase(), Some(IndependentPhase::Integrated));
    }

    /// The session's `commits` rows.
    fn commit_rows(&self) -> Vec<store::Commit> {
        self.store
            .list_commits_for_branch(&self.branch.id)
            .unwrap()
            .into_iter()
            .filter(|commit| commit.session_id.as_deref() == Some(&*self.session_id))
            .collect()
    }

    /// The row the timeline shows for the git commit `sha`, if one of the
    /// branch's `commits` rows is it.
    fn timeline_row(&self, sha: &str) -> Option<store::Commit> {
        self.store.get_commit_by_sha(&self.branch.id, sha).unwrap()
    }
}

/// A session continued after it landed goes round again, and what it
/// commits then lands like the first round's did. The session has one
/// `commits` row throughout. During the second round it still names the
/// first landing, an implementation turn leaves it alone, and the second
/// landing re-points it at the branch's new `HEAD`, as a serial session's
/// follow-up commit does. The first landing stays on the branch, and so on
/// the timeline, as the git commit it is.
#[test]
fn a_second_landing_moves_the_sessions_commit_to_the_branchs_new_head() {
    let lab = lab();
    let id = lab.session_id.as_str();
    let (_, first_landing) = lab.repo.implement();
    lab.fast_forward(&lab.config());
    assert!(lab
        .store
        .transition_from_running(
            id,
            SessionStatus::Completed,
            None,
            Some(&CompletionReason::TurnComplete)
        )
        .unwrap());
    assert_eq!(lab.recorded_commit(), Some(first_landing.clone()));

    // Continued: claimed, its worktree made again at the tip, then the
    // base.
    assert!(lab.store.claim_independent_session_restart(id).unwrap());
    let created =
        crate::branches::create_independent_worktree(&lab.repo.main, &lab.repo.side).unwrap();
    assert_eq!(created.base_sha, first_landing);
    assert!(lab
        .store
        .finish_independent_session_restart(id, &created.base_sha)
        .unwrap());

    // The second round's implementation turn commits in the side worktree.
    let second_round = lab
        .repo
        .commit_file(&lab.repo.side, "more.txt", "more\n", "feat: more");
    let implementing =
        crate::session_runner::independent::implementing_session(&lab.store, id).unwrap();
    assert_eq!(
        crate::session_runner::independent::implementation_turn_end(&implementing, &lab.repo.side),
        crate::session_runner::independent::ImplementationTurnEnd::ReadyToIntegrate
    );
    // Its hooks record nothing, so the row is the first landing's still.
    assert_eq!(
        crate::session_runner::turn_artifact_hooks(true, &CompletionReason::TurnComplete, true),
        crate::session_runner::TurnArtifactHooks::Implementation
    );
    assert_eq!(lab.recorded_commit(), Some(first_landing.clone()));
    assert!(lab
        .store
        .park_independent_session_for_integration(id)
        .unwrap());
    assert!(lab
        .store
        .claim_independent_session_for_integration(id)
        .unwrap());

    // It lands from its new base.
    let mut config = lab.config();
    config.base_sha = Some(created.base_sha.clone());
    lab.fast_forward(&config);

    assert_eq!(lab.main_head(), second_round);
    assert_eq!(lab.recorded_commit(), Some(second_round.clone()));
    let rows = lab.commit_rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    // On the timeline the new commit is the session's, and the earlier
    // one is a commit of the branch with no row of its own.
    assert_eq!(
        lab.timeline_row(&second_round).map(|row| row.id),
        Some(rows[0].id.clone())
    );
    assert!(lab.timeline_row(&first_landing).is_none());
    assert!(git::is_ancestor(&lab.repo.main, &first_landing, &second_round).unwrap());
    assert_eq!(read(&lab.repo.main, "feature.txt"), "feature\n");
    assert_eq!(read(&lab.repo.main, "more.txt"), "more\n");
}

/// The same through an agent turn: a branch that moved under the second
/// round is landed over a conflict, and the hooks link the branch's new
/// `HEAD` to the row that named the first landing.
#[test]
fn a_second_landing_through_a_turn_records_the_branchs_head() {
    let lab = lab();
    let id = lab.session_id.as_str();
    let first_landing = lab.repo.commit_file(
        &lab.repo.side,
        "feature.txt",
        "feature\n",
        "feat: add feature",
    );
    lab.fast_forward(&lab.config());
    assert!(lab
        .store
        .transition_from_running(
            id,
            SessionStatus::Completed,
            None,
            Some(&CompletionReason::TurnComplete)
        )
        .unwrap());
    assert!(lab.store.claim_independent_session_restart(id).unwrap());
    let created =
        crate::branches::create_independent_worktree(&lab.repo.main, &lab.repo.side).unwrap();
    assert!(lab
        .store
        .finish_independent_session_restart(id, &created.base_sha)
        .unwrap());
    lab.repo.commit_file(
        &lab.repo.side,
        "shared.txt",
        "one\ntwo from the session\nthree\n",
        "fix: change shared",
    );
    assert!(lab
        .store
        .park_independent_session_for_integration(id)
        .unwrap());
    assert!(lab
        .store
        .claim_independent_session_for_integration(id)
        .unwrap());
    let tip = lab.repo.land_a_conflicting_commit();

    let mut config = lab.config();
    config.base_sha = Some(created.base_sha.clone());
    let prepared = match lab.prepare_with(&config) {
        Preflight::Turn(prepared) => prepared,
        other => panic!("expected a turn, got {other:?}"),
    };
    let turn = lab.turn(&prepared);
    let range = format!("{}..{}", created.base_sha, lab.side_head());
    try_git(&lab.repo.main, &["cherry-pick", &range]).unwrap_err();
    write(
        &lab.repo.main,
        "shared.txt",
        "one\ntwo from the branch and the session\nthree\n",
    );
    try_git(&lab.repo.main, &["add", "shared.txt"]).unwrap();
    try_git(
        &lab.repo.main,
        &["-c", "core.editor=true", "cherry-pick", "--continue"],
    )
    .unwrap();
    let landed = lab.main_head();
    assert_ne!(landed, tip);

    assert_eq!(
        settle_turn(&turn, id, &lab.store, completed()).decision,
        completed()
    );
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));
    let run = turn_session_config(&config, prepared, turn);
    crate::session_runner::detect_turn_artifacts(
        &run,
        true,
        &CompletionReason::TurnComplete,
        false,
        &lab.store,
        0,
        None,
    );

    assert_eq!(lab.recorded_commit(), Some(landed.clone()));
    assert_eq!(lab.commit_rows().len(), 1);
    assert!(lab.timeline_row(&first_landing).is_none());
    assert!(git::is_ancestor(&lab.repo.main, &first_landing, &landed).unwrap());
}

/// A snapshot left pinned on a session that landed is from before the
/// landing. When the session is continued and lands again, its
/// integration finds that snapshot, and must not take it for an attempt
/// of its own that was never restored: the reset would put the branch
/// back to before the session's first landing, and before everything
/// that landed after it.
#[test]
fn a_snapshot_left_on_a_landed_session_does_not_undo_the_landing_when_it_lands_again() {
    let lab = lab();
    let id = lab.session_id.as_str();
    lab.repo.implement();
    let before_the_landing = lab.repo.land_a_conflicting_commit();
    // The first landing, through a turn, recorded with its snapshot still
    // in the clone.
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    let first_landing = lab.main_head();
    assert!(lab.store.mark_independent_session_integrated(id).unwrap());
    assert!(lab
        .store
        .transition_from_running(
            id,
            SessionStatus::Completed,
            None,
            Some(&CompletionReason::TurnComplete)
        )
        .unwrap());
    drop(prepared);
    assert_eq!(
        git::pinned_integration_snapshot(&lab.repo.main, id)
            .unwrap()
            .map(|pinned| pinned.tip),
        Some(before_the_landing)
    );
    // Another session lands on top.
    let landed_between = lab.repo.commit_file(
        &lab.repo.main,
        "between.txt",
        "between\n",
        "feat: landed between",
    );

    // Continued, and a second round committed in the new side worktree.
    assert!(lab.store.claim_independent_session_restart(id).unwrap());
    let created =
        crate::branches::create_independent_worktree(&lab.repo.main, &lab.repo.side).unwrap();
    assert_eq!(created.base_sha, landed_between);
    assert!(lab
        .store
        .finish_independent_session_restart(id, &created.base_sha)
        .unwrap());
    let second_round = lab
        .repo
        .commit_file(&lab.repo.side, "more.txt", "more\n", "feat: more");
    assert!(lab
        .store
        .park_independent_session_for_integration(id)
        .unwrap());
    assert!(lab
        .store
        .claim_independent_session_for_integration(id)
        .unwrap());

    let mut config = lab.config();
    config.base_sha = Some(created.base_sha.clone());
    lab.fast_forward(&config);

    assert_eq!(lab.main_head(), second_round);
    assert!(git::is_ancestor(&lab.repo.main, &first_landing, &second_round).unwrap());
    assert!(git::is_ancestor(&lab.repo.main, &landed_between, &second_round).unwrap());
    assert_eq!(read(&lab.repo.main, "feature.txt"), "feature\n");
    assert_eq!(read(&lab.repo.main, "between.txt"), "between\n");
    assert_eq!(read(&lab.repo.main, "more.txt"), "more\n");
    assert!(!lab.pinned());
}
