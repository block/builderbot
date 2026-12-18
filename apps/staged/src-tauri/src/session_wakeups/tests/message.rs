//! The per-session summary and the wake-up message built from it.

use super::super::evaluate::WakeReason;
use super::super::message::{
    build_wake_up_message, is_wake_up_message, summarize_target, summarize_targets, TargetSummary,
    DELETED_STATE, WAKE_UP_TAG,
};
use super::{end, fixture, GUIDANCE};
use crate::launch_resume::AnswerGate;
use crate::project_mcp::wakeup_target::{handle_for_target, target_for_handle};
use crate::store::{
    self, CompletionReason, SessionStatus, SessionWakeup, WakeupArtifactKind, WakeupMode,
    WakeupTarget,
};

fn answered() -> AnswerGate {
    AnswerGate::all_answered()
}

fn wakeup(mode: WakeupMode, targets: &[&WakeupTarget]) -> SessionWakeup {
    SessionWakeup {
        session_id: "waiting".to_string(),
        mode,
        targets: targets.iter().map(|target| (*target).clone()).collect(),
        check_in_at: None,
        created_at: 1_000,
    }
}

fn summary(state: &'static str, ended: bool) -> TargetSummary {
    TargetSummary {
        repo_session_id: "handle".to_string(),
        artifact_type: "note",
        repo: Some("owner/widgets".to_string()),
        state,
        ended,
        completion_reason: None,
        error_message: None,
        artifact_reference: None,
        awaiting_relaunch_answer: false,
        last_activity_at: None,
    }
}

// =============================================================================
// Summaries
// =============================================================================

#[test]
fn a_finished_session_is_summarised_with_its_reason_and_its_artifact() {
    let f = fixture();
    let (note_session, note_target) = f.note_child();
    f.store
        .update_note_title_and_content(
            &note_target.artifact_id,
            "Findings",
            "It works.",
            None,
            None,
        )
        .unwrap();
    f.complete(&note_session.id);

    let session = f.store.get_session(&note_session.id).unwrap();
    let summary = summarize_target(&f.store, &note_target, session.as_ref(), &answered());

    // The handle is the one the repo-session tools take.
    assert_eq!(
        target_for_handle(&summary.repo_session_id).unwrap(),
        note_target
    );
    assert_eq!(summary.artifact_type, "note");
    assert_eq!(summary.repo.as_deref(), Some("owner/widgets"));
    assert_eq!(summary.state, "completed");
    assert!(summary.ended);
    assert_eq!(summary.completion_reason.as_deref(), Some("turn_complete"));
    assert_eq!(summary.error_message, None);
    assert_eq!(
        summary.artifact_reference,
        Some(format!("#note:{}", note_target.artifact_id))
    );
    assert_eq!(
        summary.line(store::now_timestamp()),
        format!(
            "- `{}` (note in owner/widgets): completed, reason `turn_complete`, result: #note:{}",
            summary.repo_session_id, note_target.artifact_id
        )
    );
}

#[test]
fn an_artifact_is_referenced_only_once_it_has_something_to_show() {
    let f = fixture();
    let gate = answered();
    let reference = |target: &WakeupTarget| {
        let session = f.store.get_session(&target.session_id).unwrap();
        summarize_target(&f.store, target, session.as_ref(), &gate).artifact_reference
    };

    // A note with no body, a commit with no sha, a review still running.
    let (_, note) = f.note_child();
    let (_, commit) = f.child(WakeupArtifactKind::Commit);
    let (_, review) = f.child(WakeupArtifactKind::Review);
    assert_eq!(reference(&note), None);
    assert_eq!(reference(&commit), None);
    assert_eq!(reference(&review), None);

    f.store
        .update_commit_sha(&commit.artifact_id, "0123abcd")
        .unwrap();
    f.store.mark_review_completed(&review.artifact_id).unwrap();
    assert_eq!(reference(&commit).as_deref(), Some("#commit:0123abcd"));
    assert_eq!(
        reference(&review),
        Some(format!("#review:{}", review.artifact_id))
    );
}

/// The artifact kind and id in a handle are the agent's to supply, and only
/// the handle's session is checked when a wake-up is armed. A handle that
/// pairs one of the caller's sessions with another session's artifact gets
/// no reference: the summary must not confirm that some other artifact
/// exists and has content.
#[test]
fn an_artifact_that_is_not_the_session_s_own_is_not_referenced() {
    let f = fixture();
    let gate = answered();
    let reference = |target: &WakeupTarget| {
        let session = f.store.get_session(&target.session_id).unwrap();
        summarize_target(&f.store, target, session.as_ref(), &gate).artifact_reference
    };

    // Three finished artifacts, each with something to show.
    let (note_session, note) = f.note_child();
    let (commit_session, commit) = f.child(WakeupArtifactKind::Commit);
    let (review_session, review) = f.child(WakeupArtifactKind::Review);
    f.store
        .update_note_title_and_content(&note.artifact_id, "Findings", "It works.", None, None)
        .unwrap();
    f.store
        .update_commit_sha(&commit.artifact_id, "0123abcd")
        .unwrap();
    f.store.mark_review_completed(&review.artifact_id).unwrap();
    for target in [&note, &commit, &review] {
        assert!(reference(target).is_some(), "{target:?}");
    }

    // Each artifact named by a handle for a session that does not own it.
    let (other, _) = f.note_child();
    for (target, owner) in [
        (&note, &note_session),
        (&commit, &commit_session),
        (&review, &review_session),
    ] {
        assert_ne!(owner.id, other.id);
        let forged = WakeupTarget {
            session_id: other.id.clone(),
            artifact_kind: target.artifact_kind,
            artifact_id: target.artifact_id.clone(),
        };
        assert_eq!(reference(&forged), None, "{forged:?}");
    }

    // An artifact with no session at all is nobody's.
    let orphan = store::Note::new(&f.branch.id, "Loose", "Not from a session.");
    f.store.create_note(&orphan).unwrap();
    let forged = WakeupTarget {
        session_id: other.id.clone(),
        artifact_kind: WakeupArtifactKind::Note,
        artifact_id: orphan.id.clone(),
    };
    assert_eq!(reference(&forged), None);
}

#[test]
fn a_failed_session_is_summarised_with_its_error_on_one_line() {
    let f = fixture();
    let (session, target) = f.child(WakeupArtifactKind::Commit);
    let long_tail = "x".repeat(400);
    assert!(f
        .store
        .transition_from_running(
            &session.id,
            SessionStatus::Error,
            Some(&format!("the agent exited\n   with status 1\n{long_tail}")),
            Some(&CompletionReason::Crashed),
        )
        .unwrap());

    let row = f.store.get_session(&session.id).unwrap();
    let summary = summarize_target(&f.store, &target, row.as_ref(), &answered());
    assert_eq!(summary.state, "failed");
    assert!(summary.ended);
    let error = summary.error_message.clone().unwrap();
    assert!(
        error.starts_with("the agent exited with status 1 xxx"),
        "{error}"
    );
    assert!(error.ends_with("..."));
    assert_eq!(error.chars().count(), 303);
    let line = summary.line(store::now_timestamp());
    assert!(!line.contains('\n'));
    assert!(line.contains("(commit in owner/widgets): failed, reason `crashed`, error: the agent"));
}

#[test]
fn a_session_still_at_work_is_summarised_with_its_last_activity() {
    let f = fixture();
    let (session, target) = f.note_child();
    let row = f.store.get_session(&session.id).unwrap().unwrap();
    let summary = summarize_target(&f.store, &target, Some(&row), &answered());

    assert_eq!(summary.state, "running");
    assert!(!summary.ended);
    assert_eq!(summary.completion_reason, None);
    let last = summary.last_activity_at.unwrap();
    assert!(last >= row.updated_at);
    assert!(summary
        .line(last + 30_000)
        .ends_with("running, last activity under a minute ago"));
    assert!(summary
        .line(last + 60_000)
        .ends_with("last activity 1 minute ago"));
    assert!(summary
        .line(last + 45 * 60_000)
        .ends_with("last activity 45 minutes ago"));
    assert!(summary
        .line(last + 5 * 60 * 60_000 + 59 * 60_000)
        .ends_with("last activity 5 hours ago"));
}

#[test]
fn a_deleted_session_is_summarised_by_its_handle_alone() {
    let f = fixture();
    let (session, target) = f.child(WakeupArtifactKind::Review);
    f.store.delete_session(&session.id).unwrap();

    let summary = summarize_target(&f.store, &target, None, &answered());
    assert_eq!(summary.state, DELETED_STATE);
    assert!(summary.ended);
    assert_eq!(summary.repo, None);
    assert_eq!(summary.artifact_reference, None);
    assert_eq!(
        summary.line(store::now_timestamp()),
        format!(
            "- `{}` (review): deleted",
            handle_for_target(&target).unwrap()
        )
    );
}

/// A session the quit ended is reported as it reads, with the warning that
/// it may yet run again, while its launch offer is open.
#[test]
fn a_quit_ended_session_awaiting_its_offer_says_so() {
    let f = fixture();
    let (session, target) = f.note_child();
    end(
        &f.store,
        &session.id,
        SessionStatus::Cancelled,
        CompletionReason::AppQuit,
    );
    let row = f.store.get_session(&session.id).unwrap().unwrap();

    let unanswered = AnswerGate::new(row.updated_at - 1, []);
    let summary = summarize_target(&f.store, &target, Some(&row), &unanswered);
    assert_eq!(summary.state, "cancelled");
    assert!(!summary.ended);
    assert!(summary.awaiting_relaunch_answer);
    assert!(summary
        .line(store::now_timestamp())
        .contains("cancelled, reason `app_quit`; Staged was closed while it ran"));

    let summary = summarize_target(&f.store, &target, Some(&row), &answered());
    assert!(summary.ended);
    assert!(!summary.awaiting_relaunch_answer);
    assert!(summary
        .line(store::now_timestamp())
        .ends_with("cancelled, reason `app_quit`"));
}

#[test]
fn targets_are_summarised_in_the_wake_up_s_order() {
    let f = fixture();
    let (first, first_target) = f.note_child();
    let (second, second_target) = f.child(WakeupArtifactKind::Commit);
    f.complete(&second.id);
    let sessions = vec![
        f.store.get_session(&first.id).unwrap(),
        f.store.get_session(&second.id).unwrap(),
    ];

    let summaries = summarize_targets(
        &f.store,
        &[first_target, second_target],
        &sessions,
        &answered(),
    );
    let states: Vec<_> = summaries
        .iter()
        .map(|summary| (summary.artifact_type, summary.state))
        .collect();
    assert_eq!(states, vec![("note", "running"), ("commit", "completed")]);
}

// =============================================================================
// The message
// =============================================================================

#[test]
fn the_message_is_one_tagged_block_with_a_line_per_session_and_the_note_guidance() {
    let f = fixture();
    let (_, target) = f.note_child();
    let wakeup = wakeup(WakeupMode::All, &[&target]);
    let mut done = summary("completed", true);
    done.repo_session_id = "handle-one".to_string();
    done.artifact_reference = Some("#note:n1".to_string());
    let mut failed = summary("failed", true);
    failed.repo_session_id = "handle-two".to_string();
    failed.error_message = Some("boom".to_string());

    let message = build_wake_up_message(
        &wakeup,
        WakeReason::TargetsEnded,
        &[done, failed],
        2_000,
        GUIDANCE,
    );

    assert!(message.starts_with(&format!("<{WAKE_UP_TAG}>\n")));
    assert!(message.ends_with(&format!("\n</{WAKE_UP_TAG}>")));
    assert_eq!(message.matches(&format!("<{WAKE_UP_TAG}>")).count(), 1);
    assert!(message.contains("every repo session you asked to be woken for has ended"));
    assert!(message.contains("Nobody typed this message."));
    assert!(message.contains(
        "- `handle-one` (note in owner/widgets): completed, result: #note:n1\n\
         - `handle-two` (note in owner/widgets): failed, error: boom\n"
    ));
    assert!(message.contains("call `wait_for_repo_session` with its handle"));
    // Everything ended: nothing to re-arm for, only the reminder for later.
    assert!(message.contains("This wake-up is used up. If you start more repo sessions"));
    assert!(!message.contains("have not ended"));
    // The guidance closes the block, so the turn knows how to publish.
    assert!(message.ends_with(&format!("{GUIDANCE}\n</{WAKE_UP_TAG}>")));
}

#[test]
fn an_any_wake_up_tells_the_agent_to_arm_again_for_the_rest() {
    let f = fixture();
    let (_, target) = f.note_child();
    let wakeup = wakeup(WakeupMode::Any, &[&target]);
    let mut still_running = summary("running", false);
    still_running.last_activity_at = Some(1_000);

    let message = build_wake_up_message(
        &wakeup,
        WakeReason::TargetsEnded,
        &[summary("completed", true), still_running],
        61_000,
        GUIDANCE,
    );

    assert!(
        message.contains("at least one of the repo sessions you asked to be woken for has ended")
    );
    assert!(message.contains("running, last activity 1 minute ago"));
    assert!(message.contains(
        "Some of the sessions above have not ended: if you need them, call \
         `wake_when_repo_sessions_end` again with their handles before you end this turn"
    ));
}

#[test]
fn a_check_in_says_the_sessions_have_not_ended_and_what_can_be_done() {
    let f = fixture();
    let (_, target) = f.note_child();
    let paused = summary("paused", false);

    let all = build_wake_up_message(
        &wakeup(WakeupMode::All, &[&target]),
        WakeReason::CheckIn,
        &[summary("completed", true), paused.clone()],
        2_000,
        GUIDANCE,
    );
    assert!(all.contains("to check in"));
    assert!(all.contains("they have not all ended yet"));
    // The check-in is the one delivery where sessions are unfinished by
    // definition. An agent that takes "keep waiting" to mean "end the turn"
    // leaves nothing armed, so it is told the wake-up is spent and what not
    // arming again costs.
    assert!(all.contains("This wake-up is used up. Decide what to do"));
    assert!(all.contains(
        "to keep waiting, call `wake_when_repo_sessions_end` again with their handles before \
         you end this turn, or Staged will not start another turn for them"
    ));
    assert!(all.contains("stop one with `cancel_repo_session`"));
    assert!(all.contains("only the user can fix"));
    assert!(!all.contains("has ended. Nobody"));

    let any = build_wake_up_message(
        &wakeup(WakeupMode::Any, &[&target]),
        WakeReason::CheckIn,
        &[paused],
        2_000,
        GUIDANCE,
    );
    assert!(any.contains("none has ended yet"));
    assert!(any.contains("This wake-up is used up."));
}

/// Every delivery says the wake-up is spent, whatever fired it.
#[test]
fn every_wake_up_message_says_the_wake_up_is_used_up() {
    let f = fixture();
    let (_, target) = f.note_child();
    let ended = summary("completed", true);
    let running = summary("running", false);
    for (mode, reason, summaries) in [
        (
            WakeupMode::All,
            WakeReason::TargetsEnded,
            vec![ended.clone()],
        ),
        (
            WakeupMode::Any,
            WakeReason::TargetsEnded,
            vec![ended.clone(), running.clone()],
        ),
        (WakeupMode::All, WakeReason::CheckIn, vec![running.clone()]),
        (WakeupMode::Any, WakeReason::CheckIn, vec![running.clone()]),
    ] {
        let message = build_wake_up_message(
            &wakeup(mode, &[&target]),
            reason,
            &summaries,
            2_000,
            GUIDANCE,
        );
        assert!(
            message.contains("This wake-up is used up"),
            "{mode:?} {reason:?}: {message}"
        );
    }
}

/// The runner tells a run a wake-up started by its prompt.
#[test]
fn a_wake_up_message_is_recognised_as_one() {
    let f = fixture();
    let (_, target) = f.note_child();
    for reason in [WakeReason::TargetsEnded, WakeReason::CheckIn] {
        let message = build_wake_up_message(
            &wakeup(WakeupMode::All, &[&target]),
            reason,
            &[summary("completed", true)],
            2_000,
            GUIDANCE,
        );
        assert!(is_wake_up_message(&message));
        assert!(is_wake_up_message(&format!("\n  {message}")));
    }

    for other in [
        "",
        "How is it going?",
        "<action>\nRevise the note.\n</action>",
        "<wake-up-later>\n</wake-up-later>",
        "Tell me about <wake-up> blocks",
        "wake-up",
    ] {
        assert!(!is_wake_up_message(other), "{other:?}");
    }
}

/// The guidance a wake-up carries is the guidance a note follow-up sent
/// from the app carries, so a woken turn publishes its note the same way.
#[test]
fn the_note_guidance_is_the_note_follow_up_s_own() {
    use crate::session_commands::{
        build_note_followup_message_with_pikchr_reference, note_revision_guidance,
    };
    for pikchr_tools_available in [true, false] {
        let guidance =
            note_revision_guidance("/grammar.md", pikchr_tools_available, "/tmp/draft.md");
        assert!(guidance.contains("/tmp/draft.md"));
        assert!(guidance.contains("write_note"));
        for has_parsed_note in [true, false] {
            let follow_up = build_note_followup_message_with_pikchr_reference(
                has_parsed_note,
                "/grammar.md",
                pikchr_tools_available,
                "/tmp/draft.md",
            );
            assert!(follow_up.contains(&format!("{guidance}\n</action>")));
        }
    }
}

// =============================================================================
// The repo label
// =============================================================================

/// A session's line names its repo alone while the project has one branch
/// of it. Once it has several, the repo does not say which branch a
/// session is on, so the line names the branch too, for the sessions on
/// either branch.
#[test]
fn the_repo_label_names_the_branch_when_the_repo_has_several() {
    let f = fixture();
    let (first_session, first_target) = f.note_child();
    let label = |session: &store::Session, target: &WakeupTarget| {
        let row = f.store.get_session(&session.id).unwrap();
        summarize_target(&f.store, target, row.as_ref(), &answered()).repo
    };
    assert_eq!(
        label(&first_session, &first_target).as_deref(),
        Some("owner/widgets")
    );

    let repo_id = f
        .branch
        .project_repo_id
        .clone()
        .expect("the fixture's repo");
    let sibling =
        store::Branch::new(&f.branch.project_id, "follow-up", "main").with_project_repo(&repo_id);
    f.store.create_branch(&sibling).unwrap();
    let second_session = store::Session::new_running("Do the work", std::path::Path::new("/tmp"))
        .with_branch(&sibling.id)
        .with_parent_session(&f.parent.id);
    f.store.create_session(&second_session).unwrap();
    let second_target = WakeupTarget {
        session_id: second_session.id.clone(),
        artifact_kind: WakeupArtifactKind::Commit,
        artifact_id: "no-such-commit".to_string(),
    };

    assert_eq!(
        label(&first_session, &first_target).as_deref(),
        Some("owner/widgets, branch `fix-login`")
    );
    assert_eq!(
        label(&second_session, &second_target).as_deref(),
        Some("owner/widgets, branch `follow-up`")
    );
    // As the line reads in the wake-up message and the arming reply.
    let row = f.store.get_session(&second_session.id).unwrap();
    let line = summarize_target(&f.store, &second_target, row.as_ref(), &answered()).describe(0);
    assert!(
        line.contains("(commit in owner/widgets, branch `follow-up`): running"),
        "{line}"
    );
}

/// The same repository under another subpath is another repo row: a
/// branch there does not make this one's label name its branch.
#[test]
fn a_branch_under_another_subpath_leaves_the_repo_label_alone() {
    let f = fixture();
    let (session, target) = f.note_child();
    let api = store::ProjectRepo::new(
        &f.branch.project_id,
        "owner/widgets",
        Some("packages/api".to_string()),
    );
    f.store.create_project_repo(&api, "api-work").unwrap();
    let api_branch =
        store::Branch::new(&f.branch.project_id, "api-work", "main").with_project_repo(&api.id);
    f.store.create_branch(&api_branch).unwrap();

    let row = f.store.get_session(&session.id).unwrap();
    let summary = summarize_target(&f.store, &target, row.as_ref(), &answered());

    assert_eq!(summary.repo.as_deref(), Some("owner/widgets"));
}
