-- The fork a pull request's head lives in, recorded on the branch.
--
-- `project_repos.head_repo` (0011) held it for the whole repository row, which
-- was the same thing while a row had one branch. A row can hold several, and
-- only the branch imported from the fork pull request is headed in the fork:
-- a sibling created here is pushed to the repository itself.
--
-- `branches.head_repo` is the fork's `owner/name`, or NULL when the branch's
-- head is in the repository the row names. Every branch already on a row
-- inherits the row's value, which is what the row said about it until now.
-- `project_repos.head_repo` stays in the table and is no longer read or
-- written.
ALTER TABLE branches ADD COLUMN head_repo TEXT;

UPDATE branches
SET head_repo = (
    SELECT project_repos.head_repo
    FROM project_repos
    WHERE project_repos.id = branches.project_repo_id
)
WHERE project_repo_id IS NOT NULL;
