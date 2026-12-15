use super::*;
use std::path::Path;

fn rebase_session(status: SessionStatus) -> store::Session {
    let mut session = store::Session::new_running("Rebase branch", Path::new("/tmp"));
    session.status = status;
    session.pipeline =
        Some(store::PipelineExecution::from_steps(&[]).with_kind(PipelineKind::Rebase));
    session
}

/// The name of a dependency on the row's own branch, as the force push of
/// "Rebase and force push" names its rebase.
fn same_branch(noun: &str) -> DependencyName {
    DependencyName {
        noun: noun.to_string(),
        elsewhere: false,
    }
}

/// The name of a dependency on another branch.
fn elsewhere(noun: &str) -> DependencyName {
    DependencyName {
        noun: noun.to_string(),
        elsewhere: true,
    }
}

#[test]
fn status_gate_waits_on_active_and_refuses_failed_dependencies() {
    let rebase = same_branch("rebase");
    assert!(matches!(
        status_gate(Some(&rebase_session(SessionStatus::Queued)), &rebase),
        Some(DependencyGate::Waiting(_))
    ));
    assert!(matches!(
        status_gate(Some(&rebase_session(SessionStatus::Running)), &rebase),
        Some(DependencyGate::Waiting(_))
    ));
    assert_eq!(
        status_gate(Some(&rebase_session(SessionStatus::Error)), &rebase),
        Some(DependencyGate::Unmet(
            "Skipped because the rebase failed.".to_string()
        ))
    );
    assert_eq!(
        status_gate(Some(&rebase_session(SessionStatus::Cancelled)), &rebase),
        Some(DependencyGate::Unmet(
            "Skipped because the rebase was cancelled.".to_string()
        ))
    );
    assert!(matches!(
        status_gate(None, &DependencyName::unknown()),
        Some(DependencyGate::Unmet(_))
    ));
    // Completed still needs the worktree check.
    assert_eq!(
        status_gate(Some(&rebase_session(SessionStatus::Completed)), &rebase),
        None
    );
}

/// A dependency on another branch is named with its branch, in the wait
/// and in each reason a row is skipped for.
#[test]
fn status_gate_names_the_branch_of_a_dependency_on_another_branch() {
    let push = elsewhere("push of 'feat-a'");
    let gate = |status| status_gate(Some(&rebase_session(status)), &push);
    assert_eq!(
        gate(SessionStatus::Running),
        Some(DependencyGate::Waiting(
            "This waits for the push of 'feat-a' to finish first.".to_string()
        ))
    );
    // Paused and disconnected sessions have not ended either.
    for status in [SessionStatus::Paused, SessionStatus::Disconnected] {
        assert!(matches!(gate(status), Some(DependencyGate::Waiting(_))));
    }
    assert_eq!(
        gate(SessionStatus::Error),
        Some(DependencyGate::Unmet(
            "Skipped because the push of 'feat-a' failed.".to_string()
        ))
    );
    assert_eq!(
        gate(SessionStatus::Cancelled),
        Some(DependencyGate::Unmet(
            "Skipped because the push of 'feat-a' was cancelled.".to_string()
        ))
    );
}

/// A dependency that was itself skipped is `cancelled` with the reason it
/// was skipped for. On its own branch the row carries that reason; on
/// another branch it says which branch's session did not happen. A session
/// the user cancelled has no reason and reads as cancelled.
#[test]
fn a_skipped_dependency_is_told_from_a_cancelled_one() {
    let mut skipped = rebase_session(SessionStatus::Cancelled);
    skipped.error_message = Some("Skipped because the push of 'feat-a' failed.".to_string());

    assert_eq!(
        status_gate(Some(&skipped), &same_branch("rebase")),
        Some(DependencyGate::Unmet(
            "Skipped because the push of 'feat-a' failed.".to_string()
        ))
    );
    assert_eq!(
        status_gate(Some(&skipped), &elsewhere("push of 'feat-b'")),
        Some(DependencyGate::Unmet(
            "Skipped because the push of 'feat-b' was skipped.".to_string()
        ))
    );

    // Any other message on a cancelled row is not a skip.
    let mut stopped = rebase_session(SessionStatus::Cancelled);
    stopped.error_message = Some("Stopped by the user".to_string());
    assert_eq!(
        status_gate(Some(&stopped), &elsewhere("push of 'feat-b'")),
        Some(DependencyGate::Unmet(
            "Skipped because the push of 'feat-b' was cancelled.".to_string()
        ))
    );
}

/// A scripted git runner: `symbolic-ref` answers `head` (or fails when
/// `None`, as it does on a detached HEAD), and `rev-list --count` answers
/// `missing`.
fn git(
    head: Option<&'static str>,
    missing: &'static str,
) -> impl Fn(&[&str]) -> Result<String, String> {
    move |args: &[&str]| match args.first().copied() {
        Some("symbolic-ref") => head
            .map(|h| format!("{h}\n"))
            .ok_or_else(|| "fatal: ref HEAD is not a symbolic ref".to_string()),
        Some("rev-list") => {
            assert_eq!(args, ["rev-list", "--count", "HEAD..origin/main"]);
            Ok(format!("{missing}\n"))
        }
        other => panic!("unexpected git call {other:?}"),
    }
}

#[test]
fn finished_rebase_is_on_the_branch_and_contains_the_target() {
    assert_eq!(
        rebase_outcome(&git(Some("feature"), "0"), "feature", "origin/main"),
        Ok(())
    );
}

#[test]
fn rebase_left_in_progress_is_refused() {
    let reason = rebase_outcome(&git(None, "0"), "feature", "origin/main").unwrap_err();
    assert!(reason.contains("still in progress"), "{reason}");
    // HEAD attached to some other branch is just as unsafe to push from.
    assert!(rebase_outcome(&git(Some("main"), "0"), "feature", "origin/main").is_err());
}

#[test]
fn aborted_or_unfetched_rebase_is_refused() {
    // `git rebase --abort` puts HEAD back on the branch, unmoved, so only
    // the missing target commits give it away.
    let reason = rebase_outcome(&git(Some("feature"), "3"), "feature", "origin/main").unwrap_err();
    assert!(reason.contains("not on top of origin/main"), "{reason}");
}

#[test]
fn unreadable_rebase_outcome_is_refused() {
    let failing = |args: &[&str]| match args.first().copied() {
        Some("symbolic-ref") => Ok("feature\n".to_string()),
        _ => Err("fatal: bad revision".to_string()),
    };
    assert!(rebase_outcome(&failing, "feature", "origin/main").is_err());
}

struct GatedPush {
    store: Arc<Store>,
    branch: store::Branch,
    rebase: store::Session,
    push: store::Session,
    repo: crate::test_utils::TempGitRepo,
}

/// A local branch `feature` on a real repo, a rebase session linked to it
/// through its pending commit, and a queued force push gated on that rebase.
fn gated_push(rebase_status: SessionStatus) -> GatedPush {
    let repo = crate::test_utils::TempGitRepo::new();
    repo.write_file("base.txt", "base\n");
    let base = repo.commit("chore: base");
    repo.run_git(&["update-ref", "refs/remotes/origin/main", &base]);
    repo.run_git(&["checkout", "-b", "feature"]);
    repo.write_file("feature.txt", "feature\n");
    repo.commit("feat: feature");

    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let workdir =
        store::Workdir::new(&project.id, &repo.path().to_string_lossy()).with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();

    let rebase = rebase_session(rebase_status).with_branch(&branch.id);
    store.create_session(&rebase).unwrap();
    store
        .create_commit(&store::Commit::new_pending(&branch.id).with_session(&rebase.id))
        .unwrap();

    let mut push = store::Session::new_queued("Force push the current branch to the remote")
        .with_branch(&branch.id);
    push.pipeline = Some(
        store::PipelineExecution::from_steps(&[])
            .with_kind(PipelineKind::Push)
            .with_push_force(true)
            .with_depends_on_session_id(Some(rebase.id.clone())),
    );
    store.create_session(&push).unwrap();

    GatedPush {
        store,
        branch,
        rebase,
        push,
        repo,
    }
}

fn gate(fixture: &GatedPush) -> DependencyGate {
    tauri::async_runtime::block_on(evaluate_dependency_gate(
        &fixture.store,
        &fixture.branch.id,
        &fixture.push,
    ))
    .unwrap()
}

#[test]
fn rows_without_a_dependency_are_ready() {
    let fixture = gated_push(SessionStatus::Running);
    let plain = store::Session::new_queued("Push").with_branch(&fixture.branch.id);
    assert_eq!(
        tauri::async_runtime::block_on(evaluate_dependency_gate(
            &fixture.store,
            &fixture.branch.id,
            &plain,
        ))
        .unwrap(),
        DependencyGate::Ready
    );
}

#[test]
fn push_waits_while_its_rebase_is_running() {
    assert!(matches!(
        gate(&gated_push(SessionStatus::Running)),
        DependencyGate::Waiting(_)
    ));
}

#[test]
fn completed_rebase_that_landed_releases_the_push() {
    assert_eq!(
        gate(&gated_push(SessionStatus::Completed)),
        DependencyGate::Ready
    );
}

/// The case a status-only gate gets wrong: the rebase session ended
/// `completed`, but the branch never made it onto the new base.
#[test]
fn completed_rebase_that_did_not_land_skips_the_push() {
    let fixture = gated_push(SessionStatus::Completed);
    let repo = &fixture.repo;
    repo.run_git(&["checkout", "main"]);
    repo.write_file("upstream.txt", "upstream\n");
    let upstream = repo.commit("feat: upstream");
    repo.run_git(&["update-ref", "refs/remotes/origin/main", &upstream]);
    repo.run_git(&["checkout", "feature"]);

    let DependencyGate::Unmet(reason) = gate(&fixture) else {
        panic!("a branch behind its rebase target must not be force pushed");
    };
    assert!(reason.contains("not on top of origin/main"), "{reason}");

    // Detached mid-rebase is refused before the target is even consulted.
    repo.run_git(&["checkout", "--detach", "HEAD"]);
    let DependencyGate::Unmet(reason) = gate(&fixture) else {
        panic!("a detached HEAD must not be force pushed");
    };
    assert!(reason.contains("still in progress"), "{reason}");
}

fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
    tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app")
}

#[test]
fn cancelling_a_queued_rebase_skips_the_push_waiting_on_it() {
    let fixture = gated_push(SessionStatus::Cancelled);
    let app = mock_app();

    skip_dependents_of_cancelled(&fixture.store, app.handle(), &fixture.rebase.id).unwrap();

    let push = fixture
        .store
        .get_session(&fixture.push.id)
        .unwrap()
        .unwrap();
    assert_eq!(push.status, SessionStatus::Cancelled);
    assert_eq!(
        push.error_message.as_deref(),
        Some("Skipped because the rebase was cancelled.")
    );
    assert!(fixture
        .store
        .get_queued_sessions_for_branch(&fixture.branch.id)
        .unwrap()
        .is_empty());
}

#[test]
fn skipping_a_row_that_already_left_the_queue_is_a_no_op() {
    let fixture = gated_push(SessionStatus::Error);
    let app = mock_app();
    assert!(fixture
        .store
        .transition_queued_to_running(&fixture.push.id)
        .unwrap());

    assert!(!skip_dependent_session(
        &fixture.store,
        app.handle(),
        &fixture.push,
        &fixture.branch.id,
        "Skipped because the rebase failed.",
    )
    .unwrap());
    assert_eq!(
        fixture
            .store
            .get_session(&fixture.push.id)
            .unwrap()
            .unwrap()
            .status,
        SessionStatus::Running
    );
}

mod across_branches;
