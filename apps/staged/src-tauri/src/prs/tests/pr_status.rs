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
        assert_eq!(branches[0].base_branch, "main", "the base as stored");
        let reads = watcher.calls();
        assert_offloaded(&reads, background, "a project refresh's reads");
        assert!(reads.iter().all(|call| !call.write), "{reads:?}");

        let written = record_pr_status(
            &store,
            app.handle(),
            &linked.id,
            7,
            &branches[0].base_branch,
            open_pr_status(),
            lane,
        )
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

/// A project with one branch that links pull request #7.
fn project_with_a_linked_branch() -> (Arc<Store>, store::Project, store::Branch) {
    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("owner/widgets");
    store.create_project(&project).unwrap();
    let repo = store::ProjectRepo::new(&project.id, "owner/widgets", None).primary();
    store.create_project_repo(&repo, "fix-login").unwrap();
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
        &linked.base_branch,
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
        &linked.base_branch,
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
        &linked.base_branch,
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

// =============================================================================
// The base follows the pull request on GitHub
// =============================================================================

use super::super::pr_status::{base_to_follow, BASE_CHANGE_FROM_GITHUB, BRANCH_BASE_CHANGED_EVENT};

/// A fetched status in `state` whose pull request targets `base_ref`.
fn pr_status_on(state: &str, base_ref: Option<&str>) -> git::PrStatus {
    serde_json::from_value(serde_json::json!({
        "state": state,
        "isDraft": false,
        "mergeable": "MERGEABLE",
        "reviewDecision": null,
        "checksSummary": { "total": 1, "passed": 1, "failed": 0, "pending": 0, "state": "SUCCESS" },
        "headSha": "abc123",
        "failedChecks": [],
        "title": "Fix login",
        "baseRef": base_ref,
    }))
    .unwrap()
}

/// A project with a branch stacked on `feat-a` that links pull request #7,
/// and the store's change feed, drained.
fn stacked_branch_with_a_pr() -> (
    Arc<Store>,
    store::Branch,
    tokio::sync::broadcast::Receiver<store::StoreChange>,
) {
    let (tx, mut rx) = tokio::sync::broadcast::channel(64);
    let store = Arc::new(Store::in_memory().unwrap().with_change_sender(tx));
    let project = store::Project::new("owner/widgets");
    store.create_project(&project).unwrap();
    let repo = store::ProjectRepo::new(&project.id, "owner/widgets", None).primary();
    store.create_project_repo(&repo, "feat-a").unwrap();
    let child =
        store::Branch::new(&project.id, "feat-b", "origin/feat-a").with_project_repo(&repo.id);
    store.create_branch(&child).unwrap();
    store
        .update_branch_pr_number(&child.id, Some(7), Some("Fix login"))
        .unwrap();
    while rx.try_recv().is_ok() {}
    (store, child, rx)
}

/// Every `branch-base-changed` payload the app emits from here on.
fn base_events(
    app: &tauri::App<tauri::test::MockRuntime>,
) -> Arc<std::sync::Mutex<Vec<serde_json::Value>>> {
    use tauri::Listener;

    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    app.handle()
        .listen_any(BRANCH_BASE_CHANGED_EVENT, move |event| {
            seen.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });
    events
}

/// What the change feed carries for a write to `branch`.
fn branch_change(branch: &store::Branch) -> store::StoreChange {
    store::StoreChange::Branch {
        branch_id: branch.id.clone(),
        project_id: Some(branch.project_id.clone()),
    }
}

fn stored_base(store: &Store, branch_id: &str) -> String {
    store.get_branch(branch_id).unwrap().unwrap().base_branch
}

/// Record `status`, fetched for pull request `pr_number` by a caller that
/// read `seen_base` as the branch's base before it asked GitHub.
async fn record(
    store: &Arc<Store>,
    app: &tauri::App<tauri::test::MockRuntime>,
    branch_id: &str,
    pr_number: u64,
    seen_base: &str,
    status: git::PrStatus,
) -> bool {
    super::super::pr_status::record_pr_status(
        store,
        app.handle(),
        branch_id,
        pr_number,
        seen_base,
        status,
        store::StoreLane::Foreground,
    )
    .await
    .unwrap()
    .unwrap()
}

/// GitHub's base wins while the pull request is open, and only then. The
/// stored base is compared by name, whichever spelling the row has.
#[test]
fn the_base_to_follow_is_an_open_pull_requests_other_base() {
    let open_on = |base: &str| pr_status_on("OPEN", Some(base));

    // Another base: followed, as the `origin/` ref the store keeps.
    assert_eq!(
        base_to_follow(&open_on("main"), "origin/feat-a").as_deref(),
        Some("origin/main")
    );
    assert_eq!(
        base_to_follow(&open_on("feature/parent"), "main").as_deref(),
        Some("origin/feature/parent")
    );

    // The base it has, under either spelling: nothing to write. A row on a
    // bare `main` is not rewritten as `origin/main`.
    assert_eq!(base_to_follow(&open_on("main"), "origin/main"), None);
    assert_eq!(base_to_follow(&open_on("main"), "main"), None);
    // Names are compared whole and with their case, as git has them.
    assert_eq!(
        base_to_follow(&open_on("Main"), "origin/main").as_deref(),
        Some("origin/Main")
    );

    // A merged or closed pull request's base is history.
    for state in ["MERGED", "CLOSED"] {
        assert_eq!(
            base_to_follow(&pr_status_on(state, Some("main")), "origin/feat-a"),
            None,
            "{state}"
        );
    }
    // A fetch that named no base says nothing about it.
    assert_eq!(
        base_to_follow(&pr_status_on("OPEN", None), "origin/feat-a"),
        None
    );
}

/// The case the poll exists for: the parent merged, its branch was deleted
/// and GitHub retargeted the child's pull request to `main`. The stored
/// base follows, the branch list is told to refetch, and the change is
/// announced with what it was and what it is.
#[tokio::test]
async fn an_open_pull_request_on_another_base_moves_the_base_and_announces_it() {
    let (store, child, mut rx) = stacked_branch_with_a_pr();
    let app = mock_app();
    let base_events = base_events(&app);
    let status_events = status_events(&app);

    let written = record(
        &store,
        &app,
        &child.id,
        7,
        &child.base_branch,
        pr_status_on("OPEN", Some("main")),
    )
    .await;

    assert!(written);
    assert_eq!(stored_base(&store, &child.id), "origin/main");
    let events = std::mem::take(&mut *base_events.lock().unwrap());
    assert_eq!(
        events,
        vec![serde_json::json!({
            "branchId": child.id,
            "prNumber": 7,
            "from": "feat-a",
            "to": "main",
            "source": BASE_CHANGE_FROM_GITHUB,
        })]
    );
    // The status is cached and announced as for any fetch.
    assert_eq!(status_events.lock().unwrap().len(), 1);
    let cached = store.get_branch(&child.id).unwrap().unwrap();
    assert_eq!(cached.pr_state.as_deref(), Some("OPEN"));
    // Both writes publish the branch, which is what refetches the list, the
    // diff and the timeline.
    assert_eq!(rx.try_recv().unwrap(), branch_change(&child));
    assert_eq!(rx.try_recv().unwrap(), branch_change(&child));
    assert!(rx.try_recv().is_err());

    // The next poll reads the new base and finds GitHub agrees: silence.
    let written = record(
        &store,
        &app,
        &child.id,
        7,
        "origin/main",
        pr_status_on("OPEN", Some("main")),
    )
    .await;
    assert!(written);
    assert!(base_events.lock().unwrap().is_empty());
    assert!(rx.try_recv().is_err());
}

/// The steady state of every poll: GitHub names the base the branch has.
/// Nothing is written to the base, no event is sent, and once the status
/// itself has settled the change feed stays silent, so no window drops its
/// caches for a poll that found nothing new.
#[tokio::test]
async fn an_unchanged_base_writes_and_publishes_nothing() {
    let (store, child, mut rx) = stacked_branch_with_a_pr();
    let app = mock_app();
    let base_events = base_events(&app);

    // The first fetch moves the status fields off their defaults.
    assert!(
        record(
            &store,
            &app,
            &child.id,
            7,
            &child.base_branch,
            pr_status_on("OPEN", Some("feat-a")),
        )
        .await
    );
    assert_eq!(rx.try_recv().unwrap(), branch_change(&child));
    assert!(rx.try_recv().is_err());
    let before = store.get_branch(&child.id).unwrap().unwrap();

    for _ in 0..2 {
        assert!(
            record(
                &store,
                &app,
                &child.id,
                7,
                &child.base_branch,
                pr_status_on("OPEN", Some("feat-a")),
            )
            .await
        );
    }

    assert!(
        rx.try_recv().is_err(),
        "an unchanged poll publishes nothing"
    );
    assert!(base_events.lock().unwrap().is_empty());
    let after = store.get_branch(&child.id).unwrap().unwrap();
    assert_eq!(after.base_branch, before.base_branch);
    assert_eq!(after.base_branch, "origin/feat-a");

    // A row that has the bare spelling of the base is left as it is.
    store.update_branch_base(&child.id, "feat-a").unwrap();
    while rx.try_recv().is_ok() {}
    assert!(
        record(
            &store,
            &app,
            &child.id,
            7,
            "feat-a",
            pr_status_on("OPEN", Some("feat-a")),
        )
        .await
    );
    assert_eq!(stored_base(&store, &child.id), "feat-a");
    assert!(rx.try_recv().is_err());
    assert!(base_events.lock().unwrap().is_empty());
}

/// A merged pull request still names the branch it was merged into, and a
/// closed one the branch it targeted. Neither is the branch's base any
/// more: the stored base is the one that counts once the pull request is
/// not open.
#[tokio::test]
async fn a_merged_or_closed_pull_request_does_not_move_the_base() {
    for state in ["MERGED", "CLOSED"] {
        let (store, child, _rx) = stacked_branch_with_a_pr();
        let app = mock_app();
        let base_events = base_events(&app);

        let written = record(
            &store,
            &app,
            &child.id,
            7,
            &child.base_branch,
            pr_status_on(state, Some("main")),
        )
        .await;

        assert!(written, "{state}: the status is still cached");
        let cached = store.get_branch(&child.id).unwrap().unwrap();
        assert_eq!(cached.pr_state.as_deref(), Some(state));
        assert_eq!(cached.base_branch, "origin/feat-a", "{state}");
        assert!(base_events.lock().unwrap().is_empty(), "{state}");
    }
}

/// A poll reads the branch linked to #7 and, while `gh` answers, the branch
/// is linked to #8. The late answer is about a pull request the branch no
/// longer has, so its base is not this branch's base.
#[tokio::test]
async fn a_base_fetched_for_a_relinked_pull_request_is_not_written() {
    let (store, child, mut rx) = stacked_branch_with_a_pr();
    let app = mock_app();
    let base_events = base_events(&app);
    let status_events = status_events(&app);

    store
        .update_branch_pr_number(&child.id, Some(8), Some("Add metrics"))
        .unwrap();
    while rx.try_recv().is_ok() {}
    let written = record(
        &store,
        &app,
        &child.id,
        7,
        &child.base_branch,
        pr_status_on("OPEN", Some("main")),
    )
    .await;

    assert!(!written);
    assert_eq!(stored_base(&store, &child.id), "origin/feat-a");
    assert!(base_events.lock().unwrap().is_empty());
    assert!(status_events.lock().unwrap().is_empty());
    assert!(rx.try_recv().is_err());

    // Unlinked during the fetch: the same.
    store
        .update_branch_pr_number(&child.id, None, None)
        .unwrap();
    while rx.try_recv().is_ok() {}
    let written = record(
        &store,
        &app,
        &child.id,
        8,
        &child.base_branch,
        pr_status_on("OPEN", Some("main")),
    )
    .await;
    assert!(!written);
    assert_eq!(stored_base(&store, &child.id), "origin/feat-a");
    assert!(base_events.lock().unwrap().is_empty());
    assert!(rx.try_recv().is_err());
}

/// A poll reads the base as `feat-a` and, while `gh` answers, the base is
/// changed in Staged. GitHub's answer was compared against a base the
/// branch no longer has, and the change made here is the newer of the two,
/// so it is not put back. The status, which is still this pull request's,
/// is cached as usual.
#[tokio::test]
async fn a_base_changed_during_the_fetch_is_not_overwritten() {
    let (store, child, mut rx) = stacked_branch_with_a_pr();
    let app = mock_app();
    let base_events = base_events(&app);

    store
        .update_branch_base(&child.id, "origin/release")
        .unwrap();
    while rx.try_recv().is_ok() {}
    let written = record(
        &store,
        &app,
        &child.id,
        7,
        // What the poll read before the change.
        &child.base_branch,
        pr_status_on("OPEN", Some("main")),
    )
    .await;

    assert!(written, "the status is cached");
    let cached = store.get_branch(&child.id).unwrap().unwrap();
    assert_eq!(cached.pr_state.as_deref(), Some("OPEN"));
    assert_eq!(cached.base_branch, "origin/release");
    assert!(base_events.lock().unwrap().is_empty());
    // One publish, for the status. None for a base that was not written.
    assert_eq!(rx.try_recv().unwrap(), branch_change(&child));
    assert!(rx.try_recv().is_err());

    // The next poll reads the base as it is now and follows GitHub from it.
    let written = record(
        &store,
        &app,
        &child.id,
        7,
        "origin/release",
        pr_status_on("OPEN", Some("main")),
    )
    .await;
    assert!(written);
    assert_eq!(stored_base(&store, &child.id), "origin/main");
    let events = std::mem::take(&mut *base_events.lock().unwrap());
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["from"], "release");
    assert_eq!(events[0]["to"], "main");
}

/// Every refresh hands `record_pr_status` the base it read before it asked
/// GitHub, and the base is followed and announced inside the handoff that
/// wrote the status, for the reason the status event is: a caller dropped
/// while the write is pending must not leave a base moved and unannounced.
#[test]
fn every_refresh_follows_the_base_it_read_before_the_fetch() {
    let source = include_str!("../pr_status.rs");
    let record = source
        .find("pub(crate) async fn record_pr_status")
        .expect("record_pr_status");
    let record_end = record
        + source[record..]
            .find("\n}\n")
            .expect("the end of record_pr_status");
    let body = &source[record..record_end];
    let handoff = body.find("lane.run(").expect("the handoff");
    let awaited = body.rfind(".await").expect("the await");
    let follow = body.find("follow_base(").expect("the base write");
    let status_write = body
        .find("store.update_branch_pr_status(")
        .expect("the status write");
    assert!(
        handoff < status_write && status_write < follow && follow < awaited,
        "the base follows the status write, inside the handoff"
    );
    assert_eq!(
        source.matches("BRANCH_BASE_CHANGED_EVENT,").count(),
        1,
        "one place sends the base event"
    );
    assert!(
        !source.contains("\"branch-base-changed\","),
        "the event is named by BRANCH_BASE_CHANGED_EVENT alone"
    );

    // The single refresh reads the base with the pull request number, in
    // the read it makes before the fetch.
    let single = {
        let from = source
            .find("pub(crate) async fn refresh_pr_status_impl")
            .expect("refresh_pr_status_impl");
        &source[from..from + source[from..].find("\n}\n").expect("its end")]
    };
    let read = single
        .find("Ok((pr_number, github_repo, branch.base_branch))")
        .expect("the base is read with the pull request number");
    let fetch = single
        .find("git::fetch_pr_status_for_repo(")
        .expect("the fetch");
    assert!(read < fetch);
    assert!(single.contains("&seen_base,"), "{single}");

    // The project refreshes take it from `branches_to_refresh`, which reads
    // every branch before any fetch starts.
    let project = {
        let from = source
            .find("pub(crate) async fn refresh_project_pr_statuses")
            .expect("refresh_project_pr_statuses");
        &source[from..from + source[from..].find("\n}\n").expect("its end")]
    };
    assert!(project.contains("&base_branch,"), "{project}");
    let web = include_str!("../../web_server.rs");
    let arm = {
        let from = web
            .find("\"refresh_all_pr_statuses\" =>")
            .expect("the web arm");
        &web[from..from
            + web[from..]
                .find("emit_to_all(app_handle, \"pr-statuses-refreshed\"")
                .expect("the arm's last event")]
    };
    assert!(arm.contains("&base_branch,"), "{arm}");
}

// =============================================================================
// A merged pull request and the ones stacked on it
// =============================================================================

use super::super::pr_status::{live_pull_request, stacked_pull_requests};
use crate::pr_poll_scheduler::PrPollScheduler;

/// A project whose `feat-a` links pull request #5, with the poll scheduler
/// the app manages. Children are added per test with [`stacked_on`].
fn parent_with_a_pr() -> (
    Arc<Store>,
    store::ProjectRepo,
    store::Branch,
    tauri::App<tauri::test::MockRuntime>,
    Arc<PrPollScheduler>,
) {
    use tauri::Manager;

    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("owner/widgets");
    store.create_project(&project).unwrap();
    let repo = store::ProjectRepo::new(&project.id, "owner/widgets", None).primary();
    store.create_project_repo(&repo, "feat-a").unwrap();
    let parent =
        store::Branch::new(&project.id, "feat-a", "origin/main").with_project_repo(&repo.id);
    store.create_branch(&parent).unwrap();
    store
        .update_branch_pr_number(&parent.id, Some(5), Some("Parent"))
        .unwrap();
    let app = mock_app();
    let scheduler = Arc::new(PrPollScheduler::new());
    app.manage(Arc::clone(&scheduler));
    (store, repo, parent, app, scheduler)
}

/// Write a branch based on `base`, with pull request `pr` if given.
fn stacked_on(
    store: &Store,
    repo: &store::ProjectRepo,
    name: &str,
    base: &str,
    pr: Option<u64>,
) -> store::Branch {
    let branch = store::Branch::new(&repo.project_id, name, base).with_project_repo(&repo.id);
    store.create_branch(&branch).unwrap();
    if let Some(pr_number) = pr {
        store
            .update_branch_pr_number(&branch.id, Some(pr_number), Some(name))
            .unwrap();
    }
    branch
}

/// GitHub retargets a child when its parent is merged and the parent's
/// branch deleted. The child was fetched in the same round as the parent,
/// so its new base would wait for the next one. The status that first says
/// the parent is merged asks for that round now.
#[tokio::test]
async fn a_newly_merged_pull_request_polls_the_ones_stacked_on_it() {
    let (store, repo, parent, app, scheduler) = parent_with_a_pr();
    stacked_on(&store, &repo, "feat-b", "origin/feat-a", Some(7));

    record(
        &store,
        &app,
        &parent.id,
        5,
        &parent.base_branch,
        pr_status_on("OPEN", Some("main")),
    )
    .await;
    assert!(
        !scheduler.is_forced(&parent.project_id),
        "an open pull request asks for nothing"
    );

    record(
        &store,
        &app,
        &parent.id,
        5,
        &parent.base_branch,
        pr_status_on("MERGED", Some("main")),
    )
    .await;

    assert!(scheduler.is_forced(&parent.project_id));
}

/// The nudge is for the children. A merged pull request with nothing
/// stacked on it, with a child that has no pull request, or whose only
/// child's pull request is itself merged or closed, has nothing for GitHub
/// to retarget, and a branch that merely shares its base is not its child.
#[tokio::test]
async fn a_merged_pull_request_with_no_stacked_pull_request_asks_for_nothing() {
    type Children = fn(&Store, &store::ProjectRepo);
    let cases: [(&str, Children); 5] = [
        ("no other branch", |_, _| {}),
        ("a child with no pull request", |store, repo| {
            stacked_on(store, repo, "feat-b", "origin/feat-a", None);
        }),
        ("a sibling on the same base", |store, repo| {
            stacked_on(store, repo, "feat-s", "origin/main", Some(8));
        }),
        ("a child whose pull request is merged", |store, repo| {
            let child = stacked_on(store, repo, "feat-b", "origin/feat-a", Some(7));
            store
                .update_branch_pr_status(
                    &child.id,
                    Some(7),
                    Some("MERGED".to_string()),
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
        }),
        (
            "a branch of the same base in another repository",
            |store, repo| {
                let other = store::ProjectRepo::new(&repo.project_id, "owner/gadgets", None);
                store.create_project_repo(&other, "feat-b").unwrap();
                stacked_on(store, &other, "feat-b", "origin/feat-a", Some(9));
            },
        ),
    ];
    for (case, children) in cases {
        let (store, repo, parent, app, scheduler) = parent_with_a_pr();
        children(&store, &repo);

        let written = record(
            &store,
            &app,
            &parent.id,
            5,
            &parent.base_branch,
            pr_status_on("MERGED", Some("main")),
        )
        .await;

        assert!(written, "{case}");
        assert!(!scheduler.is_forced(&parent.project_id), "{case}");
    }
}

/// Only the direct children are counted. A grandchild's pull request
/// targets the child, which GitHub leaves alone when the parent merges.
#[tokio::test]
async fn only_the_branches_stacked_directly_on_it_are_counted() {
    let (store, repo, parent, _app, _scheduler) = parent_with_a_pr();
    let child = stacked_on(&store, &repo, "feat-b", "origin/feat-a", Some(7));
    let second = stacked_on(&store, &repo, "feat-b2", "feat-a", Some(8));
    stacked_on(&store, &repo, "feat-c", "origin/feat-b", Some(9));
    stacked_on(&store, &repo, "feat-d", "origin/feat-a", None);

    let (project_id, mut children) = stacked_pull_requests(&store, &parent.id)
        .unwrap()
        .expect("the branch is in the store");
    children.sort();
    let mut expected = vec![child.id.clone(), second.id.clone()];
    expected.sort();

    assert_eq!(project_id, parent.project_id);
    assert_eq!(children, expected);
    assert_eq!(stacked_pull_requests(&store, "gone").unwrap(), None);
}

/// Every poll after the merge reads `MERGED` again. Only the first one is
/// news: a repeat would poll the project on every round for as long as the
/// merged branch stays in it.
#[tokio::test]
async fn a_pull_request_already_known_to_be_merged_asks_for_nothing() {
    let (store, repo, parent, app, scheduler) = parent_with_a_pr();
    stacked_on(&store, &repo, "feat-b", "origin/feat-a", Some(7));
    // An earlier poll recorded the merge, and the scheduler acted on its
    // nudge.
    store
        .update_branch_pr_status(
            &parent.id,
            Some(5),
            Some("MERGED".to_string()),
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

    let written = record(
        &store,
        &app,
        &parent.id,
        5,
        &parent.base_branch,
        pr_status_on("MERGED", Some("main")),
    )
    .await;

    assert!(written);
    assert!(!scheduler.is_forced(&parent.project_id));
}

/// A status whose write is skipped, because the branch was relinked while
/// GitHub answered, is about a pull request the branch no longer has. It
/// nudges nothing.
#[tokio::test]
async fn a_merged_status_that_is_not_written_asks_for_nothing() {
    let (store, repo, parent, app, scheduler) = parent_with_a_pr();
    stacked_on(&store, &repo, "feat-b", "origin/feat-a", Some(7));
    store
        .update_branch_pr_number(&parent.id, Some(6), Some("Another"))
        .unwrap();

    let written = record(
        &store,
        &app,
        &parent.id,
        5,
        &parent.base_branch,
        pr_status_on("MERGED", Some("main")),
    )
    .await;

    assert!(!written);
    assert!(!scheduler.is_forced(&parent.project_id));
}

/// An app with no scheduler managed, as in the tests above this section,
/// records a merge without one.
#[tokio::test]
async fn a_merge_is_recorded_without_a_scheduler() {
    let (store, repo, parent, _app, _scheduler) = parent_with_a_pr();
    stacked_on(&store, &repo, "feat-b", "origin/feat-a", Some(7));
    let bare = mock_app();

    let written = record(
        &store,
        &bare,
        &parent.id,
        5,
        &parent.base_branch,
        pr_status_on("MERGED", Some("main")),
    )
    .await;

    assert!(written);
}

/// A pull request GitHub may still retarget: linked, and not known to be
/// merged or closed.
#[test]
fn a_live_pull_request_is_one_not_known_to_be_merged_or_closed() {
    let mut branch = store::Branch::new("p", "feat", "origin/main");
    assert_eq!(live_pull_request(&branch), None);
    branch.pr_number = Some(7);
    assert_eq!(live_pull_request(&branch), Some(7), "state not fetched");
    for (state, live) in [
        ("OPEN", true),
        ("MERGED", false),
        ("CLOSED", false),
        ("merged", false),
    ] {
        branch.pr_state = Some(state.to_string());
        assert_eq!(live_pull_request(&branch).is_some(), live, "{state}");
    }
}

/// The nudge is sent from the handoff that wrote the status, after the
/// write, and only for a status that was written.
#[test]
fn the_merged_nudge_follows_the_status_write_inside_the_handoff() {
    let source = include_str!("../pr_status.rs");
    let record = source
        .find("pub(crate) async fn record_pr_status")
        .expect("record_pr_status");
    let body = &source[record..record + source[record..].find("\n}\n").expect("its end")];
    let handoff = body.find("lane.run(").expect("the handoff");
    let read = body.find("already_merged(").expect("the earlier state");
    let status_write = body
        .find("store.update_branch_pr_status(")
        .expect("the status write");
    let written = body.find("if written {").expect("the written guard");
    let nudge = body.find("poll_stacked_pull_requests(").expect("the nudge");
    let awaited = body.rfind(".await").expect("the await");
    assert!(
        handoff < read && read < status_write && status_write < written && written < nudge,
        "{body}"
    );
    assert!(nudge < awaited);
    assert_eq!(source.matches("scheduler.force(").count(), 1);
}

// =============================================================================
// The upstream on a base the poll leaves
// =============================================================================

/// A scratch checkout on `feat-b` whose upstream is `merge` on origin,
/// registered as the worktree of `branch`.
fn worktree_tracking(
    store: &Store,
    branch: &store::Branch,
    merge: &str,
) -> crate::test_utils::TempGitRepo {
    let scratch = crate::test_utils::TempGitRepo::new();
    scratch.write_file("a.txt", "one\n");
    scratch.commit("first");
    scratch.run_git(&["checkout", "-b", "feat-b"]);
    scratch.run_git(&["config", "branch.feat-b.remote", "origin"]);
    scratch.run_git(&[
        "config",
        "branch.feat-b.merge",
        &format!("refs/heads/{merge}"),
    ]);
    store
        .create_workdir(
            &store::Workdir::new(&branch.project_id, scratch.path().to_str().unwrap())
                .with_branch(&branch.id),
        )
        .unwrap();
    scratch
}

fn merge_ref(scratch: &crate::test_utils::TempGitRepo) -> Option<String> {
    scratch
        .try_run_git(&["config", "--get", "branch.feat-b.merge"])
        .ok()
        .map(|value| value.trim().to_string())
}

/// A child made by hand from `origin/feat-a` tracks it. When GitHub moves
/// the child's pull request to `main` and the poll follows, that entry
/// would become the child's name on origin, and a push would go to
/// `feat-a`. The poll drops it with the base, as "Change base" does.
#[tokio::test]
async fn a_base_followed_from_github_drops_the_upstream_on_the_old_base() {
    let (store, child, _rx) = stacked_branch_with_a_pr();
    let scratch = worktree_tracking(&store, &child, "feat-a");
    let app = mock_app();

    record(
        &store,
        &app,
        &child.id,
        7,
        &child.base_branch,
        pr_status_on("OPEN", Some("main")),
    )
    .await;

    assert_eq!(stored_base(&store, &child.id), "origin/main");
    assert_eq!(merge_ref(&scratch), None);
    assert_eq!(
        git::upstream_branch_name(scratch.path(), "feat-b", "origin/main"),
        "feat-b"
    );
}

/// The branch's own upstream is kept when the base follows GitHub, and an
/// upstream on the base is kept while the base does not move.
#[tokio::test]
async fn a_followed_base_keeps_any_other_upstream() {
    let (store, child, _rx) = stacked_branch_with_a_pr();
    let scratch = worktree_tracking(&store, &child, "feat-b-pushed");
    let app = mock_app();
    record(
        &store,
        &app,
        &child.id,
        7,
        &child.base_branch,
        pr_status_on("OPEN", Some("main")),
    )
    .await;
    assert_eq!(stored_base(&store, &child.id), "origin/main");
    assert_eq!(
        merge_ref(&scratch).as_deref(),
        Some("refs/heads/feat-b-pushed")
    );

    let (store, child, _rx) = stacked_branch_with_a_pr();
    let scratch = worktree_tracking(&store, &child, "feat-a");
    let app = mock_app();
    for status in [
        pr_status_on("OPEN", Some("feat-a")),
        pr_status_on("MERGED", Some("main")),
    ] {
        record(&store, &app, &child.id, 7, &child.base_branch, status).await;
    }
    assert_eq!(stored_base(&store, &child.id), "origin/feat-a");
    assert_eq!(merge_ref(&scratch).as_deref(), Some("refs/heads/feat-a"));
}
