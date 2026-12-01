//! Tests of what `lib.rs` itself defines: opening and resetting the store,
//! menu dispatch, pinning a repo.
//!
//! They are in a module of their own, not a `mod tests` in `lib.rs`, so that
//! their names start with `lib_tests::`. The pre-push hook picks tests by
//! module name (see `scripts/selected-tests.mjs`), and a test named
//! `tests::…` at the crate root is one it could only reach by running every
//! test.

use super::{
    dispatch_menu_event, open_store, pin_repo_impl, read_legacy_preferences, reset_store, DbState,
    MenuDispatch, StoreIncompatibility,
};
use crate::store::{LegacyImportOutcome, LegacyStatusOptions};
use std::sync::{Arc, Barrier, Mutex};

fn reset_info(kind: &str) -> StoreIncompatibility {
    StoreIncompatibility {
        db_app_version: "0.1.0".to_string(),
        app_version: "0.2.0".to_string(),
        kind: kind.to_string(),
    }
}

#[test]
fn concurrent_store_resets_create_the_replacement_once() {
    let dir = tempfile::tempdir().unwrap();
    let db_state = Arc::new(DbState {
        db_path: dir.path().join("data.db"),
        needs_reset: Mutex::new(Some(reset_info("needs_reset"))),
    });
    let store_slot = Arc::new(Mutex::new(None));
    let (store_change_tx, _) = tokio::sync::broadcast::channel(4);
    let barrier = Arc::new(Barrier::new(3));

    let handles: Vec<_> = (0..2)
        .map(|_| {
            let db_state = Arc::clone(&db_state);
            let store_slot = Arc::clone(&store_slot);
            let store_change_tx = store_change_tx.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                reset_store(&db_state, &store_slot, &store_change_tx, &Arc::default())
                    .unwrap()
                    .is_some()
            })
        })
        .collect();

    barrier.wait();
    let results: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();

    assert_eq!(results.iter().filter(|performed| **performed).count(), 1);
    assert!(store_slot.lock().unwrap().is_some());
    assert!(db_state.needs_reset.lock().unwrap().is_none());
    assert!(db_state.db_path.exists());
}

#[test]
fn legacy_preferences_are_none_only_when_the_file_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preferences.json");

    assert_eq!(read_legacy_preferences(&path), Ok(None));

    std::fs::write(&path, "{\"project-status-options\": [").unwrap();
    let error = read_legacy_preferences(&path).unwrap_err();
    assert!(error.contains("parsing"), "{error}");

    std::fs::write(&path, "{\"project-status-options\": []}").unwrap();
    let prefs = read_legacy_preferences(&path).unwrap().unwrap();
    assert_eq!(prefs["project-status-options"], serde_json::json!([]));

    // A directory where the file should be is an error, not "missing".
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(read_legacy_preferences(&path).is_err());
}

#[test]
fn open_store_imports_the_defaults_when_there_are_no_preferences() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, _) = tokio::sync::broadcast::channel(4);

    let store = open_store(&dir.path().join("data.db"), tx, Arc::default()).unwrap();

    // The marker is gone, so a second import is a no-op...
    assert_eq!(
        store
            .import_legacy_project_statuses(&LegacyStatusOptions::Defaults)
            .unwrap(),
        LegacyImportOutcome::AlreadyImported
    );
    // ...and the Status group holds the seven defaults.
    let state = store.get_tag_state().unwrap();
    assert_eq!(state.groups.len(), 1);
    assert_eq!(state.tags.len(), 7);
}

#[test]
fn open_store_holds_the_import_while_preferences_are_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("data.db");
    let prefs_path = dir.path().join("preferences.json");
    let (tx, _) = tokio::sync::broadcast::channel(4);

    // A half-written file: another instance may be saving it right now.
    std::fs::write(&prefs_path, "{\"project-status-options\": [{\"id\": \"cu").unwrap();
    let store = open_store(&db_path, tx.clone(), Arc::default()).unwrap();

    // Nothing was imported and the marker is still there.
    assert!(store.get_tag_state().unwrap().groups.is_empty());
    drop(store);

    // Next launch, the file is whole: the user's custom list is imported.
    std::fs::write(
        &prefs_path,
        "{\"project-status-options\": [{\"id\": \"custom\", \"label\": \"Custom\"}]}",
    )
    .unwrap();
    let store = open_store(&db_path, tx, Arc::default()).unwrap();

    let state = store.get_tag_state().unwrap();
    assert_eq!(state.groups.len(), 1);
    assert_eq!(
        state.tags.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["custom"]
    );
    assert_eq!(
        store
            .import_legacy_project_statuses(&LegacyStatusOptions::Defaults)
            .unwrap(),
        LegacyImportOutcome::AlreadyImported
    );
}

#[test]
fn a_too_new_store_cannot_be_reset_by_invoking_the_command_directly() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("data.db");
    std::fs::write(&db_path, b"newer database").unwrap();
    let db_state = DbState {
        db_path: db_path.clone(),
        needs_reset: Mutex::new(Some(reset_info("too_new"))),
    };
    let store_slot = Mutex::new(None);
    let (store_change_tx, _) = tokio::sync::broadcast::channel(4);

    let error = match reset_store(&db_state, &store_slot, &store_change_tx, &Arc::default()) {
        Err(error) => error,
        Ok(_) => panic!("too-new store should not be reset"),
    };

    assert!(error.contains("newer Staged version"));
    assert_eq!(std::fs::read(db_path).unwrap(), b"newer database");
    assert!(store_slot.lock().unwrap().is_none());
    assert_eq!(
        db_state
            .needs_reset
            .lock()
            .unwrap()
            .as_ref()
            .map(|info| info.kind.as_str()),
        Some("too_new")
    );
}

/// Every menu item this app defines, with the frontend event it routes to.
const MENU_ITEMS: &[(&str, &str)] = &[
    ("new_window", "menu:new-window"),
    ("settings", "menu:settings"),
    ("find", "menu:find"),
    ("find_next", "menu:find-next"),
    ("find_previous", "menu:find-previous"),
    ("delete_project", "menu:delete-project"),
    ("zoom_in", "menu:zoom-in"),
    ("zoom_out", "menu:zoom-out"),
    ("zoom_reset", "menu:zoom-reset"),
];

#[test]
fn menu_events_go_to_the_focused_window() {
    for (id, event_name) in MENU_ITEMS {
        assert_eq!(
            dispatch_menu_event(id, true),
            MenuDispatch::EmitToFocused(event_name),
            "menu item {id} should emit {event_name} to the focused window"
        );
    }
}

#[test]
fn new_window_falls_back_to_native_creation_with_no_focused_window() {
    assert_eq!(
        dispatch_menu_event("new_window", false),
        MenuDispatch::OpenWindowUnseeded
    );
}

#[test]
fn other_menu_events_drop_with_no_focused_window() {
    for (id, _) in MENU_ITEMS.iter().filter(|(id, _)| *id != "new_window") {
        assert_eq!(
            dispatch_menu_event(id, false),
            MenuDispatch::Drop,
            "window-scoped menu item {id} has no target and should drop"
        );
    }
}

#[test]
fn unknown_menu_events_drop_regardless_of_focus() {
    for id in ["", "menu:new-window", "New Window"] {
        assert_eq!(dispatch_menu_event(id, true), MenuDispatch::Drop);
        assert_eq!(dispatch_menu_event(id, false), MenuDispatch::Drop);
    }
}

/// The lifecycle items must route with no window focused: every window
/// being hidden is exactly when `Window ▸ Staged` and a gateable `Cmd+Q`
/// matter most.
#[test]
fn lifecycle_menu_events_route_to_the_backend_regardless_of_focus() {
    for focused in [true, false] {
        assert_eq!(
            dispatch_menu_event(crate::app_lifecycle::QUIT_MENU_ID, focused),
            MenuDispatch::RequestQuit
        );
        assert_eq!(
            dispatch_menu_event(crate::app_lifecycle::SHOW_WINDOW_MENU_ID, focused),
            MenuDispatch::ShowWindow
        );
    }
}

fn store_with_badge(default_branch: Option<&str>) -> Arc<crate::store::Store> {
    let store = Arc::new(crate::store::Store::in_memory().unwrap());
    store
        .create_repo_badge(&crate::store::RepoBadge {
            github_repo: "acme/widgets".to_string(),
            subpath: String::new(),
            short_name: "wid".to_string(),
            hue: 120.0,
            created_at: crate::store::now_timestamp(),
            pinned: false,
            pin_sort_order: None,
            default_branch: None,
        })
        .unwrap();
    if let Some(branch) = default_branch {
        store
            .set_default_branch("acme/widgets", "", branch)
            .unwrap();
    }
    store
}

/// The badge already knows its default branch, so the backfill has
/// nothing to ask git or `gh` for and the test spawns no process.
#[test]
fn pin_repo_impl_pins_a_badge_and_keeps_its_default_branch() {
    let store = store_with_badge(Some("trunk"));

    pin_repo_impl(&store, "acme/widgets", "").unwrap();

    let badge = store.get_repo_badge("acme/widgets", "").unwrap().unwrap();
    assert!(badge.pinned);
    assert_eq!(badge.pin_sort_order, Some(0));
    assert_eq!(badge.default_branch.as_deref(), Some("trunk"));
}

/// The pin write fails first, so no backfill is attempted for a repo
/// that has no badge.
#[test]
fn pin_repo_impl_reports_a_missing_badge() {
    let store = store_with_badge(Some("trunk"));

    let error = pin_repo_impl(&store, "acme/unknown", "").unwrap_err();

    assert!(error.contains("No badge found"), "{error}");
}
