//! What Staged does to the branch's worktree before an integration turn:
//! the checks that can end the session without one, the snapshot, the fast
//! path, and the prompt.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::git::{
    self, HeadLeftAlone, RestoreFailed, RestoreOutcome, SinceSnapshot, UncommittedPaths,
    WorktreeSnapshot,
};
use crate::store::Store;

use super::literal::code_span;
use super::prompt::IntegrationPrompt;
use super::settle::{
    bring_back, named, names, note_kept_work, set_aside_note, set_aside_text, short,
};
use super::IntegrationConfig;

/// What the preparation came to.
#[derive(Debug)]
pub(super) enum Preflight {
    /// The session cannot integrate as things are. The branch's worktree
    /// was not touched and no snapshot is pinned. The text is the row's
    /// error.
    Refused(String),
    /// A Stop landed first. Nothing was touched and nothing is pinned.
    Cancelled,
    /// Every commit of the session is on the branch already, so there is
    /// nothing to apply. Nothing was touched and nothing is pinned.
    /// `commit` is the one on the branch that is the last of them.
    AlreadyLanded { commit: String },
    /// The branch had not moved since the session's base, so it was
    /// fast-forwarded to the session's commits: they are on the branch, and
    /// the snapshot taken before is still pinned.
    FastForwarded(PreparedTurn),
    /// An agent turn is needed. The snapshot is pinned.
    Turn(PreparedTurn),
}

#[derive(Debug)]
pub(super) struct PreparedTurn {
    /// `HEAD` of the branch's worktree before anything was done to it.
    pub(super) tip: String,
    pub(super) snapshot: WorktreeSnapshot,
    /// The prompt for the agent. Empty for a fast-forward.
    pub(super) prompt: String,
    /// The git directory the clone's worktrees share, which a turn writes
    /// in beside the branch's worktree.
    pub(super) git_dir: PathBuf,
    /// `HEAD` of the session's side worktree: the last of its commits.
    pub(super) side_head: String,
}

/// How often the wait for the harness looks for a Stop.
const SETTLE_POLL: Duration = Duration::from_millis(100);

/// Prepare the branch's worktree for the session's integration, on the
/// runner thread, with the row claimed and the branch's exclusive slot
/// held.
///
/// In order:
///
/// 1. The session's side: its worktree, its base and its commits. A
///    session whose worktree is gone, or that has nothing to land, is
///    refused.
/// 2. A snapshot left pinned by an earlier attempt, which means the
///    branch's worktree is owed a restore, is restored first, if the
///    branch is still where that attempt left it, and dropped if not.
/// 3. A session whose commits are all on the branch already
///    ([`already_on_branch`]) is done: there is no turn, no snapshot and
///    no change to the worktree. If no turn of the session's put them
///    there, what is uncommitted in its side worktree is kept under a ref
///    first, and the session is refused once to say so
///    ([`keep_leftovers`]).
/// 4. The branch's worktree: the branch checked out, no operation in
///    progress, no unmerged files, and no uncommitted change to a file the
///    session's commits touch. Each refuses, naming what is in the way.
/// 5. The tip is stored as the session's `pre_head_sha` and the worktree's
///    uncommitted state is snapshotted.
/// 6. **Fast path.** When the tip is the session's base, the side worktree
///    is clean and the user queued nothing for the turn, the branch is
///    fast-forwarded to the session's commits. A fast-forward git refuses
///    falls through to the turn.
/// 7. Otherwise the turn: after the wait the harness needs before it can
///    load the conversation again, and a refusal for staged changes, which
///    `git cherry-pick` will not start on top of.
///
/// Staged changes are refused, not set aside for the turn: unstaging them
/// would change the worktree outside the snapshot's protection, and the
/// fast-forward, which does not mind them, has been tried by then.
pub(super) fn prepare(
    config: &IntegrationConfig,
    store: &Store,
    cancel: &CancellationToken,
) -> Preflight {
    match prepare_inner(config, store, cancel) {
        Ok(preflight) => preflight,
        Err(refusal) => Preflight::Refused(refusal),
    }
}

fn prepare_inner(
    config: &IntegrationConfig,
    store: &Store,
    cancel: &CancellationToken,
) -> Result<Preflight, String> {
    let session_id = config.session_id.as_str();
    let main = config.main_worktree.as_path();
    let side = config.working_dir.as_path();
    if cancel.is_cancelled() {
        return Ok(Preflight::Cancelled);
    }

    // 1. The session's side.
    if !side.is_dir() {
        return Err(format!(
            "The session's private worktree at {} is gone, so its commits cannot be applied to \
             the branch. Nothing was changed in the branch worktree. The commits stay in the \
             repository until git prunes them, and recovering them is manual.",
            side.display()
        ));
    }
    let Some(base) = config.base_sha.as_deref() else {
        return Err(
            "The session has no base commit recorded, so there is no range of commits to apply \
             to the branch."
                .to_string(),
        );
    };
    let side_head = git::get_head_sha(side).map_err(|e| {
        format!(
            "Could not read HEAD of the session's private worktree at {}: {e}",
            side.display()
        )
    })?;
    if !main.is_dir() {
        return Err(format!(
            "The branch worktree at {} is missing.",
            main.display()
        ));
    }
    let git_dir = git::shared_git_dir(main)
        .map_err(|e| format!("Could not find the repository's git directory: {e}"))?;
    let commits = git::list_range_commits(main, base, &side_head, None)
        .map_err(|e| format!("Could not list the session's commits: {e}"))?;
    if commits.is_empty() {
        return Err(format!(
            "The session's private worktree has no commits on top of its base {}, so there is \
             nothing to apply to the branch.",
            short(base)
        ));
    }
    let leftovers = git::list_uncommitted_paths(side)
        .map_err(|e| format!("Could not read the state of the session's private worktree: {e}"))?
        .all();

    // 2. A restore an earlier attempt still owes.
    restore_earlier_attempt(config, store)?;

    // 3. Commits that are there already.
    if let Some(landed) = already_on_branch(config, base, &side_head)? {
        if !landed.by_a_turn {
            keep_leftovers(config, store, &leftovers)?;
        }
        log::info!(
            "Session {session_id}: its commits are on {} already (the last of them is {}); \
             recording the landing without a turn",
            config.branch_name,
            short(&landed.commit)
        );
        return Ok(Preflight::AlreadyLanded {
            commit: landed.commit,
        });
    }

    // Read early, to tell a turn from a fast-forward: only a turn waits for
    // the harness, and the checks below should be as late as they can be.
    let tip_before_wait = read_tip(main)?;
    let follow_up = config
        .queued_message
        .as_ref()
        .map(|message| message.content.as_str());
    let mut fast_path = tip_before_wait == base && leftovers.is_empty() && follow_up.is_none();
    if !fast_path && !wait_for_harness(config, cancel) {
        return Ok(Preflight::Cancelled);
    }

    // 4. The branch's worktree.
    let uncommitted = check_main_worktree(config, store, base, &side_head)?;
    let tip = read_tip(main)?;
    if tip != base {
        fast_path = false;
    }

    // 5. Where it is now, on the row and in the snapshot's refs.
    let snapshot_now = || -> Result<WorktreeSnapshot, String> {
        if let Err(e) = store.set_session_pre_head_sha(session_id, Some(&tip)) {
            log::warn!("Session {session_id}: could not record the branch tip: {e}");
        }
        git::snapshot_uncommitted_changes(main, session_id)
            .map_err(|e| format!("Could not record the state of the branch worktree: {e}"))
    };

    // 6. The fast path.
    let mut pinned = None;
    if fast_path {
        let snapshot = snapshot_now()?;
        if cancel.is_cancelled() {
            discard(config);
            return Ok(Preflight::Cancelled);
        }
        match git::fast_forward_to_ref(main, &side_head) {
            Ok(()) => {
                log::info!(
                    "Session {session_id}: the branch had not moved; fast-forwarded {} → {}",
                    short(&tip),
                    short(&side_head)
                );
                return Ok(Preflight::FastForwarded(PreparedTurn {
                    tip,
                    snapshot,
                    prompt: String::new(),
                    git_dir,
                    side_head,
                }));
            }
            Err(e) => {
                log::info!(
                    "Session {session_id}: git refused the fast-forward ({e}); integrating \
                     with an agent turn"
                );
                // A refused fast-forward changes nothing. Should it have
                // all the same, the turn must not start from there.
                if read_tip(main)? != tip {
                    let restored = super::settle::restore_main_worktree(
                        &super::IntegrationTurn {
                            main_worktree: config.main_worktree.clone(),
                            branch_name: config.branch_name.clone(),
                            snapshot,
                            git_dir,
                            side_head,
                            side_worktree: config.working_dir.clone(),
                        },
                        session_id,
                        store,
                    );
                    return Err(format!(
                        "The fast-forward of the branch failed part way: {e}. {}",
                        restored.text
                    ));
                }
                pinned = Some(snapshot);
                if !wait_for_harness(config, cancel) {
                    discard(config);
                    return Ok(Preflight::Cancelled);
                }
            }
        }
    }

    // 7. The turn.
    if !uncommitted.staged.is_empty() {
        if pinned.is_some() {
            discard(config);
        }
        return Err(format!(
            "The branch worktree has staged changes ({}), and git will not apply commits on \
             top of them. Commit or unstage them, then retry.",
            named(&uncommitted.staged)
        ));
    }
    let snapshot = match pinned {
        Some(snapshot) => snapshot,
        None => snapshot_now()?,
    };
    let landed = git::list_range_commits(main, base, &tip, Some(IntegrationPrompt::LANDED_LIMIT))
        .unwrap_or_else(|e| {
            log::warn!("Session {session_id}: could not list what landed on the branch: {e}");
            Vec::new()
        });
    let prompt = IntegrationPrompt {
        main_worktree: main,
        checks_dir: &config.commit_dir,
        working_dir: side,
        base,
        side_head: &side_head,
        tip: &tip,
        commits: &commits,
        landed: &landed,
        uncommitted: &snapshot.uncommitted_paths(),
        leftovers: &leftovers,
        follow_up,
    }
    .build();
    Ok(Preflight::Turn(PreparedTurn {
        tip,
        snapshot,
        prompt,
        git_dir,
        side_head,
    }))
}

fn read_tip(main: &Path) -> Result<String, String> {
    git::get_head_sha(main).map_err(|e| format!("Could not read HEAD of the branch worktree: {e}"))
}

fn discard(config: &IntegrationConfig) {
    if let Err(e) = git::discard_integration_snapshot(&config.main_worktree, &config.session_id) {
        log::warn!(
            "Session {}: could not delete its integration snapshot: {e}",
            config.session_id
        );
    }
}

/// Run the restore an earlier integration of this session left undone: its
/// snapshot is still pinned because the restore failed, or could not be
/// tried.
///
/// The row gave the branch's worktree up when that attempt ended, so other
/// sessions may have landed commits since, on top of whatever the attempt
/// left. A reset to the snapshot's tip would take those off the branch
/// with it. The restore is therefore run as one that has not held the
/// worktree ([`SinceSnapshot::Released`]): it resets only a branch that is
/// still at the commit the attempt left it at, which a failed restore
/// records beside the snapshot.
///
/// A branch that is anywhere else was moved by someone since, and stays as
/// it is. The snapshot can never be restored onto it, so it is let go. If
/// it held nothing but the tip, this attempt starts from the branch as it
/// is. If it held uncommitted changes of the user's, their commit is kept
/// under a ref outside the snapshot's ([`git::keep_changes`]) and the
/// attempt is refused once, to say on the row where those changes are; the
/// retry finds no snapshot and starts from the branch as it is.
///
/// A branch that has not moved is reset, and what is uncommitted in the
/// worktree now goes with that. It need not be this session's: the
/// branch's next session may have been stopped there with its work half
/// done. The restore keeps it in a commit before it changes anything, and
/// the attempt is refused once to say where. A restore that only took the
/// earlier attempt's own commits back off the branch has nothing of
/// anyone's to report: the ref that keeps them is logged, and the attempt
/// goes on.
///
/// Whatever a refusal here says of a kept commit goes in the session's
/// transcript as well ([`note_kept_work`]): the Retry that follows clears
/// the row's text, read or not.
fn restore_earlier_attempt(config: &IntegrationConfig, store: &Store) -> Result<(), String> {
    let session_id = config.session_id.as_str();
    // Where what a restore took out is, said on the row and in the
    // transcript.
    let taken_out_of = |set_aside: &git::SetAside| -> String {
        note_kept_work(store, session_id, &set_aside_note(set_aside));
        set_aside_text(set_aside)
    };
    let main = config.main_worktree.as_path();
    let pinned = git::pinned_integration_snapshot(main, session_id)
        .map_err(|e| format!("Could not read the branch worktree's integration snapshot: {e}"))?;
    let Some(pinned) = pinned else {
        return Ok(());
    };
    log::info!(
        "Session {session_id}: an earlier integration left the branch worktree owed a restore \
         to {}",
        short(&pinned.tip)
    );
    let restored = git::restore_worktree_to_snapshot(
        main,
        &config.branch_name,
        session_id,
        SinceSnapshot::Released,
    );
    match restored {
        // The worktree is back as that attempt found it, and what was in it
        // just now is not there any more. Whose it was is not known here:
        // another session's unfinished work, or the user's. It is refused
        // once, to say on the row where it went; the retry finds no
        // snapshot and integrates.
        Ok(RestoreOutcome::Restored {
            set_aside: Some(set_aside),
            tip,
            ..
        }) if set_aside.changes.is_some() => Err(format!(
            "An earlier integration of this session left the branch worktree owed a restore, \
             and Staged has now put it back to {}, where it was before that integration. {} \
             Retry to integrate.",
            short(&tip),
            taken_out_of(&set_aside),
        )),
        Ok(RestoreOutcome::Restored {
            set_aside: Some(set_aside),
            ..
        }) => {
            log::warn!(
                "Session {session_id}: restored the branch worktree for its earlier \
                 integration. {}",
                set_aside_text(&set_aside)
            );
            Ok(())
        }
        Ok(RestoreOutcome::Restored { .. } | RestoreOutcome::NothingPinned) => Ok(()),
        Ok(RestoreOutcome::HeadLeftAlone {
            why: HeadLeftAlone::DoesNotDescendFromTip | HeadLeftAlone::MovedSinceAttempt { .. },
            head,
            set_aside,
            ..
        }) => {
            log::warn!(
                "Session {session_id}: the branch has moved to {} since the earlier \
                 integration, which started at {} and left it at {}; dropping that \
                 integration's snapshot{}",
                short(&head),
                short(&pinned.tip),
                short(pinned.branch_last_seen_at()),
                pinned
                    .changes
                    .as_deref()
                    .map(|changes| format!(" (its uncommitted changes are the commit {changes})"))
                    .unwrap_or_default()
            );
            // The commit that holds those changes is named by nothing once
            // the snapshot is gone, and the row's text, which names it, is
            // replaced by the next attempt. It gets a ref of its own first.
            let kept = git::discard_integration_snapshot_keeping_changes(main, session_id)
                .map_err(|e| format!("Could not delete an earlier integration's snapshot: {e}"))?;
            // What ending an operation in progress took out, if the
            // restore got that far before it found the branch moved.
            let taken_out = set_aside
                .as_ref()
                .map(|set_aside| format!(" {}", taken_out_of(set_aside)))
                .unwrap_or_default();
            match kept {
                None if taken_out.is_empty() => Ok(()),
                None => Err(format!(
                    "An earlier integration of this session left the branch worktree owed a \
                     restore to {}, and {} has moved since (it is at {}), so Staged did not \
                     reset it.{taken_out} Retry to integrate from the branch as it is.",
                    short(&pinned.tip),
                    config.branch_name,
                    short(&head),
                )),
                Some(kept) => {
                    // For the row, and with `markdown` for the transcript.
                    let pointer = |markdown: bool| {
                        format!(
                            "The uncommitted changes to tracked files that the branch worktree \
                             had before an integration of this session that did not land are \
                             kept in the commit {changes}, under {}, for any that are no longer \
                             in the worktree.{}",
                            kept.namespace(),
                            bring_back_all(main, &kept.commit, "the branch worktree", markdown),
                            changes = kept.commit,
                        )
                    };
                    note_kept_work(store, session_id, &pointer(true));
                    let pointer = pointer(false);
                    Err(format!(
                        "An earlier integration of this session left the branch worktree owed \
                         a restore to {}, and {} has moved since (it is at {}), so Staged did \
                         not reset it. {pointer}{taken_out} Retry to integrate from the branch \
                         as it is.",
                        short(&pinned.tip),
                        config.branch_name,
                        short(&head),
                    ))
                }
            }
        }
        // Only from a restore that was told not to set anything aside,
        // which this one was not.
        Ok(RestoreOutcome::HeadLeftAlone {
            why: HeadLeftAlone::UncommittedWorkSince { paths },
            ..
        }) => Err(format!(
            "The branch worktree is still owed a restore from an earlier integration, and it \
             has uncommitted changes made since ({}).",
            named(&paths)
        )),
        Ok(RestoreOutcome::HeadLeftAlone {
            why: HeadLeftAlone::NotOnBranch { checked_out },
            set_aside,
            ..
        }) => Err(format!(
            "The branch worktree is {}, not on {}, and an earlier integration left it owed a \
             restore to {}. Check {} out there, then retry.{}",
            checked_out
                .map(|other| format!("on {other}"))
                .unwrap_or_else(|| "on a detached HEAD".to_string()),
            config.branch_name,
            short(&pinned.tip),
            config.branch_name,
            set_aside
                .as_ref()
                .map(|set_aside| format!(" {}", taken_out_of(set_aside)))
                .unwrap_or_default(),
        )),
        // The failure may have come after the worktree was changed, so
        // what the restore had kept by then is said with it.
        Err(RestoreFailed { error, set_aside }) => Err(format!(
            "The branch worktree is still owed a restore from an earlier integration, and it \
             failed again: {error}.{}",
            set_aside
                .as_ref()
                .map(|set_aside| format!(" {}", taken_out_of(set_aside)))
                .unwrap_or_default(),
        )),
    }
}

/// How to take back everything `commit` holds, for a kept commit that
/// holds a worktree's whole uncommitted state and nothing else: the same
/// commands a restore's set-aside work is given ([`bring_back`]), which
/// work whatever is in the worktree they are run in. `git stash apply`
/// does not: it stops at the first of the files that is still there,
/// changed or untracked, and for a snapshot's changes and a side
/// worktree's leftovers they are all still there when this is said.
///
/// A commit whose files cannot be listed is still named by the caller,
/// with nothing on how: a command that might not work is not printed.
fn bring_back_all(repo: &Path, commit: &str, into: &str, markdown: bool) -> String {
    match git::list_kept_commit_files(repo, commit) {
        Ok(files) => bring_back(&files, commit, into, markdown),
        Err(e) => {
            log::warn!("Could not list the files the kept commit {commit} holds: {e}");
            String::new()
        }
    }
}

/// Keep what is uncommitted in the session's side worktree before a
/// landing is recorded that no turn of the session's made.
///
/// Recording the landing ends the run, and the end of the run removes the
/// side worktree with whatever is in it. Ordinarily a turn has seen those
/// files first: they keep the session off the fast path, and the turn's
/// prompt names them for the agent to commit or to leave. Commits that got
/// onto the branch some other way, applied by hand after a failed
/// integration for one, skip the turn, and the files with it.
///
/// So they go in a commit under the session's kept refs
/// ([`git::keep_uncommitted_state`]) and the attempt is refused once, to
/// say on the row where they are. The retry finds the same files held by
/// that commit and records the landing. A worktree whose files cannot be
/// kept is refused each time: the landing is not worth the files.
///
/// That retry clears the row's text and the landing leaves it empty, so
/// where the files are is said in the session's transcript as well
/// ([`note_kept_work`]).
fn keep_leftovers(
    config: &IntegrationConfig,
    store: &Store,
    leftovers: &[String],
) -> Result<(), String> {
    if leftovers.is_empty() {
        return Ok(());
    }
    let session_id = config.session_id.as_str();
    let side = config.working_dir.as_path();
    let kept = git::keep_uncommitted_state(side, session_id).map_err(|e| {
        format!(
            "The session's commits are on {} already, but its private worktree has uncommitted \
             files that no integration has looked at ({}), and they could not be saved before \
             the worktree is removed: {e}",
            config.branch_name,
            named(leftovers)
        )
    })?;
    let Some(kept) = kept else {
        return Ok(());
    };
    if kept.already_kept {
        log::info!(
            "Session {session_id}: the uncommitted files of its private worktree are held by \
             {}",
            kept.kept.reference
        );
        return Ok(());
    }
    // For the row, and with `markdown` for the transcript.
    let pointer = |markdown: bool| {
        let nested = if kept.nested_repositories.is_empty() {
            String::new()
        } else {
            let side = side.display().to_string();
            format!(
                " Not in that commit, because each is a repository of its own: {}. Copy them \
                 out of {} first if they matter.",
                names(&kept.nested_repositories, markdown),
                if markdown { code_span(&side) } else { side },
            )
        };
        format!(
            "The uncommitted files this session's private worktree had that no integration has \
             looked at ({}) are kept in the commit {commit}, under {}.{}{nested}",
            names(&kept.paths, markdown),
            kept.kept.namespace(),
            bring_back_all(
                side,
                &kept.kept.commit,
                "a worktree of this repository",
                markdown
            ),
            commit = kept.kept.commit,
        )
    };
    note_kept_work(store, session_id, &pointer(true));
    let pointer = pointer(false);
    Err(format!(
        "The session's commits are on {} already, so there is nothing left to apply, and its \
         private worktree is removed once the landing is recorded. {pointer} Retry to record \
         the landing.",
        config.branch_name,
    ))
}

/// A session's commits found on its branch.
struct OnBranch {
    /// The commit of the branch that is the last of them.
    commit: String,
    /// Whether a turn of this session's put them there: the landing was
    /// marked by the run that validated it. Otherwise git found them.
    by_a_turn: bool,
}

/// Whether the session's commits (`base..side_head`) are all on the branch
/// already, and if so the commit of the branch that is the last of them.
/// Reads only.
///
/// Nothing in the ordinary course leaves a session like that: a landing
/// is recorded by the run that made it. What does is a landing whose
/// record was cut short. The snapshot is let go before the phase is
/// written, so that it never outlives the landing, and a crash or a failed
/// write between the two leaves the commits on the branch, the row in the
/// integrating phase and nothing pinned to take them back with. So does a
/// restore that could not be done, once other sessions have landed on top
/// of what its turn left, and so does someone applying the commits by
/// hand.
///
/// Two things say the commits are there:
///
/// - **The landing's mark** ([`git::marked_landing`]), which the run that
///   validated a landing writes before it lets the snapshot go and deletes
///   once the row says the same. It is there after exactly the interrupted
///   record above, whatever the commits look like: a pick whose conflict
///   was resolved by hand, a merge, an empty commit. It counts while the
///   commit it names is still on the branch.
/// - **Git itself** ([`git::range_landed_at`]), for commits that got there
///   with no landing of this session's: as themselves, or as copies that
///   make the same changes.
///
/// Without this the session could never land. Its next turn is asked to
/// cherry-pick commits that are all there, every pick comes out empty, the
/// branch does not move, and the check after the turn fails it for having
/// made no commit. Every Retry repeats that.
///
/// The answer is only given for a worktree that has the branch checked
/// out and nothing in progress. For any other the checks that follow
/// refuse, and say what to put right first.
fn already_on_branch(
    config: &IntegrationConfig,
    base: &str,
    side_head: &str,
) -> Result<Option<OnBranch>, String> {
    let main = config.main_worktree.as_path();
    if !matches!(git::get_current_branch(main), Ok(checked_out) if checked_out == config.branch_name)
    {
        return Ok(None);
    }
    let in_progress = git::operation_in_progress(main)
        .map_err(|e| format!("Could not read the state of the branch worktree: {e}"))?;
    if in_progress.is_some() {
        return Ok(None);
    }
    let tip = read_tip(main)?;
    let cannot_tell = |e: git::GitError| {
        format!("Could not tell whether the session's commits are on the branch already: {e}")
    };
    let marked = git::marked_landing(main, &config.session_id, side_head).map_err(cannot_tell)?;
    if let Some(commit) = marked {
        if git::is_ancestor(main, &commit, &tip).map_err(cannot_tell)? {
            return Ok(Some(OnBranch {
                commit,
                by_a_turn: true,
            }));
        }
    }
    let found = git::range_landed_at(main, base, side_head, &tip).map_err(cannot_tell)?;
    Ok(found.map(|commit| OnBranch {
        commit,
        by_a_turn: false,
    }))
}

/// The checks on the branch's worktree that refuse an integration. Reads
/// only. Returns the worktree's uncommitted paths.
///
/// A worktree left in the middle of a pick, or with unmerged files, is
/// most often what another session's integration left when its restore
/// could not be done: that session's snapshot is still pinned, and only
/// its own next attempt puts the worktree back. Every other integration
/// queued on the branch is refused here until then, so the refusal names
/// that session ([`owed_a_restore_by`]): told only to finish or abort the
/// pick, the reader has no way to know which row's Retry clears it.
fn check_main_worktree(
    config: &IntegrationConfig,
    store: &Store,
    base: &str,
    side_head: &str,
) -> Result<UncommittedPaths, String> {
    let main = config.main_worktree.as_path();
    let branch = config.branch_name.as_str();
    match git::get_current_branch(main) {
        Ok(checked_out) if checked_out == branch => {}
        Ok(other) => {
            return Err(format!(
                "The branch worktree has {other} checked out, not {branch}. Check {branch} out \
                 there, then retry."
            ));
        }
        Err(_) => {
            return Err(format!(
                "The branch worktree is on a detached HEAD, not on {branch}. Check {branch} \
                 out there, then retry."
            ));
        }
    }
    let in_progress = git::operation_in_progress(main)
        .map_err(|e| format!("Could not read the state of the branch worktree: {e}"))?;
    if let Some(operation) = in_progress {
        return Err(format!(
            "The branch worktree has a {operation} in progress that this session did not \
             start. {}",
            owed_a_restore_by(config, store)
                .unwrap_or_else(|| "Finish or abort it, then retry.".to_string())
        ));
    }
    let uncommitted = git::list_uncommitted_paths(main)
        .map_err(|e| format!("Could not read the state of the branch worktree: {e}"))?;
    if !uncommitted.conflicted.is_empty() {
        return Err(format!(
            "The branch worktree has unmerged files ({}). {}",
            named(&uncommitted.conflicted),
            owed_a_restore_by(config, store)
                .unwrap_or_else(|| "Resolve them, then retry.".to_string())
        ));
    }
    let changed = git::list_range_changed_paths(main, base, side_head)
        .map_err(|e| format!("Could not list the files the session's commits change: {e}"))?;
    let overlapping = uncommitted.overlapping(&changed);
    if !overlapping.is_empty() {
        return Err(format!(
            "The branch worktree has uncommitted changes to files this session's commits also \
             change ({}). Commit or discard them, then retry.",
            named(&overlapping)
        ));
    }
    Ok(uncommitted)
}

/// What to do about a branch worktree that another session's integration
/// left as it is, when the clone shows whose: the other sessions of this
/// branch that still have a snapshot pinned
/// ([`git::list_pinned_integration_snapshots`]), which is what a restore
/// that could not be done leaves. `None` when there is none, or the clone
/// or the store cannot say.
///
/// A snapshot is the clone's, and a clone has the worktrees of several
/// branches, so the store is asked which branch each session is on. This
/// session's own snapshot is not one of them: its restore was run before
/// this, and a failure there has refused already.
fn owed_a_restore_by(config: &IntegrationConfig, store: &Store) -> Option<String> {
    let pinned = git::list_pinned_integration_snapshots(&config.main_worktree).ok()?;
    let owing: Vec<String> = pinned
        .iter()
        .filter(|session_id| **session_id != config.session_id)
        .filter_map(|session_id| store.get_session(session_id).ok().flatten())
        .filter(|session| session.branch_id.as_deref() == Some(config.branch_id.as_str()))
        .map(|session| session_label(&session))
        .collect();
    let sessions = match owing.as_slice() {
        [] => return None,
        [one] => format!("another session on this branch, {one}"),
        several => format!(
            "other sessions on this branch, one of {}",
            several.join(", ")
        ),
    };
    Some(format!(
        "It is most likely what an integration of {sessions}, left when it did not land: \
         Staged could not put the branch worktree back then, and still owes it that. Retry \
         that session's integration, which puts the worktree back, then retry this one."
    ))
}

/// How long a prompt is quoted to name its session.
const LABEL_PROMPT_CHARS: usize = 60;

/// A session as its reader knows it: by the start of its prompt, which is
/// what its row shows, with its id.
fn session_label(session: &crate::store::Session) -> String {
    let first_line = session
        .prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut quoted: String = first_line.chars().take(LABEL_PROMPT_CHARS).collect();
    if first_line.chars().count() > LABEL_PROMPT_CHARS {
        quoted.push('…');
    }
    if quoted.is_empty() {
        format!("session {}", session.id)
    } else {
        format!("\"{quoted}\" (session {})", session.id)
    }
}

/// Wait until the harness can load the session's conversation again
/// ([`IntegrationConfig::load_not_before`]). Returns `false` when a Stop
/// ended the wait.
fn wait_for_harness(config: &IntegrationConfig, cancel: &CancellationToken) -> bool {
    let Some(not_before) = config.load_not_before else {
        return !cancel.is_cancelled();
    };
    let mut waited = false;
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let Some(left) = not_before.checked_duration_since(Instant::now()) else {
            break;
        };
        if left.is_zero() {
            break;
        }
        if !waited {
            log::info!(
                "Session {}: waiting {left:?} for the harness to let go of the conversation",
                config.session_id
            );
            waited = true;
        }
        std::thread::sleep(left.min(SETTLE_POLL));
    }
    true
}
