-- Record when a session last finished, so the project lists can be sorted by
-- "Last updated": the time the most recent top-level session in a project
-- finished (store/project_activity.rs).
--
-- Nothing a session row already holds says that. `status` says where the
-- session is now, so a finished session that is resumed for a follow-up reads
-- as running and its earlier finish is gone, and `updated_at` moves on writes
-- that are not a finish (a title, a config selection, a branch move or
-- transfer rewriting `working_dir`).
--
-- `finished_at` (ms since the epoch) is NULL until the session finishes, and
-- from then on is the time of its latest finish. It survives a resume, a
-- stop, a pause and an app quit, and moves only when the session finishes
-- again. (Sessions that finished before this migration: see the backfill.)
--
-- Finished means the session reached a real end, success or failure:
--
--   - `completed`, unless the session has an armed wake-up. A session that
--     ends its turn with a wake-up armed is waiting on the sessions it
--     started (`session_wakeups`, migration 0055), not finished. It finishes
--     at the end of the turn it is woken for, or when the wake-up service
--     gives up on waking it (see the trigger).
--   - `error`, unless the reason is `detached` or `app_quit`. `detached` is
--     the dead-owner sweep's claim on a remote session it is still
--     collecting, which settles to `completed` or a real failure later.
--     `app_quit` is Staged closing under the session, which launch resume
--     offers to restart.
--
-- Not finished: `queued`, `running`, `disconnected`, `paused` (a provider
-- limit or a lost network, resumed later), and `cancelled` (the user, or a
-- parent project session, stopped it).
--
-- The column is stamped by a trigger and not by the status writers, because
-- there are about thirty of those, each a guarded compare-and-set, in this
-- process and in any other Staged process on the same file. A trigger is one
-- statement of the rule that none of them can miss. It stamps the row's own
-- `updated_at`, which every status writer sets to now in the same statement.
-- Two finishes are not a status write, and the store stamps those itself,
-- when it removes a wake-up: one that was delivered to a turn that has
-- already ended, and one given up on (see the trigger).
--
-- The rule is written out four times below, since SQLite has nowhere to name
-- it once: twice in the backfill, and for the new and the old row in the
-- trigger. The tests in store/session_finished_tests.rs hold all four to
-- one table of every status and reason. It does not compile when either
-- gains a variant, and a variant given a place in it is asked of all four.
--
-- The column is not on the `Session` model: only the project activity read
-- uses it.
ALTER TABLE sessions ADD COLUMN finished_at INTEGER;

-- Existing sessions. One that is finished now can be given its `updated_at`,
-- the closest thing the row has: never earlier than the finish, and later
-- where something rewrote the row afterwards. A session that finished once
-- and is running, stopped or paused now has no record of that finish.
--
-- Only the sessions the read can need are given one: the latest finished
-- top-level session of each branch, and the latest finished project session
-- of each project. That is enough to sort every existing project as it would
-- be sorted with all of them, and to keep doing so when a branch moves to
-- another project. What it gives up: if that latest session is deleted
-- before another finishes there, the branch counts for nothing, where the
-- session before it would have counted.
--
-- Every finished session is not given one because that rewrites nearly every
-- row of `sessions`, prompt overflow chain included: a value in a new last
-- column moves the whole record. This runs when the store is first opened by
-- a build with this migration, which is during launch. Measured on a
-- copy-on-write clone of a 5.9 GB store (6,946 sessions, 384 MB of
-- `sessions`, 209 projects) on a machine under heavy load, with the rows
-- already read once:
--
--   - every finished session (6,735 rows): 9.2 s, 3.6 s to rewrite them and
--     5.5 s to commit;
--   - as below (264 rows): 2.0 s, 1.6 s of it the `UPDATE`, and the same
--     value for each of the 154 projects that have one.
--
-- Either way every row is read once to find the finished ones, as building
-- an index on `sessions` reads them (migration 0052). With nothing cached
-- that read alone took 3.6 s there.
--
-- A bare column beside a single `MAX()` is taken from the row that holds the
-- maximum, which is what picks each group's latest session.
UPDATE sessions
   SET finished_at = updated_at
 WHERE id IN (
    SELECT id FROM (
        SELECT s.id, MAX(s.updated_at)
          FROM sessions s
         WHERE s.parent_session_id IS NULL AND s.branch_id IS NOT NULL
           AND ((s.status = 'completed'
                 AND NOT EXISTS (SELECT 1 FROM session_wakeups w WHERE w.session_id = s.id))
                OR (s.status = 'error'
                    AND IFNULL(s.completion_reason, '') NOT IN ('detached', 'app_quit')))
         GROUP BY s.branch_id)
    UNION ALL
    SELECT id FROM (
        SELECT s.id, MAX(s.updated_at)
          FROM project_notes pn
          JOIN sessions s ON s.id = pn.session_id
         WHERE s.parent_session_id IS NULL AND s.branch_id IS NULL
           AND ((s.status = 'completed'
                 AND NOT EXISTS (SELECT 1 FROM session_wakeups w WHERE w.session_id = s.id))
                OR (s.status = 'error'
                    AND IFNULL(s.completion_reason, '') NOT IN ('detached', 'app_quit')))
         GROUP BY pn.project_id));

-- The project activity read wants the finished top-level sessions, by branch
-- and, for the project sessions that have no branch, by id. This holds every
-- session with a finish time and everything the read takes from one, so the
-- read never opens a `sessions` row: `finished_at` is the last column of a
-- row whose `prompt` can run to many overflow pages (see migration 0052).
-- The plan is pinned in store/project_activity.rs.
--
-- `parent_session_id` leads, and is not part of the index's `WHERE`, so that
-- the read's `parent_session_id IS NULL` is a search of the index. As a
-- condition of a partial index it would still be checked against the row.
CREATE INDEX idx_sessions_finished
    ON sessions(parent_session_id, branch_id, finished_at, id)
 WHERE finished_at IS NOT NULL;

-- A status write that takes a session from not finished to finished.
--
-- A write that leaves a finished session finished (a `completed` row whose
-- reason is corrected, say) does not move the time. `changes()` does not
-- count a trigger's writes, so the status writers still see one row changed.
--
-- There is no trigger on `session_wakeups`, because how a wake-up goes away
-- decides what its going means, and the row cannot say. There are three
-- ways (store/session_wakeups.rs):
--
--   - It is delivered. The session is claimed `running` with the wake-up
--     still armed, so that the wake-up is delivered again if the process
--     dies before the resume starts, and the delivery removes the row once
--     the resume is launched. Usually the turn is still running then, and
--     ends through here with the row gone. But a woken turn that ends
--     before that removal runs ends with its own wake-up still in the table
--     and is taken here for a turn that ends waiting. So the removal stamps
--     it: in the removal's transaction, a session that is `completed` gets
--     `finished_at` set to its `updated_at`, the time that turn ended
--     (`Store::spend_session_wakeup_armed_at`).
--   - The wake-up service gives up on it with no turn to follow: the session
--     cannot be resumed, or the wake-up names nothing to wait on. The turn
--     that armed it was the session's last, and no status write is coming to
--     say so. The store stamps `finished_at` with the time of the removal,
--     in the removal's transaction, if the session is `completed`
--     (`Store::give_up_session_wakeup_armed_at`).
--   - The user calls it off: "Stop waiting", or a Stop of the run that armed
--     it. The turn stays unstamped. The session stopped to wait and the wait
--     was called off, which is a stop and not a finish, as `cancelled` is
--     not.
--
-- A session can also replace or clear its own wake-up mid-turn, while it is
-- `running`; that turn's end comes through here like any other.
CREATE TRIGGER trg_stamp_session_finished_at
AFTER UPDATE OF status, completion_reason ON sessions
WHEN ((NEW.status = 'completed'
       AND NOT EXISTS (SELECT 1 FROM session_wakeups w WHERE w.session_id = NEW.id))
      OR (NEW.status = 'error'
          AND IFNULL(NEW.completion_reason, '') NOT IN ('detached', 'app_quit')))
 AND NOT ((OLD.status = 'completed'
           AND NOT EXISTS (SELECT 1 FROM session_wakeups w WHERE w.session_id = OLD.id))
          OR (OLD.status = 'error'
              AND IFNULL(OLD.completion_reason, '') NOT IN ('detached', 'app_quit')))
BEGIN
    UPDATE sessions SET finished_at = NEW.updated_at WHERE id = NEW.id;
END;
