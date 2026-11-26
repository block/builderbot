//! `delete_commit` on a branch whose commit sessions land in parallel:
//! which reviews go with the commit, and when the delete is refused.
//!
//! Each test drives [`delete_commit_impl`] against a real repository. The
//! times that matter are spread minutes apart and written on the rows
//! directly, except for the landing under test, which goes through the
//! store's own SHA writer, as a run's does, and so is stamped with the
//! clock.

use super::super::delete_commit_impl;
use crate::session_runner::SessionRegistry;
use crate::store::models::{Branch, Commit, Project, Review, ReviewScope, Session, Workdir};
use crate::store::{now_timestamp, CompletionReason, IndependentPhase, SessionStatus, Store};
use crate::test_utils::TempGitRepo;
use std::path::Path;
use std::sync::Arc;

const MINUTE: i64 = 60_000;

struct Lab {
    repo: TempGitRepo,
    store: Arc<Store>,
    branch: Branch,
    /// An hour before the test ran: when the session under test started.
    started_at: i64,
}

impl Lab {
    fn new() -> Self {
        let repo = TempGitRepo::new();
        repo.write_file("README.md", "base\n");
        repo.commit("base");
        repo.run_git(&["checkout", "-q", "-b", "feature"]);

        let store = Arc::new(Store::in_memory().unwrap());
        let project = Project::new("test-owner/test-repo");
        store.create_project(&project).unwrap();
        let branch = Branch::new(&project.id, "feature", "main");
        store.create_branch(&branch).unwrap();
        let workdir =
            Workdir::new(&project.id, repo.path().to_str().unwrap()).with_branch(&branch.id);
        store.create_workdir(&workdir).unwrap();

        Self {
            repo,
            store,
            branch,
            started_at: now_timestamp() - 60 * MINUTE,
        }
    }

    /// A commit on the branch, as a landing leaves one.
    fn land(&self, file: &str) -> String {
        self.repo.write_file(file, file);
        self.repo.commit(&format!("add {file}"))
    }

    fn head(&self) -> String {
        self.repo.run_git(&["rev-parse", "HEAD"]).trim().to_string()
    }

    /// A commit session that started an hour ago, and the pending commit
    /// row that was created with it.
    fn session_started(&self, session: Session) -> (Session, Commit) {
        let mut session = session.with_branch(&self.branch.id);
        session.created_at = self.started_at;
        self.store.create_session(&session).unwrap();
        let mut commit = Commit::new_pending(&self.branch.id).with_session(&session.id);
        commit.created_at = self.started_at;
        commit.updated_at = self.started_at;
        self.store.create_commit(&commit).unwrap();
        (session, commit)
    }

    fn independent_session_started(&self) -> (Session, Commit) {
        self.session_started(
            Session::new_running("add a cache", Path::new("/tmp")).as_independent(),
        )
    }

    /// The same session, with its first landing already behind it: its
    /// row names `sha` and was last written `minutes_in` minutes after the
    /// session started.
    fn independent_session_landed(&self, sha: &str, minutes_in: i64) -> (Session, Commit) {
        let (session, mut commit) = self.independent_session_started();
        self.store.delete_commit(&commit.id).unwrap();
        commit.sha = Some(sha.to_string());
        commit.updated_at = self.started_at + minutes_in * MINUTE;
        self.store.create_commit(&commit).unwrap();
        self.begin_landing(&session);
        self.end_landing(&session);
        (session, commit)
    }

    /// The session's implementation is done and the queue has given it
    /// the branch: `running`, in the integrating phase.
    fn begin_landing(&self, session: &Session) {
        assert!(self
            .store
            .park_independent_session_for_integration(&session.id)
            .unwrap());
        assert!(self
            .store
            .claim_independent_session_for_integration(&session.id)
            .unwrap());
    }

    /// Its commits are on the branch and its run has ended.
    fn end_landing(&self, session: &Session) {
        assert!(self
            .store
            .mark_independent_session_integrated(&session.id)
            .unwrap());
        self.ended(
            session,
            SessionStatus::Completed,
            CompletionReason::TurnComplete,
        );
    }

    fn ended(&self, session: &Session, status: SessionStatus, reason: CompletionReason) {
        self.store
            .update_session_status(&session.id, status, None, Some(&reason))
            .unwrap();
    }

    /// A review of `sha`, made `minutes_in` minutes after the session
    /// under test started.
    fn review_made(&self, sha: &str, minutes_in: i64) -> Review {
        self.review_at(sha, self.started_at + minutes_in * MINUTE)
    }

    fn review_at(&self, sha: &str, created_at: i64) -> Review {
        let mut review = Review::new(&self.branch.id, sha, ReviewScope::Commit);
        review.created_at = created_at;
        review.updated_at = created_at;
        self.store.create_review(&review).unwrap();
        review
    }

    /// When the commit row's SHA was last written.
    fn landed_at(&self, commit: &Commit) -> i64 {
        self.store
            .get_commit(&commit.id)
            .unwrap()
            .unwrap()
            .updated_at
    }

    fn delete(&self, sha: &str) -> Result<(), String> {
        tauri::async_runtime::block_on(delete_commit_impl(
            Arc::new(SessionRegistry::new()),
            Arc::clone(&self.store),
            self.branch.id.clone(),
            sha.to_string(),
            None,
        ))
    }

    fn has_review(&self, review: &Review) -> bool {
        self.store.get_review(&review.id).unwrap().is_some()
    }

    fn has_commit_row(&self, commit: &Commit) -> bool {
        self.store.get_commit(&commit.id).unwrap().is_some()
    }
}

// =============================================================================
// Which reviews go with the commit
// =============================================================================

/// The finding: A starts, B lands and is reviewed while A implements, A
/// lands. Deleting A's commit took B's review with it, because A's row
/// dates from A's start.
#[test]
fn deleting_an_independent_sessions_commit_keeps_the_review_of_a_commit_that_landed_meanwhile() {
    let lab = Lab::new();
    let (session, row) = lab.independent_session_started();

    let other = lab.land("other.txt");
    let review_of_other = lab.review_made(&other, 20);

    lab.begin_landing(&session);
    let landed = lab.land("cache.txt");
    assert!(lab
        .store
        .complete_pending_commit_sha(&row.id, &lab.branch.id, &landed)
        .unwrap());
    lab.end_landing(&session);
    let landed_at = lab.landed_at(&row);
    assert!(review_of_other.created_at < landed_at);
    let review_of_landed = lab.review_at(&landed, landed_at + 1);
    // Made after the landing, of an older commit: with this commit on the
    // branch, which is what a serial session's rule goes by too.
    let later_review_of_other = lab.review_at(&other, landed_at + 2);

    lab.delete(&landed).unwrap();

    assert_eq!(lab.head(), other);
    assert!(!lab.has_commit_row(&row));
    assert!(
        lab.has_review(&review_of_other),
        "a review of another commit, made before this one landed, went with it"
    );
    assert!(!lab.has_review(&review_of_landed));
    assert!(!lab.has_review(&later_review_of_other));
}

/// A continued session lands a second time and its row then names the
/// newer commit. What was reviewed before that landing, the session's own
/// first commit included, is still on the branch after the delete.
#[test]
fn deleting_the_commit_of_a_second_landing_keeps_the_reviews_made_before_it() {
    let lab = Lab::new();
    let first = lab.land("cache.txt");
    let (session, row) = lab.independent_session_landed(&first, 20);
    let review_of_first = lab.review_made(&first, 25);

    let other = lab.land("other.txt");
    let review_of_other = lab.review_made(&other, 35);

    // Continued, and landed again on top.
    assert!(lab
        .store
        .claim_independent_session_restart(&session.id)
        .unwrap());
    lab.begin_landing(&session);
    let second = lab.land("cache-eviction.txt");
    lab.store.update_commit_sha(&row.id, &second).unwrap();
    lab.end_landing(&session);
    let landed_at = lab.landed_at(&row);
    assert!(review_of_other.created_at < landed_at);
    let review_of_second = lab.review_at(&second, landed_at + 1);

    lab.delete(&second).unwrap();

    assert_eq!(lab.head(), other);
    assert!(lab.has_review(&review_of_first));
    assert!(lab.has_review(&review_of_other));
    assert!(!lab.has_review(&review_of_second));
}

/// A rebase writes the row's SHA again, which moves the time the rule
/// reads as the landing, and carries the commit's reviews over to the new
/// SHA. Those are still reviews of this commit.
#[test]
fn a_review_of_the_commit_from_before_a_rebase_still_goes_with_it() {
    let lab = Lab::new();
    let other = lab.land("other.txt");
    let review_of_other = lab.review_made(&other, 10);
    let landed = lab.land("cache.txt");
    let (_session, row) = lab.independent_session_landed(&landed, 20);
    let review_of_landed = lab.review_made(&landed, 25);

    // The rebase: the commit gets a new SHA, and the row and its review
    // follow it.
    lab.repo
        .run_git(&["commit", "-q", "--amend", "-m", "add cache.txt, reworded"]);
    let rebased = lab.head();
    assert_ne!(rebased, landed);
    assert_eq!(
        lab.store
            .remap_commit_shas(&lab.branch.id, &[(&row.id, &landed, &rebased)])
            .unwrap(),
        1
    );
    assert!(review_of_landed.created_at < lab.landed_at(&row));

    lab.delete(&rebased).unwrap();

    assert_eq!(lab.head(), other);
    assert!(!lab.has_review(&review_of_landed));
    assert!(lab.has_review(&review_of_other));
}

/// A serial session holds its branch from its start to its commit, so
/// every review since it started goes, as it always has.
#[test]
fn deleting_a_serial_sessions_commit_still_takes_every_review_since_it_started() {
    let lab = Lab::new();
    let before = lab.land("before.txt");
    let review_before_the_session = lab.review_at(&before, lab.started_at - MINUTE);
    let (session, row) =
        lab.session_started(Session::new_running("add a cache", Path::new("/tmp")));
    let review_while_it_ran = lab.review_made(&before, 20);

    let landed = lab.land("cache.txt");
    assert!(lab
        .store
        .complete_pending_commit_sha(&row.id, &lab.branch.id, &landed)
        .unwrap());
    lab.ended(
        &session,
        SessionStatus::Completed,
        CompletionReason::TurnComplete,
    );
    let review_of_landed = lab.review_at(&landed, lab.landed_at(&row) + 1);

    lab.delete(&landed).unwrap();

    assert_eq!(lab.head(), before);
    assert!(lab.has_review(&review_before_the_session));
    assert!(!lab.has_review(&review_while_it_ran));
    assert!(!lab.has_review(&review_of_landed));
}

// =============================================================================
// While a session is landing
// =============================================================================

/// The worst case of the finding: the commit is an earlier landing of the
/// session that is landing again, so the delete would move the branch
/// under the agent and take the run's row with it.
#[test]
fn a_delete_is_refused_while_a_session_is_landing_on_the_branch() {
    let lab = Lab::new();
    let before = lab.land("before.txt");
    let landed = lab.land("cache.txt");
    let (session, row) = lab.independent_session_landed(&landed, 20);
    let review = lab.review_made(&landed, 25);
    // Continued, and now landing its second commit.
    assert!(lab
        .store
        .claim_independent_session_restart(&session.id)
        .unwrap());
    lab.begin_landing(&session);

    let refusal = lab.delete(&landed).unwrap_err();

    assert!(
        refusal.contains("landing its commits on this branch"),
        "{refusal}"
    );
    assert_eq!(lab.head(), landed, "the branch moved under the landing");
    assert!(lab.has_commit_row(&row));
    assert!(lab.has_review(&review));

    // Stopped: the worktree is the user's again.
    lab.ended(
        &session,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    lab.delete(&landed).unwrap();

    assert_eq!(lab.head(), before);
    assert!(!lab.has_commit_row(&row));
    assert!(!lab.has_review(&review));
}

/// Only a landing has the branch's worktree. A session that is still
/// implementing works in its own, and one that waits its turn is not
/// running at all.
#[test]
fn sessions_that_are_not_landing_do_not_hold_up_a_delete() {
    let lab = Lab::new();
    let before = lab.land("before.txt");
    let landed = lab.land("cache.txt");
    lab.independent_session_started();
    let mut waiting = Session::new_queued("add an index")
        .as_independent()
        .with_branch(&lab.branch.id);
    waiting.independent_phase = Some(IndependentPhase::AwaitingIntegration);
    lab.store.create_session(&waiting).unwrap();

    lab.delete(&landed).unwrap();

    assert_eq!(lab.head(), before);
}
