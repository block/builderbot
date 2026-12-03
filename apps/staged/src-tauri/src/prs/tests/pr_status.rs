//! Collecting a project's per-branch PR status refreshes.

use super::*;

fn branch_task(outcome: BranchRefresh) -> tokio::task::JoinHandle<Result<BranchRefresh, String>> {
    tokio::spawn(async move { Ok(outcome) })
}

#[tokio::test]
async fn collect_branch_refresh_results_tolerates_partial_task_failure() {
    let tasks = vec![
        branch_task(BranchRefresh::Refreshed),
        tokio::spawn(async {
            panic!("simulated branch task panic");
            #[allow(unreachable_code)]
            Ok::<BranchRefresh, String>(BranchRefresh::Refreshed)
        }),
        branch_task(BranchRefresh::Failed),
    ];

    let refreshed_count = collect_branch_refresh_results(tasks).await.unwrap();

    assert_eq!(refreshed_count, 1);
}

#[tokio::test]
async fn collect_branch_refresh_results_fails_when_all_tasks_fail() {
    let tasks = vec![
        tokio::spawn(async {
            Err::<BranchRefresh, String>("simulated semaphore failure".to_string())
        }),
        tokio::spawn(async {
            panic!("simulated branch task panic");
            #[allow(unreachable_code)]
            Ok::<BranchRefresh, String>(BranchRefresh::Refreshed)
        }),
    ];

    let err = collect_branch_refresh_results(tasks).await.unwrap_err();

    assert!(err.contains("all PR status refresh tasks failed"));
    assert!(err.contains("simulated semaphore failure"));
}

#[tokio::test]
async fn collect_branch_refresh_results_fails_when_all_branches_fail() {
    let tasks = vec![
        branch_task(BranchRefresh::Failed),
        branch_task(BranchRefresh::Failed),
    ];

    let err = collect_branch_refresh_results(tasks).await.unwrap_err();

    assert!(err.contains("all PR status refresh tasks failed"));
    assert!(err.contains("2 branch refreshes failed"));
}

#[tokio::test]
async fn collect_branch_refresh_results_does_not_fail_a_skipped_write() {
    // Every PR branch relinked or unlinked mid-poll: nothing refreshed,
    // but nothing failed either, so the poll scheduler records a success.
    let tasks = vec![
        branch_task(BranchRefresh::Skipped),
        branch_task(BranchRefresh::Skipped),
    ];
    assert_eq!(collect_branch_refresh_results(tasks).await.unwrap(), 0);

    // Alongside a refresh it isn't counted as one.
    let tasks = vec![
        branch_task(BranchRefresh::Refreshed),
        branch_task(BranchRefresh::Skipped),
    ];
    assert_eq!(collect_branch_refresh_results(tasks).await.unwrap(), 1);

    // Alongside a failure, only the failure is reported.
    let tasks = vec![
        branch_task(BranchRefresh::Skipped),
        branch_task(BranchRefresh::Failed),
    ];
    let err = collect_branch_refresh_results(tasks).await.unwrap_err();
    assert!(err.contains("1 branch refreshes failed"));
}

// =============================================================================
// Where a project refresh's store calls run
// =============================================================================

fn open_pr_status() -> git::PrStatus {
    serde_json::from_value(serde_json::json!({
        "state": "OPEN",
        "isDraft": false,
        "mergeable": "MERGEABLE",
        "reviewDecision": null,
        "checksSummary": { "total": 1, "passed": 1, "failed": 0, "pending": 0, "state": "SUCCESS" },
        "headSha": "abc123",
        "failedChecks": [],
        "title": "Fix login",
    }))
    .unwrap()
}

/// A project refresh reads its branches and caches each status through the
/// lane its caller names, on the blocking pool either way: the poll
/// scheduler's in the background lane, a user's in the foreground one.
#[tokio::test]
async fn a_project_refresh_reads_and_writes_in_the_lane_it_is_given() {
    use super::super::pr_status::{branches_to_refresh, write_pr_status};
    use crate::store::call_watch::assert_offloaded;
    use crate::store::StoreLane;

    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("owner/widgets");
    store.create_project(&project).unwrap();
    let repo = store::ProjectRepo::new(&project.id, "owner/widgets", "fix-login", None).primary();
    store.create_project_repo(&repo).unwrap();
    let linked = store::Branch::new(&project.id, "fix-login", "main").with_project_repo(&repo.id);
    store.create_branch(&linked).unwrap();
    store
        .update_branch_pr_number(&linked.id, Some(7), Some("Fix login"))
        .unwrap();
    let unlinked = store::Branch::new(&project.id, "no-pr", "main").with_project_repo(&repo.id);
    store.create_branch(&unlinked).unwrap();

    for lane in [StoreLane::Background, StoreLane::Foreground] {
        let background = lane == StoreLane::Background;
        let watcher = store.watch_calls();

        let branches = lane
            .run({
                let store = Arc::clone(&store);
                let project_id = project.id.clone();
                move || branches_to_refresh(&store, &project_id)
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(branches.len(), 1, "only the branch that links a PR");
        assert_eq!(branches[0].branch_id, linked.id);
        assert_eq!(branches[0].pr_number, 7);
        assert_eq!(branches[0].github_repo, "owner/widgets");
        let reads = watcher.calls();
        assert_offloaded(&reads, background, "a project refresh's reads");
        assert!(reads.iter().all(|call| !call.write), "{reads:?}");

        let written = write_pr_status(&store, &linked.id, 7, &open_pr_status(), lane)
            .await
            .unwrap()
            .unwrap();
        assert!(written, "the branch still links #7");
        let write = watcher.calls();
        assert_offloaded(&write, background, "a project refresh's status write");
        assert!(write.iter().any(|call| call.write), "{write:?}");
    }

    let cached = store.get_branch(&linked.id).unwrap().unwrap();
    assert_eq!(cached.pr_state.as_deref(), Some("OPEN"));
}

/// The lane is the caller's to name, and only the poll scheduler, which
/// nobody waits on, names the background one.
#[test]
fn only_the_poll_scheduler_refreshes_in_the_background_lane() {
    fn lane_of<'a>(source: &'a str, call: &str) -> &'a str {
        let from = source.find(call).unwrap_or_else(|| panic!("no {call}"));
        let call = &source[from..];
        let end = call.find(".await").expect("the call is awaited");
        let call = &call[..end];
        let lane = call.find("StoreLane::").expect("the call names a lane");
        let name = &call[lane + "StoreLane::".len()..];
        &name[..name.find(',').expect("the lane is an argument")]
    }

    assert_eq!(
        lane_of(
            include_str!("../../pr_poll_scheduler.rs"),
            "crate::prs::refresh_project_pr_statuses(\n"
        ),
        "Background"
    );
    assert_eq!(
        lane_of(
            include_str!("../commands.rs"),
            "    refresh_project_pr_statuses(\n"
        ),
        "Foreground"
    );
    assert_eq!(
        lane_of(
            include_str!("../../web_server.rs"),
            "crate::prs::write_pr_status(\n"
        ),
        "Foreground"
    );
}
