//! The directory of tool-result image files.
//!
//! A settled tool row's images live here and not in `session_messages` (see
//! `tool_image_settle.rs`). A file is named after the SHA-256 of its bytes,
//! `<dir>/<first two hex digits>/<64 hex digits>`, so the two copies of one
//! result and the same picture read twice share a file, and writing one is
//! idempotent.
//!
//! The directory is named after the database file, as SQLite names that
//! file's own companions: `data.db-tool-images` beside `data.db` and
//! `data.db-wal`. Two databases in one directory therefore never share one,
//! which a sweep for unused files relies on, and a test store's files stay
//! in its temporary directory.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

/// What the directory's name adds to the database file's.
const DIR_SUFFIX: &str = "-tool-images";

/// How old a temporary file must be before a sweep takes it for one a crash
/// left behind. A write holds its temporary file for milliseconds.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Debug)]
pub(super) struct ToolImageDir {
    root: PathBuf,
}

impl ToolImageDir {
    /// The directory for the database at `database`. `None` when the path
    /// names no file to call it after.
    pub(super) fn beside(database: &Path) -> Option<Self> {
        database.file_name()?;
        Some(Self {
            root: dir_path(database),
        })
    }

    #[cfg(test)]
    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    pub(super) fn path(&self, hash: &str) -> PathBuf {
        self.root.join(hash.get(..2).unwrap_or("xx")).join(hash)
    }

    /// Make sure the file for `hash` holds `bytes`. A file of the right
    /// length that is already there is taken as it is: its name is its
    /// content, and one is only ever put in place whole.
    ///
    /// A new file is written under a temporary name, synced, and renamed
    /// into place, so a reader or a crash never finds part of one. The sync
    /// comes before the row that names the file is written, since the row
    /// no longer holds the bytes.
    pub(super) fn ensure(&self, hash: &str, bytes: &[u8]) -> io::Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = self.path(hash);
        if fs::metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() == bytes.len() as u64)
        {
            return Ok(());
        }
        let parent = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent)?;
        let temp = parent.join(format!(
            "{hash}.{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let written = (|| {
            let mut file = fs::File::create(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&temp, &path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        written
    }

    pub(super) fn read(&self, hash: &str) -> io::Result<Vec<u8>> {
        fs::read(self.path(hash))
    }

    /// Remove the file for `hash`. One that is already gone is not an error.
    pub(super) fn remove(&self, hash: &str) -> io::Result<()> {
        match fs::remove_file(self.path(hash)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// The hash of every image file in the directory. Temporary files a
    /// crash left behind are removed on the way. A directory that does not
    /// exist yet has no files.
    pub(super) fn hashes(&self) -> Vec<String> {
        let mut hashes = Vec::new();
        let Ok(shards) = fs::read_dir(&self.root) else {
            return hashes;
        };
        for shard in shards.flatten() {
            let Ok(files) = fs::read_dir(shard.path()) else {
                continue;
            };
            for file in files.flatten() {
                let Ok(name) = file.file_name().into_string() else {
                    continue;
                };
                if is_hash(&name) {
                    hashes.push(name);
                } else if name.ends_with(".tmp") && is_stale(&file) {
                    let _ = fs::remove_file(file.path());
                }
            }
        }
        hashes
    }
}

/// Where the tool image files of the database at `database` live.
pub(super) fn dir_path(database: &Path) -> PathBuf {
    PathBuf::from(format!("{}{DIR_SUFFIX}", database.display()))
}

/// The name [`ToolImageDir`] files `bytes` under.
pub(super) fn hash_of(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub(super) fn is_hash(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_stale(file: &fs::DirEntry) -> bool {
    file.metadata()
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age >= STALE_TEMP_AGE)
}
