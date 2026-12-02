//! Tests for a queued implementation that ends before its agent starts: a
//! Stop, or a failed start, in the time between the claim that makes its
//! row `running` and the handoff to the runner, and the Resume that
//! follows.
//!
//! That time is the side worktree's: git creates it, then the branch's
//! prerun actions run in it, which can be minutes. A row that ends in it is
//! at rest in the implementing phase, and whether it can be resumed is read
//! from what the row says of its worktree
//! (`missing_side_worktree_refusal`). So the claim has to have said where
//! that is. Both claims of a row that was queued are run here: the drain's,
//! of a session queued as an independent one, and the conversion's, of a
//! serial session started in parallel from its menu.
//!
//! The tests run on a real clone with the branch's own worktree. Side
//! worktrees are made where the code under test puts them, with Staged's
//! worktree directory moved to a temporary folder for the test's thread
//! (`git::worktree_seams`): nothing is made where an installed Staged keeps
//! a project's own.
//!
//! The start itself runs behind the app's own handle, which no test has.
//! What it calls is run for real here, in the order it calls it: the claim
//! and the startup marker, `make_side_worktree`, and the write that ends a
//! start that failed. A Stop is the command's own (`cancel_session_impl`),
//! and a Resume is what `resume_session_for_store` does before it launches:
//! `prepare_resume`, then `claim_direct_resume`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::super::{
    cancel_session_impl, claim_direct_resume, convert, fail_claimed_queued_start,
    failed_immediate_branch_start_owes_drain, insert_queued_branch_session, prepare_resume,
    QueuedSessionStartMode,
};
use super::tests::mock_app_with;
use super::*;
use crate::git::worktree_seams::{worktrees_under, WorktreesElsewhere};
use crate::session_queue::kick::BranchQueueKicker;
use crate::session_runner::{LivenessHold, SessionRegistry};
use crate::store::{IndependentPhase, SessionStatus};
use crate::test_utils::{run_git_in, TempDir, TempGitRepo};

/// The subpath of the repository the project's sessions work in.
const SUBPATH: &str = "apps/web";

/// How a row that waited on the queue came to be a `running`
/// implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    /// Queued as an independent session, and claimed by the drain once a
    /// parallel slot was free.
    Drain,
    /// Queued as a serial session, and converted by "Start in parallel".
    StartInParallel,
}

const ENTRIES: [Entry; 2] = [Entry::Drain, Entry::StartInParallel];

/// A clone, the worktree of its branch `feature`, and the rows that make
/// that a local branch of a project whose sessions work in [`SUBPATH`].
struct Fixture {
    _clone: TempGitRepo,
    _root: TempDir,
    main_worktree: PathBuf,
    store: Arc<Store>,
    store_slot: Mutex<Option<Arc<Store>>>,
    branch: store::Branch,
    project: store::Project,
    registry: Arc<SessionRegistry>,
    app: tauri::App<tauri::test::MockRuntime>,
    // Last, so the paths above are worked out under the temporary folder
    // for as long as anything here uses them.
    _worktrees: WorktreesElsewhere,
}

/// A queued row that has been claimed and marked as its start's, as
/// `start_queued_implementation` leaves it for the task that finishes the
/// start.
struct Claimed {
    id: String,
    start_agent_id: String,
    /// What keeps the row live while its worktree is prepared. A Stop does
    /// not see it, which is why it ends the row with a store write.
    _liveness: LivenessHold,
}

fn fixture() -> Fixture {
    let clone = TempGitRepo::new();
    std::fs::create_dir_all(clone.path().join(SUBPATH)).unwrap();
    clone.write_file(&format!("{SUBPATH}/tracked.txt"), "base\n");
    clone.commit("base");

    let root = TempDir::new("independent-early-end");
    let main_worktree = root.path().join("feature");
    clone.run_git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "feature",
        main_worktree.to_str().unwrap(),
    ]);
    run_git_in(
        &main_worktree,
        &["config", "user.email", "test@example.com"],
    );
    run_git_in(&main_worktree, &["config", "user.name", "Test"]);
    let worktrees = worktrees_under(&root.path().join("worktrees"));

    let store = Arc::new(Store::in_memory().unwrap());
    let mut project = store::Project::new("owner/repo");
    project.subpath = Some(SUBPATH.to_string());
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let workdir = store::Workdir::new(&branch.project_id, main_worktree.to_str().unwrap())
        .with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();

    Fixture {
        _clone: clone,
        _root: root,
        main_worktree,
        store_slot: Mutex::new(Some(Arc::clone(&store))),
        store,
        branch,
        project,
        registry: Arc::new(SessionRegistry::new()),
        app: mock_app_with(&Arc::new(BranchQueueKicker::recording())),
        _worktrees: worktrees,
    }
}

impl Fixture {
    fn row(&self, id: &str) -> store::Session {
        self.store.get_session(id).unwrap().unwrap()
    }

    /// A commit session waiting on the branch's queue, in `commit_mode`.
    fn queued(&self, commit_mode: CommitMode, provider: Option<&str>) -> store::Session {
        let response = insert_queued_branch_session(
            &self.store,
            None,
            &self.branch.id,
            "make the change",
            &BranchSessionType::Commit,
            commit_mode,
            provider.map(str::to_string),
            &[],
            None,
            None,
            None,
        )
        .unwrap();
        self.row(&response.session_id)
    }

    /// The claim `entry` makes on a row it finds queued, with nothing after
    /// it: the row is `running` and has no startup marker yet.
    fn claim(&self, entry: Entry) -> (store::Session, LivenessHold) {
        let (queued, claim) = match entry {
            Entry::Drain => {
                let queued = self.queued(CommitMode::Independent, Some("claude"));
                let claim = QueuedSessionClaim::new(
                    &self.branch.id,
                    &queued.id,
                    BranchSessionScheduleKind::IndependentImplement,
                    QueuedSessionStartMode::Drain,
                );
                (queued, claim)
            }
            Entry::StartInParallel => {
                let queued = self.queued(CommitMode::Serial, None);
                let prepared = convert::prepare_conversion(
                    &self.store,
                    &self.branch.id,
                    &queued.id,
                    None,
                    || Some("claude".to_string()),
                )
                .unwrap();
                (queued, prepared.claim)
            }
        };
        assert_eq!(queued.working_dir, "", "{entry:?}: a queued row names none");
        let liveness = self.registry.hold(&queued.id);
        assert_eq!(
            claim.claim(&self.store),
            Ok(QueuedSessionStart::Started),
            "{entry:?}"
        );
        (queued, liveness)
    }

    /// A row `entry` claimed and marked: `running` in the implementing
    /// phase, held live, its side worktree not made yet.
    fn claimed(&self, entry: Entry) -> Claimed {
        let (queued, liveness) = self.claim(entry);
        let start_agent_id = new_pending_branch_start_agent_id();
        assert!(self
            .store
            .mark_claimed_session_start(&queued.id, queued.agent_id.as_deref(), &start_agent_id)
            .unwrap());
        self.store
            .mark_session_artifact_started(&queued.id)
            .unwrap();

        let row = self.row(&queued.id);
        assert_eq!(row.status, SessionStatus::Running, "{entry:?}");
        assert_eq!(
            row.independent_phase,
            Some(IndependentPhase::Implementing),
            "{entry:?}"
        );
        assert_eq!(row.independent_base_sha, None, "{entry:?}");
        Claimed {
            id: queued.id,
            start_agent_id,
            _liveness: liveness,
        }
    }

    /// Where Staged puts the session's side worktree.
    fn side_worktree(&self, session_id: &str) -> PathBuf {
        git::independent_worktree_path_for(&self.branch.project_id, session_id).unwrap()
    }

    /// The directory in it the session's agent runs in.
    fn side_dir(&self, session_id: &str) -> PathBuf {
        self.side_worktree(session_id).join(SUBPATH)
    }

    /// The first part of the worktree's preparation, as the task that
    /// finishes the start runs it.
    async fn make_side_worktree(
        &self,
        claimed: &Claimed,
    ) -> Result<Option<crate::branches::IndependentWorktree>, String> {
        make_side_worktree(
            &self.store,
            &self.branch,
            &claimed.id,
            &claimed.start_agent_id,
        )
        .await
    }

    /// Whether the start would still go on: what every later step of it
    /// asks before it does anything.
    fn start_goes_on(&self, claimed: &Claimed) -> bool {
        branch_session_start_still_owned(&self.store, &claimed.id, &claimed.start_agent_id).unwrap()
    }

    /// The user's Stop.
    fn stop(&self, session_id: &str) {
        cancel_session_impl(
            &self.registry,
            &self.store_slot,
            self.app.handle(),
            session_id,
        )
        .unwrap();
        assert_eq!(self.row(session_id).status, SessionStatus::Cancelled);
    }

    /// End the row as the task that finishes the start ends one whose
    /// start failed.
    fn fail(&self, claimed: &Claimed, error: &str) {
        assert!(failed_immediate_branch_start_owes_drain(
            &self.store,
            self.app.handle(),
            &claimed.id,
            &claimed.start_agent_id,
            &self.branch.id,
            &self.branch.project_id,
            error,
        ));
        let row = self.row(&claimed.id);
        assert_eq!(row.status, SessionStatus::Error);
        assert_eq!(row.error_message.as_deref(), Some(error));
    }

    /// A Resume, up to the launch: the preparation every resume runs, and
    /// the claim of the row. Returns the directory the turn would run in.
    async fn resume(&self, session_id: &str) -> Result<PathBuf, String> {
        let row = self.row(session_id);
        let plan = prepare_resume(&self.store, &row, Some(self.branch.id.clone()), None).await?;
        if !claim_direct_resume(&self.store, &row, plan.pending_start_agent_id.as_deref())? {
            return Err("the row was not claimed".to_string());
        }
        Ok(plan.working_dir)
    }

    /// Resume `session_id` and require that it worked: the row is `running`
    /// again as an implementation, with its base, and its turn would run
    /// in its side worktree, which is there and is a checkout of the base.
    #[track_caller]
    fn assert_resumed(&self, entry: Entry, session_id: &str, resumed: Result<PathBuf, String>) {
        let working_dir = resumed.unwrap_or_else(|refusal| panic!("{entry:?}: {refusal}"));
        assert_eq!(working_dir, self.side_dir(session_id), "{entry:?}");
        assert!(working_dir.join("tracked.txt").is_file(), "{entry:?}");

        let row = self.row(session_id);
        assert_eq!(row.status, SessionStatus::Running, "{entry:?}");
        assert_eq!(
            row.independent_phase,
            Some(IndependentPhase::Implementing),
            "{entry:?}"
        );
        assert_eq!(
            row.independent_base_sha.as_deref(),
            Some(git::get_head_sha(&self.main_worktree).unwrap().as_str()),
            "{entry:?}"
        );
        assert_eq!(
            git::get_head_sha(&self.side_worktree(session_id)).unwrap(),
            git::get_head_sha(&self.main_worktree).unwrap(),
            "{entry:?}"
        );
        // The startup marker went with the claim: it was no conversation.
        assert_eq!(row.agent_id, None, "{entry:?}");
    }

    /// Resume `session_id` and require that it was refused, with a reason
    /// that names the session's side worktree and no empty path.
    #[track_caller]
    fn assert_refused(
        &self,
        entry: Entry,
        session_id: &str,
        resumed: Result<PathBuf, String>,
        because: &str,
    ) {
        let refusal = resumed.expect_err("the resume was not refused");
        assert!(refusal.contains(because), "{entry:?}: {refusal}");
        let named = format!("({})", self.side_dir(session_id).display());
        assert!(refusal.contains(&named), "{entry:?}: {refusal}");
        assert!(!refusal.contains("()"), "{entry:?}: {refusal}");
        // Refused before anything was claimed.
        assert_ne!(
            self.row(session_id).status,
            SessionStatus::Running,
            "{entry:?}"
        );
    }
}

/// The claim that makes a queued row a `running` implementation says where
/// it will work, before the worktree exists: the same directory an
/// immediate independent start's insert writes, subpath included.
#[test]
fn the_claim_of_a_queued_row_names_its_side_worktree() {
    for entry in ENTRIES {
        let f = fixture();
        let (queued, _liveness) = f.claim(entry);

        let row = f.row(&queued.id);
        assert_eq!(row.status, SessionStatus::Running, "{entry:?}");
        assert_eq!(
            row.independent_phase,
            Some(IndependentPhase::Implementing),
            "{entry:?}"
        );
        assert_eq!(
            Path::new(&row.working_dir),
            f.side_dir(&queued.id),
            "{entry:?}"
        );
        assert_eq!(
            Path::new(&row.working_dir),
            independent_session_working_dir(&f.store, &f.project, &f.branch, &queued.id).unwrap(),
            "{entry:?}"
        );
        assert!(!f.side_worktree(&queued.id).exists(), "{entry:?}");
    }
}

/// A Stop while the prerun actions run in the new worktree, which is most
/// of the time a start takes. The worktree is whole and has its base, so
/// the session resumes in it.
#[tokio::test]
async fn a_session_stopped_while_its_worktree_is_set_up_resumes_in_it() {
    for entry in ENTRIES {
        let f = fixture();
        let claimed = f.claimed(entry);
        let created = f
            .make_side_worktree(&claimed)
            .await
            .unwrap()
            .expect("the start goes on");
        assert_eq!(created.path, f.side_worktree(&claimed.id), "{entry:?}");

        f.stop(&claimed.id);
        // The prerun actions stop there, and nothing later in the start
        // touches the row.
        assert!(!f.start_goes_on(&claimed), "{entry:?}");

        let resumed = f.resume(&claimed.id).await;
        f.assert_resumed(entry, &claimed.id, resumed);
    }
}

/// A Stop while git is still making the worktree. Until git is done the
/// session is refused, with where the worktree will be. Once it is, the
/// start records the base on the stopped row and goes no further, and the
/// session resumes in the worktree.
#[tokio::test]
async fn a_session_stopped_while_git_makes_its_worktree_resumes_once_it_is_made() {
    for entry in ENTRIES {
        let f = fixture();
        let claimed = f.claimed(entry);

        f.stop(&claimed.id);
        let too_early = f.resume(&claimed.id).await;
        f.assert_refused(entry, &claimed.id, too_early, "was never created");

        assert!(
            f.make_side_worktree(&claimed).await.unwrap().is_none(),
            "{entry:?}: a stopped start does not go on"
        );
        let row = f.row(&claimed.id);
        assert_eq!(row.status, SessionStatus::Cancelled, "{entry:?}");
        assert!(row.independent_base_sha.is_some(), "{entry:?}");

        let resumed = f.resume(&claimed.id).await;
        f.assert_resumed(entry, &claimed.id, resumed);
    }
}

/// A start that fails after the worktree is ready: building the session's
/// context, say, or handing it to the runner. The session resumes in the
/// worktree.
#[tokio::test]
async fn a_session_whose_start_failed_after_its_worktree_was_made_resumes_in_it() {
    for entry in ENTRIES {
        let f = fixture();
        let claimed = f.claimed(entry);
        f.make_side_worktree(&claimed)
            .await
            .unwrap()
            .expect("the start goes on");

        f.fail(&claimed, "Failed to build the session's context");

        let resumed = f.resume(&claimed.id).await;
        f.assert_resumed(entry, &claimed.id, resumed);
    }
}

/// A start that fails because the worktree cannot be made leaves nothing
/// to resume in. The refusal says so, and where the worktree would have
/// been.
#[tokio::test]
async fn a_session_whose_worktree_could_not_be_made_is_told_so_with_its_path() {
    for entry in ENTRIES {
        let f = fixture();
        let claimed = f.claimed(entry);
        // The branch's own worktree is gone, so there is nothing to make
        // the side worktree from.
        std::fs::remove_dir_all(&f.main_worktree).unwrap();
        let error = f
            .make_side_worktree(&claimed)
            .await
            .expect_err("no worktree was made");
        f.fail(&claimed, &error);
        assert!(!f.side_worktree(&claimed.id).exists(), "{entry:?}");

        let resumed = f.resume(&claimed.id).await;
        f.assert_refused(entry, &claimed.id, resumed, "was never created");
    }
}

/// A start that fails between its claim and its handoff, before the row
/// has even been marked as the start's, has made no worktree either.
#[tokio::test]
async fn a_session_whose_start_failed_right_after_its_claim_is_told_so_with_its_path() {
    for entry in ENTRIES {
        let f = fixture();
        let (queued, _liveness) = f.claim(entry);
        fail_claimed_queued_start(
            &f.store,
            f.app.handle(),
            &f.branch.id,
            &f.branch.project_id,
            &queued.id,
            format!(
                "Queued session {} changed as its start was claimed",
                queued.id
            ),
        );
        let row = f.row(&queued.id);
        assert_eq!(row.status, SessionStatus::Error, "{entry:?}");
        assert_eq!(
            row.independent_phase,
            Some(IndependentPhase::Implementing),
            "{entry:?}: it is an independent session by then, not a queued serial one"
        );

        let resumed = f.resume(&queued.id).await;
        f.assert_refused(entry, &queued.id, resumed, "was never created");
    }
}

/// A session that had its worktree and lost it is told that, with the
/// path, and not that it was never made.
#[tokio::test]
async fn a_stopped_session_whose_worktree_was_removed_is_told_it_is_gone() {
    for entry in ENTRIES {
        let f = fixture();
        let claimed = f.claimed(entry);
        f.make_side_worktree(&claimed)
            .await
            .unwrap()
            .expect("the start goes on");
        f.stop(&claimed.id);
        crate::branches::remove_independent_worktree(
            &f.main_worktree,
            &f.side_worktree(&claimed.id),
        )
        .unwrap();

        let resumed = f.resume(&claimed.id).await;
        f.assert_refused(entry, &claimed.id, resumed, "private worktree is gone");
    }
}

/// An implementation stopped while it still waited on the queue was never
/// claimed. It has no worktree and its row names no directory, so it is
/// told it has nothing to continue from, with no empty path in the text.
#[tokio::test]
async fn an_implementation_stopped_on_the_queue_is_refused_without_an_empty_path() {
    let f = fixture();
    let queued = f.queued(CommitMode::Independent, Some("claude"));
    f.stop(&queued.id);
    assert_eq!(f.row(&queued.id).working_dir, "");

    let refusal = f
        .resume(&queued.id)
        .await
        .expect_err("the resume was not refused");
    assert!(
        refusal.contains("private worktree was never created, so"),
        "{refusal}"
    );
    assert!(!refusal.contains("()"), "{refusal}");
}
