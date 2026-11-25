-- Mark a commit session as independent, and track where it is in that life.
--
-- An independent commit session implements its change in a private side
-- worktree, in parallel with the branch's other work, then joins the branch's
-- serial queue and applies its commits to the branch's own worktree when its
-- turn comes.
--
-- `independent_phase` is NULL for every ordinary serial session, and for every
-- row that predates this column. Otherwise it is one of `implementing`,
-- `awaiting_integration`, `integrating` or `integrated`. It is stored because
-- a `queued` or `running` row means different things in different phases, and
-- branch scheduling reads it.
--
-- `independent_base_sha` is the commit the side worktree was created at: the
-- start of the range the session later applies to the branch. It is stored
-- because `pre_head_sha` is overwritten on every resume, and `git merge-base`
-- gives the wrong answer once the branch has been rebased or reset.
ALTER TABLE sessions ADD COLUMN independent_phase TEXT;
ALTER TABLE sessions ADD COLUMN independent_base_sha TEXT;
