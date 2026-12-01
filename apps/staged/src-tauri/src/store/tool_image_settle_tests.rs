//! Tests for moving a settled tool row's images to files
//! (`tool_image_settle.rs`), and for reading them back either way.

use std::path::Path;

use base64::Engine;
use rusqlite::params;
use serde_json::{json, Value};

use super::models::{AcpMessageMetadata, Branch, MessageRole, Project, Session};
use super::tool_image_files::{hash_of, ToolImageDir};
use super::tool_image_settle::SettlingBodies;
use super::{Store, ToolImageField};

pub(super) const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfirst screenshot";
pub(super) const JPEG: &[u8] = b"\xff\xd8\xff\xe0second screenshot";

pub(super) fn encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// An image block as Claude's raw tool result carries one.
pub(super) fn claude_image(bytes: &[u8], mime_type: &str) -> Value {
    json!({"type": "image", "source": {
        "type": "base64", "media_type": mime_type, "data": encode(bytes),
    }})
}

/// An image block as ACP tool content carries one, with a key of its own.
pub(super) fn acp_image(bytes: &[u8], mime_type: &str) -> Value {
    json!({"type": "content", "content": {
        "type": "image", "mimeType": mime_type, "data": encode(bytes),
        "annotations": {"audience": ["user"]},
    }})
}

pub(super) fn stored_ref(bytes: &[u8]) -> String {
    format!("sha256:{}", hash_of(bytes))
}

pub(super) fn tool_update(
    status: Option<&str>,
    output: Option<Value>,
    content: Option<Value>,
) -> AcpMessageMetadata {
    AcpMessageMetadata {
        acp_event_kind: Some("tool_call_update".to_string()),
        acp_tool_call_id: Some("tc-1".to_string()),
        acp_tool_status: status.map(str::to_string),
        acp_raw_output: output,
        acp_content: content,
        ..Default::default()
    }
}

pub(super) fn store_with_session() -> (Store, Session) {
    let store = Store::in_memory().unwrap();
    let session = Session::new_running("screenshots", Path::new("/tmp"));
    store.create_session(&session).unwrap();
    (store, session)
}

pub(super) fn tool_row(store: &Store, session: &Session) -> i64 {
    store
        .add_tool_session_message(&session.id, MessageRole::ToolCall, "Screenshot", "tc-1")
        .unwrap()
}

pub(super) fn dir(store: &Store) -> &ToolImageDir {
    store.tool_image_dir.as_ref().expect("an image directory")
}

/// The hash of every image file the store has, sorted.
pub(super) fn files(store: &Store) -> Vec<String> {
    let mut hashes = dir(store).hashes();
    hashes.sort();
    hashes
}

fn sorted(mut hashes: Vec<String>) -> Vec<String> {
    hashes.sort();
    hashes
}

/// `(field, block index, hash, MIME type, size)` of a message's rows.
pub(super) fn image_rows(
    store: &Store,
    message_id: i64,
) -> Vec<(String, i64, String, String, i64)> {
    let conn = store.hold_connection();
    let mut statement = conn
        .prepare(
            "SELECT field, block_index, hash, mime_type, size_bytes FROM tool_images
             WHERE message_id = ?1 ORDER BY field, block_index",
        )
        .unwrap();
    let rows = statement
        .query_map(params![message_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

pub(super) fn all_image_rows(store: &Store) -> i64 {
    let conn = store.hold_connection();
    conn.query_row("SELECT COUNT(*) FROM tool_images", [], |row| row.get(0))
        .unwrap()
}

/// The row's two bodies exactly as the table holds them.
pub(super) fn stored_bodies(store: &Store, message_id: i64) -> (Option<String>, Option<String>) {
    let conn = store.hold_connection();
    conn.query_row(
        "SELECT acp_raw_output, acp_content FROM session_messages WHERE id = ?1",
        params![message_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

/// Write a row's status and bodies behind the store's back, as a build from
/// before migration 0053 left a settled row: base64 in the columns, nothing
/// in `tool_images`.
pub(super) fn write_as_old_build(store: &Store, message_id: i64, output: &Value, content: &Value) {
    let conn = store.hold_connection();
    conn.execute(
        "UPDATE session_messages
         SET acp_event_kind = 'tool_call_update', acp_tool_status = 'completed',
             acp_raw_output = ?1, acp_content = ?2
         WHERE id = ?3",
        params![output.to_string(), content.to_string(), message_id],
    )
    .unwrap();
}

pub(super) fn image(
    store: &Store,
    message_id: i64,
    field: ToolImageField,
    index: usize,
) -> (String, Vec<u8>) {
    let image = store
        .get_tool_image(message_id, field, index)
        .unwrap()
        .expect("an image");
    (image.mime_type, image.bytes)
}

/// The update that carries a result and its terminal status, which is how a
/// screenshot usually arrives: the images go to files, the columns keep a
/// block naming each, and the table maps every block to its file.
#[test]
fn a_settling_update_moves_its_images_to_files() {
    let (store, session) = store_with_session();
    let id = tool_row(&store, &session);
    let output = json!([{"type": "text", "text": "2 images"}, claude_image(PNG, "image/png")]);
    let content = json!([acp_image(PNG, "image/png"), acp_image(JPEG, "image/jpeg")]);
    store
        .update_message_acp_metadata(
            id,
            &tool_update(
                Some("completed"),
                Some(output.clone()),
                Some(content.clone()),
            ),
        )
        .unwrap();

    // One file per distinct image: the copy in each column shares one.
    assert_eq!(files(&store), sorted(vec![hash_of(PNG), hash_of(JPEG)]));
    assert_eq!(dir(&store).read(&hash_of(PNG)).unwrap(), PNG);
    assert_eq!(dir(&store).read(&hash_of(JPEG)).unwrap(), JPEG);
    assert_eq!(
        image_rows(&store, id),
        [
            (
                "content".to_string(),
                0,
                hash_of(PNG),
                "image/png".to_string(),
                PNG.len() as i64
            ),
            (
                "content".to_string(),
                1,
                hash_of(JPEG),
                "image/jpeg".to_string(),
                JPEG.len() as i64
            ),
            (
                "output".to_string(),
                1,
                hash_of(PNG),
                "image/png".to_string(),
                PNG.len() as i64
            ),
        ]
    );

    // The row holds no base64, and every other key of a block is kept.
    let (stored_output, stored_content) = stored_bodies(&store, id);
    assert_eq!(
        serde_json::from_str::<Value>(&stored_output.unwrap()).unwrap(),
        json!([
            {"type": "text", "text": "2 images"},
            {"type": "image", "ref": stored_ref(PNG), "mimeType": "image/png"},
        ])
    );
    assert_eq!(
        serde_json::from_str::<Value>(&stored_content.unwrap()).unwrap(),
        json!([
            {"type": "content", "content": {
                "type": "image", "ref": stored_ref(PNG), "mimeType": "image/png",
                "annotations": {"audience": ["user"]},
            }},
            {"type": "content", "content": {
                "type": "image", "ref": stored_ref(JPEG), "mimeType": "image/jpeg",
                "annotations": {"audience": ["user"]},
            }},
        ])
    );

    assert_eq!(
        image(&store, id, ToolImageField::Output, 1),
        ("image/png".to_string(), PNG.to_vec())
    );
    assert_eq!(
        image(&store, id, ToolImageField::Content, 0),
        ("image/png".to_string(), PNG.to_vec())
    );
    assert_eq!(
        image(&store, id, ToolImageField::Content, 1),
        ("image/jpeg".to_string(), JPEG.to_vec())
    );
    // A block that is not an image, and an index past the end.
    assert_eq!(
        store.get_tool_image(id, ToolImageField::Output, 0).unwrap(),
        None
    );
    assert_eq!(
        store
            .get_tool_image(id, ToolImageField::Content, 2)
            .unwrap(),
        None
    );
}

/// The check the plan asks for: a row whose images are in files and a row
/// from before the migration, holding the same result inline, read the same.
/// Every transcript read gives both the same blocks (but for the message id
/// in each reference), and `get_tool_image` gives both the same bytes.
#[test]
fn a_row_with_files_reads_like_a_row_with_inline_images() {
    let (store, session) = store_with_session();
    let output = json!([{"type": "text", "text": "2 images"}, claude_image(PNG, "image/png")]);
    let content = json!([acp_image(PNG, "image/png"), acp_image(JPEG, "image/jpeg")]);

    let old = tool_row(&store, &session);
    write_as_old_build(&store, old, &output, &content);
    let new = tool_row(&store, &session);
    store
        .update_message_acp_metadata(
            new,
            &tool_update(
                Some("completed"),
                Some(output.clone()),
                Some(content.clone()),
            ),
        )
        .unwrap();

    // The old row was not touched: its base64 is where it was.
    let (old_output, old_content) = stored_bodies(&store, old);
    assert_eq!(old_output.unwrap(), output.to_string());
    assert_eq!(old_content.unwrap(), content.to_string());
    assert_eq!(image_rows(&store, old), []);

    let renumbered = |value: &Value| -> Value {
        serde_json::from_str(
            &value
                .to_string()
                .replace(&format!("\"{new}/"), &format!("\"{old}/")),
        )
        .unwrap()
    };
    let transcript = store.get_session_messages(&session.id).unwrap();
    let since = store
        .get_session_messages_since(&session.id, old, &[])
        .unwrap();
    let refetched = store
        .get_session_acp_metadata_messages_since(&session.id, 0, &[old, new])
        .unwrap();
    for rows in [&transcript, &since, &refetched] {
        assert_eq!(rows.len(), 2);
        let (old_row, new_row) = (&rows[0].acp, &rows[1].acp);
        assert_eq!(
            old_row.acp_raw_output.as_ref().unwrap(),
            &json!([
                {"type": "text", "text": "2 images"},
                {"type": "image", "ref": format!("{old}/output/1"), "mimeType": "image/png"},
            ])
        );
        assert_eq!(
            old_row.acp_raw_output.as_ref(),
            new_row.acp_raw_output.as_ref().map(renumbered).as_ref()
        );
        assert_eq!(
            old_row.acp_content.as_ref(),
            new_row.acp_content.as_ref().map(renumbered).as_ref()
        );
    }
    let old_body = store.get_tool_call_body(old).unwrap().unwrap();
    let new_body = store.get_tool_call_body(new).unwrap().unwrap();
    assert_eq!(
        old_body.acp_raw_output,
        new_body.acp_raw_output.as_ref().map(renumbered)
    );
    assert_eq!(
        old_body.acp_content,
        new_body.acp_content.as_ref().map(renumbered)
    );

    for (field, index) in [
        (ToolImageField::Output, 1),
        (ToolImageField::Content, 0),
        (ToolImageField::Content, 1),
    ] {
        assert_eq!(
            image(&store, old, field, index),
            image(&store, new, field, index),
            "{field}/{index}"
        );
    }
}

/// A result that arrives while the call is still running stays inline, and
/// writes no file. The update that settles the row brings only the status,
/// and moves what the row already holds.
#[test]
fn a_status_only_update_moves_the_images_the_row_already_holds() {
    let (store, session) = store_with_session();
    let id = tool_row(&store, &session);
    let output = json!([claude_image(PNG, "image/png")]);
    let content = json!([acp_image(JPEG, "image/jpeg")]);
    store
        .update_message_acp_metadata(
            id,
            &tool_update(
                Some("in_progress"),
                Some(output.clone()),
                Some(content.clone()),
            ),
        )
        .unwrap();
    assert_eq!(files(&store), Vec::<String>::new());
    assert_eq!(all_image_rows(&store), 0);
    let (stored_output, stored_content) = stored_bodies(&store, id);
    assert_eq!(stored_output.unwrap(), output.to_string());
    assert_eq!(stored_content.unwrap(), content.to_string());
    assert_eq!(
        store.get_tool_image(id, ToolImageField::Output, 0).unwrap(),
        None,
        "an in-flight row serves no reference"
    );

    store
        .update_message_acp_metadata(id, &tool_update(Some("completed"), None, None))
        .unwrap();
    assert_eq!(files(&store), sorted(vec![hash_of(PNG), hash_of(JPEG)]));
    let (stored_output, stored_content) = stored_bodies(&store, id);
    assert!(!stored_output.unwrap().contains("\"data\""));
    assert!(!stored_content.unwrap().contains("\"data\""));
    assert_eq!(
        image(&store, id, ToolImageField::Output, 0),
        ("image/png".to_string(), PNG.to_vec())
    );
    assert_eq!(
        image(&store, id, ToolImageField::Content, 0),
        ("image/jpeg".to_string(), JPEG.to_vec())
    );
}

/// The update that settles a row with the status alone writes the files of
/// what the row holds before it takes the write connection: they appear
/// while another thread still holds it. A synced file write on a starved
/// disk is then not a hold every other writer waits behind.
#[test]
fn a_status_only_update_writes_its_files_without_the_write_connection() {
    let (store, session) = store_with_session();
    let id = tool_row(&store, &session);
    store
        .update_message_acp_metadata(
            id,
            &tool_update(
                Some("in_progress"),
                Some(json!([claude_image(PNG, "image/png")])),
                Some(json!([acp_image(JPEG, "image/jpeg")])),
            ),
        )
        .unwrap();
    assert_eq!(files(&store), Vec::<String>::new());

    let held = store.hold_connection();
    std::thread::scope(|scope| {
        let settling = scope.spawn(|| {
            store
                .update_message_acp_metadata(id, &tool_update(Some("completed"), None, None))
                .unwrap();
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let both = sorted(vec![hash_of(PNG), hash_of(JPEG)]);
        while files(&store) != both || store.connection_waiters() == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the files were not written while the write connection was held elsewhere"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            !settling.is_finished(),
            "the row itself waits for the connection"
        );
        drop(held);
        settling.join().unwrap();
    });
    assert_eq!(all_image_rows(&store), 2);
    let (stored_output, stored_content) = stored_bodies(&store, id);
    assert!(!stored_output.unwrap().contains("\"data\""));
    assert!(!stored_content.unwrap().contains("\"data\""));
    assert_eq!(
        image(&store, id, ToolImageField::Output, 0),
        ("image/png".to_string(), PNG.to_vec())
    );
    assert_eq!(
        image(&store, id, ToolImageField::Content, 0),
        ("image/jpeg".to_string(), JPEG.to_vec())
    );
}

/// The bodies moved ahead of the write are used only if the row still holds
/// them. If another write reached the row in between, the settling write
/// moves what the row holds now, and never stores a body made from text
/// that is no longer there.
#[test]
fn a_body_prepared_ahead_is_dropped_if_the_row_changed_since() {
    let (store, session) = store_with_session();
    let id = tool_row(&store, &session);
    let in_flight = |output: Value| {
        store
            .update_message_acp_metadata(id, &tool_update(Some("in_progress"), Some(output), None))
            .unwrap();
    };
    in_flight(json!([claude_image(PNG, "image/png")]));

    let settle = tool_update(Some("completed"), None, None);
    let mut bodies = SettlingBodies::new(store.tool_image_dir.as_ref(), &settle);
    assert_eq!(bodies.wants_stored(), (true, true));
    let (output, content) = store
        .unsettled_image_bodies(id, bodies.wants_stored())
        .unwrap()
        .expect("the row is not settled");
    assert_eq!(content, None, "a column with no image is not read");
    bodies.prepare_stored(output, content);
    assert_eq!(files(&store), [hash_of(PNG)]);
    assert!(!bodies.has_images(), "prepared, and not yet the write's");

    // Another write replaces the result before the settling write runs.
    in_flight(json!([claude_image(JPEG, "image/jpeg")]));
    {
        let conn = store.hold_connection();
        bodies.move_stored(&conn, id).unwrap();
    }
    assert_eq!(bodies.moved().0, 1);
    let rewritten = bodies.output_json().unwrap();
    assert!(rewritten.contains(&hash_of(JPEG)), "{rewritten}");
    assert!(!rewritten.contains(&hash_of(PNG)), "{rewritten}");

    // Unchanged, the prepared body is the one taken.
    let mut bodies = SettlingBodies::new(store.tool_image_dir.as_ref(), &settle);
    let (output, content) = store
        .unsettled_image_bodies(id, bodies.wants_stored())
        .unwrap()
        .unwrap();
    bodies.prepare_stored(output, content);
    {
        let conn = store.hold_connection();
        bodies.move_stored(&conn, id).unwrap();
    }
    assert!(bodies.output_json().unwrap().contains(&hash_of(JPEG)));

    // A settled row has nothing left to prepare, and a body the update
    // brings is never read from the row.
    store.update_message_acp_metadata(id, &settle).unwrap();
    assert_eq!(
        store.unsettled_image_bodies(id, (true, true)).unwrap(),
        None
    );
    let brings_output = tool_update(Some("completed"), Some(json!([])), None);
    let bodies = SettlingBodies::new(store.tool_image_dir.as_ref(), &brings_output);
    assert_eq!(bodies.wants_stored(), (false, true));
}

/// A settled row can be written again, by a replayed update or a late one.
/// A body it brings replaces the column and that column's rows, so no row
/// points at a block that is no longer there; a body it does not bring keeps
/// its own.
#[test]
fn a_later_update_of_a_settled_row_replaces_the_rows_of_the_body_it_brings() {
    let (store, session) = store_with_session();
    let id = tool_row(&store, &session);
    store
        .update_message_acp_metadata(
            id,
            &tool_update(
                Some("completed"),
                Some(json!([
                    claude_image(PNG, "image/png"),
                    claude_image(JPEG, "image/jpeg")
                ])),
                Some(json!([acp_image(PNG, "image/png")])),
            ),
        )
        .unwrap();
    assert_eq!(image_rows(&store, id).len(), 3);

    // No status this time: the row is settled already, which the write
    // learns from the row.
    store
        .update_message_acp_metadata(
            id,
            &tool_update(
                None,
                Some(json!([
                    {"type": "text", "text": "one image"},
                    claude_image(JPEG, "image/jpeg"),
                ])),
                None,
            ),
        )
        .unwrap();
    assert_eq!(
        image_rows(&store, id)
            .into_iter()
            .map(|(field, index, hash, ..)| (field, index, hash))
            .collect::<Vec<_>>(),
        [
            ("content".to_string(), 0, hash_of(PNG)),
            ("output".to_string(), 1, hash_of(JPEG)),
        ]
    );
    assert!(!stored_bodies(&store, id).0.unwrap().contains("\"data\""));
    assert_eq!(
        store.get_tool_image(id, ToolImageField::Output, 0).unwrap(),
        None
    );
    assert_eq!(
        image(&store, id, ToolImageField::Output, 1),
        ("image/jpeg".to_string(), JPEG.to_vec())
    );
    assert_eq!(
        image(&store, id, ToolImageField::Content, 0),
        ("image/png".to_string(), PNG.to_vec())
    );

    // A body with no image at all leaves that column with no rows.
    store
        .update_message_acp_metadata(id, &tool_update(None, Some(json!({"stdout": "ok"})), None))
        .unwrap();
    assert_eq!(image_rows(&store, id).len(), 1);
    assert_eq!(
        store.get_tool_image(id, ToolImageField::Output, 1).unwrap(),
        None
    );
}

/// A tool update with no call row of its own is inserted as a hidden row,
/// already settled, and its images are moved by the insert.
#[test]
fn a_row_inserted_settled_has_its_images_in_files() {
    let (store, session) = store_with_session();
    let id = store
        .add_acp_metadata_message(
            &session.id,
            &tool_update(
                Some("completed"),
                Some(json!({"content": [claude_image(PNG, "image/png")]})),
                None,
            ),
        )
        .unwrap();
    assert_eq!(files(&store), [hash_of(PNG)]);
    assert_eq!(
        serde_json::from_str::<Value>(&stored_bodies(&store, id).0.unwrap()).unwrap(),
        json!({"content": [
            {"type": "image", "ref": stored_ref(PNG), "mimeType": "image/png"},
        ]})
    );
    assert_eq!(
        image(&store, id, ToolImageField::Output, 0),
        ("image/png".to_string(), PNG.to_vec())
    );

    // In flight, the insert stores what it was given.
    let in_flight = store
        .add_acp_metadata_message(
            &session.id,
            &tool_update(
                Some("in_progress"),
                Some(json!([claude_image(JPEG, "image/jpeg")])),
                None,
            ),
        )
        .unwrap();
    assert!(stored_bodies(&store, in_flight)
        .0
        .unwrap()
        .contains("\"data\""));
    assert_eq!(files(&store), [hash_of(PNG)]);
}

/// A payload that is not base64 cannot be a file. The block stays as it is,
/// and the block beside it still moves.
#[test]
fn an_undecodable_image_stays_inline() {
    let (store, session) = store_with_session();
    let id = tool_row(&store, &session);
    let broken = json!({"type": "image", "mimeType": "image/png", "data": "not base64!"});
    store
        .update_message_acp_metadata(
            id,
            &tool_update(
                Some("completed"),
                Some(json!([broken.clone(), claude_image(PNG, "image/png")])),
                None,
            ),
        )
        .unwrap();
    let stored: Value = serde_json::from_str(&stored_bodies(&store, id).0.unwrap()).unwrap();
    assert_eq!(stored[0], broken);
    assert_eq!(stored[1]["ref"], stored_ref(PNG));
    assert!(store.get_tool_image(id, ToolImageField::Output, 0).is_err());
    assert_eq!(
        image(&store, id, ToolImageField::Output, 1),
        ("image/png".to_string(), PNG.to_vec())
    );
}

/// With nowhere to write a file, the row is stored as it always was and
/// reads through the fallback.
#[test]
fn an_image_that_cannot_be_written_stays_inline() {
    let (store, session) = store_with_session();
    // A file where the directory should be.
    std::fs::write(dir(&store).root(), b"in the way").unwrap();
    let id = tool_row(&store, &session);
    let output = json!([claude_image(PNG, "image/png")]);
    store
        .update_message_acp_metadata(
            id,
            &tool_update(Some("completed"), Some(output.clone()), None),
        )
        .unwrap();
    assert_eq!(stored_bodies(&store, id).0.unwrap(), output.to_string());
    assert_eq!(all_image_rows(&store), 0);
    assert_eq!(
        image(&store, id, ToolImageField::Output, 0),
        ("image/png".to_string(), PNG.to_vec())
    );
}

/// A row that names a file which is gone is an error, not an empty image.
#[test]
fn a_missing_file_is_an_error() {
    let (store, session) = store_with_session();
    let id = tool_row(&store, &session);
    store
        .update_message_acp_metadata(
            id,
            &tool_update(
                Some("completed"),
                Some(json!([claude_image(PNG, "image/png")])),
                None,
            ),
        )
        .unwrap();
    dir(&store).remove(&hash_of(PNG)).unwrap();
    let error = store
        .get_tool_image(id, ToolImageField::Output, 0)
        .unwrap_err();
    assert!(error.0.contains(&hash_of(PNG)), "{error}");
}

/// A file written ahead of the write connection can be removed before its
/// row is written, by a sweep that finds no row naming it yet. The write
/// checks once it holds the transaction, and puts the file back.
#[test]
fn a_file_removed_before_its_row_is_written_is_put_back() {
    let (store, _session) = store_with_session();
    let metadata = tool_update(
        Some("completed"),
        Some(json!([claude_image(PNG, "image/png")])),
        None,
    );
    let mut bodies = SettlingBodies::new(store.tool_image_dir.as_ref(), &metadata);
    bodies.move_supplied();
    assert_eq!(files(&store), [hash_of(PNG)]);

    // The sweep: nothing names the file.
    assert_eq!(store.remove_unreferenced_tool_images().unwrap(), 1);
    assert_eq!(files(&store), Vec::<String>::new());

    assert!(bodies.confirm_files());
    assert!(bodies.has_images());
    assert_eq!(dir(&store).read(&hash_of(PNG)).unwrap(), PNG);
}

/// Deleting a session takes its messages and their `tool_images` rows, and
/// then the files only it used. A file another session's row names stays
/// until that session goes too.
#[test]
fn deleting_a_session_removes_the_files_only_it_used() {
    let (store, first) = store_with_session();
    let second = Session::new_running("more screenshots", Path::new("/tmp"));
    store.create_session(&second).unwrap();
    let settle = |session: &Session, images: Value| {
        let id = tool_row(&store, session);
        store
            .update_message_acp_metadata(id, &tool_update(Some("completed"), Some(images), None))
            .unwrap();
        id
    };
    settle(
        &first,
        json!([
            claude_image(PNG, "image/png"),
            claude_image(JPEG, "image/jpeg")
        ]),
    );
    let kept = settle(&second, json!([claude_image(PNG, "image/png")]));
    assert_eq!(files(&store), sorted(vec![hash_of(PNG), hash_of(JPEG)]));

    // The files go on another thread, after the delete has returned.
    store.delete_session(&first.id).unwrap();
    store.wait_for_tool_image_sweep();
    assert_eq!(files(&store), [hash_of(PNG)]);
    assert_eq!(all_image_rows(&store), 1);
    assert_eq!(
        image(&store, kept, ToolImageField::Output, 0),
        ("image/png".to_string(), PNG.to_vec())
    );

    store.delete_session(&second.id).unwrap();
    store.wait_for_tool_image_sweep();
    assert_eq!(files(&store), Vec::<String>::new());
    assert_eq!(all_image_rows(&store), 0);
}

/// A branch's sessions, and a project's branches, go by cascade. The files
/// go after either delete.
#[test]
fn deleting_a_branch_or_a_project_removes_their_sessions_files() {
    let store = Store::in_memory().unwrap();
    let project = Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let settle_on_new_branch = |name: &str, bytes: &[u8]| {
        let branch = Branch::new(&project.id, name, "main");
        store.create_branch(&branch).unwrap();
        let session =
            Session::new_running("screenshots", Path::new("/tmp")).with_branch(&branch.id);
        store.create_session(&session).unwrap();
        let id = tool_row(&store, &session);
        store
            .update_message_acp_metadata(
                id,
                &tool_update(
                    Some("completed"),
                    Some(json!([claude_image(bytes, "image/png")])),
                    None,
                ),
            )
            .unwrap();
        branch
    };
    let first = settle_on_new_branch("first", PNG);
    settle_on_new_branch("second", JPEG);
    assert_eq!(files(&store), sorted(vec![hash_of(PNG), hash_of(JPEG)]));

    store.delete_branch(&first.id).unwrap();
    store.wait_for_tool_image_sweep();
    assert_eq!(files(&store), [hash_of(JPEG)]);

    store.delete_project(&project.id).unwrap();
    store.wait_for_tool_image_sweep();
    assert_eq!(files(&store), Vec::<String>::new());
    assert_eq!(all_image_rows(&store), 0);
}

/// The sweep removes a file no row names and a temporary file a crash left,
/// and leaves a named file and a temporary file still being written.
#[test]
fn the_sweep_removes_only_what_nothing_names() {
    let (store, session) = store_with_session();
    assert_eq!(
        store.remove_unreferenced_tool_images().unwrap(),
        0,
        "no directory yet"
    );
    let id = tool_row(&store, &session);
    store
        .update_message_acp_metadata(
            id,
            &tool_update(
                Some("completed"),
                Some(json!([claude_image(PNG, "image/png")])),
                None,
            ),
        )
        .unwrap();

    let orphan = b"written, and then the app was killed";
    dir(&store).ensure(&hash_of(orphan), orphan).unwrap();
    let shard = dir(&store).path(&hash_of(PNG));
    let shard = shard.parent().unwrap();
    let fresh_temp = shard.join(format!("{}.1-1.tmp", hash_of(PNG)));
    let stale_temp = shard.join(format!("{}.1-2.tmp", hash_of(PNG)));
    std::fs::write(&fresh_temp, b"half").unwrap();
    std::fs::write(&stale_temp, b"half").unwrap();
    let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&stale_temp)
        .unwrap()
        .set_modified(two_hours_ago)
        .unwrap();

    assert_eq!(store.remove_unreferenced_tool_images().unwrap(), 1);
    assert_eq!(files(&store), [hash_of(PNG)]);
    assert!(fresh_temp.exists());
    assert!(!stale_temp.exists());
    assert_eq!(
        image(&store, id, ToolImageField::Output, 0),
        ("image/png".to_string(), PNG.to_vec())
    );
}

/// The writer thread's view of the store, which a session's queued writes
/// run on, moves images like any other.
#[tokio::test]
async fn a_queued_write_moves_images_too() {
    let store = std::sync::Arc::new(Store::in_memory().unwrap());
    let session = Session::new_running("screenshots", Path::new("/tmp"));
    store.create_session(&session).unwrap();
    let id = tool_row(&store, &session);
    let metadata = tool_update(
        Some("completed"),
        Some(json!([claude_image(PNG, "image/png")])),
        None,
    );
    store
        .queued(move |store| store.update_message_acp_metadata(id, &metadata))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(files(&store), [hash_of(PNG)]);
    assert_eq!(
        image(&store, id, ToolImageField::Output, 0),
        ("image/png".to_string(), PNG.to_vec())
    );
}
