//! When an independent commit session's side worktree goes away.
//!
//! The rule is the session's row: a side worktree exists while its session
//! row exists and the session's commits have not landed (see
//! [`keeps_side_worktree`]). A stopped or failed session keeps its
//! worktree, so that it can be continued or retried, and so does one that
//! finished without a commit. Nothing else is stored about a side
//! worktree, so nothing here reconciles anything: each function reads the
//! row, or is told the row is going, and removes a directory named by the
//! session's id.
//!
//! - **At the end of a run** ([`remove_side_worktree_after_run`]): the
//!   run that landed the session's commits, and any run whose row was
//!   deleted under it, leaves a worktree the rule no longer keeps.
//! - **When a session row, or its commit, is deleted**
//!   ([`release_deleted_session`]), with its snapshot refs. A session that
//!   is landing its commits is stopped and settled before its row goes
//!   ([`delete_once_integration_has_settled`]), and the time of the commits
//!   kept for it is counted again before the row goes, not after
//!   ([`renew_kept_refs_before_delete`]).
//! - **When the branch is torn down** ([`release_branch_sessions`]), for
//!   every session of the branch that still has one.
//! - **At launch** ([`sweep_orphaned_side_worktrees`]): the directories a
//!   crash, a failed removal or a row deleted while its agent ran left
//!   behind, and the snapshot refs and landing marks of sessions that have
//!   landed or are gone.
//!
//! The commits Staged keeps under `refs/staged/kept/` have a rule of their
//! own, and it is not the session's: each is work that was taken out of a
//! worktree, and deleting a session is itself one of the things that
//! keeps one. They are let go of by age, at launch, and only once no row
//! could still be pointing someone at them ([`sweep_kept_refs_in`]).
//!
//! Every removal takes the clone's worktree lock, like every other
//! `git worktree` change Staged makes in a clone, and none of them fails
//! its caller: a directory that cannot be removed is logged and left for
//! the sweep at the next launch.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod deleting;

pub(crate) use deleting::delete_once_integration_has_settled;

use super::clone_worktree_lock_for;
use crate::git;
use crate::session_runner::SessionRegistry;
use crate::store::{self, IndependentPhase, Store};

/// Whether a session whose row reads `session` keeps its side worktree:
/// the row exists and its commits are not on the branch yet. `None` is a
/// row that is gone.
pub(crate) fn keeps_side_worktree(session: Option<&store::Session>) -> bool {
    session.is_some_and(|session| session.independent_phase != Some(IndependentPhase::Integrated))
}

/// What the lifetime rule did with one side worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SideWorktree {
    /// Nothing is at the path.
    Absent,
    /// The session's row keeps it.
    Kept,
    /// It was removed.
    Removed,
    /// The rule no longer keeps it, and it could not be removed.
    Left,
}

/// Remove the side worktree a run of `session_id` worked in unless the
/// session's row keeps it (see [`keeps_side_worktree`]).
///
/// Called at the end of a session's run, once the row's terminal state is
/// written and its agent is gone: by then a session that landed is in the
/// integrated phase, and a row deleted while its agent ran, which the
/// delete left the worktree to, is gone.
///
/// The run only has to know where it ran. A working directory that is not
/// in the session's side worktree, which is every serial session's, is
/// left alone.
pub(crate) fn remove_side_worktree_after_run(
    store: &Store,
    working_dir: &Path,
    session_id: &str,
) -> SideWorktree {
    match git::independent_worktree_containing(working_dir, session_id) {
        Some(side_worktree) => {
            // A row deleted while its agent ran was left to this run, and
            // this is where the delete ends for what the session kept.
            if matches!(store.get_session(session_id), Ok(None)) {
                start_kept_refs_lifetime(side_worktree, session_id);
            }
            apply_lifetime_rule(store, side_worktree, session_id, &[])
        }
        None => SideWorktree::Absent,
    }
}

/// Count the lifetime of the commits kept for `session` from now, before
/// its row is deleted. Call it immediately before the delete, where the
/// row is still there to keep them.
///
/// The sweep at launch ([`sweep_kept_refs_in`]) runs beside everything
/// else, and lets go of an old kept ref the moment its row is gone. The
/// release that follows a delete ([`release_deleted_session`]) counts the
/// time again as well, but on a thread of its own, after the row has gone:
/// a sweep that read the row in between would delete the ref the release
/// was about to renew, and leave the commit with none. Done first, a sweep
/// that finds the row gone finds the refs already renewed. A delete that
/// then fails has only moved the time on refs its row goes on keeping.
/// The landing does the same before its phase write.
///
/// A serial session has kept nothing.
pub(crate) fn renew_kept_refs_before_delete(store: &Store, session: &store::Session) {
    if session.independent_phase.is_none() {
        return;
    }
    let worktrees = SessionWorktrees::of(store, session);
    if let Some(repo) = worktrees.repo() {
        start_kept_refs_lifetime(repo, &session.id);
    }
}

/// The two worktrees a session's refs can be read through.
struct SessionWorktrees<'a> {
    /// The branch's own worktree, when it is there.
    main: Option<PathBuf>,
    /// The side worktree the session's working directory is in, whether or
    /// not it is still there.
    side: Option<&'a Path>,
}

impl<'a> SessionWorktrees<'a> {
    fn of(store: &Store, session: &'a store::Session) -> Self {
        let main = session
            .branch_id
            .as_deref()
            .and_then(|branch_id| store.get_workdir_for_branch(branch_id).ok().flatten())
            .map(|workdir| PathBuf::from(workdir.path))
            .filter(|main_worktree| main_worktree.is_dir());
        let side =
            git::independent_worktree_containing(Path::new(&session.working_dir), &session.id);
        Self { main, side }
    }

    /// Where the session's refs are read. They are the clone's, and any
    /// worktree of it reads them. The branch's is asked first: it names the
    /// clone as well, for a side worktree that no longer can.
    fn repo(&self) -> Option<&Path> {
        self.main
            .as_deref()
            .or(self.side.filter(|side| side.is_dir()))
    }
}

/// Count the lifetime of the commits kept for a session from now
/// ([`git::restamp_kept_refs`]), for a session whose row is going or has
/// gone: until now the row kept them, whatever their age, and from now
/// nothing does but their time ([`sweep_kept_refs_in`]). `repo` is the
/// clone or any worktree of it. The same is done when a session lands, by
/// the write that records it.
fn start_kept_refs_lifetime(repo: &Path, session_id: &str) {
    if !repo.is_dir() {
        return;
    }
    if let Err(e) = git::restamp_kept_refs(repo, session_id) {
        log::warn!(
            "Session {session_id}: could not count the time of its kept commits from its \
             delete: {e}"
        );
    }
}

/// Remove the side worktree at `side_worktree` unless the row of
/// `session_id` keeps it. The clone is found from the directory itself;
/// `clones` are the ones to clear of it when the directory no longer says,
/// which is what an add that was killed part way leaves.
pub(crate) fn apply_lifetime_rule(
    store: &Store,
    side_worktree: &Path,
    session_id: &str,
    clones: &[PathBuf],
) -> SideWorktree {
    // Before the row is read: every session that is not an independent one
    // ends here, on one `stat`.
    if std::fs::symlink_metadata(side_worktree).is_err() {
        return SideWorktree::Absent;
    }
    // `None` when the row cannot be read, which keeps the worktree.
    let unkept = || match store.get_session(session_id) {
        Ok(session) if keeps_side_worktree(session.as_ref()) => None,
        Ok(Some(_)) => Some("its commits have landed"),
        Ok(None) => Some("its row is gone"),
        Err(e) => {
            log::warn!(
                "Session {session_id}: could not read its row, so its side worktree stays: {e}"
            );
            None
        }
    };
    let Some(why) = unkept() else {
        return SideWorktree::Kept;
    };
    // Asked again under the clone's lock, which a worktree is made under:
    // a session that is started over between the two reads has its row
    // moved first, and keeps the worktree it is about to get.
    match remove_side_worktree(side_worktree, clones, || unkept().is_some()) {
        Ok(true) => {
            log::info!(
                "Session {session_id}: removed its side worktree at {} ({why})",
                side_worktree.display()
            );
            SideWorktree::Removed
        }
        Ok(false) => SideWorktree::Kept,
        Err(e) => {
            log::warn!(
                "Session {session_id}: could not remove its side worktree at {} ({why}); the \
                 next launch tries again: {e}",
                side_worktree.display()
            );
            SideWorktree::Left
        }
    }
}

/// Remove a side worktree, whatever is left of it: a worktree git knows, a
/// directory it has forgotten, or one an add left half made. A path with
/// nothing at it is fine.
///
/// The clone is the one the directory names. When it names none, `clones`
/// are each cleared of it: the removal in a clone that never had the
/// worktree only deletes the directory, and in the one that did it drops
/// the entry the add left locked. With no clone at all only the directory
/// goes.
///
/// `still_wanted` is asked once the clone's lock is held, and `false`
/// leaves everything as it is. Returns whether the worktree was removed.
fn remove_side_worktree(
    side_worktree: &Path,
    clones: &[PathBuf],
    still_wanted: impl Fn() -> bool,
) -> Result<bool, String> {
    let clones = match git::clone_of_side_worktree(side_worktree) {
        Some(clone) => vec![clone],
        None => clones.to_vec(),
    };
    if clones.is_empty() {
        if !still_wanted() {
            return Ok(false);
        }
        return match std::fs::remove_dir_all(side_worktree) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(format!("cannot remove {}: {e}", side_worktree.display())),
        };
    }
    for clone in &clones {
        let lock = clone_worktree_lock_for(clone);
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        if !still_wanted() {
            return Ok(false);
        }
        git::remove_worktree_keeping_branch(clone, side_worktree)?;
    }
    Ok(true)
}

/// Let go of what an independent commit session held outside its row,
/// after the row, or the pending commit it was to land, was deleted: its
/// snapshot refs in the clone and its side worktree. `session` is the row
/// as it was read before the delete. A serial session holds nothing.
///
/// Call it after the delete. A session whose run is live then is left
/// alone: its agent is being stopped in that worktree. The end of its run
/// comes after this, finds the row gone, and removes the worktree
/// ([`remove_side_worktree_after_run`]). A run that is landing the
/// session's commits is not deleted under at all: the delete waits for it
/// to put the branch's worktree back
/// ([`delete_once_integration_has_settled`]), so what is live here is an
/// implementation, or a run of another Staged process, whose snapshot
/// stays for its own restore.
///
/// The removal runs on a thread of its own: it deletes a whole checkout,
/// and a client is waiting on the delete. The thread is returned for a
/// caller that wants to wait for it, and `None` means there was nothing to
/// do here.
pub(crate) fn release_deleted_session(
    store: &Arc<Store>,
    registry: &SessionRegistry,
    session: store::Session,
) -> Option<std::thread::JoinHandle<()>> {
    session.independent_phase?;
    if registry.is_live(&session.id) {
        log::info!(
            "Session {}: deleted while it runs; its side worktree goes when the run ends",
            session.id
        );
        return None;
    }
    let store = Arc::clone(store);
    std::thread::Builder::new()
        .name("independent-cleanup".to_string())
        .spawn(move || release_session_without_run(&store, &session))
        .map_err(|e| log::warn!("Could not start a deleted session's worktree cleanup: {e}"))
        .ok()
}

/// The work of [`release_deleted_session`], for a session nothing is
/// running.
fn release_session_without_run(store: &Store, session: &store::Session) {
    let worktrees = SessionWorktrees::of(store, session);
    let clone = worktrees
        .main
        .as_deref()
        .and_then(|main_worktree| git::get_repo_root(main_worktree).ok())
        .map(PathBuf::from);
    release_session(
        &session.id,
        worktrees.repo(),
        worktrees.side,
        clone.as_deref(),
    );
}

/// Let go of what the branch's independent commit sessions hold outside
/// their rows, before the branch's own worktree is removed and its rows
/// are deleted: each session's snapshot refs and side worktree. `clone` is
/// the clone the branch's worktree belongs to.
///
/// The sessions are the ones that have yet to land. One that landed gave
/// its worktree up then. The caller has stopped the branch's sessions, so
/// no agent is running in any of them.
pub(crate) fn release_branch_sessions(store: &Store, branch: &store::Branch, clone: &Path) {
    release_branch_sessions_at(store, branch, clone, |session_id| {
        git::independent_worktree_path_for(&branch.project_id, session_id).ok()
    });
}

/// [`release_branch_sessions`] with where each session's side worktree is
/// passed in.
pub(crate) fn release_branch_sessions_at(
    store: &Store,
    branch: &store::Branch,
    clone: &Path,
    side_worktree_of: impl Fn(&str) -> Option<PathBuf>,
) {
    let sessions = match store.get_unlanded_independent_sessions_for_branch(&branch.id) {
        Ok(sessions) => sessions,
        Err(e) => {
            log::warn!(
                "Could not list the independent sessions of branch {}; their side worktrees \
                 stay until the next launch: {e}",
                branch.id
            );
            return;
        }
    };
    for session in sessions {
        release_session(
            &session.id,
            Some(clone),
            side_worktree_of(&session.id).as_deref(),
            Some(clone),
        );
    }
}

/// Drop a session's snapshot refs, read through `repo` (the clone or any
/// worktree of it), then remove its side worktree. In that order: the refs
/// are the clone's, and the worktree is the last thing that names it.
///
/// The commits kept for the session stay, with their time counted from
/// here ([`start_kept_refs_lifetime`]): the one the dropped snapshot's
/// changes were just kept in, and any an earlier restore kept, however
/// long ago.
pub(crate) fn release_session(
    session_id: &str,
    repo: Option<&Path>,
    side_worktree: Option<&Path>,
    clone: Option<&Path>,
) {
    if let Some(repo) = repo.filter(|repo| repo.is_dir()) {
        discard_snapshot(repo, session_id);
        start_kept_refs_lifetime(repo, session_id);
    }
    let Some(side_worktree) = side_worktree else {
        return;
    };
    let there = std::fs::symlink_metadata(side_worktree).is_ok();
    if !there && clone.is_none() {
        return;
    }
    // With a clone to ask, a directory that is gone may still have an
    // entry there, which goes the same way.
    let clones: Vec<PathBuf> = clone.map(Path::to_path_buf).into_iter().collect();
    match remove_side_worktree(side_worktree, &clones, || true) {
        Ok(_) if !there => {}
        Ok(_) => log::info!(
            "Session {session_id}: removed its side worktree at {}",
            side_worktree.display()
        ),
        Err(e) => log::warn!(
            "Session {session_id}: could not remove its side worktree at {}; the next launch \
             tries again: {e}",
            side_worktree.display()
        ),
    }
}

/// Delete the snapshot refs of a session that is going away.
///
/// A snapshot still pinned for a session with no run is one a restore did
/// not get to use. With the session gone nothing will, so the refs go.
/// The commit that holds the uncommitted changes of the branch's worktree
/// is kept under a ref of its own first ([`git::keep_changes`]) and named
/// in the log: a restore that reset the worktree and then could not
/// re-apply them leaves that commit as the only place they are.
fn discard_snapshot(repo: &Path, session_id: &str) {
    // A mark left by a landing whose record was cut short speaks for a
    // session that will never be asked again.
    if let Err(e) = git::discard_landing_marks(repo, session_id) {
        log::warn!("Session {session_id}: could not delete its landing mark: {e}");
    }
    match git::pinned_integration_snapshot(repo, session_id) {
        Ok(None) => return,
        Ok(Some(pinned)) => log::warn!(
            "Session {session_id}: dropping the snapshot its unfinished integration left \
             pinned at {}",
            pinned.tip
        ),
        // The refs are there but do not read as a snapshot. They still go.
        Err(e) => log::warn!("Session {session_id}: its integration snapshot is damaged: {e}"),
    }
    match git::discard_integration_snapshot_keeping_changes(repo, session_id) {
        Ok(Some(kept)) => log::warn!(
            "Session {session_id}: the branch worktree's uncommitted changes from before that \
             integration are the commit {}, kept at {}",
            kept.commit,
            kept.reference
        ),
        Ok(None) => {}
        Err(e) => {
            log::warn!("Session {session_id}: could not delete its integration snapshot: {e}")
        }
    }
}

/// What a sweep of one `independent/` folder found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepOutcome {
    /// The sessions whose directory was removed, sorted.
    pub(crate) removed: Vec<String>,
    /// The sessions whose directory their row keeps, sorted.
    pub(crate) kept: Vec<String>,
    /// The sessions whose directory should have gone and could not be
    /// removed, sorted.
    pub(crate) left: Vec<String>,
}

/// Remove the side worktrees no session keeps any more, in every project:
/// the directories under each project's `independent/` folder whose
/// session row is gone or whose session has landed. Then have each of the
/// project's clones forget the worktrees whose directories are gone.
/// Returns how many directories were removed.
///
/// Run once at launch, off the main thread: a removal deletes a whole
/// checkout and whatever was installed in it. A directory is listed
/// whether or not git still knows it as a worktree, so this also clears
/// what an interrupted add or a half-finished removal left.
///
/// A session being started is safe from this: its row is written before
/// its worktree is made, and a row keeps its directory.
pub(crate) fn sweep_orphaned_side_worktrees(store: &Arc<Store>) -> usize {
    let projects = match store.list_projects() {
        Ok(projects) => projects,
        Err(e) => {
            log::warn!("Could not list projects to sweep their side worktrees: {e}");
            return 0;
        }
    };
    let mut removed = 0;
    for project in projects {
        let Ok(root) = git::independent_worktree_root_for(&project.id) else {
            continue;
        };
        // A project that never had an independent session has no folder,
        // and costs one `stat`.
        if !root.is_dir() {
            continue;
        }
        let clones = project_clones(store, &project);
        for clone in &clones {
            sweep_snapshots_in(store, clone);
            sweep_kept_refs_in(store, clone, SystemTime::now());
        }
        let outcome = sweep_side_worktrees_in(store, &root, &clones);
        if !outcome.removed.is_empty() || !outcome.left.is_empty() {
            log::info!(
                "Project {}: removed {} leftover side worktree(s), kept {}, could not remove {}",
                project.id,
                outcome.removed.len(),
                outcome.kept.len(),
                outcome.left.len()
            );
        }
        removed += outcome.removed.len();
        for clone in &clones {
            prune_clone(clone);
        }
    }
    removed
}

/// Drop the integration snapshots in `clone` that no restore will read
/// again: those of sessions that have landed, and of sessions whose row is
/// gone. Returns the sessions whose snapshot was dropped.
///
/// A snapshot is only ever restored for a session that has yet to land, so
/// one found on a landed session is from before the landing, and a restore
/// from it would take the landing back. Nothing leaves one there on
/// purpose: the landing drops it before it is recorded. This is for what a
/// crash between the two, or a delete that could not reach the clone, left.
pub(crate) fn sweep_snapshots_in(store: &Store, clone: &Path) -> Vec<String> {
    let pinned = match git::list_pinned_integration_snapshots(clone) {
        Ok(pinned) => pinned,
        Err(e) => {
            log::warn!(
                "Could not list the integration snapshots in {}: {e}",
                clone.display()
            );
            return Vec::new();
        }
    };
    let mut dropped = Vec::new();
    for session_id in pinned {
        // A store that cannot say keeps the snapshot.
        let Ok(session) = store.get_session(&session_id) else {
            continue;
        };
        if keeps_side_worktree(session.as_ref()) {
            continue;
        }
        discard_snapshot(clone, &session_id);
        dropped.push(session_id);
    }
    // The marks of landings whose record was cut short, for sessions that
    // have landed since or are gone: nothing will ask about them again.
    for session_id in git::list_landing_marks(clone).unwrap_or_default() {
        let Ok(session) = store.get_session(&session_id) else {
            continue;
        };
        if keeps_side_worktree(session.as_ref()) {
            continue;
        }
        if let Err(e) = git::discard_landing_marks(clone, &session_id) {
            log::warn!("Session {session_id}: could not delete its landing mark: {e}");
        }
    }
    dropped
}

/// How long a kept commit stays once nothing points anyone at it.
pub(crate) const KEPT_REF_LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Let go of the kept refs in `clone` (`refs/staged/kept/`, see
/// [`git::keep_changes`]) that have had their time. Returns the refs that
/// were deleted. `now` is passed in for the tests.
///
/// A kept commit is work Staged took out of a worktree: what a restore
/// set aside, the changes of a snapshot that was dropped, the files of a
/// side worktree that was removed. Nothing ever reads one back, so each
/// would stay for good. One goes when both of these hold:
///
/// - **Its time started [`KEPT_REF_LIFETIME`] ago or more**, by the time in
///   the ref's own name. That is when the commit was kept, until the
///   session lands or is deleted, which starts it again
///   ([`git::restamp_kept_refs`]): the time before that is time the row
///   kept the ref, and counting it would drop the commits of a session
///   that sat failed for longer than the lifetime at the first launch
///   after it landed. A name that gives no time is never old.
/// - **No row points at it.** While the session's row exists and the
///   session has not landed, its text may name the commit, and its next
///   Retry may say it again: the ref stays, however old. A row that has
///   landed keeps a ref for as long as its text still names the commit. A
///   row that is gone points at nothing.
///
/// It is not removed with the session. Deleting a session is one of the
/// things that keeps a commit (the uncommitted changes its unfinished
/// integration had pinned), and the text that named the others goes with
/// the row, so the delete is when the clock is most needed, not when the
/// work is safe to drop, and it is when the clock starts
/// ([`start_kept_refs_lifetime`]). A store that cannot say keeps the ref.
pub(crate) fn sweep_kept_refs_in(store: &Store, clone: &Path, now: SystemTime) -> Vec<String> {
    let kept = match git::list_kept_refs(clone) {
        Ok(kept) => kept,
        Err(e) => {
            log::warn!("Could not list the kept refs in {}: {e}", clone.display());
            return Vec::new();
        }
    };
    let now = now
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0);
    let mut dropped = Vec::new();
    for kept in kept {
        let old_enough = kept
            .kept_at
            .is_some_and(|kept_at| now.saturating_sub(kept_at) >= KEPT_REF_LIFETIME.as_secs());
        if !old_enough {
            continue;
        }
        let Ok(session) = store.get_session(&kept.session_id) else {
            continue;
        };
        if row_points_at(session.as_ref(), &kept.commit) {
            continue;
        }
        match git::delete_kept_ref(clone, &kept) {
            Ok(()) => {
                log::info!(
                    "Session {}: let go of the commit {} it had kept at {} for more than {} days",
                    kept.session_id,
                    kept.commit,
                    kept.reference,
                    KEPT_REF_LIFETIME.as_secs() / (24 * 60 * 60)
                );
                dropped.push(kept.reference);
            }
            Err(e) => log::warn!("Could not delete the kept ref {}: {e}", kept.reference),
        }
    }
    dropped
}

/// Whether the row of a session may still point someone at `commit`, one
/// of its kept commits: it has yet to land, so its text names the commit
/// or its next attempt may, or its text names the commit all the same.
fn row_points_at(session: Option<&store::Session>, commit: &str) -> bool {
    session.is_some_and(|session| {
        keeps_side_worktree(Some(session))
            || session
                .error_message
                .as_deref()
                .is_some_and(|text| text.contains(commit))
    })
}

/// The clones the local branches of `project` have their worktrees in.
fn project_clones(store: &Arc<Store>, project: &store::Project) -> Vec<PathBuf> {
    let Some(repos_dir) = crate::paths::repos_dir() else {
        return Vec::new();
    };
    let branches = store
        .list_branches_for_project(&project.id)
        .unwrap_or_default();
    let mut clones: Vec<PathBuf> = branches
        .iter()
        .filter(|branch| branch.branch_type == store::BranchType::Local)
        .filter_map(|branch| super::resolve_branch_repo_slug(store, project, branch).ok())
        .map(|slug| repos_dir.join(slug))
        .filter(|clone| clone.is_dir())
        .collect();
    clones.sort();
    clones.dedup();
    clones
}

/// `git worktree prune` in `clone`, under its worktree lock: an add that is
/// under way has an entry and no directory yet.
pub(crate) fn prune_clone(clone: &Path) {
    let lock = clone_worktree_lock_for(clone);
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    if let Err(e) = git::prune_worktrees(clone) {
        log::warn!("Could not prune the worktrees of {}: {e}", clone.display());
    }
}

/// The sweep of one `independent/` folder (see
/// [`sweep_orphaned_side_worktrees`]), whose project has its worktrees in
/// `clones`. A folder that is not there holds nothing, and one the sweep
/// empties is removed.
pub(crate) fn sweep_side_worktrees_in(
    store: &Store,
    root: &Path,
    clones: &[PathBuf],
) -> SweepOutcome {
    let mut outcome = SweepOutcome::default();
    let found = match git::list_independent_worktrees_in(root) {
        Ok(found) => found,
        Err(e) => {
            log::warn!(
                "Could not list the side worktrees in {}: {e}",
                root.display()
            );
            return outcome;
        }
    };
    for dir in found {
        match apply_lifetime_rule(store, &dir.path, &dir.session_id, clones) {
            SideWorktree::Removed => outcome.removed.push(dir.session_id),
            SideWorktree::Kept => outcome.kept.push(dir.session_id),
            SideWorktree::Left => outcome.left.push(dir.session_id),
            SideWorktree::Absent => {}
        }
    }
    if !outcome.removed.is_empty() {
        // Only an empty folder goes; anything still in it stops this.
        let _ = std::fs::remove_dir(root);
    }
    outcome
}

#[cfg(test)]
mod tests;
