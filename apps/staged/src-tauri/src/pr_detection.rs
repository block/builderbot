//! Which GitHub PR belongs to a branch Staged has no PR number for.
//!
//! Staged only learns a branch's PR number when it drove the PR creation or
//! the branch was created from a PR. A PR opened any other way (a session
//! running `gh pr create`, "Compare & pull request" in the browser, a
//! terminal) leaves `branches.pr_number` null. Both ways of closing that gap
//! live here and share one rule, `classify_candidates`: list the PRs on GitHub
//! whose head is the branch name and adopt the first that is open, targets
//! the branch's base and has its head in a repo this branch could have been
//! pushed to (the project repo, plus the fork for a fork setup).
//!
//! - Manual detection (`detect_branch_pr`) is the user-triggered lookup. When
//!   nothing passes it explains why each candidate was passed over, so the
//!   user can tell "no PR" apart from "a PR exists but targets the wrong
//!   base". A base mismatch is the one check the user may legitimately want
//!   to override (the PR was retargeted on GitHub, or the stored base is
//!   stale after a stack restructure), so candidates rejected on that alone
//!   are flagged `linkable` and `link_branch_pr` adopts one on request. It
//!   re-runs the same checks so a closed PR or a fork's PR can't be linked by
//!   hand. Linking such a PR also moves the branch's base to the PR's
//!   (`link_pr_and_follow_its_base`): an open PR's base is the branch's base,
//!   and the next status poll would write it anyway. Until then the diff, a
//!   rebase and a review would use a base the PR does not have.
//! - Mount-time recovery (`recover_branch_pr`) runs unprompted for pushed
//!   remote branches. It applies the same checks but adopts only a full
//!   match and never overrides, since nobody is there to decide.

use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::git;
use crate::store::{Branch, Store};

/// Why a PR with the right head branch name was not adopted.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PrRejectionReason {
    /// Only an open PR is linked; `state` is the lower-cased GitHub state
    /// (`closed` or `merged`).
    NotOpen { state: String },
    /// The PR targets a different base than the branch is based on.
    WrongBase { expected: String, actual: String },
    /// The PR's head lives in a repository this branch cannot have been
    /// pushed to — typically a fork with the same branch name. `expected`
    /// lists every acceptable repository (see [`PrExpectations::head_repos`]);
    /// `actual` is `None` when the head repository has been deleted.
    WrongHeadRepo {
        expected: Vec<String>,
        actual: Option<String>,
    },
}

impl PrRejectionReason {
    /// Whether the user may link the PR despite this reason. Only a base
    /// mismatch is soft: a closed or merged PR is not this branch's PR any
    /// more, and a PR whose head is in another repository never was.
    fn is_overridable(&self) -> bool {
        matches!(self, PrRejectionReason::WrongBase { .. })
    }

    /// Sentence for error messages; the frontend has its own copy for the
    /// dialog list.
    fn describe(&self) -> String {
        match self {
            PrRejectionReason::NotOpen { state } => format!("it is {state}"),
            PrRejectionReason::WrongBase { expected, actual } => {
                format!("it targets {actual}, not {expected}")
            }
            PrRejectionReason::WrongHeadRepo {
                expected,
                actual: Some(actual),
            } => format!(
                "its head branch lives in {actual}, not {}",
                expected.join(" or ")
            ),
            PrRejectionReason::WrongHeadRepo {
                expected,
                actual: None,
            } => format!(
                "its head repository no longer exists (this branch pushes to {})",
                expected.join(" or ")
            ),
        }
    }
}

/// A PR that matched on branch name but failed at least one check.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RejectedPrCandidate {
    pub pr_number: u64,
    pub pr_url: String,
    /// GitHub login of the PR author, so the user can tell a teammate's
    /// same-named PR apart from their own.
    pub author: String,
    pub draft: bool,
    pub reasons: Vec<PrRejectionReason>,
    /// True when every reason is overridable, so the UI can offer to link
    /// the PR anyway via `link_branch_pr`.
    pub linkable: bool,
}

impl RejectedPrCandidate {
    fn new(pr: &git::HeadBranchPr, reasons: Vec<PrRejectionReason>) -> Self {
        let linkable = !reasons.is_empty() && reasons.iter().all(PrRejectionReason::is_overridable);
        RejectedPrCandidate {
            pr_number: pr.number,
            pr_url: pr.url.clone(),
            author: pr.author.clone(),
            draft: pr.draft,
            reasons,
            linkable,
        }
    }
}

/// A PR linked by explicit user choice via `link_branch_pr`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LinkedBranchPr {
    pub pr_number: u64,
    pub pr_url: String,
}

/// Outcome of a detection pass, as returned to the frontend.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PrDetectionResult {
    /// A matching open PR was found and persisted as the branch's PR.
    #[serde(rename_all = "camelCase")]
    Found { pr_number: u64, pr_url: String },
    /// No PR on GitHub has this branch as its head.
    NotFound,
    /// PRs with this head branch exist, but none belongs to this branch.
    Rejected {
        candidates: Vec<RejectedPrCandidate>,
    },
}

/// What a PR must satisfy to be adopted as the branch's PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrExpectations {
    /// Bare base branch name (no `origin/` prefix).
    pub base_ref: String,
    /// `owner/repo` slugs the PR's head may live in. Always the repo itself,
    /// since that is where Staged clones and pushes every branch it creates;
    /// for a fork setup also the fork's `head_repo`, because the branch
    /// imported from the fork PR has its head there.
    pub head_repos: Vec<String>,
}

fn rejection_reasons(pr: &git::HeadBranchPr, expected: &PrExpectations) -> Vec<PrRejectionReason> {
    let mut reasons = Vec::new();

    if !pr.state.eq_ignore_ascii_case("open") {
        reasons.push(PrRejectionReason::NotOpen {
            state: pr.state.to_ascii_lowercase(),
        });
    }

    if pr.base_ref != expected.base_ref {
        reasons.push(PrRejectionReason::WrongBase {
            expected: expected.base_ref.clone(),
            actual: pr.base_ref.clone(),
        });
    }

    // GitHub treats owner/repo names case-insensitively, so a slug typed
    // with different casing is still the same repository.
    let acceptable_head_repo = pr.head_repo.as_deref().is_some_and(|actual| {
        expected
            .head_repos
            .iter()
            .any(|repo| actual.eq_ignore_ascii_case(repo))
    });
    if !acceptable_head_repo {
        reasons.push(PrRejectionReason::WrongHeadRepo {
            expected: expected.head_repos.clone(),
            actual: pr.head_repo.clone(),
        });
    }

    reasons
}

/// Pick the first candidate that satisfies every expectation; when none does,
/// report every candidate with its reasons (in the order GitHub returned
/// them) so the UI can explain what it saw.
pub(crate) fn classify_candidates(
    candidates: &[git::HeadBranchPr],
    expected: &PrExpectations,
) -> PrDetectionResult {
    let mut rejected = Vec::new();

    for pr in candidates {
        let reasons = rejection_reasons(pr, expected);
        if reasons.is_empty() {
            return PrDetectionResult::Found {
                pr_number: pr.number,
                pr_url: pr.url.clone(),
            };
        }
        rejected.push(RejectedPrCandidate::new(pr, reasons));
    }

    if rejected.is_empty() {
        PrDetectionResult::NotFound
    } else {
        PrDetectionResult::Rejected {
            candidates: rejected,
        }
    }
}

/// Find `pr_number` among the PRs whose head is `branch_name` and check it
/// may be linked by hand: every failed check must be overridable.
///
/// The candidate list is re-fetched by the caller rather than trusted from
/// the earlier detection pass, so a PR that was closed in between is caught.
pub(crate) fn pick_candidate_to_link<'a>(
    candidates: &'a [git::HeadBranchPr],
    pr_number: u64,
    expected: &PrExpectations,
    branch_name: &str,
) -> Result<&'a git::HeadBranchPr, String> {
    let pr = candidates
        .iter()
        .find(|pr| pr.number == pr_number)
        .ok_or_else(|| format!("PR #{pr_number} no longer has {branch_name} as its head branch"))?;

    let blocking: Vec<String> = rejection_reasons(pr, expected)
        .iter()
        .filter(|reason| !reason.is_overridable())
        .map(PrRejectionReason::describe)
        .collect();

    if blocking.is_empty() {
        Ok(pr)
    } else {
        Err(format!(
            "PR #{pr_number} cannot be linked to this branch: {}",
            blocking.join("; ")
        ))
    }
}

/// Resolve the repo a branch's PRs are listed in and what one must satisfy
/// to be adopted.
fn branch_pr_expectations(
    store: &Arc<Store>,
    branch: &Branch,
) -> Result<(String, PrExpectations), String> {
    let project = store
        .get_project(&branch.project_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Project not found: {}", branch.project_id))?;

    let (repo_slug, _) = crate::prs::resolve_branch_repo_and_subpath(store, &project, branch)?;

    // Staged clones and pushes to `repo_slug` even for a fork setup, so a PR
    // the user opened from a branch created here has its head there. The
    // branch imported from the fork PR is the exception: its head lives in
    // the fork its own `head_repo` names, so accept that as well when set.
    let mut head_repos = vec![repo_slug.clone()];
    if let Some(fork) = &branch.head_repo {
        if !fork.eq_ignore_ascii_case(&repo_slug) {
            head_repos.push(fork.clone());
        }
    }

    let expected = PrExpectations {
        base_ref: git::branch_name_without_origin(&branch.base_branch).to_string(),
        head_repos,
    };

    Ok((repo_slug, expected))
}

/// Load an unlinked branch. Errors if it already has a PR: the UI only
/// offers detection and linking when it doesn't, so reaching here means the
/// caller's view is stale.
fn load_unlinked_branch(store: &Store, branch_id: &str, action: &str) -> Result<Branch, String> {
    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;

    if let Some(pr_number) = branch.pr_number {
        return Err(format!(
            "Branch is already linked to PR #{pr_number}; nothing to {action}"
        ));
    }

    Ok(branch)
}

/// The branch `load` finds for `branch_id`, with the repo its pull requests
/// live in and what one must look like to be its own: every store read a
/// detection makes before it asks GitHub, in one trip to the blocking pool.
async fn read_branch_and_expectations(
    store: &Arc<Store>,
    branch_id: &str,
    load: impl FnOnce(&Store, &str) -> Result<Branch, String> + Send + 'static,
) -> Result<(Branch, String, PrExpectations), String> {
    let store = Arc::clone(store);
    let branch_id = branch_id.to_string();
    crate::store::store_blocking(move || {
        let branch = load(&store, &branch_id)?;
        let (repo_slug, expected) = branch_pr_expectations(&store, &branch)?;
        Ok((branch, repo_slug, expected))
    })
    .await
    .map_err(|e| format!("reading the branch's pull request expectations failed: {e}"))?
}

/// Link `pr_number` to the branch, on the blocking pool.
async fn write_branch_pr(
    store: &Arc<Store>,
    branch_id: &str,
    pr_number: u64,
    title: Option<&str>,
) -> Result<(), String> {
    let store = Arc::clone(store);
    let branch_id = branch_id.to_string();
    let title = title.map(str::to_string);
    crate::store::store_blocking(move || {
        store
            .update_branch_pr_number(&branch_id, Some(pr_number), title.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("linking the pull request did not finish: {e}"))?
}

/// Link `pr` to the branch and give the branch the base the PR targets.
///
/// For "Link anyway", where the two differ: the user was told the PR targets
/// another base and linked it regardless, so the PR's base is the one the
/// branch has from here on, as for any open PR (see
/// `prs::pr_status::base_to_follow`, which the status poll applies).
/// `seen_base` is the branch's stored base as the PR was checked against it.
/// The base is written only if it is still that
/// ([`Store::update_branch_base_for_pr`]); otherwise the link stands and the
/// next poll compares the PR's base with the base the branch has by then.
/// Bases are compared by name, so a stored `main` is not rewritten as
/// `origin/main`.
///
/// An upstream on the base the branch leaves is dropped first, as by the
/// other two writers of a base (`prs::drop_upstream_on_followed_base`). A
/// branch made by hand from `origin/<base>` tracks that base, which is read
/// as no upstream only while it is the branch's base. Left in place under
/// the pull request's base, it would be read as the branch's name on
/// origin: a push would go to the old base, and the stack would know the
/// branch by that name.
fn link_pr_and_follow_its_base(
    store: &Store,
    branch_id: &str,
    seen_base: &str,
    pr: &git::HeadBranchPr,
) -> Result<bool, String> {
    store
        .update_branch_pr_number(branch_id, Some(pr.number), Some(&pr.title))
        .map_err(|e| e.to_string())?;
    if pr.base_ref.is_empty() || git::branch_name_without_origin(seen_base) == pr.base_ref {
        return Ok(false);
    }
    crate::prs::drop_upstream_on_followed_base(store, branch_id, seen_base);
    store
        .update_branch_base_for_pr(
            branch_id,
            pr.number,
            seen_base,
            &format!("origin/{}", pr.base_ref),
        )
        .map_err(|e| e.to_string())
}

async fn list_head_branch_prs(
    repo_slug: String,
    branch_name: String,
    state: git::PrListState,
    task: &str,
) -> Result<Vec<git::HeadBranchPr>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        git::list_prs_for_head_branch(&repo_slug, &branch_name, state)
    })
    .await
    .map_err(|e| format!("{task} task failed: {e}"))?
    .map_err(|e| e.to_string())
}

/// Open PRs first, then the newest closed/merged ones.
///
/// `gh pr list --head` matches the branch name across every fork, newest
/// first, so with `--state=all` a branch's own open PR can fall outside the
/// limit when the name has a long history (fork contributors opening PRs
/// from `main` or `patch-1`). The open list is fetched on its own so what
/// can be adopted or linked never depends on that history; the all-states
/// list is only consulted when `need_history(open)` says the open PRs alone
/// don't settle the outcome, and contributes just the non-open ones.
async fn list_head_branch_prs_with_history(
    repo_slug: &str,
    branch_name: &str,
    task: &str,
    need_history: impl FnOnce(&[git::HeadBranchPr]) -> bool,
) -> Result<Vec<git::HeadBranchPr>, String> {
    let open = list_head_branch_prs(
        repo_slug.to_string(),
        branch_name.to_string(),
        git::PrListState::Open,
        task,
    )
    .await?;

    if !need_history(&open) {
        return Ok(open);
    }

    let all = list_head_branch_prs(
        repo_slug.to_string(),
        branch_name.to_string(),
        git::PrListState::All,
        task,
    )
    .await?;

    Ok(merge_open_with_history(open, all))
}

/// Append the non-open PRs from `all` to `open`, keeping each list's order.
/// Open PRs are taken from `open` alone: it is the complete list, while
/// `all` is a capped sample that may have missed some of them.
fn merge_open_with_history(
    mut open: Vec<git::HeadBranchPr>,
    all: Vec<git::HeadBranchPr>,
) -> Vec<git::HeadBranchPr> {
    open.extend(
        all.into_iter()
            .filter(|pr| !pr.state.eq_ignore_ascii_case("open")),
    );
    open
}

/// Look up PRs on GitHub whose head is this branch and link the first one
/// that belongs to it.
///
/// Shared by the `detect_branch_pr` command and the web-mode `dispatch()`
/// arm.
pub(crate) async fn detect_branch_pr_impl(
    store: Arc<Store>,
    branch_id: String,
) -> Result<PrDetectionResult, String> {
    let (branch, repo_slug, expected) = read_branch_and_expectations(&store, &branch_id, {
        |store, branch_id| load_unlinked_branch(store, branch_id, "detect")
    })
    .await?;
    // PRs are keyed by the branch on origin the checkout pushes to, which is
    // the PR head rather than the local name for a de-duplicated import.
    let remote_branch = crate::branches::resolve_remote_branch(&store, &branch).await;

    // Closed and merged PRs are never adopted, so they are only fetched when
    // no open PR satisfies the checks and the user needs to be told why.
    let candidates =
        list_head_branch_prs_with_history(&repo_slug, &remote_branch, "detect_branch_pr", |open| {
            !matches!(
                classify_candidates(open, &expected),
                PrDetectionResult::Found { .. }
            )
        })
        .await?;

    let result = classify_candidates(&candidates, &expected);

    if let PrDetectionResult::Found { pr_number, .. } = &result {
        write_branch_pr(
            &store,
            &branch_id,
            *pr_number,
            candidate_title(&candidates, *pr_number),
        )
        .await?;
        log::info!(
            "detect_branch_pr: linked PR #{} in {} to branch_id={}",
            pr_number,
            repo_slug,
            branch_id
        );
    } else {
        log::info!(
            "detect_branch_pr: no matching PR for branch_id={} in {} ({} candidate(s))",
            branch_id,
            repo_slug,
            candidates.len()
        );
    }

    Ok(result)
}

/// User-triggered lookup of a PR Staged didn't create. Persists the PR number
/// on a match; the frontend renders the outcome.
#[tauri::command(rename_all = "camelCase")]
pub async fn detect_branch_pr(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
) -> Result<PrDetectionResult, String> {
    let store = crate::get_store(&store)?;
    detect_branch_pr_impl(store, branch_id).await
}

/// Link a PR that `detect_branch_pr` reported as `linkable`, at the user's
/// request. The PR is looked up again and the checks re-run; only
/// overridable failures (a base mismatch) are waved through.
///
/// Shared by the `link_branch_pr` command and the web-mode `dispatch()` arm.
pub(crate) async fn link_branch_pr_impl(
    store: Arc<Store>,
    branch_id: String,
    pr_number: u64,
) -> Result<LinkedBranchPr, String> {
    let (branch, repo_slug, expected) = read_branch_and_expectations(&store, &branch_id, {
        |store, branch_id| load_unlinked_branch(store, branch_id, "link")
    })
    .await?;
    // PRs are keyed by the branch on origin the checkout pushes to, which is
    // the PR head rather than the local name for a de-duplicated import.
    let remote_branch = crate::branches::resolve_remote_branch(&store, &branch).await;

    // Only an open PR can be linked, but a PR closed since detection should
    // be refused as "closed" rather than "no longer has this head", so the
    // history is consulted when the number isn't among the open PRs.
    let candidates =
        list_head_branch_prs_with_history(&repo_slug, &remote_branch, "link_branch_pr", |open| {
            !open.iter().any(|pr| pr.number == pr_number)
        })
        .await?;

    let pr = pick_candidate_to_link(&candidates, pr_number, &expected, &remote_branch)?;

    // The link and the base it brings: one trip to the blocking pool.
    let base_changed = {
        let store = Arc::clone(&store);
        let branch_id = branch_id.clone();
        let seen_base = branch.base_branch.clone();
        let pr = pr.clone();
        crate::store::store_blocking(move || {
            link_pr_and_follow_its_base(&store, &branch_id, &seen_base, &pr)
        })
        .await
        .map_err(|e| format!("linking the pull request did not finish: {e}"))??
    };
    log::info!(
        "link_branch_pr: linked PR #{} in {} to branch_id={} \
         (PR base {}, branch base was {}, base written: {})",
        pr.number,
        repo_slug,
        branch_id,
        pr.base_ref,
        expected.base_ref,
        base_changed
    );

    Ok(LinkedBranchPr {
        pr_number: pr.number,
        pr_url: pr.url.clone(),
    })
}

/// User-chosen "Link anyway" for a PR detection passed over on its base
/// branch alone. Persists the PR number; the frontend renders the outcome.
#[tauri::command(rename_all = "camelCase")]
pub async fn link_branch_pr(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
    pr_number: u64,
) -> Result<LinkedBranchPr, String> {
    let store = crate::get_store(&store)?;
    link_branch_pr_impl(store, branch_id, pr_number).await
}

/// The title of candidate PR `number`, which the list already carries, so a
/// newly linked branch is searchable by it before the next status poll.
fn candidate_title(candidates: &[git::HeadBranchPr], number: u64) -> Option<&str> {
    candidates
        .iter()
        .find(|pr| pr.number == number)
        .map(|pr| pr.title.as_str())
}

/// The open PR recovery may adopt without asking: only a full match, never
/// one that "Link anyway" would have to override.
fn recoverable_pr(open: &[git::HeadBranchPr], expected: &PrExpectations) -> Option<u64> {
    match classify_candidates(open, expected) {
        PrDetectionResult::Found { pr_number, .. } => Some(pr_number),
        _ => None,
    }
}

/// Silently adopt the branch's open PR if one passes every check.
///
/// Mount-time counterpart to `detect_branch_pr`: same rule, but no near-miss
/// reporting and no override. Only open PRs are listed, since closed and
/// merged ones could never be adopted. Shared by the `recover_branch_pr`
/// command and the web-mode `dispatch()` arm.
pub(crate) async fn recover_branch_pr_impl(
    store: Arc<Store>,
    branch_id: String,
) -> Result<Option<u64>, String> {
    // The branch and what its pull request must look like: one trip to the
    // blocking pool. Every mounted branch card asks, so these reads are not
    // for a runtime worker.
    let read = {
        let store = Arc::clone(&store);
        let branch_id = branch_id.clone();
        crate::store::store_blocking(move || -> Result<_, String> {
            let branch = store
                .get_branch(&branch_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Branch not found: {branch_id}"))?;
            // Recovery is fire-and-forget on mount, so losing a race with
            // another linker is a no-op rather than an error.
            if branch.pr_number.is_some() {
                return Ok(Err(branch.pr_number));
            }
            let (repo_slug, expected) = branch_pr_expectations(&store, &branch)?;
            Ok(Ok((branch, repo_slug, expected)))
        })
        .await
        .map_err(|e| format!("recover_branch_pr read failed: {e}"))??
    };
    let (branch, repo_slug, expected) = match read {
        Ok(read) => read,
        Err(already_linked) => return Ok(already_linked),
    };
    // PRs are keyed by the branch on origin the checkout pushes to, which is
    // the PR head rather than the local name for a de-duplicated import.
    let remote_branch = crate::branches::resolve_remote_branch(&store, &branch).await;

    let open = list_head_branch_prs(
        repo_slug.clone(),
        remote_branch.clone(),
        git::PrListState::Open,
        "recover_branch_pr",
    )
    .await?;

    let Some(pr_number) = recoverable_pr(&open, &expected) else {
        log::info!(
            "recover_branch_pr: nothing adoptable for branch_id={} in {} ({} open candidate(s))",
            branch_id,
            repo_slug,
            open.len()
        );
        return Ok(None);
    };

    write_branch_pr(
        &store,
        &branch_id,
        pr_number,
        candidate_title(&open, pr_number),
    )
    .await?;
    log::info!(
        "recover_branch_pr: recovered PR #{} in {} for branch_id={}",
        pr_number,
        repo_slug,
        branch_id
    );

    Ok(Some(pr_number))
}

/// Look up the branch's PR on GitHub and persist it if one fully matches.
///
/// Called on component mount when `branch.prNumber` is null but the branch
/// has been pushed. Returns the recovered PR number, or None if no PR passes
/// the checks.
#[tauri::command(rename_all = "camelCase")]
pub async fn recover_branch_pr(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
) -> Result<Option<u64>, String> {
    let store = crate::get_store(&store)?;
    recover_branch_pr_impl(store, branch_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A detection's store calls are made for a branch card on screen, so
    /// they are off the runtime's workers and in the foreground lane.
    #[tokio::test]
    async fn a_detections_store_calls_run_on_the_blocking_pool_in_the_foreground_lane() {
        use crate::store::{self, call_watch::assert_offloaded};

        let store = Arc::new(Store::in_memory().unwrap());
        let project = store::Project::new("acme/widgets");
        store.create_project(&project).unwrap();
        let repo = store::ProjectRepo::new(&project.id, "acme/widgets", None).primary();
        store.create_project_repo(&repo, "fix-login").unwrap();
        let branch =
            store::Branch::new(&project.id, "fix-login", "main").with_project_repo(&repo.id);
        store.create_branch(&branch).unwrap();

        let watcher = store.watch_calls();
        let (read, repo_slug, expected) =
            read_branch_and_expectations(&store, &branch.id, |store, branch_id| {
                load_unlinked_branch(store, branch_id, "detect")
            })
            .await
            .unwrap();
        assert_eq!(read.id, branch.id);
        assert_eq!(repo_slug, "acme/widgets");
        assert_eq!(expected.base_ref, "main");
        assert_eq!(expected.head_repos, vec!["acme/widgets".to_string()]);
        let reads = watcher.calls();
        assert_offloaded(&reads, false, "a detection's reads");
        assert!(reads.iter().all(|call| !call.write), "{reads:?}");

        write_branch_pr(&store, &branch.id, 7, Some("Fix login"))
            .await
            .unwrap();
        let write = watcher.calls();
        assert_offloaded(&write, false, "linking the pull request");
        assert!(write.iter().any(|call| call.write), "{write:?}");
        drop(watcher);
        let linked = store.get_branch(&branch.id).unwrap().unwrap();
        assert_eq!(linked.pr_number, Some(7));

        // Linked now, so a second detection is refused by the same read.
        let refused = read_branch_and_expectations(&store, &branch.id, |store, branch_id| {
            load_unlinked_branch(store, branch_id, "detect")
        })
        .await
        .unwrap_err();
        assert!(refused.contains("already linked to PR #7"), "{refused}");
    }

    /// A project with one unlinked branch, `fix-login`, on `base`.
    fn store_with_branch_on(base: &str) -> (Arc<Store>, crate::store::Branch) {
        use crate::store;

        let store = Arc::new(Store::in_memory().unwrap());
        let project = store::Project::new("acme/widgets");
        store.create_project(&project).unwrap();
        let repo = store::ProjectRepo::new(&project.id, "acme/widgets", None).primary();
        store.create_project_repo(&repo, "fix-login").unwrap();
        let branch = store::Branch::new(&project.id, "fix-login", base).with_project_repo(&repo.id);
        store.create_branch(&branch).unwrap();
        (store, branch)
    }

    /// "Link anyway" is offered for a PR that targets another base than the
    /// branch has. Linking it used to write the PR number alone, so Staged
    /// and GitHub disagreed about the base for as long as the link lasted.
    /// The link now brings the PR's base with it.
    #[test]
    fn linking_a_pr_that_targets_another_base_writes_that_base() {
        let (store, branch) = store_with_branch_on("origin/main");
        let candidates = [pr(7, "OPEN", "feature/parent", Some("acme/widgets"))];
        let (_, expected) = branch_pr_expectations(&store, &branch).unwrap();
        // Refused by detection on its base alone, so it may be linked by hand.
        assert_eq!(
            rejection_reasons(&candidates[0], &expected),
            vec![PrRejectionReason::WrongBase {
                expected: "main".to_string(),
                actual: "feature/parent".to_string(),
            }]
        );
        let picked = pick_candidate_to_link(&candidates, 7, &expected, "fix-login").unwrap();

        let base_written =
            link_pr_and_follow_its_base(&store, &branch.id, &branch.base_branch, picked).unwrap();

        assert!(base_written);
        let linked = store.get_branch(&branch.id).unwrap().unwrap();
        assert_eq!(linked.pr_number, Some(7));
        assert_eq!(linked.pr_title.as_deref(), Some("PR 7"));
        assert_eq!(linked.base_branch, "origin/feature/parent");
        // Linked on that base, the PR is now what detection expects.
        let (_, expected) = branch_pr_expectations(&store, &linked).unwrap();
        assert_eq!(expected.base_ref, "feature/parent");
    }

    /// A base is compared by name: a branch stored on a bare `main` already
    /// has the base of a PR that targets `main`, and is not rewritten.
    #[test]
    fn linking_a_pr_on_the_branchs_own_base_leaves_the_base_as_stored() {
        for stored in ["main", "origin/main"] {
            let (store, branch) = store_with_branch_on(stored);

            let base_written = link_pr_and_follow_its_base(
                &store,
                &branch.id,
                &branch.base_branch,
                &pr(7, "OPEN", "main", Some("acme/widgets")),
            )
            .unwrap();

            assert!(!base_written, "{stored}");
            let linked = store.get_branch(&branch.id).unwrap().unwrap();
            assert_eq!(linked.pr_number, Some(7));
            assert_eq!(linked.base_branch, stored);
        }
    }

    /// The PR was checked against the base the branch had when it was read.
    /// A base changed since is newer than that check: the link stands and
    /// the base is left for the status poll to compare with the PR's.
    #[test]
    fn linking_does_not_write_over_a_base_changed_since_the_pr_was_checked() {
        let (store, branch) = store_with_branch_on("origin/main");
        store
            .update_branch_base(&branch.id, "origin/release")
            .unwrap();

        let base_written = link_pr_and_follow_its_base(
            &store,
            &branch.id,
            &branch.base_branch,
            &pr(7, "OPEN", "develop", Some("acme/widgets")),
        )
        .unwrap();

        assert!(!base_written);
        let linked = store.get_branch(&branch.id).unwrap().unwrap();
        assert_eq!(linked.pr_number, Some(7));
        assert_eq!(linked.base_branch, "origin/release");
    }

    /// A scratch checkout on `fix-login` whose upstream is `merge` on
    /// origin, registered as the worktree of `branch`.
    fn worktree_tracking(
        store: &Store,
        branch: &crate::store::Branch,
        merge: &str,
    ) -> crate::test_utils::TempGitRepo {
        let scratch = crate::test_utils::TempGitRepo::new();
        scratch.write_file("a.txt", "one\n");
        scratch.commit("first");
        scratch.run_git(&["checkout", "-b", "fix-login"]);
        scratch.run_git(&["config", "branch.fix-login.remote", "origin"]);
        scratch.run_git(&[
            "config",
            "branch.fix-login.merge",
            &format!("refs/heads/{merge}"),
        ]);
        store
            .create_workdir(
                &crate::store::Workdir::new(&branch.project_id, scratch.path().to_str().unwrap())
                    .with_branch(&branch.id),
            )
            .unwrap();
        scratch
    }

    fn merge_ref(scratch: &crate::test_utils::TempGitRepo) -> Option<String> {
        scratch
            .try_run_git(&["config", "--get", "branch.fix-login.merge"])
            .ok()
            .map(|value| value.trim().to_string())
    }

    /// A branch made by hand with `git checkout -b fix-login origin/main`
    /// tracks `main`. While `main` is its base that entry is read as no
    /// upstream. "Link anyway" then moves the base to the PR's and used to
    /// leave the entry, which from then on named the branch on origin: a
    /// push went to `main`, and the stack knew the branch as `main`. The
    /// other two writers of a base drop it; so does this one.
    #[test]
    fn linking_a_pr_on_another_base_drops_the_upstream_on_the_old_base() {
        let (store, branch) = store_with_branch_on("origin/main");
        let scratch = worktree_tracking(&store, &branch, "main");
        assert_eq!(
            crate::branches::resolve_remote_branch_sync(&store, &branch),
            "fix-login"
        );

        let base_written = link_pr_and_follow_its_base(
            &store,
            &branch.id,
            &branch.base_branch,
            &pr(7, "OPEN", "feature/parent", Some("acme/widgets")),
        )
        .unwrap();

        assert!(base_written);
        let linked = store.get_branch(&branch.id).unwrap().unwrap();
        assert_eq!(linked.base_branch, "origin/feature/parent");
        assert_eq!(merge_ref(&scratch), None);
        // Where a push goes, and the name the stack resolver reads.
        assert_eq!(
            crate::branches::resolve_remote_branch_sync(&store, &linked),
            "fix-login"
        );
    }

    /// Only an upstream on the base the branch leaves is dropped: the
    /// branch's own name on origin is kept, and so is an upstream on the
    /// base when the link writes no base.
    #[test]
    fn linking_a_pr_keeps_any_other_upstream() {
        let (store, branch) = store_with_branch_on("origin/main");
        let scratch = worktree_tracking(&store, &branch, "fix-login-pushed");
        let base_written = link_pr_and_follow_its_base(
            &store,
            &branch.id,
            &branch.base_branch,
            &pr(7, "OPEN", "feature/parent", Some("acme/widgets")),
        )
        .unwrap();
        assert!(base_written);
        assert_eq!(
            merge_ref(&scratch).as_deref(),
            Some("refs/heads/fix-login-pushed")
        );

        let (store, branch) = store_with_branch_on("origin/main");
        let scratch = worktree_tracking(&store, &branch, "main");
        let base_written = link_pr_and_follow_its_base(
            &store,
            &branch.id,
            &branch.base_branch,
            &pr(7, "OPEN", "main", Some("acme/widgets")),
        )
        .unwrap();
        assert!(!base_written);
        assert_eq!(merge_ref(&scratch).as_deref(), Some("refs/heads/main"));
    }

    /// `link_branch_pr` cannot run here, since it asks GitHub. Pin that it
    /// links through the write that brings the base, and that the unprompted
    /// paths, which adopt only a PR already on the branch's base, do not.
    #[test]
    fn only_link_anyway_writes_a_base() {
        let source = include_str!("pr_detection.rs");
        let body = |name: &str| {
            let from = source
                .find(&format!("pub(crate) async fn {name}("))
                .unwrap_or_else(|| panic!("no {name}"));
            &source[from..from + source[from..].find("\n}\n").expect("its end")]
        };

        let link = body("link_branch_pr_impl");
        assert!(link.contains("link_pr_and_follow_its_base("), "{link}");
        assert!(!link.contains("write_branch_pr("), "{link}");
        // The write that brings the base drops a stale upstream first, as
        // the other two writers of a base do.
        let from = source
            .find("\nfn link_pr_and_follow_its_base(")
            .expect("the write");
        let write = &source[from..from + source[from..].find("\n}\n").expect("its end")];
        let drop = write
            .find("drop_upstream_on_followed_base(")
            .expect("the upstream drop");
        let base = write
            .find(".update_branch_base_for_pr(")
            .expect("the base write");
        assert!(drop < base, "{write}");
        for unprompted in ["detect_branch_pr_impl", "recover_branch_pr_impl"] {
            let body = body(unprompted);
            assert!(body.contains("write_branch_pr("), "{unprompted}");
            assert!(!body.contains("update_branch_base"), "{unprompted}");
            assert!(!body.contains("follow_its_base"), "{unprompted}");
        }
    }

    fn pr(number: u64, state: &str, base_ref: &str, head_repo: Option<&str>) -> git::HeadBranchPr {
        git::HeadBranchPr {
            number,
            url: format!("https://github.com/acme/widgets/pull/{number}"),
            state: state.to_string(),
            base_ref: base_ref.to_string(),
            head_repo: head_repo.map(str::to_string),
            draft: false,
            author: "octocat".to_string(),
            title: format!("PR {number}"),
        }
    }

    fn expectations() -> PrExpectations {
        PrExpectations {
            base_ref: "main".to_string(),
            head_repos: vec!["acme/widgets".to_string()],
        }
    }

    /// A project repo imported from a fork PR: branches push to the parent,
    /// but the imported branch's head lives in the fork.
    fn fork_setup_expectations() -> PrExpectations {
        PrExpectations {
            base_ref: "main".to_string(),
            head_repos: vec!["acme/widgets".to_string(), "fork-owner/widgets".to_string()],
        }
    }

    #[test]
    fn empty_candidate_list_is_not_found() {
        assert_eq!(
            classify_candidates(&[], &expectations()),
            PrDetectionResult::NotFound
        );
    }

    #[test]
    fn adopts_first_open_pr_matching_base_and_head_repo() {
        let candidates = [
            pr(7, "MERGED", "main", Some("acme/widgets")),
            pr(9, "OPEN", "main", Some("acme/widgets")),
            pr(11, "OPEN", "main", Some("acme/widgets")),
        ];

        assert_eq!(
            classify_candidates(&candidates, &expectations()),
            PrDetectionResult::Found {
                pr_number: 9,
                pr_url: "https://github.com/acme/widgets/pull/9".to_string(),
            }
        );
    }

    #[test]
    fn history_merge_keeps_open_prs_from_the_open_list_only() {
        // The all-states list is a newest-first sample: it repeats one open
        // PR, missed another (#2), and carries the closed/merged history.
        let open = vec![
            pr(40, "OPEN", "develop", Some("acme/widgets")),
            pr(2, "OPEN", "main", Some("fork/widgets")),
        ];
        let all = vec![
            pr(41, "CLOSED", "main", Some("acme/widgets")),
            pr(40, "OPEN", "develop", Some("acme/widgets")),
            pr(39, "MERGED", "main", Some("acme/widgets")),
        ];

        let merged: Vec<u64> = merge_open_with_history(open, all)
            .iter()
            .map(|pr| pr.number)
            .collect();

        assert_eq!(merged, vec![40, 2, 41, 39]);
    }

    #[test]
    fn head_repo_comparison_ignores_case() {
        let candidates = [pr(3, "OPEN", "main", Some("Acme/Widgets"))];

        assert!(matches!(
            classify_candidates(&candidates, &expectations()),
            PrDetectionResult::Found { pr_number: 3, .. }
        ));
    }

    #[test]
    fn reports_every_reason_for_each_rejected_candidate() {
        // The author and draft flag are passed through untouched so the
        // dialog can show whose PR each candidate is.
        let fork_pr = git::HeadBranchPr {
            author: "fork-owner".to_string(),
            draft: true,
            ..pr(5, "OPEN", "main", Some("fork-owner/widgets"))
        };
        let candidates = [
            pr(4, "CLOSED", "develop", Some("acme/widgets")),
            fork_pr,
            pr(6, "OPEN", "main", None),
        ];

        let result = classify_candidates(&candidates, &expectations());

        assert_eq!(
            result,
            PrDetectionResult::Rejected {
                candidates: vec![
                    RejectedPrCandidate {
                        pr_number: 4,
                        pr_url: "https://github.com/acme/widgets/pull/4".to_string(),
                        author: "octocat".to_string(),
                        draft: false,
                        reasons: vec![
                            PrRejectionReason::NotOpen {
                                state: "closed".to_string()
                            },
                            PrRejectionReason::WrongBase {
                                expected: "main".to_string(),
                                actual: "develop".to_string(),
                            },
                        ],
                        linkable: false,
                    },
                    RejectedPrCandidate {
                        pr_number: 5,
                        pr_url: "https://github.com/acme/widgets/pull/5".to_string(),
                        author: "fork-owner".to_string(),
                        draft: true,
                        reasons: vec![PrRejectionReason::WrongHeadRepo {
                            expected: vec!["acme/widgets".to_string()],
                            actual: Some("fork-owner/widgets".to_string()),
                        }],
                        linkable: false,
                    },
                    RejectedPrCandidate {
                        pr_number: 6,
                        pr_url: "https://github.com/acme/widgets/pull/6".to_string(),
                        author: "octocat".to_string(),
                        draft: false,
                        reasons: vec![PrRejectionReason::WrongHeadRepo {
                            expected: vec!["acme/widgets".to_string()],
                            actual: None,
                        }],
                        linkable: false,
                    },
                ],
            }
        );
    }

    #[test]
    fn only_a_base_mismatch_leaves_a_candidate_linkable() {
        let candidates = [
            pr(4, "OPEN", "develop", Some("acme/widgets")),
            pr(5, "CLOSED", "develop", Some("acme/widgets")),
            pr(6, "OPEN", "develop", Some("fork-owner/widgets")),
        ];

        let PrDetectionResult::Rejected { candidates } =
            classify_candidates(&candidates, &expectations())
        else {
            panic!("expected every candidate to be rejected");
        };

        let linkable: Vec<(u64, bool)> = candidates
            .iter()
            .map(|c| (c.pr_number, c.linkable))
            .collect();
        assert_eq!(linkable, vec![(4, true), (5, false), (6, false)]);
    }

    #[test]
    fn link_accepts_an_open_pr_that_only_differs_on_base() {
        let candidates = [
            pr(4, "OPEN", "develop", Some("acme/widgets")),
            pr(9, "OPEN", "main", Some("acme/widgets")),
        ];

        let picked = pick_candidate_to_link(&candidates, 4, &expectations(), "feature").unwrap();
        assert_eq!(picked.number, 4);
    }

    #[test]
    fn link_also_accepts_a_pr_that_detection_would_have_adopted() {
        // Linking by hand after a stale detection pass should not fail just
        // because GitHub now matches; the PR is simply linked.
        let candidates = [pr(9, "OPEN", "main", Some("acme/widgets"))];

        assert!(pick_candidate_to_link(&candidates, 9, &expectations(), "feature").is_ok());
    }

    #[test]
    fn link_refuses_closed_and_foreign_head_prs() {
        let candidates = [
            pr(4, "MERGED", "develop", Some("acme/widgets")),
            pr(5, "OPEN", "develop", Some("fork-owner/widgets")),
            pr(6, "OPEN", "main", None),
        ];

        let err = pick_candidate_to_link(&candidates, 4, &expectations(), "feature").unwrap_err();
        assert_eq!(err, "PR #4 cannot be linked to this branch: it is merged");

        let err = pick_candidate_to_link(&candidates, 5, &expectations(), "feature").unwrap_err();
        assert_eq!(
            err,
            "PR #5 cannot be linked to this branch: its head branch lives in fork-owner/widgets, not acme/widgets"
        );

        let err = pick_candidate_to_link(&candidates, 6, &expectations(), "feature").unwrap_err();
        assert_eq!(
            err,
            "PR #6 cannot be linked to this branch: its head repository no longer exists (this branch pushes to acme/widgets)"
        );
    }

    #[test]
    fn link_refuses_a_pr_whose_head_is_no_longer_this_branch() {
        let candidates = [pr(4, "OPEN", "develop", Some("acme/widgets"))];

        let err = pick_candidate_to_link(&candidates, 42, &expectations(), "feature").unwrap_err();
        assert_eq!(err, "PR #42 no longer has feature as its head branch");
    }

    #[test]
    fn fork_setup_accepts_heads_in_the_parent_and_the_fork() {
        // A sibling branch created in the project is pushed to the parent;
        // the branch imported from the fork PR has its head in the fork.
        // Both are this project's PRs, so either head repo is accepted.
        let parent_head = [pr(1, "OPEN", "main", Some("acme/widgets"))];
        let fork_head = [pr(2, "OPEN", "main", Some("fork-owner/widgets"))];
        let other_fork = [pr(3, "OPEN", "main", Some("someone-else/widgets"))];

        assert!(matches!(
            classify_candidates(&parent_head, &fork_setup_expectations()),
            PrDetectionResult::Found { pr_number: 1, .. }
        ));
        assert!(matches!(
            classify_candidates(&fork_head, &fork_setup_expectations()),
            PrDetectionResult::Found { pr_number: 2, .. }
        ));
        assert_eq!(
            classify_candidates(&other_fork, &fork_setup_expectations()),
            PrDetectionResult::Rejected {
                candidates: vec![RejectedPrCandidate {
                    pr_number: 3,
                    pr_url: "https://github.com/acme/widgets/pull/3".to_string(),
                    author: "octocat".to_string(),
                    draft: false,
                    reasons: vec![PrRejectionReason::WrongHeadRepo {
                        expected: vec![
                            "acme/widgets".to_string(),
                            "fork-owner/widgets".to_string()
                        ],
                        actual: Some("someone-else/widgets".to_string()),
                    }],
                    linkable: false,
                }],
            }
        );
    }

    #[test]
    fn wrong_head_repo_message_lists_every_acceptable_repo() {
        let candidates = [pr(3, "OPEN", "main", Some("someone-else/widgets"))];

        let err = pick_candidate_to_link(&candidates, 3, &fork_setup_expectations(), "feature")
            .unwrap_err();
        assert_eq!(
            err,
            "PR #3 cannot be linked to this branch: its head branch lives in \
             someone-else/widgets, not acme/widgets or fork-owner/widgets"
        );
    }

    #[test]
    fn recovery_adopts_an_open_pr_matching_base_and_head_repo() {
        let open = [pr(9, "OPEN", "main", Some("acme/widgets"))];

        assert_eq!(recoverable_pr(&open, &expectations()), Some(9));
    }

    #[test]
    fn recovery_skips_an_open_pr_that_only_differs_on_base() {
        // "Link anyway" may override a base mismatch; recovery never does.
        let open = [pr(4, "OPEN", "develop", Some("acme/widgets"))];

        assert_eq!(recoverable_pr(&open, &expectations()), None);
    }

    #[test]
    fn recovery_skips_a_fork_pr_unless_the_fork_is_configured() {
        let open = [
            pr(1, "OPEN", "main", Some("fork-owner/widgets")),
            pr(2, "OPEN", "main", Some("acme/widgets")),
        ];

        // Without a fork setup, a same-named fork PR is someone else's.
        assert_eq!(recoverable_pr(&open, &expectations()), Some(2));

        // With one, the fork's PR comes first in GitHub's order and is
        // adopted; a parent-repo PR on its own is still adopted too.
        assert_eq!(recoverable_pr(&open, &fork_setup_expectations()), Some(1));
        assert_eq!(
            recoverable_pr(&open[1..], &fork_setup_expectations()),
            Some(2)
        );
    }

    #[test]
    fn recovery_never_adopts_closed_or_merged() {
        // Recovery only fetches open PRs, but must stay safe if that changes.
        let candidates = [
            pr(7, "MERGED", "main", Some("acme/widgets")),
            pr(8, "CLOSED", "main", Some("acme/widgets")),
        ];

        assert_eq!(recoverable_pr(&candidates, &expectations()), None);
    }

    /// The frontend switches on `kind` and reads camelCase fields; lock the
    /// wire shape so a serde attribute change can't silently break it.
    #[test]
    fn serializes_with_kind_tags_and_camel_case_fields() {
        let found = PrDetectionResult::Found {
            pr_number: 9,
            pr_url: "https://github.com/acme/widgets/pull/9".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&found).unwrap(),
            serde_json::json!({
                "kind": "found",
                "prNumber": 9,
                "prUrl": "https://github.com/acme/widgets/pull/9",
            })
        );

        assert_eq!(
            serde_json::to_value(PrDetectionResult::NotFound).unwrap(),
            serde_json::json!({ "kind": "notFound" })
        );

        let rejected = PrDetectionResult::Rejected {
            candidates: vec![RejectedPrCandidate {
                pr_number: 4,
                pr_url: "https://github.com/acme/widgets/pull/4".to_string(),
                author: "octocat".to_string(),
                draft: true,
                reasons: vec![
                    PrRejectionReason::NotOpen {
                        state: "merged".to_string(),
                    },
                    PrRejectionReason::WrongBase {
                        expected: "main".to_string(),
                        actual: "develop".to_string(),
                    },
                    PrRejectionReason::WrongHeadRepo {
                        expected: vec!["acme/widgets".to_string()],
                        actual: None,
                    },
                ],
                linkable: false,
            }],
        };
        assert_eq!(
            serde_json::to_value(&rejected).unwrap(),
            serde_json::json!({
                "kind": "rejected",
                "candidates": [{
                    "prNumber": 4,
                    "prUrl": "https://github.com/acme/widgets/pull/4",
                    "author": "octocat",
                    "draft": true,
                    "reasons": [
                        { "kind": "notOpen", "state": "merged" },
                        { "kind": "wrongBase", "expected": "main", "actual": "develop" },
                        { "kind": "wrongHeadRepo", "expected": ["acme/widgets"], "actual": null },
                    ],
                    "linkable": false,
                }],
            })
        );

        let linked = LinkedBranchPr {
            pr_number: 4,
            pr_url: "https://github.com/acme/widgets/pull/4".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&linked).unwrap(),
            serde_json::json!({
                "prNumber": 4,
                "prUrl": "https://github.com/acme/widgets/pull/4",
            })
        );
    }
}
