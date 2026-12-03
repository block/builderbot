//! The in-flight repo sessions of many project sessions, in one request.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::store::{self, Store};

/// [`super::list_child_sessions`] for every session a project's notes list
/// shows, in one request and one store read: the in-flight children of each
/// of `parent_session_ids`, keyed by parent. A parent with none in flight
/// has no entry.
///
/// The list asks about its running sessions and about each finished one
/// that may still have children going. One request per session was one
/// blocking-pool handoff and one store reader per row, all sent at once.
///
/// A store read made for a window, so it runs on the blocking pool in the
/// foreground lane; only the handle lookup is inline.
#[tauri::command(rename_all = "camelCase")]
pub async fn list_child_sessions_by_parent(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    parent_session_ids: Vec<String>,
) -> Result<HashMap<String, Vec<store::ChildSessionInfo>>, String> {
    let store = crate::get_store(&store)?;
    store::store_blocking(move || child_sessions_by_parent(&store, &parent_session_ids))
        .await
        .map_err(|e| format!("list_child_sessions_by_parent task failed: {e}"))?
}

/// [`list_child_sessions_by_parent`]'s body, for both transports.
///
/// A list longer than one request may name is refused before the store is
/// asked anything (`store::MAX_IDS_PER_REQUEST`), by the command and the
/// web route alike.
pub(crate) fn child_sessions_by_parent(
    store: &Store,
    parent_session_ids: &[String],
) -> Result<HashMap<String, Vec<store::ChildSessionInfo>>, String> {
    store::check_id_count("parentSessionIds", parent_session_ids.len())?;
    store
        .list_active_child_sessions_by_parent(parent_session_ids)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tauri::Manager;

    use super::*;
    use crate::store::call_watch::assert_offloaded;

    /// The command is an `async fn`, polled by a runtime worker. Its read is
    /// one handoff to the blocking pool and one reader, however many parents
    /// are named, and it is in the foreground lane: a window is waiting for
    /// the answer.
    #[tokio::test]
    async fn the_command_reads_every_parent_once_off_its_thread() {
        let store = Arc::new(Store::in_memory().unwrap());
        let project = store::Project::new("owner/widgets");
        store.create_project(&project).unwrap();
        let repo = store::ProjectRepo::new(&project.id, "owner/widgets", "main", None);
        store.create_project_repo(&repo).unwrap();
        let branch = store::Branch::new(&project.id, "feature", "main").with_project_repo(&repo.id);
        store.create_branch(&branch).unwrap();

        let mut parents = Vec::new();
        let mut children = Vec::new();
        for n in 0..3 {
            let parent = store::Session::new_running(&format!("project {n}"), Path::new("/tmp"));
            store.create_session(&parent).unwrap();
            let child = store::Session::new_queued("repo work").with_parent_session(&parent.id);
            store.create_session(&child).unwrap();
            store
                .create_commit(&store::Commit::new_pending(&branch.id).with_session(&child.id))
                .unwrap();
            parents.push(parent.id);
            children.push(child.id);
        }
        let childless = store::Session::new_running("started nothing", Path::new("/tmp"));
        store.create_session(&childless).unwrap();
        let mut asked = parents.clone();
        asked.push(childless.id.clone());

        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("failed to build mock app");
        app.manage(Mutex::new(Some(Arc::clone(&store))));

        let watcher = store.watch_calls();
        let by_parent =
            list_child_sessions_by_parent(app.state::<Mutex<Option<Arc<Store>>>>(), asked)
                .await
                .unwrap();

        let calls = watcher.calls();
        assert_offloaded(&calls, false, "the command for many parents' children");
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(!calls[0].write, "{calls:?}");
        assert_eq!(by_parent.len(), parents.len());
        assert!(!by_parent.contains_key(&childless.id));
        for (parent, child) in parents.iter().zip(&children) {
            let listed: Vec<_> = by_parent[parent]
                .iter()
                .map(|child| child.session_id.as_str())
                .collect();
            assert_eq!(listed, vec![child.as_str()]);
        }
        // As a client receives it: keyed by parent, camelCase rows.
        let json = serde_json::to_value(&by_parent).unwrap();
        assert_eq!(json[parents[0].as_str()][0]["sessionId"], children[0]);
        assert_eq!(json[parents[0].as_str()][0]["sessionType"], "commit");
        assert_eq!(json[parents[0].as_str()][0]["branchId"], branch.id);
    }

    /// One request holds one reader for as long as its list is, so the list
    /// has a limit. A request over it is refused by name, with no reader
    /// taken; one at the limit is answered. The body is the web route's
    /// too, so the route refuses the same request.
    #[tokio::test]
    async fn a_request_naming_too_many_parents_is_refused_before_the_store() {
        let store = Arc::new(Store::in_memory().unwrap());
        let parent = store::Session::new_running("project", Path::new("/tmp"));
        store.create_session(&parent).unwrap();
        let child = store::Session::new_queued("repo work").with_parent_session(&parent.id);
        store.create_session(&child).unwrap();
        let project = store::Project::new("owner/widgets");
        store.create_project(&project).unwrap();
        let branch = store::Branch::new(&project.id, "feature", "main");
        store.create_branch(&branch).unwrap();
        store
            .create_commit(&store::Commit::new_pending(&branch.id).with_session(&child.id))
            .unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("failed to build mock app");
        app.manage(Mutex::new(Some(Arc::clone(&store))));
        // The parent that has a child, last: an answer reached every id.
        let ids = |count: usize| -> Vec<String> {
            (1..count)
                .map(|n| format!("no-such-session-{n}"))
                .chain([parent.id.clone()])
                .collect()
        };

        let watcher = store.watch_calls();
        let refused = list_child_sessions_by_parent(
            app.state::<Mutex<Option<Arc<Store>>>>(),
            ids(store::MAX_IDS_PER_REQUEST + 1),
        )
        .await
        .unwrap_err();
        assert!(
            refused.contains("parentSessionIds")
                && refused.contains(&format!("at most {}", store::MAX_IDS_PER_REQUEST)),
            "{refused}"
        );
        assert_eq!(watcher.calls(), vec![], "a refused request reads nothing");
        // The web route's body, called as the route calls it.
        assert_eq!(
            child_sessions_by_parent(&store, &ids(store::MAX_IDS_PER_REQUEST + 1)).unwrap_err(),
            refused
        );
        assert_eq!(watcher.calls(), vec![]);

        let by_parent = list_child_sessions_by_parent(
            app.state::<Mutex<Option<Arc<Store>>>>(),
            ids(store::MAX_IDS_PER_REQUEST),
        )
        .await
        .expect("a request at the limit is answered");
        assert_eq!(by_parent.keys().collect::<Vec<_>>(), vec![&parent.id]);
        assert_eq!(watcher.calls().len(), 1, "one reader for the whole list");
    }
}
