//! Tests for moving the images of rows that settled before migration 0053
//! to files (`tool_image_backfill.rs`).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use rusqlite::params;
use serde_json::{json, Value};

use super::models::MessageRole;
use super::tool_bodies::is_settled_tool_status;
use super::tool_image_backfill::{Pacing, ToolImageBackfill, SETTLED_STATUSES};
use super::tool_image_files::hash_of;
use super::tool_image_settle_tests::{
    acp_image, all_image_rows, claude_image, dir, files, image, image_rows, store_with_session,
    stored_bodies, stored_ref, tool_row, tool_update, write_as_old_build, JPEG, PNG,
};
use super::{Store, ToolImageField};

/// No waits, and steps large enough to take a test's rows in one.
const AT_ONCE: Pacing = Pacing {
    scan_rows: 512,
    batch_bytes: 8 * 1024 * 1024,
    quiet: Duration::ZERO,
    recheck: Duration::from_millis(1),
    pause: Duration::ZERO,
    progress_every: Duration::from_secs(3600),
    cursor_every: Duration::from_secs(3600),
};

/// No waits, and one row with images to a step.
const ROW_BY_ROW: Pacing = Pacing {
    batch_bytes: 1,
    ..AT_ONCE
};

fn backfill(store: &Store) -> Option<ToolImageBackfill> {
    store
        .backfill_tool_images_paced(&AT_ONCE, &mut || true)
        .unwrap()
}

fn cursor(store: &Store) -> i64 {
    let conn = store.hold_connection();
    conn.query_row(
        "SELECT tool_image_backfill_cursor FROM app_metadata WHERE id = 1",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

/// A settled row with one image of its own in `acp_raw_output`, as a build
/// from before migration 0053 left it.
fn old_row(store: &Store, session: &super::Session, picture: &[u8]) -> i64 {
    let id = tool_row(store, session);
    write_as_old_build(
        store,
        id,
        &json!([claude_image(picture, "image/png")]),
        &Value::Null,
    );
    id
}

/// The point of it: a row the walk has moved is the row the settling write
/// would have left, in its columns, in `tool_images`, on disk, and through
/// every read.
#[test]
fn a_backfilled_row_is_what_the_settling_write_leaves() {
    let (store, session) = store_with_session();
    let output = json!([{"type": "text", "text": "2 images"}, claude_image(PNG, "image/png")]);
    let content = json!([acp_image(PNG, "image/png"), acp_image(JPEG, "image/jpeg")]);

    let old = tool_row(&store, &session);
    write_as_old_build(&store, old, &output, &content);
    let before = [
        image(&store, old, ToolImageField::Output, 1),
        image(&store, old, ToolImageField::Content, 0),
        image(&store, old, ToolImageField::Content, 1),
    ];
    let body_before = store.get_tool_call_body(old).unwrap().unwrap();
    let transcript_before = store.get_session_messages(&session.id).unwrap();

    let done = backfill(&store).expect("a walk");
    assert!(done.finished);
    assert_eq!((done.rows, done.images, done.changed), (1, 3, 0));
    assert_eq!(done.image_bytes, (2 * PNG.len() + JPEG.len()) as u64);
    assert_eq!(
        done.column_bytes_before,
        (output.to_string().len() + content.to_string().len()) as u64
    );
    let (old_output, old_content) = stored_bodies(&store, old);
    assert_eq!(
        done.column_bytes_after,
        (old_output.as_ref().unwrap().len() + old_content.as_ref().unwrap().len()) as u64
    );

    // The same row, settled by the write path.
    let new = tool_row(&store, &session);
    store
        .update_message_acp_metadata(
            new,
            &tool_update(Some("completed"), Some(output), Some(content)),
        )
        .unwrap();
    assert_eq!(
        (old_output, old_content),
        stored_bodies(&store, new),
        "the columns"
    );
    assert_eq!(image_rows(&store, old), image_rows(&store, new));
    assert_eq!(image_rows(&store, old).len(), 3);
    let mut expected = vec![hash_of(PNG), hash_of(JPEG)];
    expected.sort();
    assert_eq!(files(&store), expected);

    // And nothing a reader is given has changed.
    let after = [
        image(&store, old, ToolImageField::Output, 1),
        image(&store, old, ToolImageField::Content, 0),
        image(&store, old, ToolImageField::Content, 1),
    ];
    assert_eq!(before, after);
    let body_after = store.get_tool_call_body(old).unwrap().unwrap();
    assert_eq!(body_before.acp_raw_output, body_after.acp_raw_output);
    assert_eq!(body_before.acp_content, body_after.acp_content);
    let transcript_after = store.get_session_messages(&session.id).unwrap();
    assert_eq!(transcript_before[0].acp, transcript_after[0].acp);
}

/// Only settled rows with inline images are touched: not a row still in
/// flight, a row with no image, a row whose images are in files already, or
/// a message that is not a tool row.
#[test]
fn only_settled_rows_with_inline_images_are_moved() {
    let (store, session) = store_with_session();
    let in_flight = tool_row(&store, &session);
    let running = tool_update(
        Some("in_progress"),
        Some(json!([claude_image(PNG, "image/png")])),
        None,
    );
    store
        .update_message_acp_metadata(in_flight, &running)
        .unwrap();
    let no_image = tool_row(&store, &session);
    write_as_old_build(
        &store,
        no_image,
        &json!([{"type": "text", "text": "an \"image\" with \"data\" in its words"}]),
        &Value::Null,
    );
    let in_files = tool_row(&store, &session);
    store
        .update_message_acp_metadata(
            in_files,
            &tool_update(
                Some("completed"),
                Some(json!([claude_image(JPEG, "image/jpeg")])),
                None,
            ),
        )
        .unwrap();
    store
        .add_session_message(&session.id, MessageRole::Assistant, "\"image\" \"data\"")
        .unwrap();
    let rows = [in_flight, no_image, in_files];
    let before: Vec<_> = rows.iter().map(|id| stored_bodies(&store, *id)).collect();

    let done = backfill(&store).expect("a walk");
    assert!(done.finished);
    assert_eq!((done.rows, done.images, done.writes), (0, 0, 0));
    assert_eq!(done.walked, 4);
    let after: Vec<_> = rows.iter().map(|id| stored_bodies(&store, *id)).collect();
    assert_eq!(before, after);
    assert_eq!(files(&store), [hash_of(JPEG)]);
    assert_eq!(all_image_rows(&store), 1);

    // The in-flight row settles later, through the write path.
    store
        .update_message_acp_metadata(in_flight, &tool_update(Some("completed"), None, None))
        .unwrap();
    assert_eq!(image_rows(&store, in_flight).len(), 1);
}

/// A walk that is stopped carries on from its cursor: each row is moved
/// once, and a walk with nothing left says so.
#[test]
fn a_stopped_walk_carries_on_from_its_cursor() {
    let (store, session) = store_with_session();
    let pictures: [&[u8]; 3] = [b"one", b"two", b"three"];
    let rows: Vec<i64> = pictures
        .iter()
        .map(|picture| old_row(&store, &session, picture))
        .collect();
    assert_eq!(cursor(&store), 0);

    // Stopped after its first step, as by a quit.
    let mut steps = 0;
    let first = store
        .backfill_tool_images_paced(&ROW_BY_ROW, &mut || {
            steps += 1;
            steps <= 1
        })
        .unwrap()
        .expect("a walk");
    assert!(!first.finished);
    assert_eq!((first.rows, first.writes), (1, 1));
    assert_eq!(cursor(&store), rows[0]);
    assert_eq!(image_rows(&store, rows[0]).len(), 1);
    assert_eq!(image_rows(&store, rows[1]), []);

    let second = store
        .backfill_tool_images_paced(&ROW_BY_ROW, &mut || true)
        .unwrap()
        .expect("a walk");
    assert!(second.finished);
    assert_eq!(
        (second.rows, second.writes, second.walked),
        (2, 2, 2),
        "the first row is not read again"
    );
    assert_eq!(cursor(&store), rows[2]);
    for (row, picture) in rows.iter().zip(pictures) {
        assert_eq!(
            image(&store, *row, ToolImageField::Output, 0),
            ("image/png".to_string(), picture.to_vec())
        );
        assert_eq!(image_rows(&store, *row).len(), 1);
    }

    assert_eq!(backfill(&store), None, "nothing is left to walk");

    // A later launch walks only what was added since.
    let late = old_row(&store, &session, b"four");
    let third = backfill(&store).expect("a walk");
    assert_eq!((third.rows, third.walked), (1, 1));
    assert_eq!(cursor(&store), late);
}

/// A kill between a step's files and its rows: the files are there and
/// nothing names them, the cursor has not moved, and the next walk does the
/// step again.
#[test]
fn a_step_killed_before_its_write_is_done_again() {
    let (store, session) = store_with_session();
    let row = old_row(&store, &session, PNG);
    let before = stored_bodies(&store, row);
    let step = store
        .read_backfill_step(dir(&store), 0, row, &AT_ONCE)
        .unwrap();
    assert_eq!(step.rows.len(), 1);
    drop(step);
    assert_eq!(files(&store), [hash_of(PNG)]);
    assert_eq!(stored_bodies(&store, row), before);
    assert_eq!(cursor(&store), 0);

    let done = backfill(&store).expect("a walk");
    assert_eq!((done.rows, done.images), (1, 1));
    assert_eq!(
        image(&store, row, ToolImageField::Output, 0),
        ("image/png".to_string(), PNG.to_vec())
    );
    assert_eq!(files(&store), [hash_of(PNG)]);
}

/// A sweep for unused files between a step's files and its rows takes the
/// files, since nothing names them yet. The write puts them back before it
/// names them.
#[test]
fn a_sweep_between_the_files_and_the_rows_loses_nothing() {
    let (store, session) = store_with_session();
    let row = old_row(&store, &session, PNG);
    let mut step = store
        .read_backfill_step(dir(&store), 0, row, &AT_ONCE)
        .unwrap();
    assert_eq!(store.remove_unreferenced_tool_images().unwrap(), 1);
    assert_eq!(files(&store), Vec::<String>::new());

    let mut done = ToolImageBackfill::default();
    let written = store
        .write_backfill_step(&mut step.rows, step.last_id.unwrap(), &mut done)
        .unwrap();
    assert!(!written.file_failed);
    assert_eq!(written.cursor, row);
    assert_eq!(done.rows, 1);
    assert_eq!(files(&store), [hash_of(PNG)]);
    assert_eq!(
        image(&store, row, ToolImageField::Output, 0),
        ("image/png".to_string(), PNG.to_vec())
    );
    // And a sweep afterwards leaves the file: a row names it.
    assert_eq!(store.remove_unreferenced_tool_images().unwrap(), 0);
}

/// A row a session writes to between the step's read and its write is left
/// as that write made it. The cursor still passes it.
#[test]
fn a_row_that_changed_since_it_was_read_is_left() {
    let (store, session) = store_with_session();
    let changed = old_row(&store, &session, PNG);
    let unsettled = old_row(&store, &session, b"another");
    let untouched = old_row(&store, &session, b"a third");
    let mut step = store
        .read_backfill_step(dir(&store), 0, untouched, &AT_ONCE)
        .unwrap();
    assert_eq!(step.rows.len(), 3);

    // A later update of a settled row replaces the body it brings.
    store
        .update_message_acp_metadata(
            changed,
            &tool_update(None, Some(json!([claude_image(JPEG, "image/jpeg")])), None),
        )
        .unwrap();
    // And one puts its row back in flight.
    store
        .update_message_acp_metadata(unsettled, &tool_update(Some("in_progress"), None, None))
        .unwrap();
    let after_updates = (
        stored_bodies(&store, changed),
        image_rows(&store, changed),
        stored_bodies(&store, unsettled),
    );

    let mut done = ToolImageBackfill::default();
    store
        .write_backfill_step(&mut step.rows, step.last_id.unwrap(), &mut done)
        .unwrap();
    assert_eq!((done.rows, done.changed), (1, 2));
    assert_eq!(
        after_updates,
        (
            stored_bodies(&store, changed),
            image_rows(&store, changed),
            stored_bodies(&store, unsettled),
        )
    );
    assert_eq!(image_rows(&store, unsettled), []);
    assert_eq!(
        image(&store, changed, ToolImageField::Output, 0),
        ("image/jpeg".to_string(), JPEG.to_vec())
    );
    assert_eq!(image_rows(&store, untouched).len(), 1);
    assert_eq!(cursor(&store), untouched);
}

/// A row with one image already in a file and one still inline (its file
/// could not be written when the row settled) gets the second moved, and
/// keeps the first.
#[test]
fn a_row_with_some_images_in_files_gets_the_rest_moved() {
    let (store, session) = store_with_session();
    let row = tool_row(&store, &session);
    store
        .update_message_acp_metadata(
            row,
            &tool_update(
                Some("completed"),
                Some(json!([claude_image(PNG, "image/png")])),
                None,
            ),
        )
        .unwrap();
    // Put a second, inline block beside the stored one.
    let mixed = json!([
        {"type": "image", "ref": stored_ref(PNG), "mimeType": "image/png"},
        claude_image(JPEG, "image/jpeg"),
    ]);
    store
        .hold_connection()
        .execute(
            "UPDATE session_messages SET acp_raw_output = ?1 WHERE id = ?2",
            params![mixed.to_string(), row],
        )
        .unwrap();

    let done = backfill(&store).expect("a walk");
    assert_eq!((done.rows, done.images), (1, 1));
    assert_eq!(
        stored_bodies(&store, row).0.unwrap(),
        json!([
            {"type": "image", "ref": stored_ref(PNG), "mimeType": "image/png"},
            {"type": "image", "ref": stored_ref(JPEG), "mimeType": "image/jpeg"},
        ])
        .to_string()
    );
    assert_eq!(
        image(&store, row, ToolImageField::Output, 0),
        ("image/png".to_string(), PNG.to_vec())
    );
    assert_eq!(
        image(&store, row, ToolImageField::Output, 1),
        ("image/jpeg".to_string(), JPEG.to_vec())
    );
}

/// A payload that is not base64 can never be moved. Its row keeps it, the
/// rows round it are moved, and the cursor passes.
#[test]
fn an_undecodable_image_is_passed_over() {
    let (store, session) = store_with_session();
    let broken = tool_row(&store, &session);
    let output = json!([{"type": "image", "source": {
        "type": "base64", "media_type": "image/png", "data": "not base64!",
    }}]);
    write_as_old_build(&store, broken, &output, &Value::Null);
    let good = old_row(&store, &session, PNG);

    let done = backfill(&store).expect("a walk");
    assert!(done.finished);
    assert_eq!(done.rows, 1);
    assert_eq!(stored_bodies(&store, broken).0.unwrap(), output.to_string());
    assert_eq!(image_rows(&store, good).len(), 1);
    assert_eq!(cursor(&store), good);
    assert_eq!(backfill(&store), None);
}

/// A file that cannot be written stops the walk in front of its row, so a
/// later walk moves it. The rows before it are moved.
#[test]
fn a_file_that_cannot_be_written_stops_the_walk_before_its_row() {
    let (store, session) = store_with_session();
    let first = old_row(&store, &session, b"one");
    let second = old_row(&store, &session, b"two");
    // A file where the second image's shard directory should be.
    let shard = dir(&store).path(&hash_of(b"two"));
    let shard = shard.parent().unwrap();
    std::fs::create_dir_all(dir(&store).root()).unwrap();
    std::fs::write(shard, b"in the way").unwrap();
    assert_ne!(
        hash_of(b"one")[..2],
        hash_of(b"two")[..2],
        "the two images are in different shards"
    );

    let stopped = store
        .backfill_tool_images_paced(&ROW_BY_ROW, &mut || true)
        .unwrap()
        .expect("a walk");
    assert!(!stopped.finished);
    assert_eq!(stopped.rows, 1);
    assert_eq!(cursor(&store), first);
    assert_eq!(image_rows(&store, second), []);
    assert_eq!(
        image(&store, second, ToolImageField::Output, 0),
        ("image/png".to_string(), b"two".to_vec()),
        "still read from its column"
    );

    std::fs::remove_file(shard).unwrap();
    let done = backfill(&store).expect("a walk");
    assert!(done.finished);
    assert_eq!(done.rows, 1);
    assert_eq!(image_rows(&store, second).len(), 1);
}

/// A file can also be lost after the move: a sweep takes it, and the write
/// cannot put it back. The write then ends in front of that row, with the
/// rows before it written and the cursor short of the row, so a later walk
/// moves it. It is not counted as a row a session changed.
#[test]
fn a_file_that_cannot_be_put_back_stops_the_write_before_its_row() {
    let (store, session) = store_with_session();
    let first = old_row(&store, &session, b"one");
    let second = old_row(&store, &session, b"two");
    let mut step = store
        .read_backfill_step(dir(&store), 0, second, &AT_ONCE)
        .unwrap();
    assert_eq!(step.rows.len(), 2);
    assert!(!step.file_failed);

    // The sweep takes both files, and the second cannot be written again:
    // a file is where its shard directory was.
    assert_eq!(store.remove_unreferenced_tool_images().unwrap(), 2);
    let shard = dir(&store).path(&hash_of(b"two"));
    let shard = shard.parent().unwrap();
    std::fs::remove_dir(shard).unwrap();
    std::fs::write(shard, b"in the way").unwrap();

    let mut done = ToolImageBackfill::default();
    let written = store
        .write_backfill_step(&mut step.rows, step.last_id.unwrap(), &mut done)
        .unwrap();
    assert!(written.file_failed);
    assert_eq!(written.cursor, second - 1);
    assert_eq!(cursor(&store), second - 1);
    assert_eq!((done.rows, done.changed), (1, 0));
    assert_eq!(image_rows(&store, first).len(), 1);
    assert_eq!(image_rows(&store, second), []);
    assert_eq!(
        image(&store, second, ToolImageField::Output, 0),
        ("image/png".to_string(), b"two".to_vec()),
        "still read from its column"
    );

    std::fs::remove_file(shard).unwrap();
    let done = backfill(&store).expect("a walk");
    assert!(done.finished);
    assert_eq!(done.rows, 1);
    assert_eq!(image_rows(&store, second).len(), 1);
}

/// While a session's write is queued or running the walk waits, and it
/// carries on once the queue has been quiet for long enough.
#[test]
fn the_walk_waits_while_a_session_is_writing() {
    let (store, session) = store_with_session();
    let row = old_row(&store, &session, PNG);
    let pacing = Pacing {
        quiet: Duration::from_millis(50),
        ..AT_ONCE
    };
    let (release, released) = mpsc::channel::<()>();
    let (running, is_running) = mpsc::channel::<()>();
    store.queue_write(move |_| {
        let _ = running.send(());
        let _ = released.recv();
    });
    is_running.recv().unwrap();
    assert_eq!(store.writes_quiet_for(), None);

    std::thread::scope(|scope| {
        let walk = scope.spawn(|| {
            store
                .backfill_tool_images_paced(&pacing, &mut || true)
                .unwrap()
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!walk.is_finished());
        assert_eq!(image_rows(&store, row), [], "nothing is written meanwhile");
        assert_eq!(files(&store), Vec::<String>::new(), "or read");

        let let_go = Instant::now();
        release.send(()).unwrap();
        let done = walk.join().unwrap().expect("a walk");
        assert!(done.finished);
        assert_eq!(done.rows, 1);
        assert!(done.waited >= Duration::from_millis(200));
        assert!(
            let_go.elapsed() >= pacing.quiet,
            "the queue had to stay quiet first"
        );
    });
    assert_eq!(image_rows(&store, row).len(), 1);
}

/// The queue's quiet time starts over with each write.
#[test]
fn the_write_queue_says_how_long_it_has_been_quiet() {
    let (store, _session) = store_with_session();
    assert_eq!(
        store.writes_quiet_for(),
        Some(Duration::MAX),
        "no queue yet"
    );
    store.queue_write(|_| {});
    assert!(store.flush_writes_blocking(Duration::from_secs(30)));
    let deadline = Instant::now() + Duration::from_secs(30);
    let quiet = loop {
        // The flush's own job may still be ending.
        match store.writes_quiet_for() {
            Some(quiet) => break quiet,
            None => assert!(Instant::now() < deadline, "the queue never went quiet"),
        }
        std::thread::yield_now();
    };
    assert!(quiet < Duration::from_secs(30));
    std::thread::sleep(Duration::from_millis(20));
    assert!(store.writes_quiet_for().unwrap() >= Duration::from_millis(20));
}

/// The walk's reads are in the background lane, so they leave readers for
/// the UI: with the lane full it waits, however many readers are free.
#[test]
fn the_walk_reads_in_the_background_lane() {
    let (store, session) = store_with_session();
    old_row(&store, &session, PNG);
    let places = super::connections::READERS - super::read_lane::RESERVED_FOR_FOREGROUND;
    let (holding, held) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let released = std::sync::Mutex::new(released);
    let (store, released) = (&store, &released);
    std::thread::scope(|scope| {
        // A thread to a place: one thread's background reads share one.
        for _ in 0..places {
            let holding = holding.clone();
            scope.spawn(move || {
                super::background_reads(|| {
                    let _reader = store.read_conn();
                    holding.send(()).unwrap();
                    let _ = released.lock().unwrap().recv();
                });
            });
        }
        for _ in 0..places {
            held.recv().unwrap();
        }
        let walk = scope.spawn(|| backfill(store));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!walk.is_finished(), "the lane is full");
        // A foreground read is still served.
        drop(store.read_conn());
        drop(release);
        assert_eq!(walk.join().unwrap().expect("a walk").rows, 1);
    });
}

/// The SQL's list of terminal statuses is the one the write path settles
/// on.
#[test]
fn the_settled_statuses_are_the_write_paths() {
    let statuses: Vec<&str> = SETTLED_STATUSES
        .split(',')
        .map(|status| status.trim().trim_matches('\''))
        .collect();
    assert_eq!(statuses.len(), 7);
    for status in &statuses {
        assert!(is_settled_tool_status(Some(status)), "{status}");
    }
    for status in ["in_progress", "pending", ""] {
        assert!(!statuses.contains(&status));
        assert!(!is_settled_tool_status(Some(status)));
    }
    // Every status is moved.
    let (store, session) = store_with_session();
    for status in &statuses {
        let row = old_row(&store, &session, status.as_bytes());
        store
            .hold_connection()
            .execute(
                "UPDATE session_messages SET acp_tool_status = ?1 WHERE id = ?2",
                params![status, row],
            )
            .unwrap();
    }
    assert_eq!(backfill(&store).expect("a walk").rows, 7);
}
