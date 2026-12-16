use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{
    cleanup_lane, cleanup_project_branches_best_effort, delete_branch_with,
    remove_project_repo_with, TeardownServices, MAX_PARALLEL_CLONE_CLEANUPS,
};
use crate::actions::{ActionExecutor, ActionRegistry};
use crate::session_runner::SessionRegistry;
use crate::store::{Branch, BranchType, Project, ProjectRepo, Store, StoreChange};

fn remote_branch(project_id: &str, id: &str, branch_name: &str, workspace_name: &str) -> Branch {
    let mut branch = Branch::new_remote(project_id, branch_name, "main", workspace_name);
    branch.id = id.to_string();
    branch
}

fn local_branch(project_id: &str, id: &str) -> Branch {
    let mut branch = Branch::new(project_id, id, "main");
    branch.id = id.to_string();
    branch
}

/// Counts calls per branch id, for closures that may run on several threads.
#[derive(Default)]
struct CallLog {
    calls: Mutex<Vec<String>>,
}

impl CallLog {
    fn record(&self, branch: &Branch) -> usize {
        let mut calls = self.calls.lock().unwrap();
        calls.push(branch.id.clone());
        calls.iter().filter(|id| **id == branch.id).count()
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn count(&self, id: &str) -> usize {
        self.calls().iter().filter(|call| *call == id).count()
    }
}

#[test]
fn delete_project_cleanup_retries_branch_row_deletes_and_re_sweeps_remote_workspaces() {
    let branches = vec![
        remote_branch("project-1", "a", "feature-a", "ws-shared"),
        remote_branch("project-1", "b", "feature-b", "ws-shared"),
    ];

    let cleanups = CallLog::default();
    let deletes = CallLog::default();

    cleanup_project_branches_best_effort(
        &branches,
        |_| None,
        |branch| {
            cleanups.record(branch);
        },
        |branch| {
            if deletes.record(branch) == 1 && branch.id == "a" {
                Err("simulated transient delete failure".to_string())
            } else {
                Ok(())
            }
        },
    );

    assert_eq!(deletes.count("a"), 2);
    assert_eq!(deletes.count("b"), 1);
    assert_eq!(cleanups.calls(), ["a", "b", "a", "b"]);
}

#[test]
fn delete_project_cleanup_final_sweep_only_reprocesses_remote_branches() {
    let branches = vec![
        remote_branch("project-1", "remote", "feature-remote", "ws-shared"),
        local_branch("project-1", "local"),
    ];

    let cleanups = CallLog::default();
    let deletes = CallLog::default();

    cleanup_project_branches_best_effort(
        &branches,
        |branch| (branch.branch_type == BranchType::Local).then(|| "owner/repo".to_string()),
        |branch| {
            cleanups.record(branch);
        },
        |branch| {
            if deletes.record(branch) == 1 && branch.id == "remote" {
                Err("simulated transient delete failure".to_string())
            } else {
                Ok(())
            }
        },
    );

    assert_eq!(deletes.count("remote"), 2);
    assert_eq!(deletes.count("local"), 1);
    // The two lanes run in parallel, so only the sweep's place is fixed.
    let mut calls = cleanups.calls();
    assert_eq!(calls.pop().as_deref(), Some("remote"));
    calls.sort();
    assert_eq!(calls, ["local", "remote"]);
}

/// Six clones of two branches each: four clones are torn down at once, and
/// a clone's branches never overlap and keep their list order.
#[test]
fn delete_project_cleanup_runs_clones_in_parallel_up_to_the_cap_and_each_clone_in_order() {
    const CLONES: usize = 6;
    let clone_of = |id: &str| id.split('-').next().unwrap().to_string();
    let branches: Vec<Branch> = (1..=2)
        .flat_map(|n| (0..CLONES).map(move |clone| format!("clone{clone}-{n}")))
        .map(|id| local_branch("project-1", &id))
        .collect();

    let running: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let peak = AtomicUsize::new(0);
    let clone_overlapped = AtomicBool::new(false);
    let cleanups = CallLog::default();
    let deletes = CallLog::default();

    cleanup_project_branches_best_effort(
        &branches,
        |branch| Some(clone_of(&branch.id)),
        |branch| {
            {
                let mut running = running.lock().unwrap();
                if running
                    .iter()
                    .any(|id| clone_of(id) == clone_of(&branch.id))
                {
                    clone_overlapped.store(true, Ordering::SeqCst);
                }
                running.push(branch.id.clone());
                peak.fetch_max(running.len(), Ordering::SeqCst);
            }
            cleanups.record(branch);
            // Hold the branch until the pool has filled, so the peak is
            // observed rather than raced.
            let deadline = Instant::now() + Duration::from_secs(5);
            while peak.load(Ordering::SeqCst) < MAX_PARALLEL_CLONE_CLEANUPS
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            running.lock().unwrap().retain(|id| *id != branch.id);
        },
        |branch| {
            deletes.record(branch);
            Ok(())
        },
    );

    assert_eq!(peak.load(Ordering::SeqCst), MAX_PARALLEL_CLONE_CLEANUPS);
    assert!(!clone_overlapped.load(Ordering::SeqCst));
    for branch in &branches {
        assert_eq!(cleanups.count(&branch.id), 1, "{} cleaned once", branch.id);
        assert_eq!(deletes.count(&branch.id), 1, "{} deleted once", branch.id);
    }
    let calls = cleanups.calls();
    let position = |id: String| calls.iter().position(|call| *call == id).unwrap();
    for clone in 0..CLONES {
        assert!(position(format!("clone{clone}-1")) < position(format!("clone{clone}-2")));
    }
}

/// Local branches share a lane exactly when they share a clone: subpath repos
/// of one GitHub repo do, whatever the slug's case. Remote branches all take
/// the `None` lane.
#[test]
fn cleanup_lanes_follow_the_clone_directory() {
    let store = Arc::new(Store::in_memory().unwrap());
    let project = Project::new("block/builderbot");
    store.create_project(&project).unwrap();
    let repo = |github_repo: &str, subpath: &str| {
        let repo = ProjectRepo::new(&project.id, github_repo, Some(subpath.to_string()));
        store.create_project_repo(&repo, "feature").unwrap();
        repo
    };
    let staged = repo("block/builderbot", "apps/staged");
    let differ = repo("Block/BuilderBot", "apps/differ");
    let goose = repo("block/goose", "ui");
    let local = |repo: &ProjectRepo| {
        Branch::new(&project.id, "feature", "main").with_project_repo(&repo.id)
    };

    let lane = |branch: &Branch| cleanup_lane(&store, branch);
    let builderbot = Some("block/builderbot".to_string());
    assert_eq!(lane(&local(&staged)), builderbot);
    assert_eq!(lane(&local(&differ)), builderbot);
    // No project repo: the project's primary repo.
    assert_eq!(
        lane(&Branch::new(&project.id, "feature", "main")),
        builderbot
    );
    assert_eq!(lane(&local(&goose)), Some("block/goose".to_string()));
    assert_eq!(
        lane(&remote_branch(&project.id, "r", "feature", "ws-1").with_project_repo(&goose.id)),
        None
    );
}

/// A panicking lane costs only its own branches. Even when the first lane
/// every thread claims panics, the lanes after them still run. A panic in
/// the row-delete retry or the remote sweep costs only that step: the sweep
/// still reaches the remote branches the panicked lane never got to, and the
/// first panic, not a later one, resurfaces once everything has run.
#[test]
fn delete_project_cleanup_runs_every_lane_retry_and_sweep_when_steps_panic() {
    let panicking: Vec<String> = (0..MAX_PARALLEL_CLONE_CLEANUPS)
        .map(|n| format!("panics{n}"))
        .collect();
    let mut branches: Vec<Branch> = panicking
        .iter()
        .map(|id| local_branch("project-1", id))
        .collect();
    branches.push(local_branch("project-1", "survivor-1"));
    branches.push(local_branch("project-1", "survivor-2"));
    // The remote lane: a failed row delete that brings on the retry and the
    // sweep, then a branch whose cleanup panics on every call, abandoning the
    // one after it to the sweep.
    for id in ["remote", "remote-panics", "remote-after"] {
        branches.push(remote_branch("project-1", id, id, "ws-shared"));
    }

    let cleanups = CallLog::default();
    let deletes = CallLog::default();
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        cleanup_project_branches_best_effort(
            &branches,
            // One lane per local branch, so each panic is its own lane.
            |branch| (branch.branch_type == BranchType::Local).then(|| branch.id.clone()),
            |branch| {
                let call = cleanups.record(branch);
                if branch.id.starts_with("panics") {
                    panic!("simulated cleanup panic");
                }
                if branch.id == "remote-panics" {
                    // The same panic both times, told apart only so a later
                    // payload replacing the first one shows.
                    if call == 1 {
                        panic!("simulated cleanup panic");
                    }
                    panic!("simulated recurring sweep panic");
                }
            },
            |branch| {
                let call = deletes.record(branch);
                match (branch.id.as_str(), call) {
                    ("remote" | "survivor-2", 1) => {
                        Err("simulated transient delete failure".to_string())
                    }
                    ("survivor-2", _) => panic!("simulated retry panic"),
                    _ => Ok(()),
                }
            },
        );
    }));

    let payload = result.expect_err("the lane panic resurfaces");
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"simulated cleanup panic"),
        "the first lane panic's own payload, not scope's generic one or a later panic's"
    );
    for id in &panicking {
        assert_eq!(cleanups.count(id), 1, "{id} cleaned once");
        assert_eq!(deletes.count(id), 0, "{id} panicked before its delete");
    }
    for (id, cleaned, deleted, why) in [
        ("survivor-1", 1, 1, "no panic"),
        ("survivor-2", 1, 2, "its retry delete panicked"),
        ("remote", 2, 2, "retried, then swept"),
        ("remote-panics", 2, 0, "panicked in its lane and the sweep"),
        ("remote-after", 1, 0, "swept only"),
    ] {
        assert_eq!(cleanups.count(id), cleaned, "{id} cleanups: {why}");
        assert_eq!(deletes.count(id), deleted, "{id} deletes: {why}");
    }
}

// ---------------------------------------------------------------------------
// Deleting a branch, and removing a repo, on repo rows with several branches
// ---------------------------------------------------------------------------

/// A project in an in-memory store, and what a teardown command is handed.
/// The removal of a branch's worktree is passed to the teardown by each
/// test, so none of them has a clone or a data directory on disk.
struct Teardown {
    app: tauri::App<tauri::test::MockRuntime>,
    store: Arc<Store>,
    project: Project,
    changes: tokio::sync::broadcast::Receiver<StoreChange>,
    /// The next repo's `created_at`, so the repos' ages are told apart.
    next_created_at: std::cell::Cell<i64>,
}

fn teardown() -> Teardown {
    let (tx, changes) = tokio::sync::broadcast::channel(64);
    let store = Arc::new(Store::in_memory().unwrap().with_change_sender(tx));
    let project = Project::named("Stack").with_primary_repo("acme/widgets");
    store.create_project(&project).unwrap();
    let app = tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app");
    Teardown {
        app,
        store,
        project,
        changes,
        next_created_at: std::cell::Cell::new(1_000),
    }
}

impl Teardown {
    fn services(&self) -> TeardownServices<tauri::test::MockRuntime> {
        TeardownServices {
            store: Arc::clone(&self.store),
            action_executor: Arc::new(ActionExecutor::new()),
            action_registry: Arc::new(ActionRegistry::new()),
            session_registry: Arc::new(SessionRegistry::new()),
            app_handle: self.app.handle().clone(),
        }
    }

    /// Attach a repo, each one newer than the last. The first is the
    /// project's primary.
    fn repo(&self, github_repo: &str, subpath: Option<&str>) -> ProjectRepo {
        let mut repo = ProjectRepo::new(&self.project.id, github_repo, subpath.map(str::to_string));
        repo.created_at = self.next_created_at.get();
        self.next_created_at.set(repo.created_at + 1);
        repo.is_primary = self
            .store
            .list_project_repos(&self.project.id)
            .unwrap()
            .is_empty();
        self.store.create_project_repo(&repo, "main").unwrap();
        repo
    }

    fn branch(&self, repo: &ProjectRepo, name: &str) -> Branch {
        let branch = Branch::new(&self.project.id, name, "main").with_project_repo(&repo.id);
        self.store.create_branch(&branch).unwrap();
        branch
    }

    /// `delete_branch`, recording the branches whose resources it removed.
    fn delete_branch(&self, branch: &Branch) -> (Result<(), String>, Vec<String>) {
        let cleaned = Arc::new(Mutex::new(Vec::new()));
        let result = tauri::async_runtime::block_on(delete_branch_with(
            self.services(),
            branch.id.clone(),
            {
                let cleaned = Arc::clone(&cleaned);
                move |_, branch| {
                    cleaned.lock().unwrap().push(branch.id.clone());
                    Ok(())
                }
            },
        ));
        let cleaned = cleaned.lock().unwrap().clone();
        (result, cleaned)
    }

    /// The project's repo rows as `(github_repo, subpath, is_primary)`,
    /// primary first, then oldest first.
    fn repos(&self) -> Vec<(String, Option<String>, bool)> {
        self.store
            .list_project_repos(&self.project.id)
            .unwrap()
            .into_iter()
            .map(|repo| (repo.github_repo, repo.subpath, repo.is_primary))
            .collect()
    }

    /// The names of the project's branches on `repo`, sorted.
    fn branches_on(&self, repo: &ProjectRepo) -> Vec<String> {
        let mut names: Vec<String> = self
            .store
            .list_branches_for_project(&self.project.id)
            .unwrap()
            .into_iter()
            .filter(|branch| branch.project_repo_id.as_deref() == Some(repo.id.as_str()))
            .map(|branch| branch.branch_name)
            .collect();
        names.sort();
        names
    }

    /// The project's denormalized primary repo: `(github_repo, subpath)`.
    fn project_primary(&self) -> (Option<String>, Option<String>) {
        let project = self.store.get_project(&self.project.id).unwrap().unwrap();
        (project.github_repo, project.subpath)
    }

    /// Whether a project change was published since the last call. The
    /// frontend refetches a project's repo list on one.
    fn project_changed(&mut self) -> bool {
        let mut changed = false;
        while let Ok(change) = self.changes.try_recv() {
            changed |= matches!(change, StoreChange::Project { .. });
        }
        changed
    }
}

fn row(github_repo: &str, subpath: Option<&str>, primary: bool) -> (String, Option<String>, bool) {
    (
        github_repo.to_string(),
        subpath.map(str::to_string),
        primary,
    )
}

/// Deleting one of two branches on a repo row takes that branch only. Its
/// sibling keeps its row, the row keeps its place as the primary, and no
/// project change is published, since no repo changed.
#[test]
fn deleting_a_branch_leaves_its_siblings_on_the_repo() {
    let mut f = teardown();
    let widgets = f.repo("acme/widgets", None);
    let first = f.branch(&widgets, "feature-a");
    let second = f.branch(&widgets, "feature-b");
    f.project_changed();

    let (result, cleaned) = f.delete_branch(&first);

    result.unwrap();
    assert_eq!(
        cleaned,
        [first.id.clone()],
        "only the deleted branch is torn down"
    );
    assert!(f.store.get_branch(&first.id).unwrap().is_none());
    let sibling = f.store.get_branch(&second.id).unwrap().unwrap();
    assert_eq!(
        sibling.project_repo_id.as_deref(),
        Some(widgets.id.as_str())
    );
    assert_eq!(f.branches_on(&widgets), ["feature-b"]);
    assert_eq!(f.repos(), [row("acme/widgets", None, true)]);
    assert_eq!(
        f.project_primary(),
        (Some("acme/widgets".to_string()), None)
    );
    assert!(!f.project_changed());
}

/// The last branch on a repo row takes the row with it. That row was the
/// primary, so the oldest repo left is elected and denormalized onto the
/// project, its own branches untouched, and the repository can be attached
/// again.
#[test]
fn deleting_the_last_branch_of_a_repo_removes_the_repo_and_elects_the_next_primary() {
    let mut f = teardown();
    let widgets = f.repo("acme/widgets", None);
    let gadgets = f.repo("acme/gadgets", Some("apps/web"));
    let gizmos = f.repo("acme/gizmos", None);
    let only = f.branch(&widgets, "feature");
    f.branch(&gadgets, "feature-a");
    f.branch(&gadgets, "feature-b");
    f.branch(&gizmos, "feature");
    f.project_changed();

    let (result, cleaned) = f.delete_branch(&only);

    result.unwrap();
    assert_eq!(cleaned, [only.id.clone()]);
    assert!(f.store.get_project_repo(&widgets.id).unwrap().is_none());
    assert_eq!(
        f.repos(),
        [
            row("acme/gadgets", Some("apps/web"), true),
            row("acme/gizmos", None, false),
        ]
    );
    assert_eq!(
        f.project_primary(),
        (
            Some("acme/gadgets".to_string()),
            Some("apps/web".to_string())
        )
    );
    assert_eq!(f.branches_on(&gadgets), ["feature-a", "feature-b"]);
    assert_eq!(f.branches_on(&gizmos), ["feature"]);
    assert!(f.project_changed(), "the repo list changed");

    // An empty row left behind would refuse this as already attached.
    f.repo("acme/widgets", None);
}

/// A repo that is not the primary goes with its last branch too, and only
/// then. The primary stays, and the project row is not rewritten.
#[test]
fn deleting_the_last_branch_of_a_secondary_repo_keeps_the_primary() {
    let f = teardown();
    let widgets = f.repo("acme/widgets", None);
    let gadgets = f.repo("acme/gadgets", None);
    f.branch(&widgets, "feature");
    let first = f.branch(&gadgets, "feature-a");
    let second = f.branch(&gadgets, "feature-b");
    let project_before = f.store.get_project(&f.project.id).unwrap().unwrap();
    let both = [
        row("acme/widgets", None, true),
        row("acme/gadgets", None, false),
    ];

    f.delete_branch(&first).0.unwrap();
    assert_eq!(f.repos(), both, "a branch is left on the repo");

    f.delete_branch(&second).0.unwrap();
    assert_eq!(f.repos(), [row("acme/widgets", None, true)]);
    assert_eq!(f.branches_on(&widgets), ["feature"]);
    let project_after = f.store.get_project(&f.project.id).unwrap().unwrap();
    assert_eq!(project_after.updated_at, project_before.updated_at);
    assert_eq!(
        f.project_primary(),
        (Some("acme/widgets".to_string()), None)
    );
}

/// The last branch of a project's only repo leaves the project with no
/// repo, and no primary repo recorded on it.
#[test]
fn deleting_the_last_branch_of_the_only_repo_leaves_the_project_without_a_primary() {
    let f = teardown();
    let widgets = f.repo("acme/widgets", None);
    let only = f.branch(&widgets, "feature");

    f.delete_branch(&only).0.unwrap();

    assert_eq!(f.repos(), []);
    assert_eq!(f.project_primary(), (None, None));
}

/// A branch with no repo row is deleted as before, and no repo is touched.
#[test]
fn deleting_a_branch_with_no_repo_row_removes_no_repo() {
    let f = teardown();
    let widgets = f.repo("acme/widgets", None);
    f.branch(&widgets, "feature");
    let unlinked = Branch::new(&f.project.id, "legacy", "main");
    f.store.create_branch(&unlinked).unwrap();

    f.delete_branch(&unlinked).0.unwrap();

    assert!(f.store.get_branch(&unlinked.id).unwrap().is_none());
    assert_eq!(f.repos(), [row("acme/widgets", None, true)]);
    assert_eq!(f.branches_on(&widgets), ["feature"]);
}

/// A branch whose worktree could not be removed is not deleted, and its
/// repo stays with it, so the delete can be tried again.
#[test]
fn a_branch_whose_cleanup_fails_keeps_its_row_and_its_repo() {
    let f = teardown();
    let widgets = f.repo("acme/widgets", None);
    let only = f.branch(&widgets, "feature");

    let result = tauri::async_runtime::block_on(delete_branch_with(
        f.services(),
        only.id.clone(),
        |_, _| Err("worktree is locked".to_string()),
    ));

    assert_eq!(result.unwrap_err(), "worktree is locked");
    assert!(f.store.get_branch(&only.id).unwrap().is_some());
    assert_eq!(f.repos(), [row("acme/widgets", None, true)]);
}

/// Removing a repo takes every branch on it, then the row, and elects the
/// next primary the same way the last branch's delete does.
#[test]
fn removing_a_repo_takes_every_branch_on_it_and_elects_the_next_primary() {
    let f = teardown();
    let widgets = f.repo("acme/widgets", None);
    let gadgets = f.repo("acme/gadgets", None);
    let first = f.branch(&widgets, "feature-a");
    let second = f.branch(&widgets, "feature-b");
    f.branch(&gadgets, "feature");
    let cleaned = Arc::new(Mutex::new(Vec::new()));

    tauri::async_runtime::block_on(remove_project_repo_with(
        f.services(),
        f.project.id.clone(),
        widgets.id.clone(),
        {
            let cleaned = Arc::clone(&cleaned);
            move |_, branch| {
                cleaned.lock().unwrap().push(branch.id.clone());
                Ok(())
            }
        },
    ))
    .unwrap();

    let mut cleaned = cleaned.lock().unwrap().clone();
    cleaned.sort();
    let mut expected = vec![first.id.clone(), second.id.clone()];
    expected.sort();
    assert_eq!(cleaned, expected);
    assert!(f.store.get_branch(&first.id).unwrap().is_none());
    assert!(f.store.get_branch(&second.id).unwrap().is_none());
    assert_eq!(f.repos(), [row("acme/gadgets", None, true)]);
    assert_eq!(
        f.project_primary(),
        (Some("acme/gadgets".to_string()), None)
    );
    assert_eq!(f.branches_on(&gadgets), ["feature"]);
}

/// Removing a repo whose second branch cannot be cleaned up: the first
/// branch's worktree is gone, so its row goes too, and it is not left in
/// the project as a branch with no checkout. The failed branch and the one
/// after it keep their rows and are not touched, the repo stays for them,
/// and removing the repo again finishes the job.
#[test]
fn a_failed_cleanup_while_removing_a_repo_leaves_each_branch_whole() {
    let f = teardown();
    let widgets = f.repo("acme/widgets", None);
    // Created a millisecond apart, so the removal's order is theirs.
    let branch_at = |name: &str, created_at: i64| {
        let mut branch = Branch::new(&f.project.id, name, "main").with_project_repo(&widgets.id);
        branch.created_at = created_at;
        f.store.create_branch(&branch).unwrap();
        branch
    };
    let first = branch_at("feature-a", 1);
    let locked = branch_at("feature-b", 2);
    let third = branch_at("feature-c", 3);
    let order: Vec<String> = f
        .store
        .list_branches_for_project(&f.project.id)
        .unwrap()
        .into_iter()
        .map(|branch| branch.id)
        .collect();
    assert_eq!(
        order,
        [first.id.clone(), locked.id.clone(), third.id.clone()]
    );
    // What each cleanup found in the store when it ran: the branches that
    // still had a row.
    let cleaned = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
    let remove = |fail: bool| {
        let cleaned = Arc::clone(&cleaned);
        let locked = locked.id.clone();
        let project_id = f.project.id.clone();
        tauri::async_runtime::block_on(remove_project_repo_with(
            f.services(),
            f.project.id.clone(),
            widgets.id.clone(),
            move |store, branch| {
                let mut rows: Vec<String> = store
                    .list_branches_for_project(&project_id)
                    .unwrap()
                    .into_iter()
                    .map(|branch| branch.branch_name)
                    .collect();
                rows.sort();
                cleaned.lock().unwrap().push((branch.id.clone(), rows));
                if fail && branch.id == locked {
                    Err("worktree is locked".to_string())
                } else {
                    Ok(())
                }
            },
        ))
    };

    assert_eq!(remove(true).unwrap_err(), "worktree is locked");

    // The cleaned-up branch has no row; the other two are whole.
    assert!(f.store.get_branch(&first.id).unwrap().is_none());
    assert!(f.store.get_branch(&locked.id).unwrap().is_some());
    assert!(f.store.get_branch(&third.id).unwrap().is_some());
    assert_eq!(f.branches_on(&widgets), ["feature-b", "feature-c"]);
    assert_eq!(f.repos(), [row("acme/widgets", None, true)]);
    // The branch after the failed one was not cleaned up, and the first
    // one's row was gone before the second one's cleanup began.
    assert_eq!(
        *cleaned.lock().unwrap(),
        [
            (
                first.id.clone(),
                vec![
                    "feature-a".to_string(),
                    "feature-b".to_string(),
                    "feature-c".to_string()
                ]
            ),
            (
                locked.id.clone(),
                vec!["feature-b".to_string(), "feature-c".to_string()]
            ),
        ]
    );

    // Again, with the worktree unlocked: only the two that are left.
    cleaned.lock().unwrap().clear();
    remove(false).unwrap();
    let again: Vec<String> = cleaned
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(again, [locked.id.clone(), third.id.clone()]);
    assert!(f.repos().is_empty());
    assert_eq!(f.project_primary(), (None, None));
}

/// A branch added to a repo while the repo is being removed was not torn
/// down with the others. It keeps its repo row, and the removal says so,
/// instead of the row going from under it.
#[test]
fn removing_a_repo_keeps_the_row_of_a_branch_added_meanwhile() {
    let f = teardown();
    let widgets = f.repo("acme/widgets", None);
    let listed = f.branch(&widgets, "feature-a");
    let late = Branch::new(&f.project.id, "feature-b", "main").with_project_repo(&widgets.id);

    let result = tauri::async_runtime::block_on(remove_project_repo_with(
        f.services(),
        f.project.id.clone(),
        widgets.id.clone(),
        {
            let late = late.clone();
            // The add lands while the listed branch's worktree is removed.
            move |store, _| store.create_branch(&late).map_err(|e| e.to_string())
        },
    ));

    let error = result.unwrap_err();
    assert!(error.contains("acme/widgets"), "{error}");
    assert!(f.store.get_branch(&listed.id).unwrap().is_none());
    let late = f.store.get_branch(&late.id).unwrap().unwrap();
    assert_eq!(late.project_repo_id.as_deref(), Some(widgets.id.as_str()));
    assert_eq!(f.repos(), [row("acme/widgets", None, true)]);
}
