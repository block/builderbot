use super::*;
use tempfile::TempDir;

const HEAD: &str = "1111111111111111111111111111111111111111";
const OLDER_HEAD: &str = "2222222222222222222222222222222222222222";

/// A branch entry for `head` whose diff is the one file `path`, with
/// `merge_base` standing for the merge-base the diff was taken from.
fn entry(
    head: &str,
    merge_base: &str,
    path: &str,
) -> (CachedBranchIndex, HashMap<String, git_diff::FileDiff>) {
    let index = CachedBranchIndex {
        branch_id: "branch-1".to_string(),
        base_sha: merge_base.to_string(),
        head_sha: head.to_string(),
        files: vec![git_diff::FileDiffSummary {
            before: None,
            after: Some(PathBuf::from(path)),
            added_lines: Some(1),
            deleted_lines: Some(0),
        }],
        cached_at: 0,
    };
    let diff = git_diff::FileDiff {
        before: None,
        after: Some(git_diff::File {
            path: path.to_string(),
            content: git_diff::FileContent::Text {
                lines: vec![format!("from {merge_base}")],
            },
        }),
        alignments: vec![],
    };
    (index, HashMap::from([(path.to_string(), diff)]))
}

fn save(branch_dir: &Path, base_branch: &str, head: &str, merge_base: &str, path: &str) {
    let (index, diffs) = entry(head, merge_base, path);
    save_branch_entry(branch_dir, base_branch, &index, &diffs).unwrap();
}

/// The names of the entries under `branch_dir`, sorted.
fn entry_names(branch_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(branch_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn after_paths(index: &CachedBranchIndex) -> Vec<PathBuf> {
    index.files.iter().filter_map(|f| f.after.clone()).collect()
}

#[test]
fn one_head_under_two_bases_is_two_entries() {
    let dir = TempDir::new().unwrap();
    let branch_dir = dir.path().join("branch");

    // The branch as stacked on `feature-a`: its diff is its own file.
    save(
        &branch_dir,
        "origin/feature-a",
        HEAD,
        "tip-of-a",
        "child.rs",
    );
    // The same head against `main`: the diff is taken from further down.
    save(&branch_dir, "origin/main", HEAD, "tip-of-main", "parent.rs");

    assert_eq!(entry_names(&branch_dir).len(), 2);

    let on_a = load_branch_entry_index(&branch_dir, "origin/feature-a", HEAD).unwrap();
    assert_eq!(on_a.base_sha, "tip-of-a");
    assert_eq!(after_paths(&on_a), vec![PathBuf::from("child.rs")]);

    let on_main = load_branch_entry_index(&branch_dir, "origin/main", HEAD).unwrap();
    assert_eq!(on_main.base_sha, "tip-of-main");
    assert_eq!(after_paths(&on_main), vec![PathBuf::from("parent.rs")]);

    // Each entry holds its own files and not the other's.
    let (_, a_diffs) = entry(HEAD, "tip-of-a", "child.rs");
    assert_eq!(
        load_branch_entry_file_diff(&branch_dir, "origin/feature-a", HEAD, "child.rs"),
        a_diffs.get("child.rs").cloned()
    );
    assert_eq!(
        load_branch_entry_file_diff(&branch_dir, "origin/feature-a", HEAD, "parent.rs"),
        None
    );
    let (_, main_diffs) = entry(HEAD, "tip-of-main", "parent.rs");
    assert_eq!(
        load_branch_entry_file_diff(&branch_dir, "origin/main", HEAD, "parent.rs"),
        main_diffs.get("parent.rs").cloned()
    );
    assert_eq!(
        load_branch_entry_file_diff(&branch_dir, "origin/main", HEAD, "child.rs"),
        None
    );
}

#[test]
fn one_path_under_two_bases_keeps_each_base_s_content() {
    let dir = TempDir::new().unwrap();
    let branch_dir = dir.path().join("branch");
    save(
        &branch_dir,
        "origin/feature-a",
        HEAD,
        "tip-of-a",
        "shared.rs",
    );
    save(&branch_dir, "origin/main", HEAD, "tip-of-main", "shared.rs");

    let content = |base: &str| {
        let diff = load_branch_entry_file_diff(&branch_dir, base, HEAD, "shared.rs").unwrap();
        match diff.after.unwrap().content {
            git_diff::FileContent::Text { lines } => lines,
            other => panic!("unexpected content: {other:?}"),
        }
    };
    assert_eq!(content("origin/feature-a"), vec!["from tip-of-a"]);
    assert_eq!(content("origin/main"), vec!["from tip-of-main"]);
}

#[test]
fn an_entry_is_not_served_after_the_base_changes() {
    let dir = TempDir::new().unwrap();
    let branch_dir = dir.path().join("branch");
    save(
        &branch_dir,
        "origin/feature-a",
        HEAD,
        "tip-of-a",
        "child.rs",
    );

    // The branch is retargeted to `main` and its head does not move.
    assert!(load_branch_entry_index(&branch_dir, "origin/main", HEAD).is_none());
    assert_eq!(
        load_branch_entry_file_diff(&branch_dir, "origin/main", HEAD, "child.rs"),
        None
    );
    // It is still there for the base it was collected against.
    assert!(load_branch_entry_index(&branch_dir, "origin/feature-a", HEAD).is_some());
}

#[test]
fn an_entry_under_the_head_alone_is_not_served() {
    let dir = TempDir::new().unwrap();
    let branch_dir = dir.path().join("branch");
    // The layout before the base was part of the key: `branch/<head_sha>/`.
    let (index, diffs) = entry(HEAD, "tip-of-a", "child.rs");
    write_cache_dir(
        &branch_dir.join(HEAD),
        &serde_json::to_string(&index).unwrap(),
        &diffs,
    )
    .unwrap();
    assert!(branch_dir.join(HEAD).join("index.json").exists());

    for base in ["origin/feature-a", "origin/main", "feature-a", ""] {
        assert!(
            load_branch_entry_index(&branch_dir, base, HEAD).is_none(),
            "{base:?}"
        );
        assert_eq!(
            load_branch_entry_file_diff(&branch_dir, base, HEAD, "child.rs"),
            None,
            "{base:?}"
        );
    }
}

#[test]
fn a_base_is_keyed_by_its_origin_ref() {
    let name = |base: &str| branch_entry_name(base, HEAD);

    // The store has held both spellings of one base.
    assert_eq!(name("main"), name("origin/main"));
    assert_eq!(name(" origin/main "), name("origin/main"));
    assert_ne!(name("origin/main"), name("origin/feature-a"));
    // Another head under the same base is another entry.
    assert_ne!(
        branch_entry_name("origin/main", HEAD),
        branch_entry_name("origin/main", OLDER_HEAD)
    );

    // The name starts with the head, differs from the old head-only name and
    // is one path component whatever the base is called.
    for base in [
        "origin/main",
        "origin/feature/nested/name",
        "origin/a b",
        "",
    ] {
        let name = name(base);
        assert!(name.starts_with(&format!("{HEAD}-")), "{base:?}");
        assert_ne!(name, HEAD, "{base:?}");
        assert!(
            name.chars().all(|c| c.is_ascii_hexdigit() || c == '-'),
            "{base:?}: {name}"
        );
    }
}

#[test]
fn an_entry_saved_under_one_spelling_is_served_under_the_other() {
    let dir = TempDir::new().unwrap();
    let branch_dir = dir.path().join("branch");
    save(&branch_dir, "origin/main", HEAD, "tip-of-main", "parent.rs");

    let index = load_branch_entry_index(&branch_dir, "main", HEAD).unwrap();
    assert_eq!(index.base_sha, "tip-of-main");
    assert!(load_branch_entry_file_diff(&branch_dir, "main", HEAD, "parent.rs").is_some());
}

#[test]
fn cleanup_keeps_only_the_entry_for_the_current_base_and_head() {
    let dir = TempDir::new().unwrap();
    let branch_dir = dir.path().join("branch");
    // Left by a build that keyed on the head alone.
    let (index, diffs) = entry(HEAD, "tip-of-a", "child.rs");
    write_cache_dir(
        &branch_dir.join(HEAD),
        &serde_json::to_string(&index).unwrap(),
        &diffs,
    )
    .unwrap();
    // The same head under the base the branch had before.
    save(
        &branch_dir,
        "origin/feature-a",
        HEAD,
        "tip-of-a",
        "child.rs",
    );
    // An older head under the current base.
    save(
        &branch_dir,
        "origin/main",
        OLDER_HEAD,
        "tip-of-main",
        "old.rs",
    );
    // The entry just collected.
    save(&branch_dir, "origin/main", HEAD, "tip-of-main", "parent.rs");
    assert_eq!(entry_names(&branch_dir).len(), 4);

    remove_other_branch_entries(&branch_dir, "origin/main", HEAD).unwrap();

    assert_eq!(
        entry_names(&branch_dir),
        vec![branch_entry_name("origin/main", HEAD)]
    );
    let kept = load_branch_entry_index(&branch_dir, "origin/main", HEAD).unwrap();
    assert_eq!(after_paths(&kept), vec![PathBuf::from("parent.rs")]);
    assert!(load_branch_entry_file_diff(&branch_dir, "origin/main", HEAD, "parent.rs").is_some());
    assert!(load_branch_entry_index(&branch_dir, "origin/feature-a", HEAD).is_none());
    assert!(load_branch_entry_index(&branch_dir, "origin/main", OLDER_HEAD).is_none());
}

#[test]
fn cleanup_of_a_branch_with_no_cache_is_not_an_error() {
    let dir = TempDir::new().unwrap();
    let branch_dir = dir.path().join("branch");
    remove_other_branch_entries(&branch_dir, "origin/main", HEAD).unwrap();
    assert!(!branch_dir.exists());
}

#[test]
fn cached_branch_index_deserializes_summaries_without_line_stats() {
    let json = r#"{
            "branch_id": "branch-1",
            "base_sha": "base",
            "head_sha": "head",
            "files": [
                { "before": "src/old.ts", "after": "src/new.ts" }
            ],
            "cached_at": 0
        }"#;

    let index: CachedBranchIndex = serde_json::from_str(json).unwrap();
    assert_eq!(index.files.len(), 1);
    assert_eq!(index.files[0].added_lines, None);
    assert_eq!(index.files[0].deleted_lines, None);
}

#[test]
fn line_stats_from_patch_counts_text_changes() {
    let patch = "\
diff --git a/file.txt b/file.txt
--- a/file.txt
+++ b/file.txt
@@ -1,2 +1,3 @@
-old
+new
+added
 unchanged";

    let before = Some(git_diff::File {
        path: "file.txt".to_string(),
        content: git_diff::FileContent::Text { lines: vec![] },
    });
    let after = before.clone();

    assert_eq!(
        line_stats_from_patch(patch, &before, &after),
        (Some(2), Some(1))
    );
}

#[test]
fn line_stats_from_patch_skips_binary_content() {
    let before = Some(git_diff::File {
        path: "image.png".to_string(),
        content: git_diff::FileContent::Binary,
    });
    let after = before.clone();

    assert_eq!(line_stats_from_patch("", &before, &after), (None, None));
}
