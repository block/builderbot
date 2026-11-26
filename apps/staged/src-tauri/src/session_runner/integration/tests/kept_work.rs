//! Tests for what a session says of the work Staged kept while it landed
//! the session's commits, and for how long that work is kept:
//!
//! - every command a row prints works when it is run as printed, in the
//!   worktree the restore left, in `sh` and in zsh;
//! - where the work is stays in the session's transcript after the row's
//!   text is cleared by a re-queue, and after the session lands;
//! - the transcript's note shows any file name, and any command, as it is;
//! - a landing is marked under the commit the side worktree ends the turn
//!   at;
//! - a refusal over a pick someone else left names the session whose
//!   Retry clears it;
//! - a kept commit's time is counted from the landing, and a sweep that
//!   runs while the landing is recorded leaves the commit its ref.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use super::*;
use crate::branches::independent_cleanup::{keeps_side_worktree, sweep_kept_refs_in};

// ---------------------------------------------------------------------------
// The commands a row prints
// ---------------------------------------------------------------------------

/// A name a shell would read as more than a name.
const ODD_NAME: &str = "editor/it's new & $HOME *.txt";

/// A name zsh reads as the path of a command, `eq.txt`, which it does not
/// find.
const EQUALS_NAME: &str = "=eq.txt";

/// What an editor open on the branch did in its worktree during the turn.
#[derive(Debug, Clone, Copy)]
struct Editor {
    /// It edited tracked files, and deleted one.
    tracked: bool,
    /// It made new files.
    untracked: bool,
}

impl Editor {
    fn writes(self, main: &Path, snapshot_has_changes: bool) {
        if self.tracked {
            write(main, "other.txt", "edited in an editor\n");
            if snapshot_has_changes {
                // A file the snapshot holds a change to as well.
                write(main, "keep.txt", "keep, edited again in an editor\n");
            }
            std::fs::remove_file(main.join("gone.txt")).unwrap();
        }
        if self.untracked {
            write(main, "editor/new.txt", "made in an editor\n");
            write(main, ODD_NAME, "with a name a shell reads\n");
            write(main, EQUALS_NAME, "with a name zsh reads\n");
        }
    }
}

/// A turn that landed its commits and failed its check on what the editor
/// left, so the worktree was put back and the editor's work set aside.
/// Returns the row's text.
fn a_turn_fails_over_an_editors_work(
    lab: &Lab,
    snapshot_has_changes: bool,
    editor: Editor,
) -> String {
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    if snapshot_has_changes {
        leave_unrelated_changes(&lab.repo.main, false);
    }
    let before = lab.main_state();
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    editor.writes(&lab.repo.main, snapshot_has_changes);

    let (status, error, _, _) = lab.settle(&prepared, completed());

    assert_eq!(status, "error");
    assert_eq!(
        lab.main_state(),
        before,
        "the worktree as the turn found it"
    );
    error.expect("the row says what became of the worktree")
}

/// Every command the row prints is run as it prints it, at the top of the
/// branch worktree as the restore left it, and brings the editor's files
/// back: for a snapshot with and without tracked changes of the user's,
/// and for tracked files, untracked files and both set aside. It is run in
/// `sh`, in zsh and in zsh with `extendedglob` set (`run_as_printed`): the
/// last reads the `^` of the commit's third parent as a pattern, and any
/// zsh reads a name that starts with `=` as a command's path.
///
/// `git stash apply <commit>`, which the row used to print, fails on the
/// first of these that has a tracked change in the snapshot, and
/// `git checkout <commit> -- <file>` was never a command.
#[test]
fn the_commands_a_row_prints_bring_the_set_aside_work_back() {
    for snapshot_has_changes in [false, true] {
        for (tracked, untracked) in [(true, false), (false, true), (true, true)] {
            let case = format!(
                "snapshot_has_changes={snapshot_has_changes} tracked={tracked} \
                 untracked={untracked}"
            );
            let editor = Editor { tracked, untracked };
            let lab = lab();
            let text = a_turn_fails_over_an_editors_work(&lab, snapshot_has_changes, editor);
            let kept = lab.kept_commit_named_in(Some(&text));
            let head = lab.main_head();
            let commands = printed_commands(&text);
            assert_eq!(
                commands.len(),
                usize::from(tracked) + usize::from(untracked),
                "{case}: {text}"
            );
            for command in &commands {
                assert!(
                    command.starts_with("git --literal-pathspecs restore --source="),
                    "{case}: {command}"
                );
            }

            run_as_printed(&lab.repo.main, &text);

            let main = &lab.repo.main;
            assert_eq!(lab.main_head(), head, "{case}");
            assert_eq!(
                try_git(main, &["diff", "--cached", "--name-only"]).unwrap(),
                "",
                "{case}: nothing is staged"
            );
            if tracked {
                assert_eq!(read(main, "other.txt"), "edited in an editor\n", "{case}");
                // The file it deleted is not in the commit, and is said so
                // and not named to git, which would fail the whole command.
                assert!(
                    text.contains(
                        "Not on disk then, so the commit has no file for them: gone.txt."
                    ),
                    "{case}: {text}"
                );
                assert!(
                    commands.iter().all(|command| !command.contains("gone.txt")),
                    "{case}: {commands:?}"
                );
                assert_eq!(read(main, "gone.txt"), "gone\n", "{case}");
                assert_eq!(lab.held(&kept, "other.txt"), "edited in an editor\n");
            } else {
                assert_eq!(read(main, "other.txt"), "other\n", "{case}");
                assert!(!text.contains("Not on disk then"), "{case}: {text}");
            }
            if untracked {
                assert_eq!(
                    read(main, "editor/new.txt"),
                    "made in an editor\n",
                    "{case}"
                );
                assert_eq!(
                    read(main, ODD_NAME),
                    "with a name a shell reads\n",
                    "{case}"
                );
                let others =
                    try_git(main, &["ls-files", "--others", "--exclude-standard", "-z"]).unwrap();
                let others: Vec<&str> = others.split('\0').collect();
                assert!(others.contains(&"editor/new.txt"), "{case}: {others:?}");
                assert!(others.contains(&ODD_NAME), "{case}: {others:?}");
                assert_eq!(read(main, EQUALS_NAME), "with a name zsh reads\n", "{case}");
            } else {
                assert!(!main.join("editor").exists(), "{case}");
            }
            if snapshot_has_changes {
                // The user's own uncommitted work, which the snapshot held
                // and the restore put back, is what an apply of the whole
                // commit stops on. It is as it was, but where the editor
                // wrote over it.
                let keep = if tracked {
                    "keep, edited again in an editor\n"
                } else {
                    "keep, edited\n"
                };
                assert_eq!(read(main, "keep.txt"), keep, "{case}");
                assert_eq!(read(main, "notes.txt"), "untracked\n", "{case}");
            } else {
                assert_eq!(read(main, "keep.txt"), "keep\n", "{case}");
            }
            // The transcript's copy of the commands works as well.
            let [note] = lab.kept_work_notes().try_into().expect("one note");
            assert_eq!(printed_commands(&note), commands, "{case}");
        }
    }
}

/// More files than a row names, tracked and not: the row prints the
/// command for the first of each, and one that lists them all, and all
/// four run. A listing prints a name that is not ASCII as it is.
#[test]
fn a_row_with_more_set_aside_files_than_it_names_prints_how_to_list_them() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let tracked: Vec<String> = (0..11)
        .map(|n| format!("tracked/many-{n:02}.txt"))
        .chain(["tracked/zoë.txt".to_string()])
        .collect();
    for file in &tracked {
        lab.repo
            .commit_file(&lab.repo.main, file, "committed\n", "chore: a tracked file");
    }
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    for file in &tracked {
        write(&lab.repo.main, file, "edited\n");
    }
    for n in 0..11 {
        write(&lab.repo.main, &format!("editor/many-{n:02}.txt"), "made\n");
    }
    write(&lab.repo.main, "editor/zoë.txt", "made\n");

    let (_, error, _, _) = lab.settle(&prepared, completed());

    let text = error.unwrap();
    let kept = lab.kept_commit_named_in(Some(&text));
    assert_eq!(
        text.matches("(the first 10 of 12 files; ").count(),
        2,
        "{text}"
    );
    assert_eq!(read(&lab.repo.main, "tracked/many-00.txt"), "committed\n");
    let ran = run_as_printed(&lab.repo.main, &text);
    assert_eq!(ran.len(), 4, "{ran:?}");
    let listed = |listing: &str| -> Vec<String> {
        let (_, listed) = ran
            .iter()
            .find(|(command, _)| command.contains(listing))
            .unwrap_or_else(|| panic!("no command that lists them with {listing}: {ran:?}"));
        listed.lines().map(str::to_string).collect()
    };
    assert_eq!(listed(" diff --name-only "), tracked);
    let untracked = listed(" ls-tree -r --name-only ");
    assert_eq!(untracked.len(), 12, "{untracked:?}");
    assert_eq!(untracked[11], "editor/zoë.txt");
    assert_eq!(read(&lab.repo.main, "tracked/many-09.txt"), "edited\n");
    assert_eq!(read(&lab.repo.main, "tracked/zoë.txt"), "committed\n");
    assert!(lab.repo.main.join("editor/many-09.txt").is_file());
    assert!(!lab.repo.main.join("editor/zoë.txt").exists());
    // "The same command takes any of them."
    for (source, file, content) in [
        (kept.clone(), "tracked/zoë.txt", "edited\n"),
        (format!("{kept}^3"), "editor/zoë.txt", "made\n"),
    ] {
        try_git(
            &lab.repo.main,
            &[
                "--literal-pathspecs",
                "restore",
                &format!("--source={source}"),
                "--worktree",
                "--",
                file,
            ],
        )
        .unwrap();
        assert_eq!(read(&lab.repo.main, file), content);
    }
}

// ---------------------------------------------------------------------------
// The pointer, after the row's text is gone
// ---------------------------------------------------------------------------

/// A paused integration is put back on the queue when its limit clears,
/// with nobody asked, and that clears the row's text. Where the editor's
/// work went is still in the session's transcript then, and after the
/// session has landed, and what it says to run still works.
#[test]
fn where_kept_work_is_stays_in_the_transcript_after_a_requeue_and_a_landing() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    leave_unrelated_changes(&lab.repo.main, false);
    let end = lab.run_end(lab.prepared_turn());
    lab.agent_picks().unwrap_err();
    an_editor_writes_during_the_turn(&lab);
    let recorded = lab.record(
        &end,
        (
            "paused",
            Some("You have hit your usage limit.".to_string()),
            CompletionReason::RateLimited,
            Some(RateLimitRecovery::default()),
        ),
    );
    assert_eq!(recorded.status, "paused");
    let kept = lab.kept_commit_named_in(lab.row().error_message.as_deref());

    // The limit clears.
    assert!(lab
        .store
        .requeue_paused_independent_session_for_integration(&lab.session_id)
        .unwrap());
    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Queued);
    assert_eq!(row.error_message, None, "the row says nothing now");

    let said = |when: &str| {
        let [note] = lab.kept_work_notes().try_into().expect("one note");
        assert!(
            note.starts_with("A note from Staged, not from the agent"),
            "{when}: {note}"
        );
        assert!(
            note.contains(&format!("kept in the commit {kept}")),
            "{when}: {note}"
        );
        assert!(note.contains("other.txt"), "{when}: {note}");
        assert!(note.contains("editor/new.txt"), "{when}: {note}");
        note
    };
    said("queued again");

    // The queue reaches it, and this time it lands.
    assert!(lab
        .store
        .claim_independent_session_for_integration(&lab.session_id)
        .unwrap());
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    assert_eq!(lab.settle(&prepared, completed()), completed());
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));

    let note = said("landed");
    assert_eq!(lab.kept(), [kept], "and the commit is still kept");
    run_as_printed(&lab.repo.main, &note);
    assert_eq!(
        read(&lab.repo.main, "other.txt"),
        "edited in an editor during the turn\n"
    );
    assert_eq!(
        read(&lab.repo.main, "editor/new.txt"),
        "made in an editor during the turn\n"
    );
}

/// The same pointer is said once, however often the same thing is found:
/// the transcript does not fill with copies. Another pointer is another
/// note.
#[test]
fn the_same_kept_work_is_noted_once() {
    let lab = lab();

    settle::note_kept_work(&lab.store, &lab.session_id, "It is in the commit abc.");
    settle::note_kept_work(&lab.store, &lab.session_id, "It is in the commit abc.");
    assert_eq!(lab.kept_work_notes().len(), 1);

    settle::note_kept_work(&lab.store, &lab.session_id, "It is in the commit def.");
    let notes = lab.kept_work_notes();
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[1].contains("It is in the commit def."), "{notes:?}");
    // It says how long the commit is there for.
    assert!(notes[1].contains("until 30 days after"), "{notes:?}");
}

// ---------------------------------------------------------------------------
// The note, as the chat pane renders it
// ---------------------------------------------------------------------------

/// Names that Markdown, a shell or both read as more than a name.
const NAMES_MARKDOWN_READS: [&str; 9] = [
    "src/__init__.py",
    "docs/*starred* [link](x) <b>.md",
    "we`ird ``` name.txt",
    "new\nline.txt",
    "blank\n\nline.txt",
    "fence\n```\nend.txt",
    " spaced ",
    "#hash ~tilde a^b",
    EQUALS_NAME,
];

/// What of a Markdown text is read as Markdown: `note` without its code
/// blocks and its code spans, each found the way Markdown finds them. A
/// block runs from a line that is a fence to the next that is the same
/// fence, and a span from a run of backticks to the next run of as many.
fn read_as_markdown(note: &str) -> String {
    let is_fence = |line: &str| line.len() >= 3 && line.chars().all(|c| c == '`');
    let mut outside_blocks = Vec::new();
    let mut lines = note.split('\n');
    while let Some(line) = lines.next() {
        if is_fence(line) {
            lines.by_ref().take_while(|within| *within != line).count();
        } else {
            outside_blocks.push(line);
        }
    }
    // Paragraph by paragraph: a span does not reach past a blank line.
    let mut read = String::new();
    for paragraph in outside_blocks.join("\n").split("\n\n") {
        let runs: Vec<&str> = paragraph.split_inclusive('`').collect();
        // Pieces: text, then runs of backticks, told apart by length.
        let mut pieces: Vec<String> = Vec::new();
        for piece in runs {
            let text = piece.trim_end_matches('`');
            let ticks = piece.len() - text.len();
            match pieces.last_mut() {
                Some(last) if text.is_empty() && last.chars().all(|c| c == '`') => {
                    last.push_str(&"`".repeat(ticks));
                }
                _ => {
                    if !text.is_empty() {
                        pieces.push(text.to_string());
                    }
                    if ticks > 0 {
                        pieces.push("`".repeat(ticks));
                    }
                }
            }
        }
        let is_run = |piece: &String| piece.starts_with('`') && piece.chars().all(|c| c == '`');
        let mut at = 0;
        while at < pieces.len() {
            let close = is_run(&pieces[at])
                .then(|| (at + 1..pieces.len()).find(|&next| pieces[next] == pieces[at]))
                .flatten();
            match close {
                Some(close) => at = close + 1,
                None => {
                    read.push_str(&pieces[at]);
                    at += 1;
                }
            }
        }
        read.push('\n');
    }
    read
}

/// The chat pane renders the transcript as Markdown. In the note, every
/// file name and every command is where Markdown shows text as it is: a
/// name in a code span, a command in a code block. What is left for it to
/// read as markup has none of the names in it, and nothing it would take
/// for markup. The commands, read out of the note the way Markdown reads a
/// code block, bring every file back, whatever its name.
///
/// With the commands between backticks and the names as they are, as the
/// row has them, `src/__init__.py` shows a bold "init", and a backtick or
/// a line break in a name ends the span around the command.
#[test]
fn the_transcript_shows_any_file_name_and_any_command_as_it_is() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let before = lab.main_state();
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    for name in NAMES_MARKDOWN_READS {
        write(
            &lab.repo.main,
            name,
            &format!("{name}, made in an editor\n"),
        );
    }

    let (status, _, _, _) = lab.settle(&prepared, completed());

    assert_eq!(status, "error");
    assert_eq!(
        lab.main_state(),
        before,
        "the files are out of the worktree"
    );
    let [note] = lab.kept_work_notes().try_into().expect("one note");
    let read_as_markdown = read_as_markdown(&note);
    for name in NAMES_MARKDOWN_READS {
        assert!(
            note.contains(&literal::code_span(name)),
            "{name:?} is not in a code span: {note}"
        );
        for line in name.lines().filter(|line| !line.trim().is_empty()) {
            assert!(
                !read_as_markdown.contains(line.trim()),
                "{line:?} is read as Markdown: {read_as_markdown}"
            );
        }
    }
    assert_eq!(
        read_as_markdown
            .matches(['*', '_', '`', '<', '[', '#', '~', '\\'])
            .count(),
        0,
        "something of the note is read as markup: {read_as_markdown}"
    );
    assert!(
        read_as_markdown.starts_with("A note from Staged, not from the agent"),
        "{read_as_markdown}"
    );

    let ran = run_as_printed(&lab.repo.main, &note);

    assert_eq!(ran.len(), 1, "{ran:?}");
    for name in NAMES_MARKDOWN_READS {
        assert_eq!(
            read(&lab.repo.main, name),
            format!("{name}, made in an editor\n")
        );
    }
}

/// The note Staged writes for a restore that set files aside, whole, for
/// names Markdown reads as markup: the text the chat pane is given. The
/// frontend's `keptWorkNote.test.ts` renders the same file and looks at
/// what the pane shows. The row's text for the same restore is as it
/// always was: the names as they are, the commands between backticks.
#[test]
fn the_note_for_set_aside_files_is_written_for_markdown_and_the_row_is_not() {
    let lab = lab();
    let commit = "1".repeat(40);
    let named = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    let set_aside = git::SetAside {
        changes: Some(git::KeptChanges {
            commit: commit.clone(),
            reference: format!("refs/staged/kept/session-1/1700000000-{commit}"),
        }),
        paths: named(&[
            "_gone_.txt",
            "docs/*starred*.md",
            "new\nline.txt",
            "src/__init__.py",
            "we`ird ``` name.txt",
        ]),
        untracked: named(&["new\nline.txt", "we`ird ``` name.txt"]),
        deleted: named(&["_gone_.txt"]),
        commits: Vec::new(),
    };

    settle::note_kept_work(
        &lab.store,
        &lab.session_id,
        &settle::set_aside_note(&set_aside),
    );

    let [note] = lab.kept_work_notes().try_into().expect("one note");
    assert_eq!(note, include_str!("kept_work_note.txt").trim_end());
    assert_eq!(
        settle::set_aside_text(&set_aside),
        format!(
            "What was uncommitted in the branch worktree and was not there before the \
             integration (_gone_.txt, docs/*starred*.md, new\nline.txt, src/__init__.py, \
             we`ird ``` name.txt) was taken out of it and is kept in the commit {commit}, under \
             refs/staged/kept/session-1/. To put the files back as they were, over what is at \
             those paths now, run at the top of the branch worktree: `git --literal-pathspecs \
             restore --source={commit} --worktree -- 'docs/*starred*.md' src/__init__.py` and, \
             for the files git did not track, `git --literal-pathspecs restore \
             --source='{commit}^3' --worktree -- 'new\nline.txt' 'we`ird ``` name.txt'`. Not on \
             disk then, so the commit has no file for them: _gone_.txt. That commit's first \
             parent is where the branch was."
        )
    );

    // Another kept commit is another note, as it was.
    let another = git::SetAside {
        changes: Some(git::KeptChanges {
            commit: "2".repeat(40),
            reference: format!("refs/staged/kept/session-1/1700000000-{}", "2".repeat(40)),
        }),
        ..set_aside.clone()
    };
    for _ in 0..2 {
        settle::note_kept_work(
            &lab.store,
            &lab.session_id,
            &settle::set_aside_note(&another),
        );
    }
    let notes = lab.kept_work_notes();
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[1].contains(&"2".repeat(40)), "{notes:?}");
}

// ---------------------------------------------------------------------------
// The landing mark
// ---------------------------------------------------------------------------

/// The prompt's first step for files the implementation left uncommitted
/// is to commit them in the side worktree and land that commit too, so
/// the side worktree ends the turn at a commit the preflight never read.
/// The landing is marked under that one: the next attempt reads the side
/// worktree again and looks the mark up under what it finds. A mark under
/// the commit the turn began at would say nothing to it, and a landing
/// resolved by hand is one git cannot find without its mark.
#[test]
fn a_landing_is_marked_under_the_commit_the_side_worktree_ends_the_turn_at() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    write(&lab.repo.side, "scratch.txt", "left uncommitted\n");
    let prepared = lab.prepared_turn();
    assert!(prepared.prompt.contains("scratch.txt"));
    // The agent's turn: commit what was left, then land all of it.
    let committed = lab.repo.commit_file(
        &lab.repo.side,
        "scratch.txt",
        "left uncommitted\n",
        "chore: what was left",
    );
    assert_ne!(committed, prepared.side_head);
    lab.agent_lands_over_the_conflict();
    let landed = lab.main_head();
    assert_eq!(read(&lab.repo.main, "scratch.txt"), "left uncommitted\n");
    settle::seams::cut_the_next_record_short();

    let (status, error, _, _) = lab.settle(&prepared, completed());

    assert_eq!(status, "error");
    assert!(
        error.unwrap().contains("could not be marked as landed"),
        "the record was cut short"
    );
    assert_eq!(
        git::marked_landing(&lab.repo.main, &lab.session_id, &committed).unwrap(),
        Some(landed.clone()),
        "marked under where the side worktree is now"
    );
    lab.the_landing_was_never_recorded();

    let commit = lab.found_already_landed();

    assert_eq!(commit, landed);
    assert_eq!(
        lab.record_already_landed(&commit).status,
        SessionStatus::Completed
    );
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));
    assert_eq!(lab.recorded_commit(), Some(landed));
}

// ---------------------------------------------------------------------------
// A pick another session's integration left
// ---------------------------------------------------------------------------

impl Lab {
    /// Another independent session with a snapshot of the branch worktree
    /// pinned, which is what an integration whose restore could not be
    /// done leaves. Returns its id.
    fn another_session_is_owed_a_restore(&self, prompt: &str, branch_id: &str) -> String {
        let other = Session::new_running(prompt, &self.repo.side)
            .with_agent("conversation-2")
            .as_independent()
            .with_branch(branch_id);
        self.store.create_session(&other).unwrap();
        git::snapshot_uncommitted_changes(&self.repo.main, &other.id).unwrap();
        other.id
    }
}

/// The branch worktree was left in the middle of a pick by another
/// session's integration, whose restore could not be done: its snapshot
/// is still pinned. Every other integration on the branch is refused
/// until that session is retried, so the refusal says which one it is.
#[test]
fn a_refusal_over_a_pick_names_the_session_whose_retry_clears_it() {
    let lab = lab();
    let (_, conflicting) = lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let other = lab.another_session_is_owed_a_restore(
        "\n  Rename the flag to --dry-run\nand update the docs",
        &lab.branch.id,
    );
    try_git(&lab.repo.main, &["cherry-pick", &conflicting]).unwrap_err();

    let refusal = lab.refusal(&lab.config());

    assert!(
        refusal.starts_with(
            "The branch worktree has a cherry-pick in progress that this session did not \
             start. It is most likely what an integration of another session on this branch, "
        ),
        "{refusal}"
    );
    assert!(
        refusal.contains(&format!(
            "\"Rename the flag to --dry-run\" (session {other})"
        )),
        "{refusal}"
    );
    assert!(
        refusal.ends_with(
            "Retry that session's integration, which puts the worktree back, then retry this \
             one."
        ),
        "{refusal}"
    );
    assert!(!refusal.contains("Finish or abort it"), "{refusal}");

    // The same for the unmerged files a pick leaves when it is forgotten
    // and not aborted.
    try_git(&lab.repo.main, &["cherry-pick", "--quit"]).unwrap();
    let refusal = lab.refusal(&lab.config());
    assert!(
        refusal.starts_with("The branch worktree has unmerged files (shared.txt). It is most"),
        "{refusal}"
    );
    assert!(refusal.contains(&format!("(session {other})")), "{refusal}");
}

/// A pinned snapshot says nothing of this branch's worktree when its
/// session is on another branch of the same clone, and with none pinned
/// there is nobody to name: the refusal says what it always said.
#[test]
fn a_refusal_over_a_pick_names_nobody_when_no_session_of_the_branch_is_owed_a_restore() {
    for pinned_for_another_branch in [false, true] {
        let lab = lab();
        let (_, conflicting) = lab.repo.implement();
        lab.repo.land_a_conflicting_commit();
        if pinned_for_another_branch {
            let elsewhere = store::Branch::new(&lab.branch.project_id, "elsewhere", "main");
            lab.store.create_branch(&elsewhere).unwrap();
            lab.another_session_is_owed_a_restore("On another branch", &elsewhere.id);
        }
        try_git(&lab.repo.main, &["cherry-pick", &conflicting]).unwrap_err();

        let refusal = lab.refusal(&lab.config());

        assert_eq!(
            refusal,
            "The branch worktree has a cherry-pick in progress that this session did not \
             start. Finish or abort it, then retry."
        );
    }
}

// ---------------------------------------------------------------------------
// How long a kept commit is kept
// ---------------------------------------------------------------------------

const DAY: u64 = 24 * 60 * 60;

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A session that sat failed for longer than a kept commit's lifetime and
/// then landed. While its row had not landed the row kept the commit,
/// whatever its age. The landing is when that stops, so it is when the
/// commit's time starts: counted from when the commit was kept, the first
/// sweep after the landing would drop it.
#[test]
fn a_kept_commits_time_is_counted_from_the_landing() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    // Kept by a restore of an attempt long ago.
    let long_ago = now_seconds() - 400 * DAY;
    let kept =
        git::keep_changes_at(&lab.repo.main, &lab.session_id, &lab.repo.base, long_ago).unwrap();
    let sweep_after = |days: u64| {
        sweep_kept_refs_in(
            &lab.store,
            lab.repo.clone.path(),
            SystemTime::now() + Duration::from_secs(days * DAY),
        )
    };
    assert_eq!(sweep_after(0), [""; 0], "the row keeps it until it lands");
    let before = now_seconds();

    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    assert_eq!(lab.settle(&prepared, completed()), completed());
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));

    let [now_kept] = git::list_kept_refs(&lab.repo.main)
        .unwrap()
        .try_into()
        .expect("one kept ref");
    assert_eq!(now_kept.commit, kept.commit);
    let kept_at = now_kept.kept_at.expect("a time in its name");
    assert!(
        (before..=now_seconds()).contains(&kept_at),
        "its time is the landing's, not {long_ago}: {kept_at}"
    );
    assert_eq!(sweep_after(0), [""; 0], "the next launch leaves it");
    assert_eq!(sweep_after(29), [""; 0]);
    assert_eq!(sweep_after(31), [now_kept.reference]);
    assert_eq!(lab.kept(), [""; 0]);
}

/// The sweep at launch runs beside the queue, so a landing can be recorded
/// while it runs. Whatever the sweep makes of the row then, the commit
/// the session kept long ago still has a ref afterwards: its time is
/// counted again before the row reads as landed, while the row keeps it.
///
/// Here the sweep is at its two worst moments for a landing that counted
/// the time after the write. One sweep listed the refs before the landing
/// and reads the row the moment it is written: it finds a landed row that
/// names nothing, and deletes the old ref it listed. Another starts at
/// that moment. Neither may take the commit's last ref.
#[test]
fn a_sweep_that_runs_while_a_landing_is_recorded_leaves_the_kept_commit_its_ref() {
    let lab = lab();
    lab.repo.implement();
    lab.repo.land_a_conflicting_commit();
    let long_ago = now_seconds() - 400 * DAY;
    let kept =
        git::keep_changes_at(&lab.repo.main, &lab.session_id, &lab.repo.base, long_ago).unwrap();
    let prepared = lab.prepared_turn();
    lab.agent_lands_over_the_conflict();
    // The first sweep has listed the refs, and has yet to read the row.
    let listed = git::list_kept_refs(&lab.repo.main).unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    let swept = Rc::new(Cell::new(false));
    settle::seams::once_the_phase_is_written({
        let (store, clone) = (Arc::clone(&lab.store), lab.repo.clone.path().to_path_buf());
        let (session_id, swept) = (lab.session_id.clone(), Rc::clone(&swept));
        move || {
            let row = store.get_session(&session_id).unwrap();
            assert!(!keeps_side_worktree(row.as_ref()), "the row has landed");
            assert_eq!(row.unwrap().error_message, None);
            // So the first sweep lets go of what it listed, if it is there.
            for kept in &listed {
                let _ = git::delete_kept_ref(&clone, kept);
            }
            sweep_kept_refs_in(&store, &clone, SystemTime::now());
            swept.set(true);
        }
    });

    assert_eq!(lab.settle(&prepared, completed()), completed());

    assert!(swept.get(), "the sweeps ran while the landing was recorded");
    assert_eq!(lab.phase(), Some(IndependentPhase::Integrated));
    assert_eq!(lab.kept(), [kept.commit], "the commit still has a ref");
    let [now_kept] = git::list_kept_refs(&lab.repo.main)
        .unwrap()
        .try_into()
        .expect("one kept ref");
    assert!(now_kept.kept_at.expect("a time in its name") > long_ago);
}
