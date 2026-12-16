//! "Change base": the pull request is retargeted on GitHub before the base
//! is written, and a refusal anywhere leaves the base as it was. GitHub is a
//! fake here; nothing asks `gh`.

use super::super::retarget::{change_branch_base_with, PullRequestHost};
use super::*;
use crate::test_utils::TempGitRepo;

mod unpushed;

const REPO: &str = "owner/widgets";

/// One retarget the fake was asked for, with the base the store had for the
/// branch while GitHub was being asked.
#[derive(Debug, Clone, PartialEq)]
struct Retarget {
    github_repo: String,
    pr_number: u64,
    base: String,
    stored_base_then: String,
}

/// GitHub, accepting every retarget or refusing with `refusal`.
struct FakeGitHub {
    store: Arc<Store>,
    branch_id: String,
    refusal: Option<String>,
    asked: Mutex<Vec<Retarget>>,
}

impl FakeGitHub {
    fn accepting(store: &Arc<Store>, branch: &store::Branch) -> Self {
        Self {
            store: Arc::clone(store),
            branch_id: branch.id.clone(),
            refusal: None,
            asked: Mutex::new(Vec::new()),
        }
    }

    fn refusing(store: &Arc<Store>, branch: &store::Branch, refusal: &str) -> Self {
        Self {
            refusal: Some(refusal.to_string()),
            ..Self::accepting(store, branch)
        }
    }

    fn asked(&self) -> Vec<Retarget> {
        self.asked.lock().unwrap().clone()
    }
}

impl PullRequestHost for FakeGitHub {
    fn retarget(&self, github_repo: &str, pr_number: u64, base: &str) -> Result<(), String> {
        self.asked.lock().unwrap().push(Retarget {
            github_repo: github_repo.to_string(),
            pr_number,
            base: base.to_string(),
            stored_base_then: stored_base(&self.store, &self.branch_id),
        });
        match &self.refusal {
            Some(refusal) => Err(refusal.clone()),
            None => Ok(()),
        }
    }
}

/// A project with `owner/widgets` attached, and the store's change feed.
struct Stacked {
    store: Arc<Store>,
    project: store::Project,
    repo: store::ProjectRepo,
    changes: tokio::sync::broadcast::Receiver<store::StoreChange>,
    created: i64,
}

impl Stacked {
    fn new() -> Self {
        let (tx, changes) = tokio::sync::broadcast::channel(64);
        let store = Arc::new(Store::in_memory().unwrap().with_change_sender(tx));
        let project = store::Project::new(REPO);
        store.create_project(&project).unwrap();
        let repo = store::ProjectRepo::new(&project.id, REPO, None).primary();
        store.create_project_repo(&repo, "feat-a").unwrap();
        Self {
            store,
            project,
            repo,
            changes,
            created: 0,
        }
    }

    /// Write a branch on the repository, newer than the ones before it.
    fn branch(&mut self, name: &str, base_branch: &str) -> store::Branch {
        self.created += 1;
        let mut branch = store::Branch::new(&self.project.id, name, base_branch)
            .with_project_repo(&self.repo.id);
        branch.created_at = self.created;
        self.store.create_branch(&branch).unwrap();
        branch
    }

    /// Link pull request `pr_number` to `branch`, in `state` if one has been
    /// fetched.
    fn link(&self, branch: &store::Branch, pr_number: u64, state: Option<&str>) {
        self.store
            .update_branch_pr_number(&branch.id, Some(pr_number), Some("A pull request"))
            .unwrap();
        if let Some(state) = state {
            self.store
                .update_branch_pr_status(
                    &branch.id,
                    Some(pr_number),
                    Some(state.to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
        }
    }

    /// Give `branch` the checkout at `path` as its worktree.
    fn worktree(&self, branch: &store::Branch, path: &Path) {
        self.store
            .create_workdir(
                &store::Workdir::new(&self.project.id, path.to_str().unwrap())
                    .with_branch(&branch.id),
            )
            .unwrap();
    }

    fn base(&self, branch: &store::Branch) -> String {
        stored_base(&self.store, &branch.id)
    }

    /// The branch writes published since the last call, by branch id.
    fn branch_writes(&mut self) -> Vec<String> {
        let mut written = Vec::new();
        while let Ok(change) = self.changes.try_recv() {
            if let store::StoreChange::Branch { branch_id, .. } = change {
                written.push(branch_id);
            }
        }
        written
    }
}

fn stored_base(store: &Store, branch_id: &str) -> String {
    store.get_branch(branch_id).unwrap().unwrap().base_branch
}

/// A scratch repository on `local`, whose upstream is `merge` on `remote`.
fn checkout_tracking(local: &str, remote: &str, merge: &str) -> TempGitRepo {
    let scratch = TempGitRepo::new();
    scratch.write_file("a.txt", "one\n");
    scratch.commit("first");
    scratch.run_git(&["checkout", "-b", local]);
    scratch.run_git(&["config", &format!("branch.{local}.remote"), remote]);
    scratch.run_git(&[
        "config",
        &format!("branch.{local}.merge"),
        &format!("refs/heads/{merge}"),
    ]);
    scratch
}

/// The upstream git has for `local`, as `<remote> <merge ref>`, or nothing.
fn upstream_of(scratch: &TempGitRepo, local: &str) -> Option<String> {
    let read = |key: &str| {
        scratch
            .try_run_git(&["config", "--get", &format!("branch.{local}.{key}")])
            .ok()
            .map(|value| value.trim().to_string())
    };
    Some(format!("{} {}", read("remote")?, read("merge")?))
}

// =============================================================================
// GitHub first, then the store
// =============================================================================

/// The retarget is asked for while the store still has the old base, and
/// the new one is written once GitHub has accepted. A status poll that runs
/// between the two is told a base the store is about to have.
#[test]
fn github_is_asked_before_the_base_is_written() {
    let mut stacked = Stacked::new();
    stacked.branch("feat-a", "origin/main");
    let child = stacked.branch("feat-b", "origin/feat-a");
    stacked.link(&child, 7, Some("OPEN"));
    stacked.branch_writes();
    let github = FakeGitHub::accepting(&stacked.store, &child);

    let stored = change_branch_base_with(&stacked.store, &github, &child.id, "main").unwrap();

    assert_eq!(stored, "origin/main");
    assert_eq!(
        github.asked(),
        vec![Retarget {
            github_repo: REPO.to_string(),
            pr_number: 7,
            base: "main".to_string(),
            stored_base_then: "origin/feat-a".to_string(),
        }]
    );
    assert_eq!(stacked.base(&child), "origin/main");
    assert_eq!(stacked.branch_writes(), vec![child.id.clone()]);
}

/// The base is given with or without `origin/`. GitHub is given the bare
/// name and the store the `origin/` ref, whichever was typed.
#[test]
fn the_new_base_is_taken_in_either_spelling() {
    for typed in ["main", "origin/main", "  main  "] {
        let mut stacked = Stacked::new();
        stacked.branch("feat-a", "origin/main");
        let child = stacked.branch("feat-b", "origin/feat-a");
        stacked.link(&child, 7, Some("OPEN"));
        let github = FakeGitHub::accepting(&stacked.store, &child);

        let stored = change_branch_base_with(&stacked.store, &github, &child.id, typed).unwrap();

        assert_eq!(stored, "origin/main", "{typed:?}");
        assert_eq!(github.asked()[0].base, "main", "{typed:?}");
        assert_eq!(stacked.base(&child), "origin/main", "{typed:?}");
    }
}

/// GitHub refuses, for a base it does not have or a pull request it cannot
/// move. The base stays, nothing is published, and the refusal carries
/// GitHub's reason.
#[test]
fn a_retarget_github_refuses_leaves_the_base_unchanged() {
    let mut stacked = Stacked::new();
    stacked.branch("feat-a", "origin/main");
    let child = stacked.branch("feat-b", "origin/feat-a");
    stacked.link(&child, 7, Some("OPEN"));
    stacked.branch_writes();
    let github = FakeGitHub::refusing(
        &stacked.store,
        &child,
        "Validation Failed: Proposed base branch 'nope' was not found\n",
    );

    let refusal = change_branch_base_with(&stacked.store, &github, &child.id, "nope").unwrap_err();

    assert_eq!(
        refusal,
        "GitHub did not retarget PR #7 to 'nope', so the base was not changed: \
         Validation Failed: Proposed base branch 'nope' was not found"
    );
    assert_eq!(github.asked().len(), 1);
    assert_eq!(stacked.base(&child), "origin/feat-a");
    assert_eq!(stacked.branch_writes(), Vec::<String>::new());
}

/// A branch with no pull request has nothing to retarget: the base is
/// written and GitHub is not asked.
#[test]
fn a_branch_with_no_pull_request_gets_the_base_without_asking_github() {
    let mut stacked = Stacked::new();
    stacked.branch("feat-a", "origin/main");
    let child = stacked.branch("feat-b", "origin/feat-a");
    stacked.branch_writes();
    let github = FakeGitHub::refusing(&stacked.store, &child, "GitHub must not be asked");

    let stored = change_branch_base_with(&stacked.store, &github, &child.id, "main").unwrap();

    assert_eq!(stored, "origin/main");
    assert_eq!(github.asked(), Vec::new());
    assert_eq!(stacked.base(&child), "origin/main");
    assert_eq!(stacked.branch_writes(), vec![child.id.clone()]);
}

/// A merged or closed pull request's base is history, and the stored base
/// is the one that counts: no retarget. One whose state was never fetched
/// may be open, so it is retargeted.
#[test]
fn only_a_pull_request_that_may_be_open_is_retargeted() {
    for (state, retargeted) in [
        (Some("MERGED"), false),
        (Some("CLOSED"), false),
        (Some("OPEN"), true),
        (None, true),
    ] {
        let mut stacked = Stacked::new();
        stacked.branch("feat-a", "origin/main");
        let child = stacked.branch("feat-b", "origin/feat-a");
        stacked.link(&child, 7, state);
        let github = FakeGitHub::accepting(&stacked.store, &child);

        change_branch_base_with(&stacked.store, &github, &child.id, "main").unwrap();

        assert_eq!(github.asked().len(), usize::from(retargeted), "{state:?}");
        assert_eq!(stacked.base(&child), "origin/main", "{state:?}");
    }
}

/// A branch with no repo row is in the project's primary repository, and
/// that is where its pull request is retargeted.
#[test]
fn the_pull_request_is_retargeted_in_the_branchs_repository() {
    let stacked = Stacked::new();
    let branch = store::Branch::new(&stacked.project.id, "feat-b", "origin/feat-a");
    stacked.store.create_branch(&branch).unwrap();
    stacked.link(&branch, 12, None);
    let github = FakeGitHub::accepting(&stacked.store, &branch);

    change_branch_base_with(&stacked.store, &github, &branch.id, "main").unwrap();

    assert_eq!(github.asked()[0].github_repo, REPO);
    assert_eq!(github.asked()[0].pr_number, 12);
}

// =============================================================================
// Bases that are refused
// =============================================================================

/// Assert that changing `branch` to `base` is refused with `refusal`, with
/// GitHub not asked and nothing written.
fn assert_refused(stacked: &mut Stacked, branch: &store::Branch, base: &str, refusal: &str) {
    let before = stacked.base(branch);
    stacked.branch_writes();
    let github = FakeGitHub::accepting(&stacked.store, branch);

    let refused = change_branch_base_with(&stacked.store, &github, &branch.id, base).unwrap_err();

    assert_eq!(refused, refusal, "{base:?}");
    assert_eq!(github.asked(), Vec::new(), "{base:?}");
    assert_eq!(stacked.base(branch), before, "{base:?}");
    assert_eq!(stacked.branch_writes(), Vec::<String>::new(), "{base:?}");
}

/// A branch cannot be based on itself, by either spelling of its name.
#[test]
fn the_branch_itself_is_refused_as_its_base() {
    let mut stacked = Stacked::new();
    stacked.branch("feat-a", "origin/main");
    let child = stacked.branch("feat-b", "origin/feat-a");
    stacked.link(&child, 7, Some("OPEN"));

    for base in ["feat-b", "origin/feat-b"] {
        assert_refused(
            &mut stacked,
            &child,
            base,
            "'feat-b' is this branch. A branch cannot be based on itself.",
        );
    }
}

/// A branch stacked on this one, directly or through another, cannot be
/// its base: the branch would be its own ancestor.
#[test]
fn a_branch_stacked_on_this_one_is_refused_as_its_base() {
    let mut stacked = Stacked::new();
    let root = stacked.branch("feat-a", "origin/main");
    stacked.link(&root, 5, Some("OPEN"));
    stacked.branch("feat-b", "origin/feat-a");
    stacked.branch("feat-c", "origin/feat-b");

    for descendant in ["feat-b", "feat-c"] {
        assert_refused(
            &mut stacked,
            &root,
            descendant,
            &format!(
                "'{descendant}' is stacked on this branch, so this branch cannot be based on \
                 it. Change that branch's base first."
            ),
        );
    }
}

/// The refusal is about the stack this branch is under, not about stacks in
/// general: a sibling, a branch under a sibling, and a branch the project
/// does not have are all taken.
#[test]
fn a_branch_outside_its_own_stack_is_taken_as_its_base() {
    for base in ["feat-sibling", "feat-under-sibling", "release-2"] {
        let mut stacked = Stacked::new();
        stacked.branch("feat-a", "origin/main");
        let child = stacked.branch("feat-b", "origin/feat-a");
        stacked.branch("feat-c", "origin/feat-b");
        stacked.branch("feat-sibling", "origin/feat-a");
        stacked.branch("feat-under-sibling", "origin/feat-sibling");
        let github = FakeGitHub::accepting(&stacked.store, &child);

        let stored = change_branch_base_with(&stacked.store, &github, &child.id, base).unwrap();

        assert_eq!(stored, format!("origin/{base}"));
        assert_eq!(stacked.base(&child), format!("origin/{base}"));
    }
}

/// A branch of the same name in another repository is no descendant: a
/// base names a branch of the branch's own repository.
#[test]
fn a_branch_of_another_repository_is_not_in_the_stack() {
    let mut stacked = Stacked::new();
    let root = stacked.branch("feat-a", "origin/main");
    let other = store::ProjectRepo::new(&stacked.project.id, "owner/gadgets", None);
    stacked.store.create_project_repo(&other, "feat-b").unwrap();
    let elsewhere = store::Branch::new(&stacked.project.id, "feat-b", "origin/feat-a")
        .with_project_repo(&other.id);
    stacked.store.create_branch(&elsewhere).unwrap();
    let github = FakeGitHub::accepting(&stacked.store, &root);

    let stored = change_branch_base_with(&stacked.store, &github, &root.id, "feat-b").unwrap();

    assert_eq!(stored, "origin/feat-b");
}

/// A branch imported under a de-duplicated local name goes by its name on
/// origin. That name is the branch itself, and a child found through it is
/// a descendant.
#[test]
fn the_stack_is_read_by_the_branchs_name_on_origin() {
    let scratch = checkout_tracking("feature-x-2", "origin", "feature-x");
    let mut stacked = Stacked::new();
    let imported = stacked.branch("feature-x-2", "origin/main");
    stacked.worktree(&imported, scratch.path());
    stacked.branch("child", "origin/feature-x");

    assert_refused(
        &mut stacked,
        &imported,
        "feature-x",
        "'feature-x' is this branch. A branch cannot be based on itself.",
    );
    assert_refused(
        &mut stacked,
        &imported,
        "child",
        "'child' is stacked on this branch, so this branch cannot be based on it. \
         Change that branch's base first.",
    );
    assert_eq!(
        upstream_of(&scratch, "feature-x-2").as_deref(),
        Some("origin refs/heads/feature-x"),
        "a refusal leaves the upstream alone"
    );
}

/// The base the branch already has, a blank one, and a name git would not
/// take are refused before anything is asked or written.
#[test]
fn a_base_that_is_no_change_or_no_branch_name_is_refused() {
    let mut stacked = Stacked::new();
    stacked.branch("feat-a", "origin/main");
    let child = stacked.branch("feat-b", "origin/feat-a");
    stacked.link(&child, 7, Some("OPEN"));

    for same in ["feat-a", "origin/feat-a", " feat-a "] {
        assert_refused(
            &mut stacked,
            &child,
            same,
            "This branch is already based on 'feat-a'.",
        );
    }
    for blank in ["", "   ", "origin/"] {
        assert_refused(
            &mut stacked,
            &child,
            blank,
            "Enter the branch to base this branch on.",
        );
    }
    let github = FakeGitHub::accepting(&stacked.store, &child);
    for invalid in ["two words", "feat..a", "-x", "feat.lock"] {
        let refused =
            change_branch_base_with(&stacked.store, &github, &child.id, invalid).unwrap_err();
        assert!(
            refused.starts_with(&format!("'{invalid}' is not a valid branch name: ")),
            "{refused}"
        );
    }
    assert_eq!(github.asked(), Vec::new());
    assert_eq!(stacked.base(&child), "origin/feat-a");
}

#[test]
fn a_branch_the_store_does_not_have_is_refused() {
    let mut stacked = Stacked::new();
    let branch = stacked.branch("feat-a", "origin/main");
    let github = FakeGitHub::accepting(&stacked.store, &branch);

    let refused = change_branch_base_with(&stacked.store, &github, "gone", "main").unwrap_err();

    assert_eq!(refused, "Branch not found: gone");
    assert_eq!(github.asked(), Vec::new());
}

// =============================================================================
// The upstream on the old base
// =============================================================================

/// A branch adopted from a checkout that tracked its base has that base as
/// its upstream. Staged reads such an entry as "no upstream" while it names
/// the base. Once the base is another branch, the entry would be read as
/// where the branch is pushed, so it goes with the change.
#[test]
fn an_upstream_on_the_old_base_is_unset() {
    let scratch = checkout_tracking("feat-b", "origin", "feat-a");
    let mut stacked = Stacked::new();
    stacked.branch("feat-a", "origin/main");
    let child = stacked.branch("feat-b", "origin/feat-a");
    stacked.worktree(&child, scratch.path());
    stacked.link(&child, 7, Some("OPEN"));
    let github = FakeGitHub::accepting(&stacked.store, &child);

    change_branch_base_with(&stacked.store, &github, &child.id, "main").unwrap();

    assert_eq!(upstream_of(&scratch, "feat-b"), None);
    assert_eq!(stacked.base(&child), "origin/main");
    assert_eq!(github.asked().len(), 1);
}

/// Any other upstream is the branch's own: the branch on origin it is
/// pushed to, under its name or another, and a branch of another remote.
#[test]
fn any_other_upstream_is_kept() {
    for (remote, merge) in [
        ("origin", "feat-b"),
        ("origin", "feat-b-pushed"),
        ("fork", "feat-a"),
    ] {
        let scratch = checkout_tracking("feat-b", remote, merge);
        let mut stacked = Stacked::new();
        stacked.branch("feat-a", "origin/main");
        let child = stacked.branch("feat-b", "origin/feat-a");
        stacked.worktree(&child, scratch.path());
        let github = FakeGitHub::accepting(&stacked.store, &child);

        change_branch_base_with(&stacked.store, &github, &child.id, "main").unwrap();

        assert_eq!(
            upstream_of(&scratch, "feat-b"),
            Some(format!("{remote} refs/heads/{merge}")),
            "{remote}/{merge}"
        );
        assert_eq!(stacked.base(&child), "origin/main", "{remote}/{merge}");
    }
}

/// The upstream is dropped while the base is still the old one, before
/// GitHub is asked. A retarget GitHub then refuses leaves the base as it
/// was. The entry stays dropped, which changes nothing: Staged never read
/// it as an upstream while it named the base.
#[test]
fn a_refused_retarget_after_the_upstream_was_dropped_keeps_the_base() {
    let scratch = checkout_tracking("feat-b", "origin", "feat-a");
    let mut stacked = Stacked::new();
    stacked.branch("feat-a", "origin/main");
    let child = stacked.branch("feat-b", "origin/feat-a");
    stacked.worktree(&child, scratch.path());
    stacked.link(&child, 7, Some("OPEN"));
    let github = FakeGitHub::refusing(&stacked.store, &child, "no such base");

    change_branch_base_with(&stacked.store, &github, &child.id, "nope").unwrap_err();

    assert_eq!(stacked.base(&child), "origin/feat-a");
    assert_eq!(upstream_of(&scratch, "feat-b"), None);
    assert_eq!(
        git::upstream_branch_name(scratch.path(), "feat-b", "origin/feat-a"),
        "feat-b",
        "the branch is pushed under its own name, as before"
    );
}

/// A branch with no worktree on disk, and a remote branch, have no upstream
/// to read. The base changes all the same.
#[test]
fn a_branch_with_no_checkout_to_read_changes_its_base() {
    let mut stacked = Stacked::new();
    stacked.branch("feat-a", "origin/main");
    let missing = stacked.branch("feat-b", "origin/feat-a");
    stacked.worktree(
        &missing,
        Path::new("/nonexistent/staged-retarget-test/feat-b"),
    );
    let mut remote = store::Branch::new(&stacked.project.id, "feat-r", "origin/feat-a")
        .with_project_repo(&stacked.repo.id);
    remote.branch_type = store::BranchType::Remote;
    stacked.store.create_branch(&remote).unwrap();

    for branch in [&missing, &remote] {
        let github = FakeGitHub::accepting(&stacked.store, branch);
        let stored = change_branch_base_with(&stacked.store, &github, &branch.id, "main").unwrap();
        assert_eq!(stored, "origin/main", "{}", branch.branch_name);
    }
}

// =============================================================================
// The command
// =============================================================================

/// The desktop command and the web arm run one body, each in one handoff to
/// the blocking pool: it reads the store, runs git and waits on `gh`. The
/// blocking guards hold both to the handoff; this holds them to the body.
#[test]
fn the_command_and_the_web_arm_share_the_blocking_body() {
    let retarget = include_str!("../retarget.rs");
    let body = {
        let from = retarget
            .find("pub(crate) fn change_base_of_branch")
            .expect("change_base_of_branch");
        &retarget[from..]
    };
    assert!(
        body.contains("change_branch_base_with(store, &GitHubCli, "),
        "{body}"
    );

    let commands = include_str!("../commands.rs");
    let command = {
        let from = commands
            .find("pub async fn change_branch_base")
            .expect("the command");
        &commands[from..]
    };
    assert!(
        command.contains("store_blocking(move || change_base_of_branch("),
        "{command}"
    );

    let web = include_str!("../../web_server.rs");
    let arm = {
        let from = web.find("\"change_branch_base\" =>").expect("the web arm");
        &web[from..from + web[from..].find("\n        }\n").expect("the arm's end")]
    };
    assert!(arm.contains("blocking_json(move || {"), "{arm}");
    assert!(arm.contains("change_base_of_branch("), "{arm}");

    assert!(
        include_str!("../../lib.rs").contains("prs::commands::change_branch_base,"),
        "the command is registered"
    );
}

/// The base is written by the one unconditional store write, after the
/// retarget, and nothing here sends the event the poll sends for a base
/// GitHub changed: the user asked for this one.
#[test]
fn the_base_is_written_after_the_retarget_and_not_announced_as_githubs() {
    let source = include_str!("../retarget.rs");
    let body = {
        let from = source
            .find("pub(crate) fn change_branch_base_with")
            .expect("change_branch_base_with");
        &source[from..from + source[from..].find("\n}\n").expect("its end")]
    };
    let unset = body.find("drop_upstream_on_base(").expect("the unset");
    let retarget = body.find("host.retarget(").expect("the retarget");
    let write = body.find(".update_branch_base(").expect("the write");
    assert!(unset < retarget && retarget < write, "{body}");
    assert_eq!(source.matches(".update_branch_base(").count(), 1);
    assert!(!source.contains("BRANCH_BASE_CHANGED_EVENT"));
    assert!(!source.contains("emit_to_all"));
}
