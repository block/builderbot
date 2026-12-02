//! How big the database is when the store opens, in the log.
//!
//! Store slowness grows with the file: more pages to fault in, bigger
//! checkpoints. A log from a slow machine otherwise says nothing about
//! which of these it has, so the first thing the store logs is its size.

use std::path::Path;

use rusqlite::Connection;

use crate::store::deferred_log::store_log;

/// The database's size at one moment. A part that could not be read is
/// `None` and left out.
#[derive(Debug, Default, PartialEq)]
struct DatabaseSize {
    file_bytes: Option<u64>,
    wal_bytes: Option<u64>,
    page_size: Option<i64>,
    pages: Option<i64>,
    /// Pages in the file that hold nothing, kept for reuse.
    free_pages: Option<i64>,
    sessions: Option<i64>,
}

/// Log the size of the database at `path`, open on `conn`. All of it is
/// read from the file's header and the smallest `sessions` index, so it
/// costs a few page reads however large the database is. The line is
/// written once the caller has released `conn`.
pub(in crate::store) fn log_size(path: &Path, conn: &Connection) {
    let pragma = |name: &str| {
        conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get::<_, i64>(0))
            .ok()
    };
    let file_len = |path: &Path| std::fs::metadata(path).ok().map(|meta| meta.len());
    let mut wal_path = path.as_os_str().to_owned();
    wal_path.push("-wal");
    let size = DatabaseSize {
        file_bytes: file_len(path),
        wal_bytes: file_len(Path::new(&wal_path)),
        page_size: pragma("page_size"),
        pages: pragma("page_count"),
        free_pages: pragma("freelist_count"),
        sessions: conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .ok(),
    };
    store_log!(Info, "{}", report(&size));
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

fn report(size: &DatabaseSize) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(bytes) = size.file_bytes {
        parts.push(megabytes(bytes));
    }
    if let Some(pages) = size.pages {
        let mut text = format!("{pages} pages");
        if let Some(page_size) = size.page_size {
            text.push_str(&format!(" of {page_size} bytes"));
        }
        if let Some(free) = size.free_pages {
            text.push_str(&format!(", {free} of them free"));
        }
        parts.push(text);
    }
    // No WAL file is an empty WAL: the last connection to close removes it.
    parts.push(format!("WAL {}", megabytes(size.wal_bytes.unwrap_or(0))));
    if let Some(sessions) = size.sessions {
        parts.push(format!(
            "{sessions} {}",
            if sessions == 1 { "session" } else { "sessions" }
        ));
    }
    format!("Store database at open: {}", parts.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_reads_as_one_line() {
        let size = DatabaseSize {
            file_bytes: Some(6_335_076_761),
            wal_bytes: Some(3_355_443),
            page_size: Some(4096),
            pages: Some(1_546_649),
            free_pages: Some(1203),
            sessions: Some(6198),
        };
        assert_eq!(
            report(&size),
            "Store database at open: 6041.6 MB; 1546649 pages of 4096 bytes, 1203 of them free; \
             WAL 3.2 MB; 6198 sessions"
        );
    }

    #[test]
    fn what_could_not_be_read_is_left_out() {
        assert_eq!(
            report(&DatabaseSize::default()),
            "Store database at open: WAL 0.0 MB"
        );
        let size = DatabaseSize {
            pages: Some(12),
            sessions: Some(1),
            ..DatabaseSize::default()
        };
        assert_eq!(
            report(&size),
            "Store database at open: 12 pages; WAL 0.0 MB; 1 session"
        );
    }
}
