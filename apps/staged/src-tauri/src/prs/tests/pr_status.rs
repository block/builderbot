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
    use super::super::pr_status::{branches_to_refresh, record_pr_status};
    use crate::store::call_watch::assert_offloaded;
    use crate::store::StoreLane;

    let (store, project, linked) = project_with_a_linked_branch();
    let unlinked = store::Branch::new(&project.id, "no-pr", "main");
    store.create_branch(&unlinked).unwrap();
    let app = mock_app();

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

        let written = record_pr_status(&store, app.handle(), &linked.id, 7, open_pr_status(), lane)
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
            "crate::prs::record_pr_status(\n"
        ),
        "Foreground"
    );
}

// =============================================================================
// The status write and its event
// =============================================================================

fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
    tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app")
}

/// A project with one branch that links pull request #7.
fn project_with_a_linked_branch() -> (Arc<Store>, store::Project, store::Branch) {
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
    (store, project, linked)
}

/// Every `pr-status-changed` payload the app emits from here on.
fn status_events(
    app: &tauri::App<tauri::test::MockRuntime>,
) -> Arc<std::sync::Mutex<Vec<serde_json::Value>>> {
    use tauri::Listener;

    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    app.handle().listen_any(
        super::super::pr_status::PR_STATUS_CHANGED_EVENT,
        move |event| {
            seen.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        },
    );
    events
}

/// A status whose checks failed: what only the event tells a client.
fn failing_pr_status() -> git::PrStatus {
    serde_json::from_value(serde_json::json!({
        "state": "OPEN",
        "isDraft": false,
        "mergeable": "MERGEABLE",
        "reviewDecision": null,
        "checksSummary": { "total": 2, "passed": 1, "failed": 1, "pending": 0, "state": "FAILURE" },
        "headSha": "abc123",
        "failedChecks": [{ "name": "lint", "state": "FAILURE", "detailsUrl": null }],
        "title": "Fix login",
    }))
    .unwrap()
}

/// A web arm is dropped when its browser disconnects, and stops being
/// polled where it stands. One waiting on the status write stood before the
/// event, so the row was written and no client was told which checks
/// failed. The event belongs to the write: a request that goes away while
/// the write is pending leaves both done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_written_for_a_request_that_went_away_is_still_announced() {
    use super::super::pr_status::record_pr_status;
    use crate::store::StoreLane;
    use std::time::{Duration, Instant};

    let (store, _project, linked) = project_with_a_linked_branch();
    let app = mock_app();
    let events = status_events(&app);

    // The store is busy with another write, so this one is pending.
    let busy = store.hold_connection();
    let mut request = Box::pin(record_pr_status(
        &store,
        app.handle(),
        &linked.id,
        7,
        failing_pr_status(),
        StoreLane::Foreground,
    ));
    let waited = Instant::now();
    while store.connection_waiters() == 0 {
        assert!(
            waited.elapsed() < Duration::from_secs(30),
            "the status write never reached the store"
        );
        tokio::select! {
            biased;
            _ = &mut request => panic!("the write finished with the store held"),
            () = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
    }
    assert!(events.lock().unwrap().is_empty());

    // The browser disconnects: the arm, and this future with it, is dropped
    // and never polled again. Then the store frees up.
    drop(request);
    drop(busy);

    let waited = Instant::now();
    while events.lock().unwrap().is_empty() {
        assert!(
            waited.elapsed() < Duration::from_secs(30),
            "the status was written for nobody: no event was sent"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let events = std::mem::take(&mut *events.lock().unwrap());
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["branchId"], linked.id);
    assert_eq!(events[0]["prChecksStatus"], "FAILURE");
    assert_eq!(events[0]["failedChecks"][0]["name"], "lint");
    let cached = store.get_branch(&linked.id).unwrap().unwrap();
    assert_eq!(cached.pr_checks_status.as_deref(), Some("FAILURE"));
}

/// Awaited to its end, the write is announced once, with the row already
/// written when a listener hears of it; and a status fetched for a pull
/// request the branch no longer links is neither written nor announced.
#[tokio::test]
async fn a_status_is_announced_once_it_is_written_and_only_then() {
    use super::super::pr_status::record_pr_status;
    use crate::store::StoreLane;
    use tauri::Listener;

    let (store, _project, linked) = project_with_a_linked_branch();
    let app = mock_app();
    let events = status_events(&app);
    let written_when_heard = Arc::new(std::sync::Mutex::new(Vec::new()));
    app.handle()
        .listen_any(super::super::pr_status::PR_STATUS_CHANGED_EVENT, {
            let store = Arc::clone(&store);
            let branch_id = linked.id.clone();
            let written_when_heard = Arc::clone(&written_when_heard);
            move |_| {
                let branch = store.get_branch(&branch_id).unwrap().unwrap();
                written_when_heard.lock().unwrap().push(branch.pr_state);
            }
        });

    // Fetched for #8, which the branch does not link.
    let written = record_pr_status(
        &store,
        app.handle(),
        &linked.id,
        8,
        open_pr_status(),
        StoreLane::Foreground,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!written);
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(
        store.get_branch(&linked.id).unwrap().unwrap().pr_state,
        None
    );

    let written = record_pr_status(
        &store,
        app.handle(),
        &linked.id,
        7,
        open_pr_status(),
        StoreLane::Foreground,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(written);
    let events = std::mem::take(&mut *events.lock().unwrap());
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["branchId"], linked.id);
    assert_eq!(events[0]["prState"], "OPEN");
    assert_eq!(events[0]["prMergeable"], true);
    assert_eq!(events[0]["prHeadSha"], "abc123");
    assert_eq!(
        *written_when_heard.lock().unwrap(),
        vec![Some("OPEN".to_string())]
    );
}

/// The refreshes that have an `AppHandle` to emit with cannot run here, so
/// pin where each sends the event from: nowhere of its own. The single
/// refresh (the command, the web `refresh_pr_status` arm and a finished PR
/// session), the project refresh and the web `refresh_all_pr_statuses` arm
/// all record through `record_pr_status`, the one place the event is named.
#[test]
fn every_refresh_announces_a_status_from_the_handoff_that_wrote_it() {
    let source = include_str!("../pr_status.rs");
    let event = "PR_STATUS_CHANGED_EVENT";
    let record = source
        .find("pub(crate) async fn record_pr_status")
        .expect("record_pr_status");
    let record_end = record
        + source[record..]
            .find("\n}\n")
            .expect("the end of record_pr_status");
    let handoff = record
        + source[record..record_end]
            .find("lane.run(")
            .expect("the handoff");
    let awaited = record
        + source[record..record_end]
            .rfind(".await")
            .expect("the await");
    let emits: Vec<_> = source.match_indices("emit_to_all(").collect();
    let status_emits: Vec<_> = emits
        .iter()
        .filter(|(at, _)| {
            source[*at..]
                .lines()
                .take(3)
                .any(|line| line.contains(event))
        })
        .collect();
    assert_eq!(
        status_emits.len(),
        1,
        "one place sends the status event: {status_emits:?}"
    );
    let emit = status_emits[0].0;
    assert!(
        handoff < emit && emit < awaited,
        "the event is sent inside the handoff, before its await"
    );
    assert!(
        !source.contains("\"pr-status-changed\","),
        "the event is named by {event} alone"
    );
    for caller in [
        "pub(crate) async fn refresh_pr_status_impl",
        "pub(crate) async fn refresh_project_pr_statuses",
    ] {
        let from = source.find(caller).unwrap_or_else(|| panic!("no {caller}"));
        let body = &source[from..from + source[from..].find("\n}\n").expect("its end")];
        assert!(body.contains("record_pr_status("), "{caller}");
    }

    let web = include_str!("../../web_server.rs");
    let arm = {
        let from = web
            .find("\"refresh_all_pr_statuses\" =>")
            .expect("the web arm");
        let to = from
            + web[from..]
                .find("emit_to_all(app_handle, \"pr-statuses-refreshed\"")
                .expect("the arm's last event");
        &web[from..to]
    };
    assert!(arm.contains("crate::prs::record_pr_status("), "{arm}");
    assert!(!arm.contains("emit_to_all("), "{arm}");
    let single = {
        let from = web.find("\"refresh_pr_status\" =>").expect("the web arm");
        &web[from..from + web[from..].find("Ok(Value::Null)").expect("its end")]
    };
    assert!(
        single.contains("crate::prs::refresh_pr_status_impl("),
        "{single}"
    );
    assert!(!single.contains("emit_to_all("), "{single}");
}
