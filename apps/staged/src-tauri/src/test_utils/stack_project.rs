//! A project whose branches are stacked, in an in-memory store.
//!
//! Shared by the tests of what is said about a stack: the description the
//! surfaces share (`stack::describe`), the project information agents are
//! given (`session_commands::stack_context`) and the reply of the tool that
//! adds a branch (`project_mcp::add_branch`).

use std::cell::Cell;
use std::sync::Arc;

use super::default_branch_checkout::worktree_with_default_branch;
use super::TempGitRepo;
use crate::store::{Branch, Project, ProjectRepo, RepoBadge, Store};

pub const REPO: &str = "acme/widgets";

/// The project "Widgets" with `acme/widgets` attached as its primary
/// repository, whose default branch is stored as `main`.
///
/// Stored is not yet known: a base is reported as one the project does not
/// have only once a local checkout confirms the default branch. A test
/// that expects that gives a branch one with [`StackProject::checkout`].
pub struct StackProject {
    pub store: Arc<Store>,
    pub project: Project,
    pub repo: ProjectRepo,
    /// Each branch is written later than the one before it.
    written: Cell<i64>,
}

impl Default for StackProject {
    fn default() -> Self {
        Self::new()
    }
}

impl StackProject {
    pub fn new() -> Self {
        Self::with_store(Store::in_memory().unwrap())
    }

    /// [`Self::new`] in `store`, for a test that gives the store a change
    /// feed first.
    pub fn with_store(store: Store) -> Self {
        let store = Arc::new(store);
        let mut project = Project::new(REPO);
        project.name = "Widgets".to_string();
        store.create_project(&project).unwrap();
        let repo = ProjectRepo::new(&project.id, REPO, None).primary();
        store.create_project_repo(&repo, "feat-a").unwrap();
        store
            .create_repo_badge(&RepoBadge {
                github_repo: REPO.to_string(),
                subpath: String::new(),
                short_name: "w".to_string(),
                hue: 0.0,
                created_at: 0,
                pinned: false,
                pin_sort_order: None,
                default_branch: Some("main".to_string()),
            })
            .unwrap();
        Self {
            store,
            project,
            repo,
            written: Cell::new(0),
        }
    }

    /// Attach another repo row: another repository, or `acme/widgets`
    /// under a subpath.
    pub fn attach(&self, github_repo: &str, subpath: Option<&str>) -> ProjectRepo {
        let repo = ProjectRepo::new(&self.project.id, github_repo, subpath.map(str::to_string));
        self.store.create_project_repo(&repo, "first").unwrap();
        repo
    }

    /// Write a branch on `repo`. `prepare` finishes its row first.
    pub fn branch_on(
        &self,
        repo: &ProjectRepo,
        name: &str,
        base: &str,
        prepare: impl FnOnce(&mut Branch),
    ) -> Branch {
        let mut branch = Branch::new(&self.project.id, name, base).with_project_repo(&repo.id);
        self.written.set(self.written.get() + 10);
        branch.created_at = self.written.get();
        prepare(&mut branch);
        self.store.create_branch(&branch).unwrap();
        branch
    }

    /// Give `branch` a local checkout whose `origin/HEAD` is `main`, which
    /// confirms the stored default branch for every branch of its
    /// repository. Keep it for as long as the project is read.
    pub fn checkout(&self, branch: &Branch) -> TempGitRepo {
        worktree_with_default_branch(&self.store, branch, "main")
    }

    /// A branch on `acme/widgets` with no pull request.
    pub fn branch(&self, name: &str, base: &str) -> Branch {
        self.branch_on(&self.repo, name, base, |_| {})
    }

    /// A branch on `acme/widgets` whose pull request GitHub last reported
    /// in `state`.
    pub fn branch_with_pr(&self, name: &str, base: &str, pr_number: u64, state: &str) -> Branch {
        self.branch_on(&self.repo, name, base, |branch| {
            branch.pr_number = Some(pr_number);
            branch.pr_state = Some(state.to_string());
        })
    }
}
