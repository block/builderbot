-- Project search loads one index of every titled note, project note and
-- review across all projects each time it opens (`list_project_search_items`,
-- store/project_search.rs). It wants five short values per row: the id, the
-- branch or project, the title and `updated_at`. It never wants a body.
--
-- It read the bodies anyway. Nothing indexed what it asks for, so each of the
-- three statements walked its table, and in `notes` and `project_notes`
-- `updated_at` is stored after `content` in the row. A body over about 4 KB
-- spills into a chain of overflow pages, and SQLite has to follow the chain
-- to reach the column behind it. So the read cost about as much as loading
-- every note in the store. On 2026-12-02, with the machine overloaded, one
-- such read held a store reader for 180 s (2,362 pages; the slowest hold in
-- that day's log).
--
-- These three indexes hold every column the statements read from their
-- table, so SQLite answers from the index and never opens the table. Measured
-- on a copy-on-write clone of a 5.9 GB store (1,090 notes, 592 project notes
-- and 295 reviews), pages read from the file by a fresh connection per
-- statement, about 10 of which are the schema:
--
--   notes            3,795 -> 131
--   project notes      812 ->  39
--   reviews             70 ->  48
--   one search open  4,677 -> 218
--
-- Reviews have no body and gain little; theirs is here so that all three
-- statements read the same way and none depends on how wide `reviews` grows.
-- What the reviews and notes statements still read beyond the index is
-- `branches`, for the project a branch is in now.
--
-- The statements are unchanged. Their plans are pinned by
-- store/project_search_index_tests.rs, which fails if a statement comes to
-- name a column its index lacks, or to word its title filter differently.
--
-- The columns: `title` is last because it is the long one. A branch note's
-- session stub is titled with its whole prompt (up to 6 KB on that store),
-- and the statement cuts it to 300 characters only after reading it. The
-- statements read every entry, so they do not seek on the leading columns;
-- the branch or project leads so that one parent's entries sit together.
-- `id` has to be named: these tables key on a TEXT id, which an index does
-- not carry the way it carries a rowid.
--
-- The indexes are partial, on the filter the statements already apply. That
-- leaves out the few untitled rows (a project note's session stub before its
-- session titles it, an untitled review), and it means no other statement
-- can be planned onto these indexes: SQLite considers a partial index only
-- when the statement's WHERE implies the index's, and only the search
-- statements filter on a non-empty title. The reads by branch and by project
-- keep `idx_notes_branch`, `idx_project_notes_project` and
-- `idx_reviews_branch` (checked on the clone).
--
-- The cost is on writes: each titled row has one more index entry, written
-- when the row is created and rewritten when its title, `updated_at` or
-- branch changes. `updated_at` moves on every save of a note, so each save
-- rewrites one entry of about the title's length.
--
-- Building the indexes reads the three tables once, when the store is opened
-- during launch, the first time a build with this migration runs. That is
-- the cost of one of the old searches: 0.34 s, 0.09 s and 0.004 s on the
-- clone with the pages cached. They are small: 388 KB, 116 KB and 56 KB
-- there.

CREATE INDEX idx_notes_search
    ON notes(branch_id, updated_at, id, title)
    WHERE title <> '';
CREATE INDEX idx_project_notes_search
    ON project_notes(project_id, updated_at, id, title)
    WHERE title <> '';
CREATE INDEX idx_reviews_search
    ON reviews(branch_id, updated_at, id, title)
    WHERE title IS NOT NULL AND title <> '';
