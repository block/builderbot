-- A tool result that returns a picture (a screenshot, a `read` of an image
-- file) carries it as base64 inside `session_messages.acp_raw_output` and,
-- for most agents, a second time inside `acp_content`. One settled screenshot
-- row is 330 to 660 KB. On the store this was measured on, 9,154 such rows
-- held 1,990 MB of base64 in a 4,820 MB `session_messages` table, and nothing
-- reads those bytes until someone opens the tool card.
--
-- From this migration on, when a tool row settles the store writes each image
-- to a file named after the SHA-256 of its bytes, in a directory beside the
-- database (`data.db-tool-images`), and leaves a small block in the column in
-- its place:
--
--     {"type":"image","ref":"sha256:<hex>","mimeType":"image/png"}
--
-- This table says which file each such block stands for. One row per block:
-- the message, which of the two columns (`output` for `acp_raw_output`,
-- `content` for `acp_content`), and the block's index in that column's list,
-- which together are the reference the transcript already hands the client
-- (`<message_id>/<field>/<index>`, see store/tool_images.rs). `get_tool_image`
-- resolves a reference through this table and reads the file. A row the table
-- does not know is one written before this migration, with the base64 still
-- in the column, and is read from there as before. Nothing here moves those
-- rows.
--
-- The rows go with their message (`ON DELETE CASCADE`), however the message
-- is deleted: with its session, its branch or its project. The primary key
-- leads with `message_id`, so the cascade finds a message's rows without
-- reading the table.
--
-- A file is shared by every block with the same bytes: the two copies of one
-- result, and the same picture read twice. It can be removed once no row
-- names its hash, and `idx_tool_images_hash` is what answers that.

CREATE TABLE tool_images (
    message_id  INTEGER NOT NULL REFERENCES session_messages(id) ON DELETE CASCADE,
    field       TEXT NOT NULL,
    block_index INTEGER NOT NULL,
    hash        TEXT NOT NULL,
    mime_type   TEXT NOT NULL,
    size_bytes  INTEGER NOT NULL,
    PRIMARY KEY (message_id, field, block_index)
) WITHOUT ROWID;

CREATE INDEX idx_tool_images_hash ON tool_images(hash);
