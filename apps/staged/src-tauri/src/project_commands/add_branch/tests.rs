//! Tests for adding a branch to an attached repo, against an in-memory
//! store. GitHub and the background setup are stood in for.

use std::cell::RefCell;

use super::*;

/// What an add does outside the store: the base it resolves and the setup
/// it starts.
#[derive(Default)]
struct Outside {
    /// The repositories whose default branch was asked for.
    default_branch_asked: RefCell<Vec<String>>,
    /// The ids of the branches whose setup was started.
    setups: RefCell<Vec<String>>,
}

impl Outside {
    fn add(
        &self,
        store: &Store,
        project_id: &str,
        request: AddProjectBranchRequest,
    ) -> Result<store::Branch, String> {
        self.add_after(store, project_id, request, || {})
    }

    /// An add during whose wait on GitHub `during_the_wait` happens.
    fn add_after(
        &self,
        store: &Store,
        project_id: &str,
        request: AddProjectBranchRequest,
        during_the_wait: impl Fn(),
    ) -> Result<store::Branch, String> {
        add_project_branch_with(
            store,
            project_id,
            request,
            &|given, github_repo| {
                during_the_wait();
                self.resolve_base(given, github_repo)
            },
            |branch| {
                // The row is written by the time its setup starts.
                assert!(store.get_branch(&branch.id).unwrap().is_some());
                self.setups.borrow_mut().push(branch.id.clone());
            },
        )
    }

    /// `git::resolve_default_branch`, for a GitHub where every repository's
    /// default branch is `trunk`.
    fn resolve_base(&self, given: Option<String>, github_repo: &str) -> String {
        base_on_origin(given.unwrap_or_else(|| {
            self.default_branch_asked
                .borrow_mut()
                .push(github_repo.to_string());
            "trunk".to_string()
        }))
    }

    fn nothing_happened(&self) -> bool {
        self.default_branch_asked.borrow().is_empty() && self.setups.borrow().is_empty()
    }
}

fn base_on_origin(base: String) -> String {
    if base.starts_with("origin/") {
        base
    } else {
        format!("origin/{base}")
    }
}

/// A project holding `acme/widgets` at the repository root, on one branch.
struct Widgets {
    store: Arc<Store>,
    project: store::Project,
    repo: store::ProjectRepo,
    first: store::Branch,
}

fn widgets_on(branch: &str) -> Widgets {
    widgets_in(store::ProjectLocation::Local, branch)
}

fn widgets_in(location: store::ProjectLocation, branch: &str) -> Widgets {
    let store = Arc::new(Store::in_memory().unwrap());
    let mut project = store::Project::named("Widget fixes");
    project.location = location;
    store.create_project(&project).unwrap();
    let repo = store::ProjectRepo::new(&project.id, "acme/widgets", None).primary();
    store.create_project_repo(&repo, branch).unwrap();
    let first = match location {
        store::ProjectLocation::Local => store::Branch::new(&project.id, branch, "origin/main"),
        store::ProjectLocation::Remote => {
            store::Branch::new_remote(&project.id, branch, "origin/main", "stg-widgets")
        }
    }
    .with_project_repo(&repo.id);
    store.create_branch(&first).unwrap();
    Widgets {
        store,
        project,
        repo,
        first,
    }
}

impl Widgets {
    /// A request for `branch` on the project's `acme/widgets` row, starting
    /// from `main`.
    fn branch(&self, branch: &str) -> AddProjectBranchRequest {
        AddProjectBranchRequest {
            project_repo_id: self.repo.id.clone(),
            branch_name: branch.to_string(),
            default_branch: Some("main".to_string()),
            ..Default::default()
        }
    }

    fn branch_names(&self) -> Vec<String> {
        branch_names(&self.store, &self.project.id)
    }
}

fn branch_names(store: &Store, project_id: &str) -> Vec<String> {
    let mut names: Vec<String> = store
        .list_branches_for_project(project_id)
        .unwrap()
        .into_iter()
        .map(|branch| branch.branch_name)
        .collect();
    names.sort();
    names
}

// --- What an add writes -------------------------------------------

/// The branch goes on the repo row the project already has, beside the
/// branch that is there, and its setup is started for that branch by id.
/// Nothing about the repository changes.
#[test]
fn a_branch_is_written_on_the_repo_row_and_its_setup_started() {
    let w = widgets_on("fix-login");
    let outside = Outside::default();

    let added = outside
        .add(&w.store, &w.project.id, w.branch("fix-docs"))
        .unwrap();

    let stored = w.store.get_branch(&added.id).unwrap().unwrap();
    assert_eq!(stored.branch_name, "fix-docs");
    assert_eq!(stored.project_id, w.project.id);
    assert_eq!(stored.project_repo_id.as_deref(), Some(w.repo.id.as_str()));
    assert_eq!(stored.base_branch, "origin/main");
    assert_eq!(stored.branch_type, store::BranchType::Local);
    assert_eq!(stored.workspace_name, None);
    assert_eq!(stored.pr_number, None);
    assert_eq!(stored.head_repo, None);
    assert!(!stored.setup_complete);
    assert_eq!(*outside.setups.borrow(), [added.id.clone()]);

    // The first branch is as it was, and the two share the one row.
    assert_eq!(w.branch_names(), ["fix-docs", "fix-login"]);
    let first = w.store.get_branch(&w.first.id).unwrap().unwrap();
    assert_eq!(first.project_repo_id, stored.project_repo_id);
    assert_eq!(first.base_branch, "origin/main");
    let repos = w.store.list_project_repos(&w.project.id).unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].id, w.repo.id);
    assert!(repos[0].is_primary);
    // No pull request, so no note.
    assert!(w
        .store
        .list_project_notes(&w.project.id)
        .unwrap()
        .is_empty());
}

/// With no base given the branch starts from the repository's default
/// branch, which is asked of GitHub for the repo row's repository.
#[test]
fn a_branch_with_no_base_starts_from_the_repositorys_default_branch() {
    let w = widgets_on("fix-login");
    let outside = Outside::default();

    let added = outside
        .add(
            &w.store,
            &w.project.id,
            AddProjectBranchRequest {
                default_branch: None,
                ..w.branch("fix-docs")
            },
        )
        .unwrap();

    assert_eq!(added.base_branch, "origin/trunk");
    assert_eq!(*outside.default_branch_asked.borrow(), ["acme/widgets"]);
}

/// A named base is where the branch starts, and GitHub is not asked for the
/// default. Another branch of the project is a base like any other.
#[test]
fn a_named_base_is_used_and_the_default_is_not_looked_up() {
    let w = widgets_on("fix-login");
    let outside = Outside::default();
    let on = |branch: &str, base: &str| AddProjectBranchRequest {
        default_branch: Some(base.to_string()),
        ..w.branch(branch)
    };

    let release = outside
        .add(&w.store, &w.project.id, on("backport", "release/2.x"))
        .unwrap();
    let prefixed = outside
        .add(&w.store, &w.project.id, on("hotfix", "origin/develop"))
        .unwrap();
    let stacked = outside
        .add(&w.store, &w.project.id, on("fix-login-tests", "fix-login"))
        .unwrap();

    assert_eq!(release.base_branch, "origin/release/2.x");
    assert_eq!(prefixed.base_branch, "origin/develop");
    assert_eq!(stacked.base_branch, "origin/fix-login");
    assert!(outside.default_branch_asked.borrow().is_empty());
    assert_eq!(outside.setups.borrow().len(), 3);
}

/// A pull request's branch carries the pull request's number, base and
/// fork, and its description is saved as a project note. The fork is the
/// new branch's alone: the branch already on the row is not headed there.
#[test]
fn a_pull_request_brings_its_number_base_fork_and_note() {
    let w = widgets_on("fix-login");
    let outside = Outside::default();

    let added = outside
        .add(
            &w.store,
            &w.project.id,
            AddProjectBranchRequest {
                pr_number: Some(12),
                default_branch: Some("develop".to_string()),
                head_repo: Some("forker/widgets".to_string()),
                pr_note: Some(PrNote::for_pull_request(12, "Fix docs", "Why.")),
                ..w.branch("fix-docs")
            },
        )
        .unwrap();

    let stored = w.store.get_branch(&added.id).unwrap().unwrap();
    assert_eq!(stored.pr_number, Some(12));
    assert_eq!(stored.base_branch, "origin/develop");
    assert_eq!(stored.head_repo.as_deref(), Some("forker/widgets"));
    let first = w.store.get_branch(&w.first.id).unwrap().unwrap();
    assert_eq!(first.head_repo, None);
    assert_eq!(first.pr_number, None);
    let notes = w.store.list_project_notes(&w.project.id).unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].title, "PR #12: Fix docs");
    assert_eq!(*outside.setups.borrow(), [added.id]);
}

#[test]
fn the_name_is_stored_without_surrounding_whitespace() {
    let w = widgets_on("fix-login");

    let added = Outside::default()
        .add(&w.store, &w.project.id, w.branch("  fix-docs "))
        .unwrap();

    assert_eq!(added.branch_name, "fix-docs");
}

// --- Refusals -----------------------------------------------------

/// A name the repo row already has is refused, in the words every add uses
/// for a branch in use, and nothing is written or set up.
#[test]
fn a_name_the_repo_already_has_in_the_project_is_refused() {
    let w = widgets_on("fix-login");
    let outside = Outside::default();

    let err = outside
        .add(&w.store, &w.project.id, w.branch("fix-login"))
        .unwrap_err();

    assert_eq!(
        err,
        "Branch 'fix-login' of 'acme/widgets' is already attached to this project at the \
         repository root. A branch can be checked out once per project, so give a different \
         branch name."
    );
    assert_eq!(w.branch_names(), ["fix-login"]);
    assert!(outside.setups.borrow().is_empty());

    // A branch added here is held to the same rule by the next add.
    outside
        .add(&w.store, &w.project.id, w.branch("fix-docs"))
        .unwrap();
    let err = outside
        .add(&w.store, &w.project.id, w.branch("fix-docs"))
        .unwrap_err();
    assert!(err.contains("Branch 'fix-docs' of 'acme/widgets'"), "{err}");
    assert_eq!(w.branch_names(), ["fix-docs", "fix-login"]);
    assert_eq!(outside.setups.borrow().len(), 1);
}

/// Every branch of a repository in a project is a checkout in one clone, so
/// a name held by another attachment of the repository is taken too.
#[test]
fn a_name_held_by_another_attachment_of_the_repository_is_refused() {
    let w = widgets_on("fix-login");
    let docs = store::ProjectRepo::new(&w.project.id, "acme/widgets", Some("docs".to_string()));
    w.store.create_project_repo(&docs, "fix-docs").unwrap();
    w.store
        .create_branch(
            &store::Branch::new(&w.project.id, "fix-docs", "origin/main")
                .with_project_repo(&docs.id),
        )
        .unwrap();
    let outside = Outside::default();

    let err = outside
        .add(&w.store, &w.project.id, w.branch("fix-docs"))
        .unwrap_err();

    assert!(
        err.contains("Branch 'fix-docs' of 'acme/widgets' is already attached")
            && err.contains("at subpath 'docs'"),
        "{err}"
    );
    assert_eq!(w.branch_names(), ["fix-docs", "fix-login"]);
    assert!(outside.setups.borrow().is_empty());
}

/// A pull request the project already has a branch for is refused whatever
/// name the new branch is given.
#[test]
fn a_pull_request_the_project_already_has_is_refused() {
    let w = widgets_on("fix-login");
    let outside = Outside::default();
    let for_pr = |branch: &str, number: u64| AddProjectBranchRequest {
        pr_number: Some(number),
        ..w.branch(branch)
    };
    outside
        .add(&w.store, &w.project.id, for_pr("fix-docs", 12))
        .unwrap();

    let err = outside
        .add(&w.store, &w.project.id, for_pr("fix-docs-again", 12))
        .unwrap_err();

    assert!(
        err.contains("Branch 'fix-docs-again' of 'acme/widgets' is already attached")
            && err.contains("checked out as 'fix-docs'"),
        "{err}"
    );
    assert_eq!(w.branch_names(), ["fix-docs", "fix-login"]);
    assert_eq!(outside.setups.borrow().len(), 1);
    // Another pull request of the repository is free.
    outside
        .add(&w.store, &w.project.id, for_pr("fix-tests", 13))
        .unwrap();
}

/// A remote project's workspace has one checkout per repository, so a
/// second branch of a repo is refused there, before GitHub is asked.
#[test]
fn a_second_branch_in_a_remote_project_is_refused() {
    let w = widgets_in(store::ProjectLocation::Remote, "fix-login");
    let outside = Outside::default();

    let err = outside
        .add(
            &w.store,
            &w.project.id,
            AddProjectBranchRequest {
                default_branch: None,
                ..w.branch("fix-docs")
            },
        )
        .unwrap_err();

    assert_eq!(
        err,
        "Cannot add another branch of 'acme/widgets' to 'Widget fixes': it is a remote \
         project, and a workspace has one checkout per repository."
    );
    assert_eq!(w.branch_names(), ["fix-login"]);
    assert!(outside.nothing_happened());
}

/// The repo row is named by id alone, so it is held to the project the
/// caller named: a control caller's reach is decided by that project.
#[test]
fn a_repo_row_of_another_project_is_refused() {
    let w = widgets_on("fix-login");
    let other = store::Project::named("Elsewhere");
    w.store.create_project(&other).unwrap();
    let outside = Outside::default();

    // The other project names this project's row.
    let err = outside
        .add(&w.store, &other.id, w.branch("fix-docs"))
        .unwrap_err();
    assert_eq!(
        err,
        format!("Repository not found in this project: {}", w.repo.id)
    );
    // A row that does not exist, and a project that does not.
    let err = outside
        .add(
            &w.store,
            &w.project.id,
            AddProjectBranchRequest {
                project_repo_id: "no-such-row".to_string(),
                ..w.branch("fix-docs")
            },
        )
        .unwrap_err();
    assert_eq!(err, "Repository not found in this project: no-such-row");
    let err = outside
        .add(&w.store, "no-such-project", w.branch("fix-docs"))
        .unwrap_err();
    assert_eq!(err, "Project not found: no-such-project");

    assert_eq!(w.branch_names(), ["fix-login"]);
    assert!(branch_names(&w.store, &other.id).is_empty());
    assert!(outside.nothing_happened());
}

/// The first branch of a repo may leave its name to be inferred from the
/// project's. A later one may not, and a name git would refuse fails here
/// and not in the background checkout.
#[test]
fn a_blank_or_invalid_name_is_refused_before_anything_is_looked_up() {
    let w = widgets_on("fix-login");
    let outside = Outside::default();
    let unbased = |branch: &str| AddProjectBranchRequest {
        default_branch: None,
        ..w.branch(branch)
    };

    for blank in ["", "   "] {
        let err = outside
            .add(&w.store, &w.project.id, unbased(blank))
            .unwrap_err();
        assert!(
            err.contains("A branch name is required"),
            "{blank:?}: {err}"
        );
    }
    let err = outside
        .add(&w.store, &w.project.id, unbased("fix docs"))
        .unwrap_err();
    assert!(
        err.starts_with("'fix docs' is not a valid branch name:"),
        "{err}"
    );

    assert_eq!(w.branch_names(), ["fix-login"]);
    assert!(outside.nothing_happened());
}

// --- What changed during the wait on GitHub -------------------------

/// The repo row can be removed while GitHub is asked for the default
/// branch: deleting a repo's last branch takes the row with it. The add
/// then writes nothing, where a branch pointing at no row would be a card
/// with no repository.
#[test]
fn a_repo_removed_during_the_wait_takes_no_branch() {
    let w = widgets_on("fix-login");
    let outside = Outside::default();

    let err = outside
        .add_after(&w.store, &w.project.id, w.branch("fix-docs"), || {
            assert!(w.store.delete_branch_and_unused_repo(&w.first.id).unwrap());
        })
        .unwrap_err();

    assert_eq!(
        err,
        format!("Repository not found in this project: {}", w.repo.id)
    );
    assert!(w.branch_names().is_empty());
    assert!(w
        .store
        .list_project_repos(&w.project.id)
        .unwrap()
        .is_empty());
    assert!(outside.setups.borrow().is_empty());
}

/// What the add leans on when the row goes between its last read and its
/// write: the store refuses a branch on a repo row that does not exist.
#[test]
fn the_store_refuses_a_branch_on_a_repo_row_that_is_gone() {
    let w = widgets_on("fix-login");
    let dangling =
        store::Branch::new(&w.project.id, "fix-docs", "origin/main").with_project_repo("gone");

    assert!(w.store.create_branch(&dangling).is_err());
    assert_eq!(w.branch_names(), ["fix-login"]);
}

/// A transfer to a workspace that finished during the wait made the project
/// remote. The add is judged against the project as it is at the write.
#[test]
fn a_project_that_became_remote_during_the_wait_is_refused() {
    let w = widgets_on("fix-login");
    let outside = Outside::default();

    let err = outside
        .add_after(&w.store, &w.project.id, w.branch("fix-docs"), || {
            w.store
                .update_project(
                    &w.project.id,
                    &w.project.name,
                    w.project.github_repo.as_deref(),
                    &store::ProjectLocation::Remote,
                    None,
                )
                .unwrap();
        })
        .unwrap_err();

    assert!(err.contains("it is a remote project"), "{err}");
    assert_eq!(w.branch_names(), ["fix-login"]);
    assert!(outside.setups.borrow().is_empty());
}

/// A branch of the same name written during the wait, by another add, is
/// seen at the write.
#[test]
fn a_branch_written_during_the_wait_is_seen_at_the_write() {
    let w = widgets_on("fix-login");
    let outside = Outside::default();

    let err = outside
        .add_after(&w.store, &w.project.id, w.branch("fix-docs"), || {
            w.store
                .create_branch(
                    &store::Branch::new(&w.project.id, "fix-docs", "origin/main")
                        .with_project_repo(&w.repo.id),
                )
                .unwrap();
        })
        .unwrap_err();

    assert!(err.contains("Branch 'fix-docs' of 'acme/widgets'"), "{err}");
    assert_eq!(w.branch_names(), ["fix-docs", "fix-login"]);
    assert!(outside.setups.borrow().is_empty());
}

/// Adds racing for real. They ask for one pull request under different
/// names, which no unique index stops: only judging the branch free under
/// the lock the row is written under leaves exactly one written.
#[test]
fn racing_adds_of_one_pull_request_write_exactly_one() {
    let w = widgets_on("fix-login");
    let requests: Vec<AddProjectBranchRequest> = (0..6)
        .map(|n| AddProjectBranchRequest {
            pr_number: Some(12),
            ..w.branch(&format!("fix-docs-{n}"))
        })
        .collect();
    let start = std::sync::Barrier::new(requests.len());
    let setups = std::sync::atomic::AtomicUsize::new(0);

    let written = std::thread::scope(|scope| {
        let adds: Vec<_> = requests
            .into_iter()
            .map(|request| {
                let (store, project_id, start, setups) = (&w.store, &w.project.id, &start, &setups);
                scope.spawn(move || {
                    start.wait();
                    add_project_branch_with(
                        store,
                        project_id,
                        request,
                        &|given, _| base_on_origin(given.expect("a base was given")),
                        |_| {
                            setups.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        },
                    )
                    .is_ok()
                })
            })
            .collect();
        adds.into_iter()
            .map(|add| add.join().unwrap())
            .filter(|written| *written)
            .count()
    });

    assert_eq!(written, 1);
    assert_eq!(setups.load(std::sync::atomic::Ordering::SeqCst), 1);
    let for_the_pull_request = w
        .store
        .list_branches_for_project(&w.project.id)
        .unwrap()
        .iter()
        .filter(|branch| branch.pr_number == Some(12))
        .count();
    assert_eq!(for_the_pull_request, 1);
}
