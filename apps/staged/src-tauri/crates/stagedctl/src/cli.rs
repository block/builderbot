//! The clap command tree. Help prose is written for agents: it teaches the
//! addressing scheme, the hashtag reference forms, and what each verb does
//! to the app, and it is byte-pinned by tests so it can never drift from
//! what ships.

use clap::{Parser, Subcommand, ValueEnum};

const ROOT_LONG_ABOUT: &str = "\
Control a running Staged app from the command line.

stagedctl is built for agents running inside Staged-spawned sessions: the
app injects $STAGEDCTL_LOCK into those sessions — a per-session credential
file — and stagedctl uses it to find the app and authenticate with zero
configuration. The credential covers every project in the app,
read-write, not only the session's own, and is revoked when the session
ends; it is the only credential a spawned session is issued, and a
session must not try to obtain another (see `stagedctl connect --help`).
Outside a session it tries each
running Staged instance (~/.staged/control/<pid>/discovery.json), newest
first, until one answers, and authenticates with a connected-app grant
if `stagedctl connect` has been approved on this machine; without any
credential the app refuses commands (exit 4). Control files are read
only when they are owner-private (0600 inside a 0700 directory, no
symlinks). An empty $STAGEDCTL_LOCK is an error (exit 3), never a
fallback to the instance file.

Addressing:
  <project>   a project name or id, as printed by `stagedctl project list`
  --repo      a repo address of the form <owner>/<repo>[:<subpath>], as
              printed by `stagedctl project get <project>`. Every verb
              compares the repo's name without case, and the subpath
              without slashes or spaces around it
  --branch    with --repo, a branch name as printed by `stagedctl project
              get <project>`; needed only when the repo has several
              branches in the project
  <tag>       a tag id, <group>/<name>, or a bare tag name when only one
              tag has it, as printed by `stagedctl tag list`
  <group>     a tag group name or id, as printed by `stagedctl tag list`
  <note>      a note's hashtag reference, #note:<id> or #project-note:<id>,
              as printed by `stagedctl timeline show`; quote it, or leave
              the # off (an unquoted # starts a shell comment)

Ids print in hashtag reference form (#note:<id>, #project-note:<id>,
#review:<id>, #commit:<sha>) so they can be pasted directly into session
prompts. Every command also accepts --json for machine-readable output.

Exit codes:
  0  success
  1  command failed (stderr carries `code: message`)
  2  transport fault talking to the app
  3  no running Staged app, or the app was updated (restart Staged)
  4  not authorized: no credential (run `stagedctl connect` outside a
     session), the request was denied, the credential was revoked or
     expired, a grant file no longer matches the app's record (run
     `stagedctl disconnect` then `stagedctl connect`), or the command
     addresses something outside the credential's scope (report it; do
     not retry)";

#[derive(Parser, Debug)]
#[command(
    name = "stagedctl",
    version,
    about = "Control a running Staged app from the command line",
    long_about = ROOT_LONG_ABOUT
)]
pub struct Cli {
    /// Path to the app's control file (defaults to $STAGEDCTL_LOCK, then
    /// live ~/.staged/control/<pid>/discovery.json files, newest first)
    #[arg(long, global = true, value_name = "PATH")]
    pub lock_path: Option<std::path::PathBuf>,

    /// Print machine-readable JSON on stdout instead of human-readable text
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Noun,
}

#[derive(Subcommand, Debug)]
pub enum Noun {
    /// Inspect and create projects, attach repos and add branches to them,
    /// and show one in the app
    #[command(alias = "projects", subcommand)]
    Project(ProjectVerb),

    /// Read project and repo timelines (commits, notes, reviews, images)
    #[command(alias = "timelines", subcommand)]
    Timeline(TimelineVerb),

    /// Start, observe, wait for, and cancel agent sessions
    #[command(alias = "sessions", subcommand)]
    Session(SessionVerb),

    /// Attach images to a repo's timeline
    #[command(alias = "images", subcommand)]
    Image(ImageVerb),

    /// Move and copy notes between projects
    #[command(alias = "notes", subcommand)]
    Note(NoteVerb),

    /// Read and edit the tag catalog: tag groups, tags, and which projects
    /// carry them
    #[command(alias = "tags", subcommand)]
    Tag(TagVerb),

    /// Ask the Staged user to approve this client (outside a spawned session)
    #[command(long_about = "\
Ask the Staged user to approve this client. Use this when stagedctl runs
outside a Staged-spawned session (no $STAGEDCTL_LOCK) — from a terminal,
a script, or an agent the user started themselves.

The request appears in the Staged window as a consent dialog naming
--client, the projects it would reach, and whether it may write; the
command waits (up to --timeout seconds) for the answer. Approval stores
a grant on this machine (~/.staged/control/grants/, owner-private) that
later invocations use without asking again; it lasts thirty days from
its last use and can be revoked at any time in the app under
Settings ▸ Connected apps, or with `stagedctl disconnect`.

Exit 4 with `authorization_denied` when the user declines. A request
left unanswered for five minutes expires in the app; the default
--timeout gives up a minute earlier so an approval never lands after
this command has stopped listening for it.

Not for Staged-spawned sessions. A spawned session is issued only its
own credential, which already covers every project, read-write, and
must not try to obtain a connected-app grant: the app refuses `connect`
(exit 4, `scope_denied`) when the caller presents a session credential
or when its process is traceable to a running session's agent, and the
CLI refuses it locally under a per-session $STAGEDCTL_LOCK. That check
is a strong default, not a sandbox — same-user processes are not a hard
security boundary — and the rule holds either way. A grant would reach
no further than the session's credential does. It would outlast the
session and be recorded as a client's work, not the session's.")]
    Connect {
        /// The name shown to the user in the consent dialog
        #[arg(long, value_name = "NAME")]
        client: String,

        /// Confine the grant to one project (name or id); default: every
        /// project
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,

        /// Ask for read access only (no starting, cancelling or attaching)
        #[arg(long)]
        read_only: bool,

        /// Seconds to wait for the user's answer
        #[arg(long, value_name = "SECONDS", default_value_t = 240)]
        timeout: u64,
    },

    /// Forget this machine's connected-app grants and revoke them in Staged
    #[command(long_about = "\
Forget the connected-app grants stored on this machine and, when a Staged
app is running, revoke them there too so their live credentials stop
working at once. With --client only the grants approved under that name
are removed. Grants a Staged app cannot be reached for are still removed
locally; revoke them in Settings ▸ Connected apps if needed.

Not for Staged-spawned sessions (exit 4, `scope_denied`, when the
caller presents a session credential or its process is traceable to a
running session): a session's credential is its own, not a
connected-app grant.")]
    Disconnect {
        /// Only the grants approved under this client name
        #[arg(long, value_name = "NAME")]
        client: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProjectVerb {
    /// List every project in the app
    #[command(long_about = "\
List every project in the app.

Each line shows the project name, its primary repo address, where its
branches run (local or remote), and the project id. Both the name and the
id are accepted anywhere a <project> argument is expected.

A session's own credential lists every project, as a connected-app
grant approved for every project does. Under a grant approved for one
project the list holds that project.

With --tag, only the projects carrying that tag are listed. Repeating the
flag narrows further: a project must carry every tag named (AND), even
when the tags are in the same group.")]
    List {
        /// Only projects carrying this tag (id, <group>/<name>, or a bare
        /// name); repeat to require several
        #[arg(long, value_name = "TAG")]
        tag: Vec<String>,
    },

    /// Show one project's repos and branches
    #[command(long_about = "\
Show one project: every attached repo with its address, and every branch
with its base branch, PR status, and worktree location.

The printed repo addresses (<owner>/<repo>[:<subpath>]) are exactly what
the --repo flag of `timeline show`, `session start`, `session list`, and
`image add` expects. A repo with several branches lists each of them.
The name after `branch` is what --branch takes, and those verbs need it
to tell the repo's branches apart.

A repo's branches are listed in the order the app shows them. A stacked
branch is one whose base is another branch instead of the repo's default
branch; its diff and pull request are read against that branch. Each
stack is one block, a branch after the one it is stacked on, and such a
branch is marked `stacked on <branch>`, with the name --branch takes. A
base that is a branch the project does not have is marked
`stacked on <base> (not in project)`.

With --json each branch also has `stackedOn`, the name of the project
branch it is stacked on or null, and `depth`, the number of project
branches under it in its stack. Both are absent from a Staged that does
not know stacks.")]
    Get {
        /// Project name or id (see `stagedctl project list`)
        project: String,
    },

    /// Show a project in the Staged window and bring that window to the front
    #[command(long_about = "\
Show a project in the Staged app. The Staged window you were last in is
brought to the front and switched to the project: the window that holds
focus, or else the one that held it most recently and is still open.
Prints the project's name and id and the pid of the Staged instance that
showed it. A project that is already on screen is a success too.

With no <project>, the project is the one whose workspace the current
directory is in: any directory under
~/.staged/workspaces/<local|remote>/projects/<project-id>/, where Staged
keeps a project's worktrees. From any other directory the command exits 1
(`not_in_workspace`) without looking for the app; pass a <project> there.

A <project> that matches nothing (`not_found`), or several projects when
case is ignored (`ambiguous`), exits 1 before any window is touched. So
does a directory whose project the app does not list (`not_found`): the
worktree of a project that was deleted, or of one that a grant confined
to another project does not reach.

Otherwise the window is raised whether or not it could switch, so the
user sees what is in the way. When it could not, the command exits 1:
  ui_busy     a dialog is open in the window, or the diff comment being
              written could not be saved: close or finish it and run the
              command again. Also when another `project open` replaced
              this one before the window answered it.
  ui_timeout  the window did not answer in time
  not_found   the project was deleted meanwhile

Needs a connected-app grant with write access that reaches the project
(see `stagedctl connect --help`): showing a project marks it read and
records it as the last one shown, so a read-only grant is refused (exit
4, `scope_denied`). Not for Staged-spawned sessions: the app refuses a
session's credential the same way, whichever project is named, though
that credential reaches every project. An agent must not pull the user's
window away.

When Staged is not running, the command starts it, waits for it to come
up, and then asks as above; the app holds the request until its window
has loaded. A window that is still loading is not shown early: it comes
to the front once it is ready, which can be after the command has
exited. What it starts is the Staged.app this stagedctl is bundled in,
and nothing else. A line on stderr says so; stdout is unchanged. A
Staged that is running but too busy to answer is treated the same way:
opening the app only brings it forward, and the command uses it as soon
as it answers.

Staged is never started:
  - with --no-launch: the command exits 3 instead;
  - when --lock-path or $STAGEDCTL_LOCK names a control file. That
    points at one instance, and when it is gone the command exits 3, so
    a spawned session never starts an app;
  - when this machine holds no unexpired connected-app grant (exit 4,
    `authorization_required`). Start Staged and run `stagedctl connect`
    once; the consent dialog is not raised for you;
  - from a development build, whose app needs its dev server (exit 3).
    Run `just dev`;
  - beside a Staged that is running but cannot be used, such as one
    that was updated underneath this CLI (exit 3).
A <project> name is looked up only once the app is up, so a name that
matches nothing still exits 1 (`not_found`) after Staged has started. A
directory outside every project workspace never starts it.")]
    Open {
        /// Project name or id (see `stagedctl project list`); omit it to
        /// open the project the current directory belongs to
        project: Option<String>,

        /// Exit 3 instead of starting Staged when it is not running
        #[arg(long)]
        no_launch: bool,
    },

    /// Create a project, optionally with its first repo
    #[command(long_about = "\
Create a project. Without --repo it is empty; attach repos afterwards
with `stagedctl project add-repo`. With --repo, that repo becomes the
project's primary repo and gets one branch:

  --branch   an existing remote branch, or the name of a new one. When
             the branch has an open pull request, the pull request is
             linked as with --pr.
  --pr       the pull request's branch and base. A pull request from a
             fork is found through the fork or its parent repo. Its
             description is saved as a project note titled
             \"PR #<number>: <title>\".
  neither    a new branch named after the project, with the user's
             branch prefix, as the New Project form does when its
             branch field is left blank.

--base is the branch a new branch starts from and the one the branch is
compared against (main and origin/main mean the same). Without it the
repo's default branch is used. A --base the repo does not have is
refused, and so is a branch name git would not accept.

The app checks the repo the way the New Project form does, before it
writes anything: the repo must exist on GitHub, a subpath must be a
directory in it, and the root of a monorepo (20 or more modules) is
refused unless --allow-monorepo-root is given. Name the subpath of the
service or package to work in where there is one. Project names are
unique: a name another project has is refused.

--location is local unless given. The location the New Project form
remembers is neither read nor changed.

  local    Staged creates a git worktree for the branch on this machine
           and then runs the repo's setup actions, in the background.
  remote   The branch runs in a Blox workspace, which Staged provisions.
           This needs the `sq` CLI and is refused without it; it never
           falls back to a local project. The workspace starts while a
           Staged window is open.

The command returns once the project exists; setup carries on in the
background, and a failure there is written to the app's log, not
reported here. `stagedctl project get` shows the branch's worktree once
it exists.

A session may create projects, and its credential covers them as it
covers every other project: it can add repos to a created project, read
it and start sessions in it. A connected app approved for every project
may create projects too. One approved for a single project may not
create (exit 4, `scope_denied`): reconnect without --project.

The project shows at once in the app's sidebar, where the user can
delete it. stagedctl has no delete.")]
    Create {
        /// The project's name; must not be another project's
        name: String,

        /// Where the project's branches run
        #[arg(long, value_name = "LOCATION", value_enum, default_value_t = ProjectLocation::Local)]
        location: ProjectLocation,

        /// The project's first repo, <owner>/<repo>[:<subpath>]; default:
        /// no repo
        #[arg(long, value_name = "REPO")]
        repo: Option<String>,

        /// An existing remote branch, or the name of a new one; default: a
        /// new branch named after the project (needs --repo, not with --pr)
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,

        /// A pull request number: use its branch and base (needs --repo,
        /// not with --branch or --base)
        #[arg(long, value_name = "NUMBER", value_parser = clap::value_parser!(u64).range(1..))]
        pr: Option<u64>,

        /// The base branch; default: the repo's default branch (needs
        /// --repo, not with --pr)
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,

        /// Accept the root of a monorepo (needs --repo)
        #[arg(long)]
        allow_monorepo_root: bool,
    },

    /// Attach a repo to a project, with one branch
    #[command(long_about = "\
Attach a repo to a project, with one branch. <PROJECT> is a name or id
among the projects this credential covers (see `stagedctl project
list`).

--repo names the repo and, for part of a monorepo, its subpath. One repo
may be attached several times under different subpaths. A repo and
subpath the project already has is refused before anything is written
(exit 1, `already_attached`), naming the branches it has there. Another
branch of that repo is added with `stagedctl project add-branch`.

The branch is chosen as in `stagedctl project create`: --branch for an
existing remote branch or a new one, --pr for a pull request's branch
and base (its description is saved as a project note), neither for a
new branch named after the project. --base is the branch a new branch
starts from; without it the repo's default branch is used. A branch the
same repo already has in the project is refused, since a branch can be
checked out once per project.

The app checks the repo before it writes anything: the repo must exist
on GitHub, a subpath must be a directory in it, and the root of a
monorepo (20 or more modules) is refused unless --allow-monorepo-root is
given. The first repo a project gets becomes its primary repo.
stagedctl cannot change which repo is primary.

--reason says why the repo was added. It is shown on the repo's branch
card in the app.

What starts depends on where the project runs, and all of it is in the
background after the command returns:

  local    Staged creates a git worktree for the branch on this machine
           and then runs the repo's setup actions.
  remote   The repo is cloned into the project's Blox workspace, which
           must be running. The first repo of a remote project has no
           workspace to join: its branch provisions one, which starts
           while a Staged window is open.

A failure in that setup is written to the app's log, not reported here.

Needs write access to the project (exit 4, `scope_denied`, under a
read-only credential, or a grant approved for another project). A
session may add repos to any project. The repo shows at
once in the project, where the user can remove it. stagedctl has no
remove.")]
    AddRepo {
        /// Project name or id (see `stagedctl project list`)
        project: String,

        /// The repo to attach, <owner>/<repo>[:<subpath>]
        #[arg(long, value_name = "REPO")]
        repo: String,

        /// An existing remote branch, or the name of a new one; default: a
        /// new branch named after the project (not with --pr)
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,

        /// A pull request number: use its branch and base (not with
        /// --branch or --base)
        #[arg(long, value_name = "NUMBER", value_parser = clap::value_parser!(u64).range(1..))]
        pr: Option<u64>,

        /// The base branch; default: the repo's default branch (not with
        /// --pr)
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,

        /// Why the repo is being added; shown on its branch card
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,

        /// Accept the root of a monorepo
        #[arg(long)]
        allow_monorepo_root: bool,
    },

    /// Add a branch to a repo a project already has
    #[command(long_about = "\
Add a branch to a repo a project already has. <PROJECT> is a name or id
among the projects this credential covers (see `stagedctl project
list`).

--repo names the repo as `stagedctl project get` prints it, with its
subpath where it has one. A repo the project does not have is refused
(exit 1, `not_found`): attach it, with its first branch, using
`stagedctl project add-repo`.

The branch is one of:

  --branch   an existing remote branch, or the name of a new one. When
             the branch has an open pull request, the pull request is
             linked as with --pr.
  --pr       the pull request's branch and base. Its description is
             saved as a project note titled
             \"PR #<number>: <title>\". The pull request must be one the
             repo itself has, from a branch of it or from a fork.

One of them is required. Only a repo's first branch is named after the
project.

--base is the branch a new branch starts from and the one the branch is
compared against (main and origin/main mean the same). Without it the
repo's default branch is used. A --base the repo does not have is
refused, and so is a branch name git would not accept.

To stack the new branch on a branch the project already has, give that
branch as --base, by the name it has on origin. That is the name
`stagedctl project get` prints for it, except for a pull request that
was checked out under a de-duplicated name (<name>-2), which goes by
the pull request's branch name. The new branch then starts from that
branch, and its diff and pull request are read against it.
`stagedctl project get` marks it `stacked on <branch>`.

The app refuses, before it writes anything:

  - a branch the repo already has in the project, by name or by pull
    request, under this subpath or another: a branch can be checked out
    once per project;
  - a --base that is a project branch with commits that are not on
    origin, or that was never pushed: the new branch would start
    without them. Push that branch in the app first;
  - a remote project, where a workspace has one checkout per repository.

Staged creates a git worktree for the branch on this machine and then
runs the repo's setup actions, in the background after the command
returns. A failure there is written to the app's log, not reported
here. `stagedctl project get` shows the branch's worktree once it
exists.

Each branch has its own worktree, timeline and sessions: a session on
one does not see the commits and notes of another. Once a repo has
several branches, --repo alone no longer names one, and `timeline show`,
`session start` and `image add` are refused without --branch (exit 1,
`ambiguous`, listing the names). The output prints the --repo and
--branch that address the new branch.

Needs write access to the project (exit 4, `scope_denied`, under a
read-only credential, or a grant approved for another project). A
session may add branches to any project. The branch shows at once in
the project as its own card, where the user can delete it. stagedctl
has no delete.")]
    AddBranch {
        /// Project name or id (see `stagedctl project list`)
        project: String,

        /// The repo to add the branch to, <owner>/<repo>[:<subpath>] (see
        /// `stagedctl project get`)
        #[arg(long, value_name = "REPO")]
        repo: String,

        /// An existing remote branch, or the name of a new one (this or
        /// --pr is required, not both)
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,

        /// A pull request number: use its branch and base (not with
        /// --branch or --base)
        #[arg(long, value_name = "NUMBER", value_parser = clap::value_parser!(u64).range(1..))]
        pr: Option<u64>,

        /// The base branch; default: the repo's default branch (not with
        /// --pr)
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,
    },

    /// Show one project's tags: its choice in each group, then its free tags
    #[command(long_about = "\
Show one project's tags.

One line per tag group, in the app's group order, with the tag the project
has in that group or (none). A last line lists the project's ungrouped
tags. The group marked as the project icon is the one whose tag draws the
project's icon in the sidebar and grid.")]
    Tags {
        /// Project name or id (see `stagedctl project list`)
        project: String,
    },

    /// Tag a project: pick its tag in a group, or add free tags
    #[command(long_about = "\
Tag a project. Each <tag> is applied in the order given: a grouped tag
becomes the project's choice in that group, replacing whatever it had
there (a project holds one tag per group); an ungrouped tag is added to
the project's free tags. Tags the project already carries are left as
they are. Naming two tags from the same group in one call is refused
before anything is written.

A <tag> that no tag in the catalog answers to exits 1 (`not_found`) and
writes nothing. With --create, each such bare name is instead created as
a new ungrouped tag with an automatic colour and added to the project in
the same step, which is what the tag picker's \"Create tag\" row does.
--create never creates a tag inside a group: use `stagedctl tag create
--group` for that, or name an existing tag.

Everything this verb does shows in the project header, where it can be
undone with the group pill's None or the chip's ×.

Each step is its own write on the app. If one fails, or the re-read after
them fails, the steps that landed are printed before the error; under
--json the result is { ok: false, applied: [...], error }, where each
applied row carries the request and the app's raw result only. Run
`stagedctl project tags` for the project's tags as they stand.")]
    Tag {
        /// Project name or id (see `stagedctl project list`)
        project: String,

        /// Tag id, <group>/<name>, or a bare tag name (see `stagedctl tag
        /// list`); at most one tag per group
        #[arg(required = true, value_name = "TAG")]
        tags: Vec<String>,

        /// Create each bare name that no tag has, as an ungrouped tag
        #[arg(long)]
        create: bool,
    },

    /// Untag a project: remove the named tags, or clear its choice in a group
    #[command(long_about = "\
Remove tags from a project. Each named <tag> is taken off the project,
whether it is a grouped tag or a free one; a tag the project does not
carry is left alone. With --group instead, the project's choice in that
group is cleared, whatever it is (the group pill's None), and no <tag>
arguments are accepted.

Everything this verb does shows in the project header, where it can be
undone by picking the tag again.

Each step is its own write on the app. If one fails, or the re-read after
them fails, the steps that landed are printed before the error; under
--json the result is { ok: false, applied: [...], error }, where each
applied row carries the request and the app's raw result only. Run
`stagedctl project tags` for the project's tags as they stand.")]
    Untag {
        /// Project name or id (see `stagedctl project list`)
        project: String,

        /// Tag id, <group>/<name>, or a bare tag name (see `stagedctl tag list`)
        #[arg(value_name = "TAG")]
        tags: Vec<String>,

        /// Clear the project's choice in this group (name or id) instead of
        /// naming tags
        #[arg(long, value_name = "GROUP")]
        group: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum TagVerb {
    /// List every tag group and its tags, then the ungrouped tags
    #[command(long_about = "\
List the tag catalog: every tag group in the app's order with its tags,
then the ungrouped tags under a Tags heading.

A group line shows the group name, whether its tag draws the project icon
and whether its board is pinned to the sidebar, and the group id. A tag
line shows the tag as <group>/<name> (or the bare name for an ungrouped
tag), its colour, its icon if it has one, how many projects carry it, and
the tag id. Any of those forms is accepted where a <tag> argument is
expected; a bare name works when only one tag in the catalog has it.

With --group, only that group's tags are listed.")]
    List {
        /// Only this group's tags (group name or id)
        #[arg(long, value_name = "GROUP")]
        group: Option<String>,
    },

    /// Show one tag and the projects carrying it
    #[command(long_about = "\
Show one tag: its group (if any), colour and icon, and every project that
carries it.

A session's own credential shows every project carrying the tag. Under a
connected-app grant approved for one project the list holds at most that
project.")]
    Show {
        /// Tag id, <group>/<name>, or a bare tag name (see `stagedctl tag list`)
        tag: String,
    },

    /// Create a tag, ungrouped or inside a group
    #[command(long_about = "\
Create a tag. Without --group it is an ungrouped tag (a free tag any
project may carry alongside its others); with --group it joins that group,
where a project holds one tag at a time. The new tag goes last in its
group or in the ungrouped list.

Without --color the app picks the least-used colour. --icon takes a
kebab-case Lucide icon name (circle-check, flame, …); without it the tag
draws as a dot. A name is trimmed, must be 1 to 64 characters, and must
not match another tag in the same group (or another ungrouped tag),
ignoring case.

Needs a credential that reaches every project, since the catalog is
shared by every project. A session's own credential does. A
connected-app grant approved for one project is refused (exit 4,
`scope_denied`); to create and assign an ungrouped tag under one, use
`stagedctl project tag <project> <name> --create`.

Shows at once in Settings ▸ Tags, where the user can rename or delete it.")]
    Create {
        /// The tag's name
        name: String,

        /// Put the tag in this group (name or id); default: ungrouped
        #[arg(long, value_name = "GROUP")]
        group: Option<String>,

        /// The tag's colour; default: the least-used colour
        #[arg(long, value_name = "COLOR", value_enum)]
        color: Option<TagColor>,

        /// A kebab-case Lucide icon name; default: none (a dot)
        #[arg(long, value_name = "ICON")]
        icon: Option<String>,
    },

    /// Change a tag's name, colour or icon
    #[command(long_about = "\
Change a tag's name, colour or icon. Only the flags given change; the
rest of the tag stays as it is. --no-icon removes the icon so the tag
draws as a dot. At least one of the flags is required.

The tag keeps its id and every project carrying it, so this is how a tag
is renamed in place. The new name must not match another tag in the same
group (or another ungrouped tag), ignoring case.

The edit reads the tag, fills the unset flags from it and sends the whole
value, so a change made elsewhere (Settings ▸ Tags, another stagedctl)
between that read and the write is overwritten; the printed row is the
tag as it stands afterwards.

Needs a credential that reaches every project, which a session's own
does (exit 4, `scope_denied`, under a grant approved for one project). Shows at once in Settings ▸ Tags.")]
    Edit {
        /// Tag id, <group>/<name>, or a bare tag name (see `stagedctl tag list`)
        tag: String,

        /// The new name
        #[arg(long, value_name = "NAME")]
        name: Option<String>,

        /// The new colour
        #[arg(long, value_name = "COLOR", value_enum)]
        color: Option<TagColor>,

        /// The new icon, a kebab-case Lucide icon name
        #[arg(long, value_name = "ICON", conflicts_with = "no_icon")]
        icon: Option<String>,

        /// Remove the icon
        #[arg(long)]
        no_icon: bool,
    },

    /// Move a tag into a group, out to the ungrouped list, or to a new place
    #[command(long_about = "\
Move a tag: into a group with --group, out of its group into the
ungrouped list with --ungroup, or to a new place in its own group with
--group <its group> --index <n>. --index is the zero-based position in
the destination; without it the tag goes last.

Moving a tag into a group it was not in changes what it means: a project
holds one tag per group, so every project that carries the moving tag
AND already has a tag in the destination group keeps that one and loses
the moving tag. The command counts those projects and refuses with
`conflicts` (exit 1) unless --yes is given; with no such project it goes
ahead. That is the same confirmation Settings ▸ Tags asks for. A move
within a group, or out to the ungrouped list, never drops anything.

The tag keeps its id. A tag whose name matches another in the destination,
ignoring case, is refused before anything is written; rename one first.

Needs a credential that reaches every project, which a session's own
does (exit 4, `scope_denied`, under a grant approved for one project). Shows at once in Settings ▸ Tags and
in the header of every project carrying the tag.")]
    Move {
        /// Tag id, <group>/<name>, or a bare tag name (see `stagedctl tag list`)
        tag: String,

        /// The destination group (name or id)
        #[arg(long, value_name = "GROUP", conflicts_with = "ungroup")]
        group: Option<String>,

        /// Make the tag ungrouped
        #[arg(long)]
        ungroup: bool,

        /// Zero-based position in the destination; default: last
        #[arg(long, value_name = "N")]
        index: Option<usize>,

        /// Go ahead when projects would lose the tag (see above)
        #[arg(long)]
        yes: bool,
    },

    /// Inspect and edit tag groups
    #[command(alias = "groups", subcommand)]
    Group(TagGroupVerb),
}

#[derive(Subcommand, Debug)]
pub enum TagGroupVerb {
    /// List every tag group with its flags and tag count
    #[command(long_about = "\
List every tag group in the app's order.

Each line shows the group name, whether its tag draws the project icon
(at most one group does), whether its board is pinned to the projects
sidebar, how many tags it holds, and the group id. Both the name and the
id are accepted anywhere a <group> argument is expected.")]
    List,

    /// Create a tag group, empty or from a template
    #[command(long_about = "\
Create a tag group. It goes last in the group order. A project holds one
tag from each group, and the home page can show a board with one column
per tag of the group.

--template fills the group: `status` creates the seven project statuses
Staged shipped before tags (Idea, In progress, Polishing, Needs review,
Done, On hold, Blocked), `priority` creates P0 to P3, and `blank` (the
default) creates no tags. These are the same templates as Settings ▸ Tags'
New group menu. The name is free: a second Status group may be called
\"Status 2\" or anything else not already a group name, ignoring case.

When no group drives the project icon yet, the new group does, as in
Settings, so projects get an icon as soon as they pick a tag from it.

Needs a credential that reaches every project, which a session's own
does (exit 4, `scope_denied`, under a grant approved for one project). Shows at once in Settings ▸ Tags,
where the user can rename or delete it.")]
    Create {
        /// The group's name
        name: String,

        /// The tags to create with the group
        #[arg(long, value_name = "TEMPLATE", value_enum, default_value_t = GroupTemplate::Blank)]
        template: GroupTemplate,
    },

    /// Rename a tag group
    #[command(long_about = "\
Rename a tag group. Its tags, their ids and every project's choice stay
as they are; only the name shown on pills, menus and the board changes.
The new name must not be another group's, ignoring case.

Needs a credential that reaches every project, which a session's own
does (exit 4, `scope_denied`, under a grant approved for one project). Shows at once in Settings ▸ Tags.")]
    Rename {
        /// Group name or id (see `stagedctl tag group list`)
        group: String,

        /// The new name
        name: String,
    },

    /// Choose which group's tag draws each project's icon
    #[command(long_about = "\
Choose the group whose tag draws each project's icon in the sidebar and
grid. At most one group does; naming a group takes the role from the
current one. With --none no group does, and every project shows its
pull-request status instead. A project without a tag in the icon group
shows its pull-request status too.

Needs a credential that reaches every project, which a session's own
does (exit 4, `scope_denied`, under a grant approved for one project). Shows at once in Settings ▸ Tags and
on every project's icon.")]
    SetIcon {
        /// Group name or id (see `stagedctl tag group list`)
        #[arg(value_name = "GROUP", conflicts_with = "none")]
        group: Option<String>,

        /// No group drives the project icon
        #[arg(long)]
        none: bool,
    },

    /// Pin a group's board to the projects sidebar, or unpin it
    #[command(long_about = "\
Pin a group's board to the projects sidebar (--on) or unpin it (--off).
A pinned group gets a row under the Projects heading that opens its board,
one column per tag, in place of a project. Any number of groups may be
pinned. Exactly one of --on and --off is required.

Needs a credential that reaches every project, which a session's own
does (exit 4, `scope_denied`, under a grant approved for one project). Shows at once in the sidebar and in
Settings ▸ Tags.")]
    SetSidebar {
        /// Group name or id (see `stagedctl tag group list`)
        group: String,

        /// Pin the board
        #[arg(long, conflicts_with = "off")]
        on: bool,

        /// Unpin the board
        #[arg(long)]
        off: bool,
    },

    /// Put the tag groups in a new order
    #[command(long_about = "\
Put the tag groups in a new order: list every group (name or id) exactly
once, first to last. The order is where the groups appear in Settings ▸
Tags, the project header's pills, the menus and the filter list. A list
that leaves a group out or names one twice is refused before anything is
written.

Needs a credential that reaches every project, which a session's own
does (exit 4, `scope_denied`, under a grant approved for one project). Shows at once in Settings ▸ Tags.")]
    Reorder {
        /// Every group, in the new order (names or ids)
        #[arg(required = true, value_name = "GROUP")]
        groups: Vec<String>,
    },
}

/// A tag's colour. Mirrors the app's `TagColor` wire values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum TagColor {
    Green,
    Red,
    Amber,
    Blue,
    Purple,
    Cyan,
    Gray,
}

impl TagColor {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Red => "red",
            Self::Amber => "amber",
            Self::Blue => "blue",
            Self::Purple => "purple",
            Self::Cyan => "cyan",
            Self::Gray => "gray",
        }
    }
}

/// Where a project's branches run. Mirrors the app's `ProjectLocation` wire
/// values, which are also what the control surface accepts for `location`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ProjectLocation {
    /// Git worktrees on this machine
    Local,
    /// A Blox workspace
    Remote,
}

impl ProjectLocation {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// What `tag group create --template` fills the new group with. The
/// templates themselves live in `tags.rs`, copied from the frontend's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum GroupTemplate {
    /// Idea, In progress, Polishing, Needs review, Done, On hold, Blocked
    Status,
    /// P0, P1, P2, P3
    Priority,
    /// No tags
    Blank,
}

#[derive(Subcommand, Debug)]
pub enum TimelineVerb {
    /// Show a project's timeline, or a single repo's with --repo
    #[command(long_about = "\
Show a project's timeline, or a single repo's with --repo.

Without --repo this prints the whole project: its project notes, then one
timeline per repo. With --repo it prints only that repo's timeline. Items
are ordered oldest to newest and print with hashtag references (#note:<id>,
#review:<id>, #commit:<sha>, #project-note:<id>) that can be pasted into
session prompts. An item produced by a still-running session carries a
[session <status>] suffix.

Timelines are the way to find finished work: a completed session shows up
here as its artifact (commit, note, review, or image), not in
`session list`.")]
    Show {
        /// Project name or id (see `stagedctl project list`)
        project: String,

        /// Repo address <owner>/<repo>[:<subpath>] (see `stagedctl project get`)
        #[arg(long, value_name = "REPO")]
        repo: Option<String>,

        /// Branch name, only needed when the repo has more than one branch
        /// in this project
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum SessionVerb {
    /// Start an agent session (spends tokens; visible in the app)
    #[command(long_about = "\
Start an agent session. This spawns a real agent that edits the worktree
and spends tokens; the session appears immediately in the app's timeline
and can be cancelled with `stagedctl session cancel`.

With --repo, starts a session on that repo's branch; --type is required
and picks the artifact the session produces: a commit, a branch note, or
a code review. Without --repo, starts a project-level session, which
researches across the whole project, writes a project note, and may fan
work out into the project's repos; --type is not allowed there.

Commit sessions on one branch run one at a time, in the order started.
With --independent, a commit session implements its change in a private
worktree, in parallel with the branch's other work, and then lands its
commits on the branch in the order the sessions were started. Use it for a
change that does not depend on other unfinished work on the branch and is
unlikely to touch the same files. On a remote (Blox) branch, or with an
agent that cannot land from a second worktree, the session runs serially
instead and the output says so. The output's `mode:` line (`commitMode` in
JSON) is the mode the app reported: `independent`, `serial`, or `unknown`
when the app did not say, which is an app from before independent sessions
that started a serial one.

Prints the new session id and the artifact's hashtag reference. Follow up
with `stagedctl session wait <sessionId>` to block until it finishes.")]
    Start {
        /// Project name or id (see `stagedctl project list`)
        project: String,

        /// Repo address <owner>/<repo>[:<subpath>]; omit to start a
        /// project-level session
        #[arg(long, value_name = "REPO")]
        repo: Option<String>,

        /// Branch name, only needed when the repo has more than one branch
        /// in this project
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,

        /// What the session produces (required with --repo, invalid without)
        #[arg(long, value_name = "TYPE", value_enum)]
        r#type: Option<SessionType>,

        /// Implement in a private worktree in parallel, then land in start
        /// order (only with --type commit)
        #[arg(long)]
        independent: bool,

        /// The prompt for the agent
        #[arg(long, value_name = "TEXT")]
        prompt: String,
    },

    /// Show one session's status (works for finished sessions too)
    #[command(long_about = "\
Show one session: status (queued, running, disconnected, completed, error,
cancelled), why it ended, its provider, prompt, and working directory.

A commit session started with --independent also has a phase:
implementing (in its private worktree; queued until it can start),
awaiting_integration (implemented, and queued again for its turn to land
on the branch), integrating (landing its commits), or integrated (landed).
A landed session that is continued goes back to implementing, in a new
private worktree at the branch's tip, and through the phases again.

disconnected means Staged lost its connection to a remote (Blox) session
mid-turn. It is not finished: the remote turn may still be running, and
the session returns to running when Staged reattaches it.

Session ids come from `session start`, `session list`, or the [session ...]
suffixes in `timeline show`.")]
    Status {
        /// Session id
        #[arg(value_name = "SESSION_ID")]
        session_id: String,
    },

    /// Block until a session finishes (default timeout 240s)
    #[command(long_about = "\
Poll the app until the session reaches a terminal state: completed, error,
or cancelled. Waiting continues through queued, running, and disconnected
(a remote session whose connection dropped; its turn may still be running).
A session started with --independent is queued a second time, after it has
run, while it waits its turn to land on the branch; waiting continues
through that as well, and ends once its commits have landed (or it
finished without making any).

Exit 0 when the session completes. Exits 1 with `session_error` or
`session_cancelled` when it ends any other way, and with `wait_timeout`
when --timeout elapses — in that case the session KEEPS RUNNING; waiting
never cancels anything. If the session is disconnected when --timeout
elapses, the code is `session_disconnected` instead. A status this
stagedctl doesn't recognize exits 1 with `unknown_status`.")]
    Wait {
        /// Session id
        #[arg(value_name = "SESSION_ID")]
        session_id: String,

        /// Seconds to wait before giving up (the session keeps running)
        #[arg(long, value_name = "SECONDS", default_value_t = 240)]
        timeout: u64,
    },

    /// Cancel a queued or running session
    #[command(long_about = "\
Cancel a queued or running session. The session's pending artifact stays
in the timeline marked as cancelled. Undo by starting a new session.")]
    Cancel {
        /// Session id
        #[arg(value_name = "SESSION_ID")]
        session_id: String,
    },

    /// List queued, running, and disconnected sessions
    #[command(long_about = "\
List every queued, running, and disconnected session in the app,
optionally narrowed to one project, one repo, or one branch of a repo.
Completed sessions are not listed — find them through their artifact in
`timeline show`, or directly with `session status <id>`.

--repo keeps the sessions on every branch the project has of that repo.
--branch keeps one branch's. A name the repo has no branch of is refused
(exit 1, `not_found`), so a mistyped name does not read as no sessions.")]
    List {
        /// Only sessions in this project (name or id)
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,

        /// Only sessions on this repo's branches; requires --project
        #[arg(long, value_name = "REPO")]
        repo: Option<String>,

        /// Only sessions on this branch of the repo; requires --repo
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ImageVerb {
    /// Attach an image file to a repo's timeline
    #[command(long_about = "\
Attach a local image file to a repo's timeline, where sessions on that
branch can see it and users can view or delete it.

The file is read from this machine's filesystem: it must exist, be at most
10 MB, and be a png, jpg, jpeg, gif, or webp.")]
    Add {
        /// Project name or id (see `stagedctl project list`)
        project: String,

        /// Repo address <owner>/<repo>[:<subpath>] (see `stagedctl project get`)
        #[arg(long, value_name = "REPO")]
        repo: String,

        /// Branch name, only needed when the repo has more than one branch
        /// in this project
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,

        /// Path to the image file
        #[arg(long, value_name = "PATH")]
        file: std::path::PathBuf,
    },
}

#[derive(Subcommand, Debug)]
pub enum NoteVerb {
    /// Move a note, with its session, to another project
    #[command(long_about = "\
Move a note to another project. <NOTE> is a hashtag reference as
`stagedctl timeline show` prints it: #note:<id> for a branch note,
#project-note:<id> for a project note. Quote it, or leave the # off: an
unquoted # starts a shell comment. --to is the destination, a project
name or id (see `stagedctl project list`).

This is \"Move to project\" in the note's menu in the app. The note keeps
its id, so its reference still resolves, and what comes with it depends
on its kind:

  branch note    lands on the destination's branch for the repo and
                 subpath the note's branch tracks. When the destination
                 has several, that is the one named like the note's
                 branch, and the oldest when none is. Its session
                 comes with it, so the transcript stays with the note,
                 and so do the images and videos in its body. Its link
                 to the project note it was written under is dropped,
                 and moving it back does not restore that link. A title
                 another note on the landing branch has gets a number:
                 \"<title> (2)\".
  project note   lands in the destination project with its session and
                 media, and takes its child notes along. Each child
                 lands, with its own session, on the destination's
                 branch for its repo and subpath, chosen as for a
                 branch note, still linked to the project note. The
                 output lists each child by its reference, with the
                 repo and branch it landed on.
                 If the app cannot read the children back once the
                 move is done, the output says so and --json has
                 `children: null`. They moved all the same.

Commits and code reviews are not part of a note. They stay on the branch
they were made on.

A destination that does not track a repo the move needs gets it first,
the way `stagedctl project add-repo` adds one without --branch: a new
branch named after the project, set up in the background (a worktree,
or a clone into a remote project's workspace). The output names each
repo added this way. Such a repo stays in the project when a later step
of the move fails, and the error then names it: \"<repo> was added to
<project> along the way and remains tracked there.\"

The app refuses a move, with the note left where it was (exit 1,
`app_error`, the app's own message), when:
  - the note is already in the destination project;
  - the note is still being written, or its session or a child note's
    is queued or running. Wait for it with `stagedctl session wait`;
  - the note's branch, or a child note's, tracks no repo;
  - a project note has child notes and either project runs on a remote
    workspace, or a child note is on a remote branch or on a branch
    outside the project note's own project.

Needs write access to both projects, the one the note is in and the
destination. A read-only credential is refused (exit 4, `scope_denied`).
A credential confined to one project, which a connected-app grant
approved for that project is, also exits 4 (`scope_denied`) for:
  - a note in a project it does not reach;
  - a <NOTE> that names no note of that kind: an id that does not
    exist, or a project note's id written as #note:<id>, or the other
    way round. So exit 4 can mean a mistyped reference and not a
    missing permission; the message then says \"not found\". A
    credential for every project gets the app's own error for it
    (exit 1, `app_error`);
  - a note whose body embeds an image or video from a project it does
    not reach, or a project note with such a child note. The move would
    carry that media into the destination.
A destination it does not reach is not among its projects and exits 1
(`not_found`). A session's own credential is not confined: it may move
notes between any two projects.

A move shows at once in both projects. The user can move the note back
in the app, and `stagedctl note move` can too. stagedctl has no delete,
and cannot remove a repo a move added.")]
    Move {
        /// The note: '#note:<id>' or '#project-note:<id>' (see `stagedctl
        /// timeline show`)
        #[arg(value_name = "NOTE")]
        note: String,

        /// The destination project, by name or id (see `stagedctl project
        /// list`)
        #[arg(long, value_name = "PROJECT")]
        to: String,
    },

    /// Copy a note into a project as a new standalone note
    #[command(long_about = "\
Copy a note into a project. <NOTE> and --to are as in `stagedctl note
move`: a hashtag reference (#note:<id> or #project-note:<id>, quoted or
without the #) and a project name or id.

This is \"Copy to project\" in the note's menu in the app. The original
is left exactly as it is. The copy is a new note with its own id, which
this command prints as a hashtag reference. It holds the original's
title and body as they read now, with its own copies of the images and
videos in the body, and nothing else:

  - no session. The transcript stays with the original, and the copy is
    editable in the app like a note the user wrote;
  - no link to a parent project note and no child notes. Copying a
    project note copies that one note;
  - no suggested next steps.

A copy of a branch note lands on the destination's branch for the repo
and subpath the note's branch tracks, the one `stagedctl note move`
would put it on. A destination that does not track that repo gets it
first, as in `stagedctl note move`, and the output names it. The repo
stays in the project when the copy then fails, and the error names it.
A title another note on the landing branch has gets a number:
\"<title> (2)\". A copy of a project note lands in the destination
project and never adds a repo.

--to may be the project the note is already in. That duplicates the
note beside the original, on the same branch for a branch note.

The app refuses a copy (exit 1, `app_error`, the app's own message)
when the note has never finished being written, or when a branch
note's branch tracks no repo. A finished note whose session was resumed
and is running again can be copied, where it could not be moved: the
copy is the note as it reads now.

Needs write access to both projects, the one the note is in and the
destination, as `stagedctl note move` does. A read-only credential is
refused (exit 4, `scope_denied`). A credential confined to one
project, which a connected-app grant approved for that project is, also
exits 4 (`scope_denied`) for:
  - a note in a project it does not reach;
  - a <NOTE> that names no note of that kind: an id that does not
    exist, or the other kind's id. The message then says \"not found\",
    and a credential for every project gets exit 1 (`app_error`);
  - a note whose body embeds an image or video from a project it does
    not reach. The copy would duplicate that media in the destination.
    A project note's child notes are not copied, so theirs do not
    count.
A destination it does not reach exits 1 (`not_found`). A session's own
credential is not confined: it may copy notes between any two projects.

A copy shows at once in the destination, where the user can delete it.
stagedctl has no delete.")]
    Copy {
        /// The note: '#note:<id>' or '#project-note:<id>' (see `stagedctl
        /// timeline show`)
        #[arg(value_name = "NOTE")]
        note: String,

        /// The destination project, by name or id (see `stagedctl project
        /// list`)
        #[arg(long, value_name = "PROJECT")]
        to: String,
    },
}

/// What a repo-scoped session produces. Mirrors the app's
/// `BranchSessionType` wire values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SessionType {
    /// Investigate and write a note on the branch
    Note,
    /// Make changes and commit them
    Commit,
    /// Review a commit and leave comments
    Review,
}

impl SessionType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Commit => "commit",
            Self::Review => "review",
        }
    }
}

/// Render `--help` for the root and every noun, verb and sub-noun verb, in
/// a stable order, for the help-pinning test.
pub fn render_all_help() -> String {
    use clap::CommandFactory;

    fn walk(cmd: &mut clap::Command, path: &str, out: &mut String) {
        cmd.build();
        out.push_str(&format!("=== {path} --help ===\n"));
        out.push_str(&cmd.clone().render_long_help().to_string());
        out.push('\n');
        let children: Vec<String> = cmd
            .get_subcommands()
            .filter(|c| c.get_name() != "help")
            .map(|c| c.get_name().to_string())
            .collect();
        for child in children {
            let mut child_cmd = cmd.find_subcommand(&child).unwrap().clone();
            walk(&mut child_cmd, &format!("{path} {child}"), out);
        }
    }

    let mut out = String::new();
    walk(&mut Cli::command(), "stagedctl", &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn command_tree_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn plural_noun_aliases_parse_and_stay_hidden() {
        for (plural, singular) in [
            ("projects", "list"),
            ("timelines", "show"),
            ("sessions", "list"),
            ("images", "add"),
            ("notes", "move"),
            ("tags", "list"),
        ] {
            let args: Vec<&str> = match (plural, singular) {
                ("notes", _) => vec!["stagedctl", plural, "move", "#note:n1", "--to", "proj"],
                ("images", _) => vec![
                    "stagedctl",
                    plural,
                    "add",
                    "proj",
                    "--repo",
                    "o/r",
                    "--file",
                    "x.png",
                ],
                ("timelines", _) => vec!["stagedctl", plural, "show", "proj"],
                _ => vec!["stagedctl", plural, singular],
            };
            assert!(
                Cli::try_parse_from(&args).is_ok(),
                "plural alias {plural} should parse: {args:?}"
            );
        }

        // Hidden: every noun has its plural alias, and none are visible.
        // The verb-shaped top-level commands (connect, disconnect) take no
        // subcommands and have no plural.
        for noun in Cli::command()
            .get_subcommands()
            .filter(|c| c.get_name() != "help")
        {
            let aliases: Vec<&str> = noun.get_all_aliases().collect();
            if !noun.has_subcommands() {
                assert!(
                    aliases.is_empty(),
                    "{} is a verb, not a noun; no alias",
                    noun.get_name()
                );
                continue;
            }
            assert_eq!(
                aliases,
                vec![format!("{}s", noun.get_name())],
                "noun {} should have exactly its plural as a hidden alias",
                noun.get_name()
            );
            assert_eq!(
                noun.get_visible_aliases().count(),
                0,
                "aliases on {} must stay hidden in help",
                noun.get_name()
            );
        }
    }

    #[test]
    fn connect_and_disconnect_parse_their_flags() {
        let cli = Cli::try_parse_from([
            "stagedctl",
            "connect",
            "--client",
            "my agent",
            "--project",
            "Widgets",
            "--read-only",
            "--timeout",
            "30",
        ])
        .unwrap();
        match cli.command {
            Noun::Connect {
                client,
                project,
                read_only,
                timeout,
            } => {
                assert_eq!(client, "my agent");
                assert_eq!(project.as_deref(), Some("Widgets"));
                assert!(read_only);
                assert_eq!(timeout, 30);
            }
            other => panic!("parsed {other:?}"),
        }
        let cli = Cli::try_parse_from(["stagedctl", "connect", "--client", "x"]).unwrap();
        match cli.command {
            Noun::Connect {
                project,
                read_only,
                timeout,
                ..
            } => {
                assert_eq!(project, None);
                assert!(!read_only);
                assert_eq!(
                    timeout, 240,
                    "a minute inside the request's five-minute lifetime in the app, so the \
                     CLI gives up before an approval could land uncollected"
                );
            }
            other => panic!("parsed {other:?}"),
        }
        assert!(
            Cli::try_parse_from(["stagedctl", "connect"]).is_err(),
            "--client is required"
        );
        let cli = Cli::try_parse_from(["stagedctl", "disconnect"]).unwrap();
        assert!(matches!(cli.command, Noun::Disconnect { client: None }));
        let cli = Cli::try_parse_from(["stagedctl", "disconnect", "--client", "x"]).unwrap();
        assert!(matches!(cli.command, Noun::Disconnect { client: Some(c) } if c == "x"));
    }

    #[test]
    fn note_verbs_take_a_note_and_a_destination() {
        for noun in ["note", "notes"] {
            let cli =
                Cli::try_parse_from(["stagedctl", noun, "move", "#note:n1", "--to", "My Project"])
                    .unwrap();
            assert!(
                matches!(cli.command, Noun::Note(NoteVerb::Move { note, to }) if note == "#note:n1" && to == "My Project")
            );
            // The reference is one argument however it is spelled, and
            // --json stays global.
            let cli = Cli::try_parse_from([
                "stagedctl",
                noun,
                "copy",
                "--to",
                "p2",
                "project-note:pn1",
                "--json",
            ])
            .unwrap();
            assert!(cli.json);
            assert!(
                matches!(cli.command, Noun::Note(NoteVerb::Copy { note, to }) if note == "project-note:pn1" && to == "p2")
            );
        }
        // Both are required: a move with nowhere to go, or nothing to move,
        // is a usage error. The second is what an unquoted #note:... leaves
        // behind once the shell has dropped it as a comment.
        for args in [
            vec!["stagedctl", "note", "move", "#note:n1"],
            vec!["stagedctl", "note", "move", "--to", "p2"],
            vec!["stagedctl", "note", "copy", "#note:n1"],
            vec!["stagedctl", "note", "copy", "--to", "p2"],
            vec![
                "stagedctl",
                "note",
                "move",
                "#note:n1",
                "#note:n2",
                "--to",
                "p2",
            ],
            // The destination is a flag, not a second positional.
            vec!["stagedctl", "note", "move", "#note:n1", "p2"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
        }
        // A bare `note` has no default verb.
        assert!(Cli::try_parse_from(["stagedctl", "note"]).is_err());
    }

    #[test]
    fn help_rendering_reaches_the_note_verbs() {
        let help = render_all_help();
        for section in [
            "=== stagedctl note --help ===",
            "=== stagedctl note move --help ===",
            "=== stagedctl note copy --help ===",
        ] {
            assert!(help.contains(section), "help lacks {section}");
        }
        // The root teaches how a note is named, beside the other addresses.
        assert!(help.contains("  <note>      a note's hashtag reference"));
    }

    #[test]
    fn project_open_takes_at_most_one_project() {
        for noun in ["project", "projects"] {
            let cli = Cli::try_parse_from(["stagedctl", noun, "open", "Widgets"]).unwrap();
            assert!(
                matches!(cli.command, Noun::Project(ProjectVerb::Open { project, no_launch: false }) if project.as_deref() == Some("Widgets"))
            );
        }
        // A name with spaces is one argument, and --json stays global.
        let cli =
            Cli::try_parse_from(["stagedctl", "project", "open", "My Project", "--json"]).unwrap();
        assert!(cli.json);
        assert!(
            matches!(cli.command, Noun::Project(ProjectVerb::Open { project, no_launch: false }) if project.as_deref() == Some("My Project"))
        );
        // No project means the current directory's, with or without flags.
        for args in [
            &["stagedctl", "project", "open"][..],
            &["stagedctl", "project", "open", "--json"][..],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(
                cli.command,
                Noun::Project(ProjectVerb::Open {
                    project: None,
                    no_launch: false
                })
            ));
        }
        // --no-launch goes either side of the project, or with none.
        for args in [
            &["stagedctl", "project", "open", "--no-launch", "Widgets"][..],
            &["stagedctl", "project", "open", "Widgets", "--no-launch"][..],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(
                matches!(cli.command, Noun::Project(ProjectVerb::Open { project, no_launch: true }) if project.as_deref() == Some("Widgets"))
            );
        }
        let cli = Cli::try_parse_from(["stagedctl", "project", "open", "--no-launch"]).unwrap();
        assert!(matches!(
            cli.command,
            Noun::Project(ProjectVerb::Open {
                project: None,
                no_launch: true
            })
        ));
        // It is `project open`'s alone: no other verb starts the app.
        assert!(Cli::try_parse_from(["stagedctl", "project", "list", "--no-launch"]).is_err());
        assert!(
            Cli::try_parse_from(["stagedctl", "project", "open", "a", "b"]).is_err(),
            "one project at a time"
        );
    }

    #[test]
    fn tag_verbs_parse_their_arguments() {
        let cli = Cli::try_parse_from(["stagedctl", "tag", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Noun::Tag(TagVerb::List { group: None })
        ));
        let cli = Cli::try_parse_from(["stagedctl", "tag", "list", "--group", "Status"]).unwrap();
        assert!(
            matches!(cli.command, Noun::Tag(TagVerb::List { group: Some(g) }) if g == "Status")
        );
        let cli = Cli::try_parse_from(["stagedctl", "tag", "show", "Status/Done"]).unwrap();
        assert!(matches!(cli.command, Noun::Tag(TagVerb::Show { tag }) if tag == "Status/Done"));
        for groups in ["group", "groups"] {
            let cli = Cli::try_parse_from(["stagedctl", "tag", groups, "list"]).unwrap();
            assert!(matches!(
                cli.command,
                Noun::Tag(TagVerb::Group(TagGroupVerb::List))
            ));
        }
        let cli = Cli::try_parse_from(["stagedctl", "project", "tags", "Widgets"]).unwrap();
        assert!(
            matches!(cli.command, Noun::Project(ProjectVerb::Tags { project }) if project == "Widgets")
        );

        // `project tag` needs at least one tag; --create is a plain flag.
        let cli = Cli::try_parse_from([
            "stagedctl",
            "project",
            "tag",
            "Widgets",
            "Status/Done",
            "q4",
            "--create",
        ])
        .unwrap();
        match cli.command {
            Noun::Project(ProjectVerb::Tag {
                project,
                tags,
                create,
            }) => {
                assert_eq!(project, "Widgets");
                assert_eq!(tags, vec!["Status/Done", "q4"]);
                assert!(create);
            }
            other => panic!("parsed {other:?}"),
        }
        assert!(
            Cli::try_parse_from(["stagedctl", "project", "tag", "Widgets"]).is_err(),
            "at least one <tag> is required"
        );

        // `project untag` takes tags, or --group; the pairing is validate()'s.
        let cli = Cli::try_parse_from(["stagedctl", "project", "untag", "Widgets", "q4"]).unwrap();
        match cli.command {
            Noun::Project(ProjectVerb::Untag {
                project,
                tags,
                group,
            }) => {
                assert_eq!(project, "Widgets");
                assert_eq!(tags, vec!["q4"]);
                assert_eq!(group, None);
            }
            other => panic!("parsed {other:?}"),
        }
        let cli = Cli::try_parse_from([
            "stagedctl",
            "project",
            "untag",
            "Widgets",
            "--group",
            "Status",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Noun::Project(ProjectVerb::Untag { tags, group: Some(g), .. })
                if tags.is_empty() && g == "Status"
        ));

        // `project list` keeps working bare, and --tag repeats.
        let cli = Cli::try_parse_from(["stagedctl", "project", "list"]).unwrap();
        assert!(matches!(cli.command, Noun::Project(ProjectVerb::List { tag }) if tag.is_empty()));
        let cli = Cli::try_parse_from([
            "stagedctl",
            "project",
            "list",
            "--tag",
            "status/done",
            "--tag",
            "q4",
        ])
        .unwrap();
        match cli.command {
            Noun::Project(ProjectVerb::List { tag }) => assert_eq!(tag, vec!["status/done", "q4"]),
            other => panic!("parsed {other:?}"),
        }
    }

    #[test]
    fn project_write_verbs_parse_their_arguments() {
        // create: only the name is required, and the location is local.
        let cli = Cli::try_parse_from(["stagedctl", "project", "create", "Fix login"]).unwrap();
        match cli.command {
            Noun::Project(ProjectVerb::Create {
                name,
                location,
                repo,
                branch,
                pr,
                base,
                allow_monorepo_root,
            }) => {
                assert_eq!(name, "Fix login");
                assert_eq!(location, ProjectLocation::Local);
                assert_eq!((repo, branch, pr, base), (None, None, None, None));
                assert!(!allow_monorepo_root);
            }
            other => panic!("parsed {other:?}"),
        }
        let cli = Cli::try_parse_from([
            "stagedctl",
            "projects",
            "create",
            "Fix login",
            "--location",
            "remote",
            "--repo",
            "acme/widgets:services/auth",
            "--branch",
            "fix-login",
            "--base",
            "develop",
            "--allow-monorepo-root",
        ])
        .unwrap();
        match cli.command {
            Noun::Project(ProjectVerb::Create {
                location,
                repo,
                branch,
                pr,
                base,
                allow_monorepo_root,
                ..
            }) => {
                assert_eq!(location, ProjectLocation::Remote);
                assert_eq!(repo.as_deref(), Some("acme/widgets:services/auth"));
                assert_eq!(branch.as_deref(), Some("fix-login"));
                assert_eq!(pr, None);
                assert_eq!(base.as_deref(), Some("develop"));
                assert!(allow_monorepo_root);
            }
            other => panic!("parsed {other:?}"),
        }
        assert!(
            Cli::try_parse_from(["stagedctl", "project", "create"]).is_err(),
            "the name is required"
        );
        assert!(
            Cli::try_parse_from(["stagedctl", "project", "create", "n", "--location", "cloud"])
                .is_err(),
            "a location is local or remote"
        );
        for bad in ["0", "-3", "forty-two"] {
            assert!(
                Cli::try_parse_from([
                    "stagedctl",
                    "project",
                    "create",
                    "n",
                    "--repo",
                    "o/r",
                    "--pr",
                    bad
                ])
                .is_err(),
                "--pr {bad} is not a pull request number"
            );
        }

        // add-repo: the project and --repo are required. The flag pairings
        // (--pr against --branch and --base) are validate()'s.
        let cli = Cli::try_parse_from([
            "stagedctl",
            "project",
            "add-repo",
            "Fix login",
            "--repo",
            "acme/widgets",
            "--pr",
            "42",
            "--reason",
            "needs the auth service",
        ])
        .unwrap();
        match cli.command {
            Noun::Project(ProjectVerb::AddRepo {
                project,
                repo,
                branch,
                pr,
                base,
                reason,
                allow_monorepo_root,
            }) => {
                assert_eq!(project, "Fix login");
                assert_eq!(repo, "acme/widgets");
                assert_eq!((branch, base), (None, None));
                assert_eq!(pr, Some(42));
                assert_eq!(reason.as_deref(), Some("needs the auth service"));
                assert!(!allow_monorepo_root);
            }
            other => panic!("parsed {other:?}"),
        }
        assert!(
            Cli::try_parse_from(["stagedctl", "project", "add-repo", "Fix login"]).is_err(),
            "--repo is required"
        );
        assert!(
            Cli::try_parse_from(["stagedctl", "project", "add-repo", "--repo", "o/r"]).is_err(),
            "the project is required"
        );
        // Neither verb offers what the control surface refuses or what the
        // app cannot undo.
        for flag in ["--head-repo", "--primary", "--set-as-primary"] {
            assert!(Cli::try_parse_from([
                "stagedctl",
                "project",
                "add-repo",
                "p",
                "--repo",
                "o/r",
                flag,
                "x"
            ])
            .is_err());
        }
    }

    #[test]
    fn project_location_values_match_the_wire() {
        // clap's lowercase value names must equal what the app accepts for
        // `location` from a control caller.
        let rules = include_str!("../../../src/web_server/control_project_args.rs");
        for location in [ProjectLocation::Local, ProjectLocation::Remote] {
            let cli = Cli::try_parse_from([
                "stagedctl",
                "project",
                "create",
                "n",
                "--location",
                location.as_str(),
            ])
            .unwrap();
            assert!(matches!(
                cli.command,
                Noun::Project(ProjectVerb::Create { location: l, .. }) if l == location
            ));
            assert!(
                rules.contains(&format!("Some(\"{}\")", location.as_str())),
                "the control surface no longer takes location {:?}",
                location.as_str()
            );
        }
    }

    #[test]
    fn tag_catalog_verbs_parse_their_arguments() {
        let cli = Cli::try_parse_from([
            "stagedctl",
            "tag",
            "create",
            "Blocked",
            "--group",
            "Status",
            "--color",
            "red",
            "--icon",
            "octagon-minus",
        ])
        .unwrap();
        match cli.command {
            Noun::Tag(TagVerb::Create {
                name,
                group,
                color,
                icon,
            }) => {
                assert_eq!(name, "Blocked");
                assert_eq!(group.as_deref(), Some("Status"));
                assert_eq!(color, Some(TagColor::Red));
                assert_eq!(icon.as_deref(), Some("octagon-minus"));
            }
            other => panic!("parsed {other:?}"),
        }
        assert!(
            Cli::try_parse_from(["stagedctl", "tag", "create", "x", "--color", "pink"]).is_err(),
            "colours come from the app's palette"
        );

        // edit: --icon and --no-icon exclude each other at parse time; the
        // "at least one flag" rule is validate()'s.
        let cli = Cli::try_parse_from([
            "stagedctl",
            "tag",
            "edit",
            "Status/Done",
            "--name",
            "Shipped",
            "--no-icon",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Noun::Tag(TagVerb::Edit { tag, name: Some(name), color: None, icon: None, no_icon: true })
                if tag == "Status/Done" && name == "Shipped"
        ));
        assert!(Cli::try_parse_from([
            "stagedctl",
            "tag",
            "edit",
            "x",
            "--icon",
            "flame",
            "--no-icon"
        ])
        .is_err());

        // move: --group and --ungroup exclude each other; --index and --yes
        // are plain flags.
        let cli = Cli::try_parse_from([
            "stagedctl",
            "tag",
            "move",
            "q4",
            "--group",
            "Status",
            "--index",
            "2",
            "--yes",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Noun::Tag(TagVerb::Move { tag, group: Some(g), ungroup: false, index: Some(2), yes: true })
                if tag == "q4" && g == "Status"
        ));
        let cli = Cli::try_parse_from(["stagedctl", "tag", "move", "q4", "--ungroup"]).unwrap();
        assert!(matches!(
            cli.command,
            Noun::Tag(TagVerb::Move {
                group: None,
                ungroup: true,
                index: None,
                yes: false,
                ..
            })
        ));
        assert!(Cli::try_parse_from([
            "stagedctl",
            "tag",
            "move",
            "q4",
            "--group",
            "Status",
            "--ungroup"
        ])
        .is_err());

        // group create: the template defaults to blank.
        let cli = Cli::try_parse_from(["stagedctl", "tag", "group", "create", "Owner"]).unwrap();
        assert!(matches!(
            cli.command,
            Noun::Tag(TagVerb::Group(TagGroupVerb::Create { name, template: GroupTemplate::Blank }))
                if name == "Owner"
        ));
        let cli = Cli::try_parse_from([
            "stagedctl",
            "tag",
            "groups",
            "create",
            "Status 2",
            "--template",
            "status",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Noun::Tag(TagVerb::Group(TagGroupVerb::Create {
                template: GroupTemplate::Status,
                ..
            }))
        ));
        let cli = Cli::try_parse_from(["stagedctl", "tag", "group", "rename", "Status", "Stage"])
            .unwrap();
        assert!(matches!(
            cli.command,
            Noun::Tag(TagVerb::Group(TagGroupVerb::Rename { group, name }))
                if group == "Status" && name == "Stage"
        ));
        let cli = Cli::try_parse_from(["stagedctl", "tag", "group", "set-icon", "--none"]).unwrap();
        assert!(matches!(
            cli.command,
            Noun::Tag(TagVerb::Group(TagGroupVerb::SetIcon {
                group: None,
                none: true
            }))
        ));
        assert!(
            Cli::try_parse_from(["stagedctl", "tag", "group", "set-icon", "Status", "--none"])
                .is_err()
        );
        let cli =
            Cli::try_parse_from(["stagedctl", "tag", "group", "set-sidebar", "Status", "--on"])
                .unwrap();
        assert!(matches!(
            cli.command,
            Noun::Tag(TagVerb::Group(TagGroupVerb::SetSidebar { group, on: true, off: false }))
                if group == "Status"
        ));
        assert!(Cli::try_parse_from([
            "stagedctl",
            "tag",
            "group",
            "set-sidebar",
            "Status",
            "--on",
            "--off"
        ])
        .is_err());
        let cli =
            Cli::try_parse_from(["stagedctl", "tag", "group", "reorder", "Priority", "Status"])
                .unwrap();
        assert!(matches!(
            cli.command,
            Noun::Tag(TagVerb::Group(TagGroupVerb::Reorder { groups }))
                if groups == vec!["Priority", "Status"]
        ));
        assert!(
            Cli::try_parse_from(["stagedctl", "tag", "group", "reorder"]).is_err(),
            "the new order needs at least one group"
        );
    }

    #[test]
    fn tag_color_values_match_the_wire() {
        // clap's lowercase value names must equal the app's serde names.
        for color in [
            TagColor::Green,
            TagColor::Red,
            TagColor::Amber,
            TagColor::Blue,
            TagColor::Purple,
            TagColor::Cyan,
            TagColor::Gray,
        ] {
            let cli =
                Cli::try_parse_from(["stagedctl", "tag", "create", "x", "--color", color.as_str()])
                    .unwrap();
            assert!(matches!(
                cli.command,
                Noun::Tag(TagVerb::Create { color: Some(c), .. }) if c == color
            ));
        }
    }

    #[test]
    fn help_rendering_reaches_the_tag_group_verbs() {
        let help = render_all_help();
        assert!(
            help.contains("=== stagedctl tag group --help ==="),
            "{help}"
        );
        assert!(
            help.contains("=== stagedctl tag group list --help ==="),
            "{help}"
        );
    }

    /// `--independent` is a bare switch on `session start`, off unless given.
    #[test]
    fn session_start_parses_the_independent_switch() {
        let start = |extra: &[&str]| {
            let mut args = vec![
                "stagedctl",
                "session",
                "start",
                "p",
                "--repo",
                "o/r",
                "--type",
                "commit",
                "--prompt",
                "x",
            ];
            args.extend_from_slice(extra);
            match Cli::try_parse_from(args).unwrap().command {
                Noun::Session(SessionVerb::Start { independent, .. }) => independent,
                other => panic!("unexpected parse: {other:?}"),
            }
        };
        assert!(!start(&[]));
        assert!(start(&["--independent"]));

        // A switch, not an option: it takes no value.
        assert!(Cli::try_parse_from([
            "stagedctl",
            "session",
            "start",
            "p",
            "--prompt",
            "x",
            "--independent=yes",
        ])
        .is_err());
    }

    #[test]
    fn session_type_values_match_the_wire() {
        assert_eq!(SessionType::Note.as_str(), "note");
        assert_eq!(SessionType::Commit.as_str(), "commit");
        assert_eq!(SessionType::Review.as_str(), "review");
        // clap's lowercase value names must equal the wire values.
        for (value, expected) in [("note", SessionType::Note), ("commit", SessionType::Commit)] {
            let cli = Cli::try_parse_from([
                "stagedctl",
                "session",
                "start",
                "p",
                "--repo",
                "o/r",
                "--type",
                value,
                "--prompt",
                "x",
            ])
            .unwrap();
            match cli.command {
                Noun::Session(SessionVerb::Start { r#type, .. }) => {
                    assert_eq!(r#type, Some(expected))
                }
                other => panic!("unexpected parse: {other:?}"),
            }
        }
    }
}
