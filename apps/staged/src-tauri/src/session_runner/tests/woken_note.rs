//! The note a woken session owes: which runs owe it, and what they are
//! asked.

use std::sync::Arc;

use super::*;
use crate::launch_resume::plan::{
    PROJECT_SESSION_RESUME_PROMPT, PROJECT_SESSION_WAITING_RESUME_PROMPT,
    REPO_SESSION_RESUME_PROMPT,
};
use crate::rate_limit_scheduler::{AUTO_RETRY_RESUME_PROMPT, NETWORK_RESUME_PROMPT};
use crate::session_runner::auth_resume::AUTH_RESUME_PROMPT;
use crate::session_runner::woken_note::{is_resume_prompt, run_owes_woken_note, turn_followup};
use crate::session_wakeups::message::WAKE_UP_TAG;
use crate::store::{
    Project, ProjectNote, Session, SessionWakeup, WakeupArtifactKind, WakeupMode, WakeupTarget,
};

const DRAFT: &str = "/tmp/staged-note-draft-sess-1.md";
/// The note as the session left it when it ended its turn to wait.
const WAITING_NOTE: &str = "Two sessions are still running.";

fn wake_up_message() -> String {
    format!("<{WAKE_UP_TAG}>\nEvery repo session you asked about has ended.\n</{WAKE_UP_TAG}>")
}

/// A project session whose note holds `content`. Returns the session's id
/// and the note's.
fn project_session(store: &Store, content: &str) -> (String, String) {
    let session = Session::new_running("coordinate", std::path::Path::new("."));
    store.create_session(&session).unwrap();
    let project = Project::new(&format!("test/woken-note-{}", session.id));
    store.create_project(&project).unwrap();
    let note = ProjectNote::new(&project.id, "Plan", content).with_session(&session.id);
    store.create_project_note(&note).unwrap();
    (session.id, note.id)
}

fn user(store: &Store, session_id: &str, content: &str) {
    store
        .add_session_message(session_id, MessageRole::User, content)
        .unwrap();
}

fn assistant(store: &Store, session_id: &str, content: &str) {
    store
        .add_session_message(session_id, MessageRole::Assistant, content)
        .unwrap();
}

/// A session waiting again: a wake-up armed for a child it started.
fn arm_wake_up(store: &Store, session_id: &str) {
    let child = Session::new_running("do the work", std::path::Path::new("."))
        .with_parent_session(session_id);
    store.create_session(&child).unwrap();
    let armed = store
        .arm_session_wakeup_unless(
            &SessionWakeup {
                session_id: session_id.to_string(),
                mode: WakeupMode::All,
                targets: vec![WakeupTarget {
                    session_id: child.id,
                    artifact_kind: WakeupArtifactKind::Commit,
                    artifact_id: "commit-1".to_string(),
                }],
                check_in_at: None,
                created_at: crate::store::now_timestamp(),
            },
            |_| Ok(false),
        )
        .unwrap();
    assert!(armed.armed);
}

#[test]
fn the_prompts_staged_resumes_a_turn_with_are_recognised() {
    for prompt in [
        AUTO_RETRY_RESUME_PROMPT,
        NETWORK_RESUME_PROMPT,
        REPO_SESSION_RESUME_PROMPT,
        PROJECT_SESSION_RESUME_PROMPT,
        PROJECT_SESSION_WAITING_RESUME_PROMPT,
        AUTH_RESUME_PROMPT,
    ] {
        assert!(is_resume_prompt(prompt), "{prompt}");
        assert!(is_resume_prompt(&format!("  {prompt}\n")), "{prompt}");
    }
    assert!(!is_resume_prompt(
        "Continue where you left off, then add tests."
    ));
    assert!(!is_resume_prompt(&wake_up_message()));
    assert!(!is_resume_prompt(""));
}

/// `is_resume_prompt` lists the resume prompts by name. A new one is found
/// here by the naming rule the app's own list relies on
/// (`stagedResumePrompts.test.ts`): a `…RESUME_PROMPT` constant in one of
/// the three files that hold them.
#[test]
fn every_resume_prompt_constant_is_one_is_resume_prompt_knows() {
    let declared = |source: &str| {
        source
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("pub(crate) const "))
            .filter_map(|rest| rest.split_once(": &str"))
            .map(|(name, _)| name.to_string())
            .filter(|name| name.ends_with("RESUME_PROMPT"))
            .collect::<Vec<_>>()
    };
    let mut names = declared(include_str!("../../rate_limit_scheduler.rs"));
    names.extend(declared(include_str!("../../launch_resume/plan.rs")));
    names.extend(declared(include_str!("../auth_resume.rs")));
    names.sort();
    assert_eq!(
        names,
        [
            "AUTH_RESUME_PROMPT",
            "AUTO_RETRY_RESUME_PROMPT",
            "NETWORK_RESUME_PROMPT",
            "PROJECT_SESSION_RESUME_PROMPT",
            "PROJECT_SESSION_WAITING_RESUME_PROMPT",
            "REPO_SESSION_RESUME_PROMPT",
        ],
        "a resume prompt was added or removed: update `woken_note::is_resume_prompt`"
    );
}

/// The run a wake-up starts owes the revision, and so does the run that
/// carries that turn on after it was cut short. The second used to owe
/// nothing: it starts on a resume prompt, and the obligation was read from
/// the run's own prompt. A woken turn that hit a rate limit, or that Staged
/// was closed on, then ended without `write_note` and left the note from
/// before the wait as the session's result.
#[test]
fn a_run_that_carries_a_woken_turn_on_owes_what_the_turn_owed() {
    let store = Arc::new(Store::in_memory().unwrap());
    let (session_id, _note_id) = project_session(&store, WAITING_NOTE);
    user(&store, &session_id, "Coordinate the work.");
    assistant(&store, &session_id, "Started two sessions; waiting.");

    // Before any wake-up: a resumed turn owes nothing.
    user(&store, &session_id, AUTO_RETRY_RESUME_PROMPT);
    assert!(!run_owes_woken_note(
        &store,
        &session_id,
        AUTO_RETRY_RESUME_PROMPT
    ));
    assistant(&store, &session_id, "Still waiting.");

    // The wake-up's own run.
    let wake_up = wake_up_message();
    assert!(run_owes_woken_note(&store, &session_id, &wake_up));
    user(&store, &session_id, &wake_up);
    assistant(&store, &session_id, "Reading the results.");

    // Cut short and carried on, by each of the ways that happens. The
    // run's prompt is stored before the run reads the transcript, or
    // after: either way it is passed over. The resume after `auth_required`
    // is sent inside a run, so a later run only ever finds its row; passing
    // over that row is what the last three rounds check.
    for resume in [
        AUTO_RETRY_RESUME_PROMPT,
        AUTH_RESUME_PROMPT,
        NETWORK_RESUME_PROMPT,
        PROJECT_SESSION_RESUME_PROMPT,
        PROJECT_SESSION_WAITING_RESUME_PROMPT,
    ] {
        assert!(
            run_owes_woken_note(&store, &session_id, resume),
            "before its prompt is stored: {resume}"
        );
        // Cut short again: the next resume still carries the same turn.
        user(&store, &session_id, resume);
        assert!(
            run_owes_woken_note(&store, &session_id, resume),
            "after: {resume}"
        );
    }

    // A message from the user is not a resume, whatever came before it.
    assert!(!run_owes_woken_note(
        &store,
        &session_id,
        "How is it going?"
    ));
}

/// What ends the obligation between the wake-up and a resume: the user
/// taking the conversation over, the one follow-up having been asked
/// already, and the note having been revised.
#[test]
fn a_resumed_turn_owes_nothing_once_the_woken_turn_was_answered_or_overtaken() {
    let wake_up = wake_up_message();
    let woken = || {
        let store = Arc::new(Store::in_memory().unwrap());
        let (session_id, note_id) = project_session(&store, WAITING_NOTE);
        user(&store, &session_id, &wake_up);
        assistant(&store, &session_id, "Reading the results.");
        (store, session_id, note_id)
    };
    let owed = |store: &Store, session_id: &str| {
        run_owes_woken_note(store, session_id, AUTO_RETRY_RESUME_PROMPT)
    };

    let (store, session_id, _) = woken();
    assert!(owed(&store, &session_id));
    // The user sent a message after the woken turn; its turn is what a
    // later resume carries on, and that one is a chat answer.
    user(&store, &session_id, "How is it going?");
    assert!(!owed(&store, &session_id));

    // The woken run asked once already. A turn is asked once.
    let (store, session_id, _) = woken();
    user(
        &store,
        &session_id,
        &woken_note_followup_prompt(Some(DRAFT)),
    );
    assert!(!owed(&store, &session_id));

    // The note was revised after the wake-up arrived, before the turn was
    // cut short.
    let (store, session_id, note_id) = woken();
    std::thread::sleep(std::time::Duration::from_millis(5));
    store
        .update_project_note_title_and_content(&note_id, "Plan", "All three finished.", None, None)
        .unwrap();
    assert!(!owed(&store, &session_id));
}

/// What a completed turn is followed by, from the store as the run finds
/// it. A woken run whose turn published nothing is asked to bring the
/// stored note up to date, in the words for that; any other run is asked to
/// write a note only when there is none. Passing `false` for a woken run,
/// or sending it the plain prompt, are the two mistakes this pins.
#[test]
fn a_woken_run_is_asked_to_bring_its_stored_note_up_to_date() {
    let store = Arc::new(Store::in_memory().unwrap());
    let (session_id, _) = project_session(&store, WAITING_NOTE);
    let followup = |turn_delivered: bool, woken_run: bool, attempts_used: u32| {
        turn_followup(
            &store,
            &session_id,
            turn_delivered,
            woken_run,
            attempts_used,
            Some(DRAFT),
        )
    };

    assert_eq!(
        followup(false, true, 0),
        Some(woken_note_followup_prompt(Some(DRAFT)))
    );
    assert_ne!(
        woken_note_followup_prompt(Some(DRAFT)),
        note_write_followup_prompt(Some(DRAFT))
    );
    // The same turn in a run nothing woke is a chat answer.
    assert_eq!(followup(false, false, 0), None);
    // Published, or asked already.
    assert_eq!(followup(true, true, 0), None);
    assert_eq!(
        followup(false, true, NOTE_WRITE_FOLLOWUP_MAX_ATTEMPTS),
        None
    );
    // Woken, and waiting again on what is still running.
    arm_wake_up(&store, &session_id);
    assert_eq!(followup(false, true, 0), None);

    // A note with no body yet is asked for in the plain words, woken or not.
    let (fresh, _) = project_session(&store, "");
    for woken_run in [false, true] {
        assert_eq!(
            turn_followup(&store, &fresh, false, woken_run, 0, Some(DRAFT)),
            Some(note_write_followup_prompt(Some(DRAFT)))
        );
    }
}

/// The turn loop lives in a closure that needs a real agent connection, so
/// its use of the two functions above is pinned by source text, like
/// `late_stop`'s `finish_session_run` test: the run reads what it owes from
/// the store and its prompt, and hands that to the follow-up decision.
#[test]
fn the_turn_loop_reads_what_the_run_owes_and_passes_it_to_the_follow_up() {
    let source = include_str!("../../session_runner.rs");
    let start = "pub fn start_session(";
    let body = &source[source.find(start).expect(start)..];
    let owes = "let woken_run =\n                woken_note::run_owes_woken_note(&store, \
                &config.session_id, &config.prompt);";
    let owes_at = body
        .find(owes)
        .expect("`start_session` reads what the run owes with `run_owes_woken_note`");
    let followup = body[owes_at..]
        .find("woken_note::turn_followup(")
        .expect("the follow-up is decided by `woken_note::turn_followup`");
    let call = &body[owes_at + followup..];
    let call = &call[..call.find(");").expect("end of the call")];
    assert!(
        call.contains("woken_run,"),
        "the follow-up decision must be given what the run owes: {call}"
    );
    assert_eq!(
        body.matches("let woken_run").count(),
        1,
        "`woken_run` has one definition"
    );
}
