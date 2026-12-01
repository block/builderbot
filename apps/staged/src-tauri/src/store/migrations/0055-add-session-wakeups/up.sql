-- A session's request to be started again when other sessions end.
--
-- A project session that starts long-running repo sessions can end its turn
-- instead of polling them. The request it leaves behind is a row here: which
-- sessions it is waiting on, whether it wants all of them or any one of them
-- to have ended, and when to check in if they have not. The wake-up service
-- (`session_wakeups/`) reads the rows and the current status of their
-- targets, and resumes the session when the condition holds.
--
-- A row exists only while the request is armed: it is deleted when the
-- wake-up is delivered, replaced when the session asks again, and removed
-- when the session is stopped. So there is no status column and no history.
--
-- `session_id` is the waiting session, and the primary key: one armed
-- wake-up per session. The row goes with its session (the store runs with
-- `PRAGMA foreign_keys=ON`).
--
-- `targets` is a JSON array of `{session_id, artifact_kind, artifact_id}`,
-- the decoded form of the handles `start_repo_session` returns. It is not a
-- foreign key: a target that has been deleted counts as ended, and the
-- wake-up message still names it.
--
-- `check_in_at` (ms since the epoch) is when to wake the session anyway with
-- the targets' current state; NULL for no check-in.
CREATE TABLE session_wakeups (
    session_id  TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    mode        TEXT NOT NULL CHECK (mode IN ('all', 'any')),
    targets     TEXT NOT NULL,
    check_in_at INTEGER,
    created_at  INTEGER NOT NULL
);
