//! Re-parenting a branch into a different project.
//!
//! Everything else a branch owns — commits, notes, reviews, sessions and their
//! messages, comments, reviewed files — hangs off `branch_id` and follows the
//! branch for free. Only four things carry a `project_id` of their own and have
//! to be rewritten in step with it: the branch row, its `project_repos` row,
//! its `workdirs` row, and its images. One link points the other way and has
//! to be cut instead: a child note's `parent_project_note_id` names a project
//! note, and project notes stay with their project. The move clears it, the
//! way moving a single note to another branch does, so the note surfaces on
//! its branch's timeline in the destination and deleting that parent can no
//! longer cascade into a project it isn't in.
//!
//! All of that lives here, in one transaction, as `UPDATE`s and one `INSERT`
//! only — the `AFTER DELETE` triggers on the artifact tables garbage-collect
//! sessions, so a delete-and-reinsert would take transcripts with it.

use rusqlite::{params, OptionalExtension};

use super::models::ProjectRepo;
use super::session_feed::updated_session_ids;
use super::{now_timestamp, Store, StoreChange, StoreError};

/// Which `project_repos` row the moved branch points at once it lands.
///
/// The relationship is N:1 — sibling branches can share one row — so the row
/// only travels when the moved branch is the last one on it.
///
/// The caller picks one from the branches it reads before the move, and the
/// worktree is relocated between that read and the transaction. A branch can
/// be added to the row, or the last sibling deleted from it, in that time.
/// [`Store::move_branch_to_project`] therefore checks the choice again inside
/// its transaction and refuses a move whose choice no longer holds (see
/// [`STALE_PLACEMENT`]).
#[derive(Debug, Clone)]
pub enum RepoPlacement {
    /// Carry the branch's own row into the destination project.
    Reparent { repo_id: String },
    /// Insert this clone in the destination and leave the source row for the
    /// siblings still pointing at it.
    Clone(ProjectRepo),
}

impl RepoPlacement {
    fn repo_id(&self) -> &str {
        match self {
            Self::Reparent { repo_id } => repo_id,
            Self::Clone(repo) => &repo.id,
        }
    }
}

/// The refusal of a move whose [`RepoPlacement`] was chosen from branches that
/// have changed since. Nothing is written, and a move made again chooses from
/// the branches as they are then.
pub(crate) const STALE_PLACEMENT: &str = "The branches this repository has in the project \
    changed while the branch was being moved, so the branch was not moved. Move it again.";

/// The worktree relocation half of a move: which `workdirs` row to rewrite and
/// where to. Absent for a branch whose worktree was never set up.
#[derive(Debug, Clone)]
pub struct WorkdirMove {
    pub workdir_id: String,
    pub old_path: String,
    pub new_path: String,
}

/// Everything [`Store::move_branch_to_project`] rewrites, resolved by the
/// caller before any of it is applied.
#[derive(Debug, Clone)]
pub struct BranchMove {
    pub branch_id: String,
    pub source_project_id: String,
    pub target_project_id: String,
    pub repo: RepoPlacement,
    pub workdir: Option<WorkdirMove>,
}

impl Store {
    /// Whether the repo row `repo_id` holds a branch besides `branch_id`.
    ///
    /// Counted by the row, not by the project: a branch of another project
    /// that points at the row is on it. That is how
    /// [`Store::move_branch_to_project`] counts before it carries or clones
    /// the row, so a move planned on this answer is refused only when the
    /// row's branches change in between.
    pub fn repo_row_has_another_branch(
        &self,
        repo_id: &str,
        branch_id: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.read_conn();
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM branches WHERE project_repo_id = ?1 AND id != ?2)",
            params![repo_id, branch_id],
            |row| row.get(0),
        )
        .map_err(Into::into)
    }

    /// Move a branch into another project, rewriting every `project_id` that
    /// points at the old one and detaching the branch's child notes from their
    /// project notes, which stay behind.
    ///
    /// The `branches(project_id, project_repo_id, branch_name)` and
    /// `workdirs(project_id, path)` unique indexes are the backstop against a
    /// destination that already holds this branch, so violations surface as
    /// user-readable errors rather than raw SQLite text.
    ///
    /// The repo placement is held to the branches as they are inside the
    /// transaction, and the move is refused with [`STALE_PLACEMENT`] when it
    /// no longer fits them:
    ///
    /// - a row is carried across only while the moved branch is the only one
    ///   on it. Carrying it from under a sibling would leave that sibling in
    ///   the source project on another project's repo row;
    /// - a row is cloned only while a sibling still shares it. Cloning the
    ///   row of a branch that is alone on it would leave the source row with
    ///   no branch, which still counts as attached and refuses the
    ///   repository being added again.
    pub fn move_branch_to_project(&self, mv: &BranchMove) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let now = now_timestamp();
        // Sessions whose `working_dir` the move rewrites, for the session feed.
        let mut moved_sessions = Vec::new();

        match &mv.repo {
            RepoPlacement::Reparent { repo_id } => {
                // Primary is re-elected per project below, so hand the row over
                // unelected and let the destination decide.
                // The guard is part of the write: the row moves only if no
                // other branch is on it at this point.
                let carried = tx
                    .execute(
                        "UPDATE project_repos SET project_id = ?1, is_primary = 0, updated_at = ?2
                         WHERE id = ?3
                           AND NOT EXISTS (
                               SELECT 1 FROM branches
                                WHERE project_repo_id = ?3 AND id != ?4)",
                        params![mv.target_project_id, now, repo_id, mv.branch_id],
                    )
                    .map_err(|e| duplicate_repo_error(&e))?;
                if carried == 0 {
                    return Err(StoreError(STALE_PLACEMENT.to_string()));
                }
            }
            RepoPlacement::Clone(repo) => {
                // A branch with no repo row, the other case a clone is made
                // for, joins to nothing here and is let through.
                let alone_on_its_row: bool = tx.query_row(
                    "SELECT EXISTS (
                         SELECT 1 FROM branches b
                          INNER JOIN project_repos r ON r.id = b.project_repo_id
                          WHERE b.id = ?1
                            AND NOT EXISTS (
                                SELECT 1 FROM branches s
                                 WHERE s.project_repo_id = r.id AND s.id != b.id))",
                    params![mv.branch_id],
                    |row| row.get(0),
                )?;
                if alone_on_its_row {
                    return Err(StoreError(STALE_PLACEMENT.to_string()));
                }
                // `project_repos.branch_name` is `NOT NULL` and written once
                // (see `create_project_repo`). The clone exists for the moved
                // branch, so it is named after that branch, not after
                // whichever branch the source row was attached with. A
                // branch that is gone has no name to give, which fails the
                // insert before anything else is rewritten.
                tx.execute(
                    "INSERT INTO project_repos (id, project_id, github_repo, branch_name, subpath,
                        is_primary, reason, created_at, updated_at)
                     VALUES (?1, ?2, ?3, (SELECT branch_name FROM branches WHERE id = ?4), ?5,
                        0, ?6, ?7, ?8)",
                    params![
                        repo.id,
                        mv.target_project_id,
                        repo.github_repo,
                        mv.branch_id,
                        repo.subpath,
                        repo.reason,
                        repo.created_at,
                        now,
                    ],
                )
                .map_err(|e| {
                    if is_constraint_violation(&e, &["project_repos.branch_name"]) {
                        StoreError(format!("Branch not found: {}", mv.branch_id))
                    } else {
                        duplicate_repo_error(&e)
                    }
                })?;
            }
        }

        tx.execute(
            "UPDATE branches SET project_id = ?1, project_repo_id = ?2, updated_at = ?3
             WHERE id = ?4",
            params![mv.target_project_id, mv.repo.repo_id(), now, mv.branch_id],
        )
        .map_err(|e| duplicate_branch_error(&e))?;

        if let Some(wd) = &mv.workdir {
            tx.execute(
                "UPDATE workdirs SET project_id = ?1, path = ?2, updated_at = ?3 WHERE id = ?4",
                params![mv.target_project_id, wd.new_path, now, wd.workdir_id],
            )
            .map_err(|e| duplicate_workdir_error(&e))?;

            // `sessions.working_dir` is an absolute-path snapshot taken when the
            // session started, so it has to be rewritten by hand. Matching on
            // the old worktree path rather than on the branch's artifacts is
            // both narrower and wider in the right ways: a path under this
            // worktree belongs to this branch and nothing else, and it catches
            // sessions whose link to the branch runs through something this
            // query would otherwise have to enumerate. The suffix is preserved
            // so a session rooted at a repo subpath keeps it, separator and
            // all — `substr` starts at the separator character itself.
            let (old_slash, old_backslash) = session_dir_prefixes(&wd.old_path, cfg!(windows));
            moved_sessions = updated_session_ids(
                &tx,
                "UPDATE sessions
                    SET working_dir = ?1 || substr(working_dir, ?2), updated_at = ?3
                  WHERE working_dir = ?4
                     OR instr(working_dir, ?5) = 1
                     OR instr(working_dir, ?6) = 1
                  RETURNING id",
                params![
                    wd.new_path,
                    wd.old_path.chars().count() as i64 + 1,
                    now,
                    wd.old_path,
                    old_slash,
                    old_backslash,
                ],
            )?;
        }

        // Detach the branch's child notes (see the module docs). Their parent
        // project notes don't move, so each link would now cross projects.
        // `updated_at` is left alone: only the link changed, not the note.
        tx.execute(
            "UPDATE notes SET parent_project_note_id = NULL
             WHERE branch_id = ?1 AND parent_project_note_id IS NOT NULL",
            params![mv.branch_id],
        )?;

        // Branch-scoped images only: an image with no `branch_id` belongs to a
        // project note and stays where it is.
        tx.execute(
            "UPDATE images SET project_id = ?1 WHERE branch_id = ?2",
            params![mv.target_project_id, mv.branch_id],
        )?;

        elect_primary_repo(&tx, &mv.source_project_id, now)?;
        elect_primary_repo(&tx, &mv.target_project_id, now)?;

        tx.commit()?;
        self.mark_sessions_written(&moved_sessions);
        // A move mutates *two* projects' branch surfaces, and `project_id` on a
        // `Branch` change means "this project's branch list is affected", not
        // "this branch's current parent" — so name both. Without the source
        // publish nothing in the feed says the branch left, and a consumer that
        // scopes its invalidation to the named project would leave the branch
        // listed under its old project too.
        //
        // Detached child notes need no `Notes` change. They join this branch's
        // timeline, and the `Branch` changes already cover the timeline. The
        // parent project note's own row is unchanged, and losing a child
        // doesn't publish for its project here, just as it doesn't in
        // `move_note_to_branch`.
        self.publish(StoreChange::Branch {
            branch_id: mv.branch_id.clone(),
            project_id: Some(mv.target_project_id.clone()),
        });
        self.publish(StoreChange::Branch {
            branch_id: mv.branch_id.clone(),
            project_id: Some(mv.source_project_id.clone()),
        });
        self.publish(StoreChange::Project {
            project_id: Some(mv.source_project_id.clone()),
        });
        self.publish(StoreChange::Project {
            project_id: Some(mv.target_project_id.clone()),
        });
        Ok(())
    }
}

/// The prefixes a `sessions.working_dir` can start with when it lives under
/// `old_path`. Working dirs are stored via `Path::to_string_lossy`, so on
/// Windows the separator `PathBuf::join` inserts after the worktree root is
/// `\`, while a path that arrived as a string can still use `/`; both have to
/// match. On Unix the pair collapses to `/` alone: a backslash is an ordinary
/// filename character there, and matching it would move a sibling directory
/// that merely has one in its name.
fn session_dir_prefixes(old_path: &str, windows: bool) -> (String, String) {
    let slash = format!("{old_path}/");
    let backslash = if windows {
        format!("{old_path}\\")
    } else {
        slash.clone()
    };
    (slash, backslash)
}

/// Make sure a project has exactly one primary repo and that
/// `projects.github_repo`/`subpath` still denormalize it.
///
/// The sitting primary keeps the job, a project that just lost its primary
/// promotes its oldest remaining repo, and a project with no repos left
/// denormalizes to NULL. Removing a repo row re-elects through this too (see
/// `remove_unused_repo_row`).
pub(super) fn elect_primary_repo(
    tx: &rusqlite::Transaction<'_>,
    project_id: &str,
    now: i64,
) -> Result<(), StoreError> {
    let primary: Option<(String, String, Option<String>)> = tx
        .query_row(
            "SELECT id, github_repo, subpath FROM project_repos
              WHERE project_id = ?1 AND is_primary = 1
              ORDER BY created_at ASC LIMIT 1",
            params![project_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;

    let elected = match primary {
        Some(existing) => Some(existing),
        None => {
            let next: Option<(String, String, Option<String>)> = tx
                .query_row(
                    "SELECT id, github_repo, subpath FROM project_repos
                      WHERE project_id = ?1 ORDER BY created_at ASC LIMIT 1",
                    params![project_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if let Some((id, _, _)) = &next {
                tx.execute(
                    "UPDATE project_repos SET is_primary = 1, updated_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
            }
            next
        }
    };

    match elected {
        Some((_, github_repo, subpath)) => tx.execute(
            "UPDATE projects SET github_repo = ?1, subpath = ?2, updated_at = ?3 WHERE id = ?4",
            params![github_repo, subpath, now, project_id],
        )?,
        None => tx.execute(
            "UPDATE projects SET github_repo = NULL, subpath = NULL, updated_at = ?1 WHERE id = ?2",
            params![now, project_id],
        )?,
    };
    Ok(())
}

/// Whether `err` is a constraint violation naming one of `needles`.
///
/// The index or column name only comes back as message text, so the code has to
/// be checked too: without it any future error that happens to mention
/// `project_repos` would be rewritten into a confidently wrong explanation.
fn is_constraint_violation(err: &rusqlite::Error, needles: &[&str]) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(inner, Some(msg))
            if inner.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            needles.iter().any(|needle| msg.contains(needle))
        }
        _ => false,
    }
}

fn duplicate_repo_error(err: &rusqlite::Error) -> StoreError {
    if is_constraint_violation(
        err,
        &["idx_project_repos_unique", "project_repos.github_repo"],
    ) {
        return StoreError(
            "The destination project already has this repository attached.".to_string(),
        );
    }
    StoreError(err.to_string())
}

pub(super) fn duplicate_branch_error(err: &rusqlite::Error) -> StoreError {
    if is_constraint_violation(err, &["branches.branch_name"]) {
        return StoreError(
            "The destination project already tracks a branch with this name for this repository."
                .to_string(),
        );
    }
    StoreError(err.to_string())
}

pub(super) fn duplicate_workdir_error(err: &rusqlite::Error) -> StoreError {
    if is_constraint_violation(err, &["workdirs.path"]) {
        return StoreError(
            "The destination project already has a worktree at that path.".to_string(),
        );
    }
    StoreError(err.to_string())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::store::models::{Branch, Image, Note, Project, ProjectNote, Session, Workdir};

    struct Fixture {
        store: Store,
        source: Project,
        target: Project,
        repo: ProjectRepo,
        branch: Branch,
    }

    /// A branch on its own `project_repos` row in `source`, plus an empty
    /// `target` project to move it into.
    fn fixture() -> Fixture {
        fixture_in(Store::in_memory().unwrap())
    }

    /// [`fixture`] over a caller-supplied store, so the change-feed test can
    /// build the same shape on a store with a sender attached.
    fn fixture_in(store: Store) -> Fixture {
        let source = Project::named("source").with_primary_repo("acme/widgets");
        let target = Project::named("target");
        store.create_project(&source).unwrap();
        store.create_project(&target).unwrap();

        let repo = ProjectRepo::new(&source.id, "acme/widgets", None).primary();
        store.create_project_repo(&repo, "feature").unwrap();

        let branch = Branch::new(&source.id, "feature", "origin/main").with_project_repo(&repo.id);
        store.create_branch(&branch).unwrap();

        Fixture {
            store,
            source,
            target,
            repo,
            branch,
        }
    }

    fn reparent(f: &Fixture, workdir: Option<WorkdirMove>) -> BranchMove {
        BranchMove {
            branch_id: f.branch.id.clone(),
            source_project_id: f.source.id.clone(),
            target_project_id: f.target.id.clone(),
            repo: RepoPlacement::Reparent {
                repo_id: f.repo.id.clone(),
            },
            workdir,
        }
    }

    /// A move rewrites two projects' branch lists, so the feed names both. A
    /// consumer that scopes its invalidation to the named project has no other
    /// way to hear that the branch left the source — the branch row itself now
    /// points at the target, so an enrichment lookup could never resolve it.
    ///
    /// Detaching a child note adds nothing: the note joins this branch's
    /// timeline, which the `Branch` changes already cover.
    #[test]
    fn change_feed_publishes_one_branch_change_per_touched_project() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(64);
        let f = fixture_in(Store::in_memory().unwrap().with_change_sender(tx));
        let parent = ProjectNote::new(&f.source.id, "Plan", "body");
        f.store.create_project_note(&parent).unwrap();
        let child = Note::new(&f.branch.id, "Step 1", "body").with_parent_project_note(&parent.id);
        f.store.create_note(&child).unwrap();
        while rx.try_recv().is_ok() {}

        f.store.move_branch_to_project(&reparent(&f, None)).unwrap();

        let branch_change = |project_id: &str| StoreChange::Branch {
            branch_id: f.branch.id.clone(),
            project_id: Some(project_id.to_string()),
        };
        assert_eq!(rx.try_recv().unwrap(), branch_change(&f.target.id));
        assert_eq!(rx.try_recv().unwrap(), branch_change(&f.source.id));
        // The two `Project` changes cover the repo re-election on either side.
        assert_eq!(
            rx.try_recv().unwrap(),
            StoreChange::Project {
                project_id: Some(f.source.id.clone()),
            }
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            StoreChange::Project {
                project_id: Some(f.target.id.clone()),
            }
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn carries_the_branch_its_repo_row_and_its_images() {
        let f = fixture();
        let image = Image::new(
            Some(&f.branch.id),
            &f.source.id,
            "shot.png",
            "image/png",
            12,
            false,
        );
        f.store.create_image(&image).unwrap();
        // A project-note image has no branch and must not follow.
        let project_image = Image::new(None, &f.source.id, "note.png", "image/png", 12, false);
        f.store.create_image(&project_image).unwrap();

        f.store.move_branch_to_project(&reparent(&f, None)).unwrap();

        let moved = f.store.get_branch(&f.branch.id).unwrap().unwrap();
        assert_eq!(moved.project_id, f.target.id);
        assert_eq!(moved.project_repo_id.as_deref(), Some(f.repo.id.as_str()));
        assert_eq!(
            f.store
                .get_project_repo(&f.repo.id)
                .unwrap()
                .unwrap()
                .project_id,
            f.target.id
        );
        assert_eq!(
            f.store.get_image(&image.id).unwrap().unwrap().project_id,
            f.target.id
        );
        assert_eq!(
            f.store
                .get_image(&project_image.id)
                .unwrap()
                .unwrap()
                .project_id,
            f.source.id
        );
    }

    /// The point of moving via `UPDATE` rather than delete-and-reinsert: the
    /// `AFTER DELETE` triggers would have taken the session transcript with it.
    #[test]
    fn keeps_the_branch_artifacts_and_their_sessions() {
        let f = fixture();
        let session =
            Session::new_running("do the thing", Path::new("/tmp/wt")).with_branch(&f.branch.id);
        f.store.create_session(&session).unwrap();
        let note = Note::new(&f.branch.id, "Findings", "body").with_session(&session.id);
        f.store.create_note(&note).unwrap();

        f.store.move_branch_to_project(&reparent(&f, None)).unwrap();

        assert_eq!(
            f.store.list_notes_for_branch(&f.branch.id).unwrap().len(),
            1
        );
        assert!(f.store.get_session(&session.id).unwrap().is_some());
        // The session resolves to the destination through its branch.
        assert_eq!(
            f.store
                .get_project_id_for_session(&session.id)
                .unwrap()
                .as_deref(),
            Some(f.target.id.as_str())
        );
    }

    /// The parent project note stays in the source project, so a child note
    /// on the moved branch is detached from it: the note shows on its
    /// branch's timeline in the destination, and deleting the parent no
    /// longer reaches into another project. A child of the same parent on a
    /// branch that stays keeps its link.
    #[test]
    fn detaches_the_branchs_child_notes_from_their_project_note() {
        let f = fixture();
        let parent = ProjectNote::new(&f.source.id, "Plan", "body");
        f.store.create_project_note(&parent).unwrap();
        let child = Note::new(&f.branch.id, "Step 1", "body").with_parent_project_note(&parent.id);
        f.store.create_note(&child).unwrap();
        let other_repo = ProjectRepo::new(&f.source.id, "acme/other", None);
        f.store.create_project_repo(&other_repo, "main").unwrap();
        let staying =
            Branch::new(&f.source.id, "main", "origin/main").with_project_repo(&other_repo.id);
        f.store.create_branch(&staying).unwrap();
        let sibling = Note::new(&staying.id, "Step 2", "body").with_parent_project_note(&parent.id);
        f.store.create_note(&sibling).unwrap();

        f.store.move_branch_to_project(&reparent(&f, None)).unwrap();

        let ids = |notes: Vec<Note>| notes.into_iter().map(|n| n.id).collect::<Vec<_>>();
        assert!(f
            .store
            .get_note(&child.id)
            .unwrap()
            .unwrap()
            .parent_project_note_id
            .is_none());
        assert_eq!(
            ids(f.store.list_notes_for_branch(&f.branch.id).unwrap()),
            vec![child.id.clone()]
        );
        assert_eq!(
            ids(f.store.list_child_notes(&parent.id).unwrap()),
            vec![sibling.id.clone()]
        );

        // Deleting the parent now takes only the child that stayed behind.
        f.store.delete_project_note(&parent.id).unwrap();
        assert!(f.store.get_note(&child.id).unwrap().is_some());
        assert!(f.store.get_note(&sibling.id).unwrap().is_none());
    }

    #[test]
    fn rewrites_the_workdir_and_the_session_working_dirs_under_it() {
        let f = fixture();
        let workdir = Workdir::new(&f.source.id, "/wt/source/acme-widgets--feature")
            .with_branch(&f.branch.id);
        f.store.create_workdir(&workdir).unwrap();

        let at_root = Session::new_running("root", Path::new("/wt/source/acme-widgets--feature"));
        let at_subpath = Session::new_running(
            "sub",
            Path::new("/wt/source/acme-widgets--feature/apps/web"),
        );
        // A sibling path that merely shares the prefix's characters must not move.
        let elsewhere =
            Session::new_running("other", Path::new("/wt/source/acme-widgets--feature-two"));
        for session in [&at_root, &at_subpath, &elsewhere] {
            f.store.create_session(session).unwrap();
        }

        f.store
            .move_branch_to_project(&reparent(
                &f,
                Some(WorkdirMove {
                    workdir_id: workdir.id.clone(),
                    old_path: workdir.path.clone(),
                    new_path: "/wt/target/acme-widgets--feature".to_string(),
                }),
            ))
            .unwrap();

        let moved = f.store.get_workdir(&workdir.id).unwrap().unwrap();
        assert_eq!(moved.project_id, f.target.id);
        assert_eq!(moved.path, "/wt/target/acme-widgets--feature");

        let working_dir = |id: &str| f.store.get_session(id).unwrap().unwrap().working_dir;
        assert_eq!(working_dir(&at_root.id), "/wt/target/acme-widgets--feature");
        assert_eq!(
            working_dir(&at_subpath.id),
            "/wt/target/acme-widgets--feature/apps/web"
        );
        assert_eq!(
            working_dir(&elsewhere.id),
            "/wt/source/acme-widgets--feature-two"
        );
    }

    /// Windows records a `\` after the worktree root but can still hold `/`
    /// in paths that arrived as strings; Unix must treat `\` as a filename
    /// character, not a separator.
    #[test]
    fn session_prefixes_match_the_platforms_separators() {
        assert_eq!(
            session_dir_prefixes(r"C:\wt\x", true),
            (r"C:\wt\x/".to_string(), r"C:\wt\x\".to_string())
        );
        assert_eq!(
            session_dir_prefixes("/wt/x", false),
            ("/wt/x/".to_string(), "/wt/x/".to_string())
        );
    }

    /// A sibling directory whose name happens to continue the worktree's with
    /// a backslash is not under the worktree on Unix and must stay put.
    #[cfg(not(windows))]
    #[test]
    fn leaves_a_backslash_named_sibling_alone_on_unix() {
        let f = fixture();
        let workdir = Workdir::new(&f.source.id, "/wt/source/acme-widgets--feature")
            .with_branch(&f.branch.id);
        f.store.create_workdir(&workdir).unwrap();
        let sibling =
            Session::new_running("other", Path::new(r"/wt/source/acme-widgets--feature\evil"));
        f.store.create_session(&sibling).unwrap();

        f.store
            .move_branch_to_project(&reparent(
                &f,
                Some(WorkdirMove {
                    workdir_id: workdir.id.clone(),
                    old_path: workdir.path.clone(),
                    new_path: "/wt/target/acme-widgets--feature".to_string(),
                }),
            ))
            .unwrap();

        assert_eq!(
            f.store
                .get_session(&sibling.id)
                .unwrap()
                .unwrap()
                .working_dir,
            r"/wt/source/acme-widgets--feature\evil"
        );
    }

    /// On Windows the session paths under the worktree continue with `\`, and
    /// have to follow the move just as `/`-separated ones do.
    #[cfg(windows)]
    #[test]
    fn rewrites_backslash_separated_session_paths_on_windows() {
        let f = fixture();
        let workdir = Workdir::new(&f.source.id, r"C:\wt\source\acme-widgets--feature")
            .with_branch(&f.branch.id);
        f.store.create_workdir(&workdir).unwrap();
        let at_subpath = Session::new_running(
            "sub",
            Path::new(r"C:\wt\source\acme-widgets--feature\apps\web"),
        );
        f.store.create_session(&at_subpath).unwrap();

        f.store
            .move_branch_to_project(&reparent(
                &f,
                Some(WorkdirMove {
                    workdir_id: workdir.id.clone(),
                    old_path: workdir.path.clone(),
                    new_path: r"C:\wt\target\acme-widgets--feature".to_string(),
                }),
            ))
            .unwrap();

        assert_eq!(
            f.store
                .get_session(&at_subpath.id)
                .unwrap()
                .unwrap()
                .working_dir,
            r"C:\wt\target\acme-widgets--feature\apps\web"
        );
    }

    #[test]
    fn clones_a_repo_row_that_sibling_branches_still_need() {
        let f = fixture();
        let sibling =
            Branch::new(&f.source.id, "other", "origin/main").with_project_repo(&f.repo.id);
        f.store.create_branch(&sibling).unwrap();

        let clone = ProjectRepo::new(&f.target.id, "acme/widgets", None);
        f.store
            .move_branch_to_project(&BranchMove {
                repo: RepoPlacement::Clone(clone.clone()),
                ..reparent(&f, None)
            })
            .unwrap();

        // The source row stays behind for the sibling.
        let source_repo = f.store.get_project_repo(&f.repo.id).unwrap().unwrap();
        assert_eq!(source_repo.project_id, f.source.id);
        assert_eq!(
            f.store
                .get_branch(&sibling.id)
                .unwrap()
                .unwrap()
                .project_repo_id,
            Some(f.repo.id.clone())
        );
        // …and the moved branch points at the clone in the destination.
        let moved = f.store.get_branch(&f.branch.id).unwrap().unwrap();
        assert_eq!(moved.project_repo_id.as_deref(), Some(clone.id.as_str()));
        assert_eq!(
            f.store
                .get_project_repo(&clone.id)
                .unwrap()
                .unwrap()
                .project_id,
            f.target.id
        );
    }

    /// The whole of the source and target projects' repo rows and branch
    /// rows, for asserting that a refused move wrote nothing.
    fn rows(f: &Fixture) -> String {
        let mut out = Vec::new();
        for project in [&f.source, &f.target] {
            for repo in f.store.list_project_repos(&project.id).unwrap() {
                out.push(format!(
                    "repo {} in {} primary={}",
                    repo.id, repo.project_id, repo.is_primary
                ));
            }
            for branch in f.store.list_branches_for_project(&project.id).unwrap() {
                out.push(format!(
                    "branch {} in {} on {:?}",
                    branch.branch_name, branch.project_id, branch.project_repo_id
                ));
            }
            let project = f.store.get_project(&project.id).unwrap().unwrap();
            out.push(format!(
                "project {} primary {:?}",
                project.name, project.github_repo
            ));
        }
        out.sort();
        out.join("\n")
    }

    /// A move planned while its branch was alone on the repo row carries the
    /// row across. A sibling written on the row before the move commits (an
    /// add, while the worktree was being relocated) would be left in the
    /// source project on the target's repo row. The move is refused instead
    /// and writes nothing.
    #[test]
    fn a_row_is_not_carried_from_under_a_branch_added_since_the_plan() {
        let f = fixture();
        let workdir = Workdir::new(&f.source.id, "/wt/source/feature").with_branch(&f.branch.id);
        f.store.create_workdir(&workdir).unwrap();
        // Planned with the branch alone on its row.
        let planned = reparent(
            &f,
            Some(WorkdirMove {
                workdir_id: workdir.id.clone(),
                old_path: workdir.path.clone(),
                new_path: "/wt/target/feature".to_string(),
            }),
        );
        let sibling = Branch::new(&f.source.id, "added-meanwhile", "origin/main")
            .with_project_repo(&f.repo.id);
        f.store.create_branch(&sibling).unwrap();
        let before = rows(&f);

        let err = f.store.move_branch_to_project(&planned).unwrap_err();

        assert_eq!(err.0, STALE_PLACEMENT);
        assert_eq!(rows(&f), before);
        // The repo is still the source's, with both branches on it.
        let repo = f.store.get_project_repo(&f.repo.id).unwrap().unwrap();
        assert_eq!(repo.project_id, f.source.id);
        for id in [&f.branch.id, &sibling.id] {
            let branch = f.store.get_branch(id).unwrap().unwrap();
            assert_eq!(branch.project_id, f.source.id);
            assert_eq!(branch.project_repo_id.as_deref(), Some(f.repo.id.as_str()));
        }
        assert_eq!(
            f.store
                .get_workdir_for_branch(&f.branch.id)
                .unwrap()
                .unwrap()
                .path,
            "/wt/source/feature"
        );

        // Planned again, with the sibling in view, the move is a clone and
        // goes through.
        let clone = ProjectRepo::new(&f.target.id, "acme/widgets", None);
        f.store
            .move_branch_to_project(&BranchMove {
                repo: RepoPlacement::Clone(clone.clone()),
                ..reparent(&f, None)
            })
            .unwrap();
        let moved = f.store.get_branch(&f.branch.id).unwrap().unwrap();
        assert_eq!(moved.project_repo_id.as_deref(), Some(clone.id.as_str()));
    }

    /// The other order. A move planned while a sibling shared the row clones
    /// the row. With the sibling deleted before the move commits, the clone
    /// would leave the source row with no branch: still attached, so the
    /// repository could not be added to the source project again. The move is
    /// refused instead and writes nothing.
    #[test]
    fn a_row_is_not_cloned_once_its_last_sibling_is_gone() {
        let f = fixture();
        let sibling =
            Branch::new(&f.source.id, "other", "origin/main").with_project_repo(&f.repo.id);
        f.store.create_branch(&sibling).unwrap();
        // Planned with the sibling on the row.
        let clone = ProjectRepo::new(&f.target.id, "acme/widgets", None);
        let planned = BranchMove {
            repo: RepoPlacement::Clone(clone.clone()),
            ..reparent(&f, None)
        };
        // The sibling's delete keeps the row: the moved branch is still on it.
        assert!(!f.store.delete_branch_and_unused_repo(&sibling.id).unwrap());
        let before = rows(&f);

        let err = f.store.move_branch_to_project(&planned).unwrap_err();

        assert_eq!(err.0, STALE_PLACEMENT);
        assert_eq!(rows(&f), before);
        assert!(f.store.get_project_repo(&clone.id).unwrap().is_none());
        assert!(f.store.list_project_repos(&f.target.id).unwrap().is_empty());

        // Planned again, the branch is alone on its row and takes it along,
        // so the source project is left with no row for the repository.
        f.store.move_branch_to_project(&reparent(&f, None)).unwrap();
        assert!(f.store.list_project_repos(&f.source.id).unwrap().is_empty());
        assert_eq!(
            f.store
                .get_project_repo(&f.repo.id)
                .unwrap()
                .unwrap()
                .project_id,
            f.target.id
        );
    }

    /// What a move's plan asks: whether a row holds a branch besides the one
    /// moved. The row is what counts, as in the guards above, so a branch of
    /// another project that points at it shares it.
    #[test]
    fn a_row_is_shared_with_any_other_branch_on_it_whatever_its_project() {
        let f = fixture();
        let shared = |branch: &Branch| {
            f.store
                .repo_row_has_another_branch(&f.repo.id, &branch.id)
                .unwrap()
        };
        assert!(!shared(&f.branch), "alone on its row");

        // A branch of the target project on the source's row.
        let stray = Branch::new(&f.target.id, "stray", "origin/main").with_project_repo(&f.repo.id);
        f.store.create_branch(&stray).unwrap();
        assert!(shared(&f.branch));
        assert!(shared(&stray));

        // A branch on another row, or on none, is not on this one.
        let other_row = ProjectRepo::new(&f.source.id, "acme/gadgets", None);
        f.store
            .create_project_repo(&other_row, "elsewhere")
            .unwrap();
        f.store.delete_branch(&stray.id).unwrap();
        let elsewhere =
            Branch::new(&f.source.id, "elsewhere", "origin/main").with_project_repo(&other_row.id);
        f.store.create_branch(&elsewhere).unwrap();
        f.store
            .create_branch(&Branch::new(&f.source.id, "legacy", "origin/main"))
            .unwrap();
        assert!(!shared(&f.branch));
    }

    /// A branch with no repo row has no row to leave empty, so the clone
    /// made for it is not held to a sibling.
    #[test]
    fn a_branch_with_no_repo_row_is_cloned_a_row_without_a_sibling() {
        let f = fixture();
        let legacy = Branch::new(&f.source.id, "legacy", "origin/main");
        f.store.create_branch(&legacy).unwrap();
        let clone = ProjectRepo::new(&f.target.id, "acme/gadgets", None);

        f.store
            .move_branch_to_project(&BranchMove {
                branch_id: legacy.id.clone(),
                repo: RepoPlacement::Clone(clone.clone()),
                ..reparent(&f, None)
            })
            .unwrap();

        let moved = f.store.get_branch(&legacy.id).unwrap().unwrap();
        assert_eq!(moved.project_id, f.target.id);
        assert_eq!(moved.project_repo_id.as_deref(), Some(clone.id.as_str()));
    }

    /// A cloned row's own `branch_name` column is the moved branch's name.
    /// The source row was attached with another branch, and its name stays
    /// with the source.
    #[test]
    fn a_cloned_repo_row_is_named_after_the_moved_branch() {
        let f = fixture();
        let sibling =
            Branch::new(&f.source.id, "other", "origin/main").with_project_repo(&f.repo.id);
        f.store.create_branch(&sibling).unwrap();

        let clone = ProjectRepo::new(&f.target.id, "acme/widgets", None);
        f.store
            .move_branch_to_project(&BranchMove {
                branch_id: sibling.id.clone(),
                repo: RepoPlacement::Clone(clone.clone()),
                ..reparent(&f, None)
            })
            .unwrap();

        assert_eq!(
            f.store.project_repo_first_branch_name(&clone.id).as_deref(),
            Some("other")
        );
        assert_eq!(
            f.store
                .project_repo_first_branch_name(&f.repo.id)
                .as_deref(),
            Some("feature")
        );
    }

    /// A clone for a branch that is not there has no name to take, and the
    /// move writes nothing.
    #[test]
    fn a_clone_for_a_missing_branch_is_refused_and_writes_nothing() {
        let f = fixture();
        let clone = ProjectRepo::new(&f.target.id, "acme/widgets", None);

        let err = f
            .store
            .move_branch_to_project(&BranchMove {
                branch_id: "no-such-branch".to_string(),
                repo: RepoPlacement::Clone(clone.clone()),
                ..reparent(&f, None)
            })
            .unwrap_err();

        assert_eq!(err.0, "Branch not found: no-such-branch");
        assert!(f.store.get_project_repo(&clone.id).unwrap().is_none());
        assert!(f.store.list_project_repos(&f.target.id).unwrap().is_empty());
    }

    #[test]
    fn promotes_the_arriving_repo_when_the_destination_had_none() {
        let f = fixture();

        f.store.move_branch_to_project(&reparent(&f, None)).unwrap();

        let target_primary = f
            .store
            .get_primary_project_repo(&f.target.id)
            .unwrap()
            .unwrap();
        assert_eq!(target_primary.id, f.repo.id);
        assert_eq!(
            f.store
                .get_project(&f.target.id)
                .unwrap()
                .unwrap()
                .github_repo
                .as_deref(),
            Some("acme/widgets")
        );
        // The source lost its only repo, so it denormalizes to NULL.
        let source = f.store.get_project(&f.source.id).unwrap().unwrap();
        assert!(source.github_repo.is_none());
        assert!(f
            .store
            .get_primary_project_repo(&f.source.id)
            .unwrap()
            .is_none());
    }

    #[test]
    fn leaves_the_destinations_own_primary_in_place() {
        let f = fixture();
        let existing = ProjectRepo::new(&f.target.id, "acme/other", None).primary();
        f.store.create_project_repo(&existing, "main").unwrap();

        f.store.move_branch_to_project(&reparent(&f, None)).unwrap();

        assert_eq!(
            f.store
                .get_primary_project_repo(&f.target.id)
                .unwrap()
                .unwrap()
                .id,
            existing.id
        );
        assert!(
            !f.store
                .get_project_repo(&f.repo.id)
                .unwrap()
                .unwrap()
                .is_primary
        );
    }

    #[test]
    fn re_elects_the_sources_next_repo_when_the_primary_leaves() {
        let f = fixture();
        let remaining = ProjectRepo::new(&f.source.id, "acme/other", None);
        f.store.create_project_repo(&remaining, "main").unwrap();

        f.store.move_branch_to_project(&reparent(&f, None)).unwrap();

        assert_eq!(
            f.store
                .get_primary_project_repo(&f.source.id)
                .unwrap()
                .unwrap()
                .id,
            remaining.id
        );
        assert_eq!(
            f.store
                .get_project(&f.source.id)
                .unwrap()
                .unwrap()
                .github_repo
                .as_deref(),
            Some("acme/other")
        );
    }

    /// The unique indexes are the backstop inside the transaction, and a
    /// violation has to leave the branch where it was, child notes still
    /// attached.
    #[test]
    fn rolls_back_when_the_destination_already_has_the_repo() {
        let f = fixture();
        let conflict = ProjectRepo::new(&f.target.id, "acme/widgets", None);
        f.store.create_project_repo(&conflict, "main").unwrap();
        let parent = ProjectNote::new(&f.source.id, "Plan", "body");
        f.store.create_project_note(&parent).unwrap();
        let child = Note::new(&f.branch.id, "Step 1", "body").with_parent_project_note(&parent.id);
        f.store.create_note(&child).unwrap();

        let err = f
            .store
            .move_branch_to_project(&reparent(&f, None))
            .unwrap_err();

        assert!(
            err.to_string().contains("already has this repository"),
            "unexpected error: {err}"
        );
        assert_eq!(
            f.store
                .get_branch(&f.branch.id)
                .unwrap()
                .unwrap()
                .project_id,
            f.source.id
        );
        assert_eq!(
            f.store
                .get_project_repo(&f.repo.id)
                .unwrap()
                .unwrap()
                .project_id,
            f.source.id
        );
        assert_eq!(
            f.store
                .get_note(&child.id)
                .unwrap()
                .unwrap()
                .parent_project_note_id
                .as_deref(),
            Some(parent.id.as_str())
        );
    }

    /// Only a constraint violation may be rewritten into the friendly message:
    /// the index name is matched in the error's text, so an unrelated failure
    /// that happens to mention it has to keep its own words.
    #[test]
    fn explains_only_constraint_violations() {
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked writing idx_project_repos_unique".to_string()),
        );
        let violation = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE),
            Some("UNIQUE constraint failed: index 'idx_project_repos_unique'".to_string()),
        );

        assert!(duplicate_repo_error(&busy).to_string().contains("locked"));
        assert!(duplicate_repo_error(&violation)
            .to_string()
            .contains("already has this repository"));
    }

    /// The move rewrites `sessions.working_dir` in bulk, which a frame of the
    /// session stream carries: exactly the rewritten sessions are marked on
    /// the session feed.
    #[test]
    fn marks_the_sessions_whose_working_dir_it_rewrites() {
        let feed = std::sync::Arc::new(crate::store::SessionFeed::default());
        feed.set_active(true);
        let f = fixture_in(Store::in_memory().unwrap().with_session_feed(feed.clone()));
        let workdir = Workdir::new(&f.source.id, "/wt/source/acme-widgets--feature")
            .with_branch(&f.branch.id);
        f.store.create_workdir(&workdir).unwrap();
        let at_root = Session::new_running("root", Path::new("/wt/source/acme-widgets--feature"));
        let at_subpath = Session::new_running(
            "sub",
            Path::new("/wt/source/acme-widgets--feature/apps/web"),
        );
        let elsewhere = Session::new_running("other", Path::new("/wt/elsewhere"));
        for session in [&at_root, &at_subpath, &elsewhere] {
            f.store.create_session(session).unwrap();
        }
        feed.drain();

        f.store
            .move_branch_to_project(&reparent(
                &f,
                Some(WorkdirMove {
                    workdir_id: workdir.id.clone(),
                    old_path: workdir.path.clone(),
                    new_path: "/wt/target/acme-widgets--feature".to_string(),
                }),
            ))
            .unwrap();

        let marks = feed.drain();
        let mut marked: Vec<&str> = marks.keys().map(String::as_str).collect();
        marked.sort_unstable();
        let mut expected = vec![at_root.id.as_str(), at_subpath.id.as_str()];
        expected.sort_unstable();
        assert_eq!(marked, expected);
        assert!(marks.values().all(|dirty| dirty.session));
    }
}
