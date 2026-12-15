//! Scope enforcement for control-server callers, consulted by `dispatch`
//! ahead of its arm table.
//!
//! A `DispatchCaller::Control(grant)` carries the projects its credential
//! reaches (one, or all of them) and whether it may write. Every allowlisted control command
//! has a row in [`CONTROL_SCOPE`] saying how to find the project a call
//! addresses — a `projectId` argument, a branch id, a session id, the
//! `create_image` pair, or a note and the project it is sent to — and
//! whether the command changes the app. The check runs before any arm, so a
//! confined credential cannot read or touch the rows of a project outside
//! its reach however it spells the request, and a read-only credential
//! never reaches a writing arm. The two commands that take no identifier
//! (`list_projects`, `get_active_sessions`) are filtered inside their arms
//! instead, through [`reach`]. `create_project` addresses no project either,
//! since the project does not exist yet. It has its own rule, below.
//!
//! # Who is confined
//!
//! A session's credential is not: it is minted for every project, read-write
//! (`ControlGrant::for_session`), the same scope as a connected app the user
//! approved for every project. So a session passes every reach test here, for
//! any project's ids, and its listings are not filtered. The one confined
//! credential is a connected app approved for a single project (`stagedctl
//! connect --project`). A session is told apart from an unconfined app in
//! one row only, `open_project` (see "Table shape").
//!
//! # Reach
//!
//! A confined credential reaches the one project the user approved it for,
//! and no other. The test is [`require_in_scope`], which compares two ids
//! and reads nothing. The result filters take the same project from
//! [`reach`].
//!
//! Who created a project does not enter into it. `projects.created_by`
//! records the control actor behind a project, as the string
//! [`Actor::started_by`](crate::control_server::Actor::started_by) gives, for
//! attribution. No reach test reads it. Only an unconfined credential can
//! create a project, so no project names a confined one as its creator.
//!
//! # Creating a project
//!
//! `create_project` ([`ScopeKey::NewProject`]) names no project to compare,
//! so the decision is the access level and whether the credential is
//! confined. A session may create one, and so may a connected app approved
//! for every project: both hold an unconfined credential. A confined one may
//! not, whoever holds it. The one minted is a connected app approved for one
//! project, and the user's consent named that project. The arm stamps the
//! new project with the caller's actor string (`project_commands::control`).
//! `add_project_repo` is an ordinary `projectId` command, so a session may
//! add repos to any project. `add_project_branch` is one too. It also names
//! a repo row (`projectRepoId`), which this check does not read: the shared
//! body refuses a row that is not the project's
//! (`project_commands::add_branch`), so a confined credential cannot put a
//! branch on another project's repo by sending its own `projectId`.
//!
//! # Tags
//!
//! The tag catalog (groups and tags) is shared by every project, so it has
//! its own rules. Any grant may read it (`get_tag_state`; the arm confines
//! the `assignments` to the projects within [`reach`], so a confined grant
//! learns no other project's tags), and any writing grant may set the
//! assignments of a project it reaches (`set_project_group_tag`,
//! `set_project_tag_assigned`, by `projectId`). Editing the catalog itself
//! (`update_tag`, `move_tag` and the group commands) takes an unconfined
//! writing grant, which a session's is, since a rename from a grant approved
//! for one project would show on every project. `create_tag` is the one
//! exception: a confined grant may create a tag if the call assigns it to
//! its own project in the same request (`assignProjectId`), which is what
//! the tag picker's "Create tag" row does. The two deletes are not
//! allowlisted at all.
//!
//! # Moving and copying notes
//!
//! The four note transfers (`move_note_to_project`, `copy_note_to_project`
//! and their project-note twins) address two projects: the one the note is
//! in, found through the note, and the `targetProjectId` it is sent to. Both
//! must be within reach. A credential that reached only the source could
//! push a note, its session and its repo into a project it was never given;
//! one that reached only the destination could pull a note out of a project
//! it cannot read. A copy into the note's own project names one project
//! twice and needs no more than that one. A confined credential reaches one
//! project, so that copy is the only transfer it can make. A move there
//! passes this check too, and the transfer refuses it as already in place.
//!
//! One thing a transfer carries can come from outside those two: media. A
//! note's body embeds stored images and videos by id
//! (`staged-media://<id>`), and the transfer puts each one in the
//! destination whichever project its row is in. A confined caller that knew
//! an id could otherwise have a note of its own embed it, and copy the file
//! into its own project. So the media a note embeds must be within
//! reach as well, as the `imageIds` of a start command must
//! ([`require_note_media_in_scope`]). A moved project note's child notes are
//! held to the same, since their bodies travel with it. A reference with no
//! row carries nothing and is let through, as the transfer leaves it.
//!
//! The check goes by the row and does not look for the file. A row whose
//! file is gone carries nothing either: the transfer leaves that reference
//! as it is, and the row in the project it is in. So a note the user moved
//! after such a file was lost still embeds a row of the project it left. If
//! that project is out of reach, a transfer of the note is refused for
//! media that would not have travelled. It takes a lost file to get there,
//! and the check keeps to the row.
//!
//! The bodies are read when the request arrives. A transfer that has to add
//! a repo reads them again once the repo is in, so a body saved during that
//! add is carried unchecked. Closing that takes a check inside the
//! transfer, which this module does not reach into.
//!
//! Nothing else a transfer touches lies outside those two. A moved project
//! note takes its child notes along, and the transfer refuses a child whose
//! branch is in another project. The repo it adds to the destination is one
//! the source already tracks, which `add_project_repo` would let the same
//! credential attach.
//!
//! # Table shape
//!
//! `open_project` is the one command decided by who holds the grant as well
//! as by its scope. It raises a window and switches the project it shows,
//! which is the user's to ask for: a connected app's grant covering the
//! project may, a session's credential may not, though it reaches every
//! project. The refusal is about who moves the user's window, not about
//! reach.
//!
//! This is a table iterated with `find`, not a `match`, on purpose: the
//! dispatch parity tests locate `dispatch`'s arm table by its `match` over
//! `command` and each arm by its `"<name>" =>` spelling, so neither may
//! appear here (pinned in the tests below).

use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::{arg, control_create_image_args, opt_arg, DispatchCaller};
use crate::control_server::{Access, Actor, ControlGrant};
use crate::note_media::refs;
use crate::store::Store;

/// Prefix on a `dispatch` error that denotes a scope refusal, so the control
/// server can answer it as `403 scope_denied` rather than a plain command
/// error. Stripped from the message the CLI shows.
pub(crate) const SCOPE_DENIED_PREFIX: &str = "scope_denied: ";

/// How a command names the project it addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeKey {
    /// No identifier: the arm filters its results by [`reach`].
    ResultFilter,
    /// A `projectId` argument.
    ProjectArg,
    /// `create_project`: no project exists to compare. An unconfined grant
    /// may: any session's, and a connected app's approved for every project.
    /// A confined grant may not, which is a connected app approved for one
    /// project.
    NewProject,
    /// A `branchId` argument; the branch's project.
    BranchArg,
    /// A `sessionId` argument; the session's project, through its project
    /// note or branch, or its parent session's for a diagram child.
    SessionArg,
    /// `create_image`'s `branchId` + `projectId`, which must agree.
    CreateImage,
    /// A read of the shared tag catalog: no identifier, any grant. The arm
    /// confines the per-project assignments by [`reach`].
    Catalog,
    /// `create_tag`: unconfined grants may create anything; a confined grant
    /// must assign the new tag to its own project (`assignProjectId`).
    CreateTag,
    /// An edit to the shared tag catalog: only an unconfined grant.
    Unconfined,
    /// `open_project`'s `projectId`, from a connected app only: a session's
    /// credential is refused though it reaches the project, so an agent
    /// cannot pull the user's window to a project.
    OpenProject,
    /// A branch note's `noteId` and the `targetProjectId` it moves or copies
    /// to: the note's project, through its branch, and the destination. Both
    /// must be within reach.
    NoteTransfer,
    /// [`ScopeKey::NoteTransfer`] for a project note: `projectNoteId`, whose
    /// row names its project, and `targetProjectId`. A move takes the note's
    /// child notes along (`with_children`), so the media their bodies embed
    /// is checked with the note's own.
    ProjectNoteTransfer { with_children: bool },
}

/// One row per allowlisted control command: how to resolve its project,
/// and the access it needs.
pub(crate) const CONTROL_SCOPE: &[(&str, ScopeKey, Access)] = &[
    ("list_projects", ScopeKey::ResultFilter, Access::ReadOnly),
    ("create_project", ScopeKey::NewProject, Access::ReadWrite),
    ("list_project_repos", ScopeKey::ProjectArg, Access::ReadOnly),
    ("add_project_repo", ScopeKey::ProjectArg, Access::ReadWrite),
    (
        "add_project_branch",
        ScopeKey::ProjectArg,
        Access::ReadWrite,
    ),
    (
        "list_branches_for_project",
        ScopeKey::ProjectArg,
        Access::ReadOnly,
    ),
    ("get_branch_timeline", ScopeKey::BranchArg, Access::ReadOnly),
    (
        "get_project_timeline",
        ScopeKey::ProjectArg,
        Access::ReadOnly,
    ),
    ("list_project_notes", ScopeKey::ProjectArg, Access::ReadOnly),
    // A write: the window marks the project read and persists it as the
    // last one shown.
    ("open_project", ScopeKey::OpenProject, Access::ReadWrite),
    (
        "start_branch_session",
        ScopeKey::BranchArg,
        Access::ReadWrite,
    ),
    (
        "start_project_session",
        ScopeKey::ProjectArg,
        Access::ReadWrite,
    ),
    ("get_session", ScopeKey::SessionArg, Access::ReadOnly),
    (
        "get_active_sessions",
        ScopeKey::ResultFilter,
        Access::ReadOnly,
    ),
    ("cancel_session", ScopeKey::SessionArg, Access::ReadWrite),
    ("create_image", ScopeKey::CreateImage, Access::ReadWrite),
    ("get_tag_state", ScopeKey::Catalog, Access::ReadOnly),
    (
        "set_project_group_tag",
        ScopeKey::ProjectArg,
        Access::ReadWrite,
    ),
    (
        "set_project_tag_assigned",
        ScopeKey::ProjectArg,
        Access::ReadWrite,
    ),
    ("create_tag", ScopeKey::CreateTag, Access::ReadWrite),
    ("update_tag", ScopeKey::Unconfined, Access::ReadWrite),
    ("move_tag", ScopeKey::Unconfined, Access::ReadWrite),
    ("create_tag_group", ScopeKey::Unconfined, Access::ReadWrite),
    ("rename_tag_group", ScopeKey::Unconfined, Access::ReadWrite),
    (
        "set_icon_tag_group",
        ScopeKey::Unconfined,
        Access::ReadWrite,
    ),
    (
        "set_tag_group_sidebar",
        ScopeKey::Unconfined,
        Access::ReadWrite,
    ),
    (
        "reorder_tag_groups",
        ScopeKey::Unconfined,
        Access::ReadWrite,
    ),
    (
        "move_note_to_project",
        ScopeKey::NoteTransfer,
        Access::ReadWrite,
    ),
    (
        "copy_note_to_project",
        ScopeKey::NoteTransfer,
        Access::ReadWrite,
    ),
    (
        "move_project_note_to_project",
        ScopeKey::ProjectNoteTransfer {
            with_children: true,
        },
        Access::ReadWrite,
    ),
    (
        "copy_project_note_to_project",
        ScopeKey::ProjectNoteTransfer {
            with_children: false,
        },
        Access::ReadWrite,
    ),
];

/// The projects a caller's results are confined to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Every project: a web caller, or an all-projects grant (a session's,
    /// or a connected app's approved for every project).
    All,
    /// A confined credential: the one project it was approved for.
    Project(String),
}

impl Reach {
    /// Whether a row of this project may be shown to the caller.
    pub(super) fn contains(&self, project_id: &str) -> bool {
        match self {
            Self::All => true,
            Self::Project(own) => own == project_id,
        }
    }

    /// [`Reach::contains`] for a row that may belong to no project. An
    /// unconfined caller sees such a row and a confined one does not.
    pub(super) fn contains_optional(&self, project_id: Option<&str>) -> bool {
        match self {
            Self::All => true,
            Self::Project(own) => project_id == Some(own.as_str()),
        }
    }
}

/// What a caller's results must be confined to: everything for an
/// unconfined caller (a web caller, or an all-projects grant), else the
/// grant's own project. For the arms that take no identifier, which filter
/// their rows by it.
pub(super) fn reach(caller: &DispatchCaller) -> Reach {
    match caller {
        DispatchCaller::Control(grant) => match grant.project_scope() {
            Some(own) => Reach::Project(own.to_string()),
            None => Reach::All,
        },
        DispatchCaller::Web => Reach::All,
    }
}

/// Refuse `cmd` for `grant` unless it stays within the grant's scope and
/// access.
///
/// The scope decision reads the store, so `dispatch` runs it on the
/// blocking pool, ahead of the arm. The reads are single-row lookups, with
/// one exception: a project-note move lists the note's child notes, whose
/// bodies travel with it.
pub(crate) fn check_with_store(
    cmd: &str,
    args: &Value,
    grant: &ControlGrant,
    store: &Store,
) -> Result<(), String> {
    let Some((_, key, required)) = CONTROL_SCOPE.iter().find(|(name, ..)| *name == cmd) else {
        // Unreachable through the control server (it rejects anything off
        // its allowlist first); fail closed for any other caller.
        return Err(denied(format!("{cmd} has no control scope rule")));
    };
    if *required == Access::ReadWrite && grant.access == Access::ReadOnly {
        return Err(denied(format!(
            "{cmd} changes the app and this credential is read-only"
        )));
    }
    let scope = grant.project_scope();
    match key {
        ScopeKey::ResultFilter => Ok(()),
        ScopeKey::ProjectArg => {
            let project_id: String = arg(args, "projectId")?;
            require_in_scope(grant, &project_id, &elsewhere("project"))?;
            require_images_in_scope(store, args, grant)
        }
        // Decided by the scope alone, whoever holds it, so that no project
        // can name a confined credential as its creator. The actor only
        // picks the wording: a connected app is told how to get a credential
        // that may create.
        ScopeKey::NewProject => match scope {
            Some(allowed) => Err(denied(match &grant.actor {
                Actor::App { .. } => format!(
                    "{cmd} needs a connected app approved for every project; this one was \
                     approved for project {allowed} only. Reconnect without --project to \
                     create projects"
                ),
                Actor::Session { .. } => format!(
                    "{cmd} needs a credential for every project; {}",
                    covers(allowed)
                ),
            })),
            None => Ok(()),
        },
        ScopeKey::BranchArg => {
            let branch_id: String = arg(args, "branchId")?;
            if scope.is_some() {
                let project_id = branch_project(store, &branch_id)?;
                require_in_scope(grant, &project_id, &elsewhere("branch"))?;
            }
            require_images_in_scope(store, args, grant)
        }
        ScopeKey::SessionArg => {
            let session_id: String = arg(args, "sessionId")?;
            if scope.is_some() {
                let project_id = session_project(store, &session_id)?;
                require_in_scope(grant, &project_id, &elsewhere("session"))?;
            }
            Ok(())
        }
        ScopeKey::CreateImage => {
            let (branch_id, project_id, _) = control_create_image_args(args)?;
            // Nothing downstream checks the pair agrees (the images table
            // has independent foreign keys), so every control caller gets
            // this check, scoped or not.
            let branch_project_id = branch_project(store, &branch_id)?;
            if branch_project_id != project_id {
                return Err(denied(format!(
                    "branchId {branch_id} belongs to project {branch_project_id}, not projectId \
                     {project_id}"
                )));
            }
            require_in_scope(grant, &project_id, &elsewhere("project"))
        }
        ScopeKey::Catalog => Ok(()),
        ScopeKey::CreateTag => {
            let Some(allowed) = scope else {
                return Ok(());
            };
            // A grouped tag becomes an option in a shared group, which every
            // project's pill for that group then offers: a catalog edit, not
            // what the picker's "Create tag" row does (ungrouped, assigned).
            let group_id: Option<String> = opt_arg(args, "groupId")?;
            if group_id.is_some() {
                return Err(denied(format!(
                    "{cmd} with a groupId adds an option to a shared tag group; {}, and it may \
                     only create an ungrouped tag it assigns to that project",
                    covers(allowed)
                )));
            }
            let assign_project_id: Option<String> = opt_arg(args, "assignProjectId")?;
            match assign_project_id {
                Some(project_id) => require_in_scope(grant, &project_id, &elsewhere("project")),
                None => Err(denied(format!(
                    "{cmd} edits the shared tag catalog; {}, and it may only create a tag it \
                     assigns to that project (assignProjectId)",
                    covers(allowed)
                ))),
            }
        }
        ScopeKey::Unconfined => match scope {
            Some(allowed) => Err(denied(format!(
                "{cmd} edits the shared tag catalog, which needs a credential for every \
                 project; {}",
                covers(allowed)
            ))),
            None => Ok(()),
        },
        ScopeKey::OpenProject => {
            if let Actor::Session { session_id, .. } = &grant.actor {
                return Err(denied(format!(
                    "{cmd} raises a Staged window and switches the project it shows, which a \
                     spawned session may not do: this credential belongs to Staged session \
                     {session_id}; `stagedctl project open` is for clients the user runs \
                     outside a session"
                )));
            }
            let project_id: String = arg(args, "projectId")?;
            require_in_scope(grant, &project_id, &elsewhere("project"))
        }
        ScopeKey::NoteTransfer => {
            let note_id: String = arg(args, "noteId")?;
            let target_project_id: String = arg(args, "targetProjectId")?;
            if scope.is_some() {
                let note = store
                    .get_note(&note_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| denied(format!("note {note_id} not found")))?;
                let project_id = branch_project(store, &note.branch_id)?;
                require_in_scope(grant, &project_id, &elsewhere("note"))?;
                require_in_scope(grant, &target_project_id, DESTINATION_OUT_OF_REACH)?;
                require_note_media_in_scope(store, grant, "the note", &note.content)?;
            }
            Ok(())
        }
        ScopeKey::ProjectNoteTransfer { with_children } => {
            let note_id: String = arg(args, "projectNoteId")?;
            let target_project_id: String = arg(args, "targetProjectId")?;
            if scope.is_some() {
                let note = store
                    .get_project_note(&note_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| denied(format!("project note {note_id} not found")))?;
                let project_id = &note.project_id;
                require_in_scope(grant, project_id, &elsewhere("project note"))?;
                require_in_scope(grant, &target_project_id, DESTINATION_OUT_OF_REACH)?;
                require_note_media_in_scope(store, grant, "the project note", &note.content)?;
                if *with_children {
                    for child in store
                        .list_child_notes(&note.id)
                        .map_err(|e| e.to_string())?
                    {
                        require_note_media_in_scope(
                            store,
                            grant,
                            &format!("its child note #note:{}", child.id),
                            &child.content,
                        )?;
                    }
                }
            }
            Ok(())
        }
    }
}

fn denied(message: String) -> String {
    format!("{SCOPE_DENIED_PREFIX}{message}")
}

/// What a confined credential reaches, as every refusal says it: the one
/// project it was approved for (see the module docs).
fn covers(allowed: &str) -> String {
    format!("this credential covers project {allowed} only")
}

/// The refusal for a row the caller named that is in a project outside its
/// reach: "the branch belongs to another project".
fn elsewhere(what: &str) -> String {
    format!("the {what} belongs to another project")
}

/// The refusal for the project a note transfer is sent to, which the caller
/// named itself. A destination that does not exist is refused in the same
/// words, so a confined caller learns nothing about projects it cannot
/// reach.
const DESTINATION_OUT_OF_REACH: &str =
    "the destination is a project outside this credential's reach";

/// The reach test, for every check that needs one: `Ok` when the grant is
/// unconfined or `project_id` is its own project (see the module docs).
/// Anything else is refused with `refusal`, followed by what the credential
/// does cover.
///
/// Nothing is read: the ids are compared as given. A project that does not
/// exist is refused like any other the grant does not cover.
fn require_in_scope(grant: &ControlGrant, project_id: &str, refusal: &str) -> Result<(), String> {
    let Some(allowed) = grant.project_scope() else {
        return Ok(());
    };
    if allowed == project_id {
        return Ok(());
    }
    Err(denied(format!("{refusal}; {}", covers(allowed))))
}

/// The project of each `imageIds` entry, for the two start commands: an
/// image from a project outside the grant's reach cannot be attached to a
/// prompt.
fn require_images_in_scope(
    store: &Store,
    args: &Value,
    grant: &ControlGrant,
) -> Result<(), String> {
    if grant.project_scope().is_none() {
        return Ok(());
    }
    let image_ids: Option<Vec<String>> = opt_arg(args, "imageIds")?;
    for image_id in image_ids.unwrap_or_default() {
        let image = store
            .get_image(&image_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| denied(format!("image {image_id} not found")))?;
        require_in_scope(
            grant,
            &image.project_id,
            &format!("image {image_id} belongs to another project"),
        )?;
    }
    Ok(())
}

/// The project of each stored image or video `content` embeds, for the note
/// transfers: the transfer puts every one of them in the destination, so
/// media from a project outside the grant's reach cannot ride along in a
/// note's body. `content` is the body of `whose` ("the note"). Media of the
/// note's own project passes with the rest: the caller has been found to
/// reach that project, and a confined grant reaches no other.
///
/// A reference with no row is passed over. The transfer leaves it as it is
/// and carries nothing for it. A row whose file is gone is not passed over,
/// though the transfer carries nothing for that either (see the module
/// docs).
fn require_note_media_in_scope(
    store: &Store,
    grant: &ControlGrant,
    whose: &str,
    content: &str,
) -> Result<(), String> {
    if grant.project_scope().is_none() {
        return Ok(());
    }
    // Sorted, so the refusal names the same id every time.
    let mut media_ids: Vec<String> = refs::media_ids(content).into_iter().collect();
    media_ids.sort();
    for media_id in media_ids {
        let Some(image) = store.get_image(&media_id).map_err(|e| e.to_string())? else {
            continue;
        };
        require_in_scope(
            grant,
            &image.project_id,
            &format!("{whose} embeds media {media_id}, which belongs to another project"),
        )?;
    }
    Ok(())
}

fn branch_project(store: &Store, branch_id: &str) -> Result<String, String> {
    store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .map(|branch| branch.project_id)
        .ok_or_else(|| denied(format!("branch {branch_id} not found")))
}

/// A session's project: its project note's or its branch's, else — for a
/// diagram child, which has neither — its parent session's, one level up.
fn session_project(store: &Store, session_id: &str) -> Result<String, String> {
    if let Some(project_id) = store
        .get_project_id_for_session(session_id)
        .map_err(|e| e.to_string())?
    {
        return Ok(project_id);
    }
    let parent = store
        .get_session(session_id)
        .map_err(|e| e.to_string())?
        .and_then(|session| session.parent_session_id);
    if let Some(parent_id) = parent {
        if let Some(project_id) = store
            .get_project_id_for_session(&parent_id)
            .map_err(|e| e.to_string())?
        {
            return Ok(project_id);
        }
    }
    Err(denied(format!(
        "session {session_id} not found or belongs to no project"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_server::Scope;
    use crate::store::{Branch, Image, Note, Project, ProjectNote, Session};
    use serde_json::json;
    use std::collections::HashSet;

    /// Two projects, a branch, a branch session, a diagram child of that
    /// session and an image in each.
    struct Fixture {
        store: Store,
        project_a: String,
        project_b: String,
        branch_a: String,
        branch_b: String,
        session_a: String,
        session_b: String,
        child_of_a: String,
        orphan: String,
        image_a: String,
        image_b: String,
    }

    fn fixture() -> Fixture {
        let store = Store::in_memory().unwrap();
        let project_a = Project::named("alpha");
        let project_b = Project::named("beta");
        store.create_project(&project_a).unwrap();
        store.create_project(&project_b).unwrap();
        let branch_a = Branch::new(&project_a.id, "feat/a", "main");
        let branch_b = Branch::new(&project_b.id, "feat/b", "main");
        store.create_branch(&branch_a).unwrap();
        store.create_branch(&branch_b).unwrap();
        let dir = std::env::temp_dir();
        let session_a = Session::new_running("a", &dir).with_branch(&branch_a.id);
        let session_b = Session::new_running("b", &dir).with_branch(&branch_b.id);
        let child_of_a = Session::new_running("diagram", &dir).with_parent_session(&session_a.id);
        let orphan = Session::new_running("orphan", &dir);
        for session in [&session_a, &session_b, &child_of_a, &orphan] {
            store.create_session(session).unwrap();
        }
        let image_a = Image::new(
            Some(&branch_a.id),
            &project_a.id,
            "a.png",
            "image/png",
            1,
            false,
        );
        let image_b = Image::new(
            Some(&branch_b.id),
            &project_b.id,
            "b.png",
            "image/png",
            1,
            false,
        );
        store.create_image(&image_a).unwrap();
        store.create_image(&image_b).unwrap();
        Fixture {
            store,
            project_a: project_a.id,
            project_b: project_b.id,
            branch_a: branch_a.id,
            branch_b: branch_b.id,
            session_a: session_a.id,
            session_b: session_b.id,
            child_of_a: child_of_a.id,
            orphan: orphan.id,
            image_a: image_a.id,
            image_b: image_b.id,
        }
    }

    /// A connected app's grant of any scope and access, under grant id
    /// `caller`.
    ///
    /// The tests of confinement below use it with a `Scope::Project`, which
    /// is the confined credential production mints: a connected app the user
    /// approved for one project (`stagedctl connect --project`). A session
    /// start mints `Scope::AllProjects` ([`session_credential`]), and no
    /// session holds a confined grant.
    fn grant(scope: Scope, access: Access) -> ControlGrant {
        ControlGrant {
            actor: Actor::App {
                grant_id: "caller".to_string(),
                client: "test".to_string(),
            },
            scope,
            branch_id: None,
            access,
        }
    }

    /// A read-write grant confined to `project_id` (see [`grant`]).
    fn scoped(project_id: &str) -> ControlGrant {
        grant(Scope::Project(project_id.to_string()), Access::ReadWrite)
    }

    /// A session's grant as a session start mints it: every project,
    /// read-write.
    fn session_credential(session_id: &str) -> ControlGrant {
        ControlGrant::for_session(session_id.to_string(), 1, None)
    }

    fn assert_denied(result: Result<(), String>, needle: &str) {
        let err = result.expect_err("should be denied");
        assert!(
            err.starts_with(SCOPE_DENIED_PREFIX),
            "a scope refusal must carry the prefix: {err}"
        );
        assert!(err.contains(needle), "expected {needle:?} in: {err}");
    }

    // -------------------------------------------------------------------
    // Table shape
    // -------------------------------------------------------------------

    #[test]
    fn scope_table_uses_no_match_arm_spellings() {
        // `dispatch`'s parity tests find its arm table by the first match
        // over `command` in a source and an arm by the `"<name>" =>`
        // spelling; this module must never satisfy either search.
        let source = include_str!("control_scope.rs");
        let marker = format!("match {} {{", "command");
        assert!(
            !source.contains(&marker),
            "control_scope.rs must not match over `command`"
        );
        for (name, ..) in CONTROL_SCOPE {
            let arm = format!("\"{name}\" =>");
            assert!(
                !source.contains(&arm),
                "control_scope.rs must not spell an arm for {name}"
            );
        }
    }

    #[test]
    fn dispatch_consults_the_scope_check_before_its_arm_table() {
        let source = include_str!("../web_server.rs");
        let check_at = source
            .find("control_scope::check_with_store(&command, &args, &grant, &store)")
            .expect("dispatch should call control_scope::check_with_store");
        let arms_at = source
            .find(&format!("match {} {{", "command"))
            .expect("dispatch should have an arm table");
        assert!(
            check_at < arms_at,
            "the scope check must run before any arm can"
        );
    }

    // -------------------------------------------------------------------
    // Resolvers
    // -------------------------------------------------------------------

    #[test]
    fn project_argument_commands_compare_the_project_id() {
        let f = fixture();
        let g = scoped(&f.project_a);
        for cmd in [
            "list_project_repos",
            "list_branches_for_project",
            "get_project_timeline",
            "list_project_notes",
            "start_project_session",
        ] {
            check_with_store(cmd, &json!({ "projectId": f.project_a }), &g, &f.store)
                .unwrap_or_else(|e| panic!("{cmd} on own project: {e}"));
            assert_denied(
                check_with_store(cmd, &json!({ "projectId": f.project_b }), &g, &f.store),
                "another project",
            );
        }
        let err = check_with_store("list_project_repos", &json!({}), &g, &f.store).unwrap_err();
        assert!(
            err.contains("missing argument: projectId") && !err.starts_with(SCOPE_DENIED_PREFIX),
            "a missing argument is a plain command error: {err}"
        );
    }

    #[test]
    fn branch_argument_commands_resolve_the_branch_project() {
        let f = fixture();
        let g = scoped(&f.project_a);
        for cmd in ["get_branch_timeline", "start_branch_session"] {
            check_with_store(cmd, &json!({ "branchId": f.branch_a }), &g, &f.store)
                .unwrap_or_else(|e| panic!("{cmd} on own branch: {e}"));
            assert_denied(
                check_with_store(cmd, &json!({ "branchId": f.branch_b }), &g, &f.store),
                "another project",
            );
            assert_denied(
                check_with_store(cmd, &json!({ "branchId": "nope" }), &g, &f.store),
                "not found",
            );
        }
    }

    #[test]
    fn session_argument_commands_resolve_through_branch_and_parent() {
        let f = fixture();
        let g = scoped(&f.project_a);
        for cmd in ["get_session", "cancel_session"] {
            check_with_store(cmd, &json!({ "sessionId": f.session_a }), &g, &f.store)
                .unwrap_or_else(|e| panic!("{cmd} on own session: {e}"));
            check_with_store(cmd, &json!({ "sessionId": f.child_of_a }), &g, &f.store)
                .unwrap_or_else(|e| panic!("{cmd} on a diagram child walks to the parent: {e}"));
            assert_denied(
                check_with_store(cmd, &json!({ "sessionId": f.session_b }), &g, &f.store),
                "another project",
            );
            assert_denied(
                check_with_store(cmd, &json!({ "sessionId": f.orphan }), &g, &f.store),
                "no project",
            );
            assert_denied(
                check_with_store(cmd, &json!({ "sessionId": "nope" }), &g, &f.store),
                "not found",
            );
        }
    }

    #[test]
    fn start_commands_check_every_attached_image() {
        let f = fixture();
        let g = scoped(&f.project_a);
        check_with_store(
            "start_branch_session",
            &json!({ "branchId": f.branch_a, "imageIds": [f.image_a] }),
            &g,
            &f.store,
        )
        .unwrap();
        assert_denied(
            check_with_store(
                "start_branch_session",
                &json!({ "branchId": f.branch_a, "imageIds": [f.image_a, f.image_b] }),
                &g,
                &f.store,
            ),
            "image",
        );
        assert_denied(
            check_with_store(
                "start_project_session",
                &json!({ "projectId": f.project_a, "imageIds": [f.image_b] }),
                &g,
                &f.store,
            ),
            "image",
        );
        assert_denied(
            check_with_store(
                "start_project_session",
                &json!({ "projectId": f.project_a, "imageIds": ["nope"] }),
                &g,
                &f.store,
            ),
            "not found",
        );
    }

    #[test]
    fn create_image_requires_branch_and_project_to_agree() {
        let f = fixture();
        let own = json!({
            "branchId": f.branch_a, "projectId": f.project_a, "filePath": "/tmp/x.png"
        });
        check_with_store("create_image", &own, &scoped(&f.project_a), &f.store).unwrap();
        let mismatch = json!({
            "branchId": f.branch_a, "projectId": f.project_b, "filePath": "/tmp/x.png"
        });
        // Even an unconfined caller cannot file a branch's image under
        // another project.
        assert_denied(
            check_with_store(
                "create_image",
                &mismatch,
                &ControlGrant::test_all_projects(),
                &f.store,
            ),
            "belongs to project",
        );
        let other = json!({
            "branchId": f.branch_b, "projectId": f.project_b, "filePath": "/tmp/x.png"
        });
        assert_denied(
            check_with_store("create_image", &other, &scoped(&f.project_a), &f.store),
            "another project",
        );
        // The arg-shape rules still apply ahead of the scope ones.
        let relative = json!({
            "branchId": f.branch_a, "projectId": f.project_a, "filePath": "x.png"
        });
        let err = check_with_store("create_image", &relative, &scoped(&f.project_a), &f.store)
            .unwrap_err();
        assert!(err.contains("absolute filePath"), "got: {err}");
    }

    #[test]
    fn result_filtered_commands_pass_the_check_and_expose_the_filter() {
        let f = fixture();
        let g = scoped(&f.project_a);
        for cmd in ["list_projects", "get_active_sessions"] {
            check_with_store(cmd, &json!({}), &g, &f.store).unwrap();
        }
        assert_eq!(
            reach(&DispatchCaller::Control(g.clone())),
            Reach::Project(f.project_a.clone())
        );
        assert_eq!(
            reach(&DispatchCaller::Control(ControlGrant::test_all_projects())),
            Reach::All
        );
        assert_eq!(reach(&DispatchCaller::Web), Reach::All);
    }

    // -------------------------------------------------------------------
    // One project, whoever created the others
    // -------------------------------------------------------------------

    /// A project with a branch, a running branch session, a diagram child of
    /// that session and an image: everything a command can address it by.
    struct Rows {
        project: String,
        branch: String,
        session: String,
        child: String,
        image: String,
    }

    /// The fixture's project B, which the user made: no creator. It has no
    /// diagram child, so its session stands in for one.
    fn own_rows_of_b(f: &Fixture) -> Rows {
        Rows {
            project: f.project_b.clone(),
            branch: f.branch_b.clone(),
            session: f.session_b.clone(),
            child: f.session_b.clone(),
            image: f.image_b.clone(),
        }
    }

    /// The fixture's project A, which the confined grants below are
    /// approved for.
    fn own_rows(f: &Fixture) -> Rows {
        Rows {
            project: f.project_a.clone(),
            branch: f.branch_a.clone(),
            session: f.session_a.clone(),
            child: f.child_of_a.clone(),
            image: f.image_a.clone(),
        }
    }

    /// A project recorded as created by `creator`, as `create_project`
    /// stamps one made through the control server.
    fn create_project_by(f: &Fixture, name: &str, creator: &str) -> Rows {
        let project = Project::named(name).with_created_by(creator);
        f.store.create_project(&project).unwrap();
        let branch = Branch::new(&project.id, &format!("feat/{name}"), "main");
        f.store.create_branch(&branch).unwrap();
        let dir = std::env::temp_dir();
        let session = Session::new_running(name, &dir).with_branch(&branch.id);
        let child = Session::new_running("diagram", &dir).with_parent_session(&session.id);
        f.store.create_session(&session).unwrap();
        f.store.create_session(&child).unwrap();
        let image = Image::new(
            Some(&branch.id),
            &project.id,
            "c.png",
            "image/png",
            1,
            false,
        );
        f.store.create_image(&image).unwrap();
        Rows {
            project: project.id,
            branch: branch.id,
            session: session.id,
            child: child.id,
            image: image.id,
        }
    }

    /// The creator string of the [`grant`] and [`scoped`] callers: what
    /// `Actor::started_by` gives for their actor. No confined grant can
    /// create a project, so production never writes a row that names one.
    /// The tests write it to show that the reach test would not read it.
    const CALLER: &str = "app:caller";

    /// A connected app approved for one project, as `stagedctl connect
    /// --project` leaves the user with.
    fn app_grant(grant_id: &str, project_id: &str) -> ControlGrant {
        ControlGrant {
            actor: Actor::App {
                grant_id: grant_id.to_string(),
                client: "test".to_string(),
            },
            scope: Scope::Project(project_id.to_string()),
            branch_id: None,
            access: Access::ReadWrite,
        }
    }

    /// One call per way a command can address the project of `created`: by
    /// project, by branch, by session (a diagram child included), by
    /// attached image and by the `create_image` pair.
    fn calls_addressing(created: &Rows, own_project: &str) -> Vec<(&'static str, Value)> {
        let mut calls = Vec::new();
        for cmd in [
            "list_project_repos",
            "list_branches_for_project",
            "get_project_timeline",
            "list_project_notes",
            "start_project_session",
        ] {
            calls.push((cmd, json!({ "projectId": created.project })));
        }
        calls.push((
            "add_project_repo",
            json!({ "projectId": created.project, "githubRepo": "acme/widgets" }),
        ));
        calls.push((
            "add_project_branch",
            json!({ "projectId": created.project, "projectRepoId": "r", "branchName": "b" }),
        ));
        for cmd in ["get_branch_timeline", "start_branch_session"] {
            calls.push((cmd, json!({ "branchId": created.branch })));
        }
        for cmd in ["get_session", "cancel_session"] {
            calls.push((cmd, json!({ "sessionId": created.session })));
            calls.push((cmd, json!({ "sessionId": created.child })));
        }
        // An image of that project, attached to a prompt in the caller's
        // own project.
        calls.push((
            "start_project_session",
            json!({ "projectId": own_project, "imageIds": [created.image] }),
        ));
        calls.push((
            "create_image",
            json!({
                "branchId": created.branch, "projectId": created.project, "filePath": "/tmp/x.png"
            }),
        ));
        calls.push((
            "set_project_group_tag",
            json!({ "projectId": created.project, "groupId": "g", "tagId": null }),
        ));
        calls.push((
            "set_project_tag_assigned",
            json!({ "projectId": created.project, "tagId": "t", "assigned": true }),
        ));
        calls
    }

    #[test]
    fn a_confined_grant_reaches_its_own_project_by_every_identifier() {
        let f = fixture();
        let own = own_rows(&f);
        for g in [scoped(&f.project_a), app_grant("g1", &f.project_a)] {
            for (cmd, args) in calls_addressing(&own, &f.project_a) {
                check_with_store(cmd, &args, &g, &f.store)
                    .unwrap_or_else(|e| panic!("{cmd} {args} on the own project: {e}"));
            }
            assert_eq!(
                reach(&DispatchCaller::Control(g.clone())),
                Reach::Project(f.project_a.clone())
            );
        }
    }

    /// A confined grant reaches no project but its own, by any identifier.
    /// Who created the other project makes no difference: the user in the
    /// app (no creator), a session, another connected app, or a row that
    /// names the calling grant itself.
    #[test]
    fn a_confined_grant_reaches_no_other_project_whoever_created_it() {
        let f = fixture();
        let others = [
            ("the user", own_rows_of_b(&f)),
            ("a session", create_project_by(&f, "gamma", "session:other")),
            ("another app", create_project_by(&f, "delta", "app:g2")),
            ("the caller", create_project_by(&f, "epsilon", CALLER)),
            ("the g1 grant", create_project_by(&f, "zeta", "app:g1")),
        ];
        for g in [scoped(&f.project_a), app_grant("g1", &f.project_a)] {
            for (creator, other) in &others {
                for (cmd, args) in calls_addressing(other, &f.project_a) {
                    let err = check_with_store(cmd, &args, &g, &f.store).expect_err(&format!(
                        "{cmd} {args} on a project {creator} created should be refused"
                    ));
                    assert!(
                        err.starts_with(SCOPE_DENIED_PREFIX),
                        "{cmd} on a project {creator} created must be a scope refusal: {err}"
                    );
                }
                assert_denied(
                    check_with_store(
                        "create_tag",
                        &json!({ "name": "q4", "assignProjectId": other.project }),
                        &g,
                        &f.store,
                    ),
                    "another project",
                );
                // An image of the own project does not carry a start into
                // the other one, nor the other's image into the own.
                assert_denied(
                    check_with_store(
                        "start_branch_session",
                        &json!({ "branchId": other.branch, "imageIds": [f.image_a] }),
                        &g,
                        &f.store,
                    ),
                    "another project",
                );
                assert_denied(
                    check_with_store(
                        "start_branch_session",
                        &json!({ "branchId": f.branch_a, "imageIds": [f.image_a, other.image] }),
                        &g,
                        &f.store,
                    ),
                    "image",
                );
            }
            // The rows that name the grant as creator widen nothing.
            assert_eq!(
                reach(&DispatchCaller::Control(g.clone())),
                Reach::Project(f.project_a.clone()),
                "{:?}",
                g.actor
            );
        }
        // A project that does not exist is refused in the same words.
        assert_denied(
            check_with_store(
                "list_project_repos",
                &json!({ "projectId": "nope" }),
                &scoped(&f.project_a),
                &f.store,
            ),
            "another project",
        );
    }

    #[test]
    fn a_read_only_confined_grant_reads_its_own_project_and_writes_nothing() {
        let f = fixture();
        let g = grant(Scope::Project(f.project_a.clone()), Access::ReadOnly);
        for (cmd, args) in calls_addressing(&own_rows(&f), &f.project_a) {
            let writes = CONTROL_SCOPE
                .iter()
                .any(|(name, _, access)| *name == cmd && *access == Access::ReadWrite);
            let result = check_with_store(cmd, &args, &g, &f.store);
            if writes {
                assert_denied(result, "read-only");
            } else {
                result.unwrap_or_else(|e| panic!("{cmd} {args} is a read: {e}"));
            }
        }
        // Reading is still confined: another project is refused for reach,
        // and its writes for access, which is judged first.
        for (cmd, args) in calls_addressing(&own_rows_of_b(&f), &f.project_a) {
            let writes = CONTROL_SCOPE
                .iter()
                .any(|(name, _, access)| *name == cmd && *access == Access::ReadWrite);
            assert_denied(
                check_with_store(cmd, &args, &g, &f.store),
                if writes {
                    "read-only"
                } else {
                    "another project"
                },
            );
        }
    }

    /// What the three result-filtered arms return for `grant`, as the
    /// project ids of the rows each keeps: `list_projects`,
    /// `get_active_sessions` and the assignments of `get_tag_state`.
    fn filtered_results(f: &Fixture, grant: &ControlGrant) -> [HashSet<String>; 3] {
        let reach = reach(&DispatchCaller::Control(grant.clone()));
        let projects = super::super::confine_projects(f.store.list_projects().unwrap(), &reach);
        let sessions = super::super::confine_active_sessions(
            crate::session_commands::get_active_sessions_impl(
                &f.store,
                &crate::session_runner::SessionRegistry::new(),
            )
            .unwrap(),
            &reach,
        );
        let tag_state = super::super::confine_tag_state(f.store.get_tag_state().unwrap(), &reach);
        [
            projects.into_iter().map(|project| project.id).collect(),
            sessions
                .into_iter()
                .map(|session| session.project_id.unwrap_or_else(|| "none".to_string()))
                .collect(),
            tag_state
                .assignments
                .into_iter()
                .map(|assignment| assignment.project_id)
                .collect(),
        ]
    }

    #[test]
    fn result_filters_keep_a_confined_grants_own_project_and_no_other() {
        let f = fixture();
        // Projects control actors created, the calling grants among them.
        let by_caller = create_project_by(&f, "gamma", CALLER);
        let by_session = create_project_by(&f, "delta", "session:other");
        let by_app = create_project_by(&f, "epsilon", "app:g1");
        let every_project = [
            &f.project_a,
            &f.project_b,
            &by_caller.project,
            &by_session.project,
            &by_app.project,
        ];
        // One tag assignment per project, so each has a row in all three
        // results. Each already has a running branch session.
        for (index, project_id) in every_project.iter().enumerate() {
            f.store
                .create_tag(
                    &crate::store::NewTag {
                        name: format!("tag-{index}"),
                        color: None,
                        icon: None,
                    },
                    None,
                    Some(project_id.as_str()),
                )
                .unwrap();
        }
        let ids = |projects: &[&String]| -> HashSet<String> {
            projects.iter().map(|id| id.to_string()).collect()
        };

        // A confined grant sees its own project only, read-write or
        // read-only, and whichever rows name it as their creator.
        for confined in [
            scoped(&f.project_a),
            app_grant("g1", &f.project_a),
            grant(Scope::Project(f.project_a.clone()), Access::ReadOnly),
        ] {
            for results in filtered_results(&f, &confined) {
                assert_eq!(results, ids(&[&f.project_a]), "{:?}", confined.actor);
            }
        }
        for results in filtered_results(&f, &app_grant("g1", &f.project_b)) {
            assert_eq!(results, ids(&[&f.project_b]));
        }
        // An unconfined grant sees every project. Its session list also
        // carries the sessions that belong to no project. A session's grant
        // is one: it lists what a connected app approved for every project
        // does, whichever projects it created.
        let everything = ids(&every_project);
        let mut with_unowned = everything.clone();
        with_unowned.insert("none".to_string());
        for unconfined in [
            ControlGrant::test_all_projects(),
            session_credential("caller"),
            session_credential("other"),
        ] {
            let [projects, sessions, assignments] = filtered_results(&f, &unconfined);
            assert_eq!(projects, everything, "{:?}", unconfined.actor);
            assert_eq!(assignments, everything, "{:?}", unconfined.actor);
            assert_eq!(sessions, with_unowned, "{:?}", unconfined.actor);
        }
    }

    // -------------------------------------------------------------------
    // Tags
    // -------------------------------------------------------------------

    #[test]
    fn catalog_reads_pass_for_any_grant() {
        let f = fixture();
        for g in [
            scoped(&f.project_a),
            grant(Scope::Project(f.project_a.clone()), Access::ReadOnly),
            ControlGrant::test_all_projects(),
            grant(Scope::AllProjects, Access::ReadOnly),
        ] {
            check_with_store("get_tag_state", &json!({}), &g, &f.store).unwrap();
        }
    }

    #[test]
    fn tag_assignments_follow_the_project_argument() {
        let f = fixture();
        let g = scoped(&f.project_a);
        check_with_store(
            "set_project_group_tag",
            &json!({ "projectId": f.project_a, "groupId": "g", "tagId": null }),
            &g,
            &f.store,
        )
        .unwrap();
        check_with_store(
            "set_project_tag_assigned",
            &json!({ "projectId": f.project_a, "tagId": "t", "assigned": true }),
            &g,
            &f.store,
        )
        .unwrap();
        for cmd in ["set_project_group_tag", "set_project_tag_assigned"] {
            assert_denied(
                check_with_store(
                    cmd,
                    &json!({ "projectId": f.project_b, "groupId": "g", "tagId": "t", "assigned": true }),
                    &g,
                    &f.store,
                ),
                "another project",
            );
        }
    }

    #[test]
    fn create_tag_by_a_scoped_grant_must_assign_its_own_project() {
        let f = fixture();
        let g = scoped(&f.project_a);
        // The picker's create: a tag made and assigned to the own project.
        check_with_store(
            "create_tag",
            &json!({ "name": "q4", "assignProjectId": f.project_a }),
            &g,
            &f.store,
        )
        .unwrap();
        // An unassigned tag is a catalog edit, which a scoped grant can't make.
        assert_denied(
            check_with_store("create_tag", &json!({ "name": "q4" }), &g, &f.store),
            "assignProjectId",
        );
        assert_denied(
            check_with_store(
                "create_tag",
                &json!({ "name": "q4", "assignProjectId": null }),
                &g,
                &f.store,
            ),
            "assignProjectId",
        );
        // Nor assign one to another project.
        assert_denied(
            check_with_store(
                "create_tag",
                &json!({ "name": "q4", "assignProjectId": f.project_b }),
                &g,
                &f.store,
            ),
            "another project",
        );
        // Nor put the tag in a group, even assigned to its own project: that
        // adds an option every project's pill for the group then offers.
        assert_denied(
            check_with_store(
                "create_tag",
                &json!({ "name": "q4", "groupId": "g", "assignProjectId": f.project_a }),
                &g,
                &f.store,
            ),
            "groupId",
        );
        // An explicit null groupId is the ungrouped case.
        check_with_store(
            "create_tag",
            &json!({ "name": "q4", "groupId": null, "assignProjectId": f.project_a }),
            &g,
            &f.store,
        )
        .unwrap();
        // An unconfined grant may create a tag anywhere, assigned or not.
        let all = ControlGrant::test_all_projects();
        check_with_store("create_tag", &json!({ "name": "q4" }), &all, &f.store).unwrap();
        check_with_store(
            "create_tag",
            &json!({ "name": "q4", "groupId": "g", "assignProjectId": f.project_b }),
            &all,
            &f.store,
        )
        .unwrap();
    }

    /// Every catalog edit except `create_tag`, with arguments that would
    /// pass the arm.
    fn catalog_writes() -> Vec<(&'static str, serde_json::Value)> {
        vec![
            (
                "update_tag",
                json!({ "tagId": "t", "name": "Done", "color": "green", "icon": null }),
            ),
            (
                "move_tag",
                json!({ "tagId": "t", "groupId": "g", "index": 0 }),
            ),
            ("create_tag_group", json!({ "name": "Status", "tags": [] })),
            (
                "rename_tag_group",
                json!({ "groupId": "g", "name": "State" }),
            ),
            ("set_icon_tag_group", json!({ "groupId": "g" })),
            (
                "set_tag_group_sidebar",
                json!({ "groupId": "g", "shown": true }),
            ),
            ("reorder_tag_groups", json!({ "groupIds": ["g"] })),
        ]
    }

    #[test]
    fn catalog_writes_need_an_unconfined_grant() {
        let f = fixture();
        let confined = scoped(&f.project_a);
        let all = ControlGrant::test_all_projects();
        // A session's grant is unconfined, so the catalog is its to edit.
        let session = session_credential("caller");
        for (cmd, args) in catalog_writes() {
            assert_denied(
                check_with_store(cmd, &args, &confined, &f.store),
                "covers project",
            );
            check_with_store(cmd, &args, &all, &f.store).unwrap();
            check_with_store(cmd, &args, &session, &f.store)
                .unwrap_or_else(|e| panic!("{cmd} under a session's grant: {e}"));
        }
        let unconfined: Vec<&str> = CONTROL_SCOPE
            .iter()
            .filter(|(_, key, _)| *key == ScopeKey::Unconfined)
            .map(|(name, ..)| *name)
            .collect();
        let expected: Vec<&str> = catalog_writes().iter().map(|(cmd, _)| *cmd).collect();
        assert_eq!(
            unconfined, expected,
            "the unconfined set is exactly the catalog edits"
        );
    }

    // -------------------------------------------------------------------
    // open_project
    // -------------------------------------------------------------------

    /// A connected app's grant, as `stagedctl connect` leaves the user with.
    fn connected_app_grant(scope: Scope, access: Access) -> ControlGrant {
        ControlGrant {
            actor: Actor::App {
                grant_id: "g1".to_string(),
                client: "terminal".to_string(),
            },
            scope,
            branch_id: None,
            access,
        }
    }

    #[test]
    fn open_project_follows_a_connected_apps_project_scope() {
        let f = fixture();
        let confined = connected_app_grant(Scope::Project(f.project_a.clone()), Access::ReadWrite);
        check_with_store(
            "open_project",
            &json!({ "projectId": f.project_a }),
            &confined,
            &f.store,
        )
        .unwrap();
        assert_denied(
            check_with_store(
                "open_project",
                &json!({ "projectId": f.project_b }),
                &confined,
                &f.store,
            ),
            "another project",
        );
        let all = connected_app_grant(Scope::AllProjects, Access::ReadWrite);
        for project_id in [&f.project_a, &f.project_b] {
            check_with_store(
                "open_project",
                &json!({ "projectId": project_id }),
                &all,
                &f.store,
            )
            .unwrap();
        }
        let err = check_with_store("open_project", &json!({}), &all, &f.store).unwrap_err();
        assert!(
            err.contains("missing argument: projectId") && !err.starts_with(SCOPE_DENIED_PREFIX),
            "a missing argument is a plain command error: {err}"
        );
    }

    /// Navigation marks the project read and persists it as the last shown,
    /// so a read-only grant cannot open even a project it may read.
    #[test]
    fn open_project_is_refused_to_a_read_only_grant() {
        let f = fixture();
        for scope in [Scope::Project(f.project_a.clone()), Scope::AllProjects] {
            assert_denied(
                check_with_store(
                    "open_project",
                    &json!({ "projectId": f.project_a }),
                    &connected_app_grant(scope, Access::ReadOnly),
                    &f.store,
                ),
                "read-only",
            );
        }
    }

    /// An agent must not pull the user's window to a project, so a
    /// session's credential is refused for every project, and before the
    /// argument is looked at. Its reach is not the reason: it reaches them
    /// all.
    #[test]
    fn open_project_is_refused_to_a_session_credential() {
        let f = fixture();
        let session = session_credential("caller");
        assert_eq!(session.project_scope(), None);
        for args in [
            json!({ "projectId": f.project_a }),
            json!({ "projectId": f.project_b }),
            json!({}),
        ] {
            assert_denied(
                check_with_store("open_project", &args, &session, &f.store),
                "spawned session may not",
            );
        }
        // No other command is decided by the actor.
        let actor_keyed: Vec<&str> = CONTROL_SCOPE
            .iter()
            .filter(|(_, key, _)| *key == ScopeKey::OpenProject)
            .map(|(name, ..)| *name)
            .collect();
        assert_eq!(actor_keyed, ["open_project"]);
    }

    // -------------------------------------------------------------------
    // Creating a project and adding a repo
    // -------------------------------------------------------------------

    #[test]
    fn a_session_and_an_all_projects_grant_may_create_a_project() {
        let f = fixture();
        let args = json!({ "name": "gamma" });
        // A session may.
        check_with_store(
            "create_project",
            &args,
            &session_credential("caller"),
            &f.store,
        )
        .unwrap();
        check_with_store(
            "create_project",
            &args,
            &ControlGrant::test_all_projects(),
            &f.store,
        )
        .unwrap();
    }

    #[test]
    fn create_project_is_refused_to_read_only_and_to_single_project_app_grants() {
        let f = fixture();
        let args = json!({ "name": "gamma" });
        for read_only in [
            grant(Scope::Project(f.project_a.clone()), Access::ReadOnly),
            grant(Scope::AllProjects, Access::ReadOnly),
        ] {
            assert_denied(
                check_with_store("create_project", &args, &read_only, &f.store),
                "read-only",
            );
        }
        // The user approved this app for one project. The refusal says how
        // to get a credential that may create.
        let err = check_with_store(
            "create_project",
            &args,
            &app_grant("g1", &f.project_a),
            &f.store,
        );
        assert_denied(err.clone(), "approved for every project");
        assert_denied(err.clone(), &format!("project {} only", f.project_a));
        assert_denied(err, "Reconnect without --project");
        // A project that names the grant as its creator changes nothing.
        create_project_by(&f, "delta", "app:g1");
        assert_denied(
            check_with_store(
                "create_project",
                &args,
                &app_grant("g1", &f.project_a),
                &f.store,
            ),
            "approved for every project",
        );
    }

    /// The refusal goes by the scope and not by who holds it, which is what
    /// keeps a confined credential from being any project's creator. A
    /// session start mints every project ([`session_credential`]), so a
    /// session confined to one is built by hand here.
    #[test]
    fn create_project_is_refused_to_a_confined_grant_whoever_holds_it() {
        let f = fixture();
        let confined_session = ControlGrant {
            scope: Scope::Project(f.project_a.clone()),
            ..session_credential("caller")
        };
        assert!(matches!(confined_session.actor, Actor::Session { .. }));
        let result = check_with_store(
            "create_project",
            &json!({ "name": "gamma" }),
            &confined_session,
            &f.store,
        );
        assert_denied(result.clone(), "needs a credential for every project");
        assert_denied(
            result.clone(),
            &format!("covers project {} only", f.project_a),
        );
        // A session cannot connect, so it is not told to reconnect.
        let refusal = result.unwrap_err();
        assert!(!refusal.contains("Reconnect"), "{refusal}");
    }

    #[test]
    fn add_project_repo_reaches_a_confined_grants_own_project_only() {
        adding_reaches_a_confined_grants_own_project_only(
            "add_project_repo",
            &json!({ "githubRepo": "a/b" }),
        );
    }

    /// The check goes by `projectId` and does not read the repo row: the id
    /// here names no row at all. Holding the row to that project is the
    /// shared body's (`project_commands::add_branch`), tested there.
    #[test]
    fn add_project_branch_reaches_a_confined_grants_own_project_only() {
        adding_reaches_a_confined_grants_own_project_only(
            "add_project_branch",
            &json!({ "projectRepoId": "r", "branchName": "b" }),
        );
    }

    /// `cmd` adds to the project its `projectId` names: `what` is the rest
    /// of its arguments.
    fn adding_reaches_a_confined_grants_own_project_only(cmd: &str, what: &Value) {
        let f = fixture();
        let created = create_project_by(&f, "gamma", CALLER);
        let g = scoped(&f.project_a);
        let add_to = |project_id: &str| {
            let mut args = what.clone();
            args["projectId"] = json!(project_id);
            args
        };
        check_with_store(cmd, &add_to(&f.project_a), &g, &f.store).unwrap();
        for project_id in [f.project_b.as_str(), created.project.as_str(), "nope"] {
            assert_denied(
                check_with_store(cmd, &add_to(project_id), &g, &f.store),
                "another project",
            );
        }
        // An app approved for another project reaches neither.
        let other = app_grant("other", &f.project_b);
        for project_id in [&f.project_a, &created.project] {
            assert_denied(
                check_with_store(cmd, &add_to(project_id), &other, &f.store),
                "another project",
            );
        }
        // A read-only grant adds nothing, even where it may read.
        for project_id in [&f.project_a, &f.project_b] {
            assert_denied(
                check_with_store(
                    cmd,
                    &add_to(project_id),
                    &grant(Scope::Project(f.project_a.clone()), Access::ReadOnly),
                    &f.store,
                ),
                "read-only",
            );
        }
        check_with_store(
            cmd,
            &add_to(&f.project_b),
            &ControlGrant::test_all_projects(),
            &f.store,
        )
        .unwrap();
        // The project is the one thing the check needs of the arguments.
        let err = check_with_store(cmd, what, &g, &f.store).unwrap_err();
        assert!(err.contains("missing argument: projectId"), "{err}");
    }

    // -------------------------------------------------------------------
    // Starting a project session
    // -------------------------------------------------------------------

    /// A project session of `project_id`: a session row and the project note
    /// that names it, as `start_project_session_for_store` writes them.
    fn project_session_in(f: &Fixture, project_id: &str) -> String {
        let session = Session::new_running("coordinate", &std::env::temp_dir());
        f.store.create_session(&session).unwrap();
        f.store
            .create_project_note(&ProjectNote::new(project_id, "", "").with_session(&session.id))
            .unwrap();
        session.id
    }

    fn start_project_session_in(project_id: &str) -> Value {
        json!({ "projectId": project_id, "prompt": "go" })
    }

    /// A project session's credential starts a project session in any
    /// project, on any run of that session, exactly as a repo session's
    /// does. The table decides `start_project_session` by the grant's reach
    /// and the images alone, and does not ask what kind of session holds the
    /// grant. A connected app's grant is decided the same, within its reach.
    #[test]
    fn a_project_session_starts_one_in_any_project_as_a_repo_session_does() {
        let f = fixture();
        let coordinator = project_session_in(&f, &f.project_a);
        // A project that has a project session of its own is no different.
        project_session_in(&f, &f.project_b);

        for epoch in [1, 2] {
            let project_session = ControlGrant::for_session(coordinator.clone(), epoch, None);
            let repo_session =
                ControlGrant::for_session(f.session_a.clone(), epoch, Some(f.branch_a.clone()));
            for project in [&f.project_a, &f.project_b] {
                let args = start_project_session_in(project);
                assert_eq!(
                    check_with_store("start_project_session", &args, &project_session, &f.store),
                    Ok(()),
                    "a project session's grant, run {epoch}"
                );
                assert_eq!(
                    check_with_store("start_project_session", &args, &repo_session, &f.store),
                    Ok(()),
                    "a repo session's grant, run {epoch}"
                );
            }
        }
        let own = start_project_session_in(&f.project_a);
        for g in [
            &app_grant("g1", &f.project_a),
            &ControlGrant::test_all_projects(),
        ] {
            check_with_store("start_project_session", &own, g, &f.store)
                .unwrap_or_else(|e| panic!("{:?}: {e}", g.actor));
        }
        assert_denied(
            check_with_store(
                "start_project_session",
                &start_project_session_in(&f.project_b),
                &app_grant("g1", &f.project_a),
                &f.store,
            ),
            "another project",
        );
    }

    /// A session's start is held to the argument check like any `projectId`
    /// command: a missing argument is a plain command error, not a scope
    /// refusal. Images are not a scope matter for it, since it reaches every
    /// project's.
    #[test]
    fn a_project_sessions_start_keeps_the_argument_check() {
        let f = fixture();
        let coordinator = project_session_in(&f, &f.project_a);
        let g = session_credential(&coordinator);

        let err = check_with_store("start_project_session", &json!({}), &g, &f.store).unwrap_err();
        assert!(
            err.contains("missing argument: projectId") && !err.starts_with(SCOPE_DENIED_PREFIX),
            "{err}"
        );
        check_with_store(
            "start_project_session",
            &json!({ "projectId": f.project_a, "imageIds": [f.image_a, f.image_b] }),
            &g,
            &f.store,
        )
        .unwrap();
    }

    // -------------------------------------------------------------------
    // A session's credential reaches every project
    // -------------------------------------------------------------------

    /// The grant a session start mints is not confined to the session's
    /// project. Every command that addresses a project, by any identifier,
    /// passes for a project the session neither runs in nor created: here a
    /// project the user made (`project_b`) and one another session created.
    #[test]
    fn a_session_grant_reaches_a_project_other_than_its_own_by_every_identifier() {
        let f = fixture();
        // The session runs in project A, on branch A.
        let g = ControlGrant::for_session(f.session_a.clone(), 1, Some(f.branch_a.clone()));
        assert_eq!(g.project_scope(), None, "minted for every project");
        assert_eq!(g.access, Access::ReadWrite);
        assert_eq!(reach(&DispatchCaller::Control(g.clone())), Reach::All);

        let by_other = create_project_by(&f, "gamma", "session:other");
        for (cmd, args) in calls_addressing(&by_other, &f.project_a) {
            check_with_store(cmd, &args, &g, &f.store)
                .unwrap_or_else(|e| panic!("{cmd} {args} on another session's project: {e}"));
        }
        for (cmd, args) in [
            ("list_project_repos", json!({ "projectId": f.project_b })),
            (
                "list_branches_for_project",
                json!({ "projectId": f.project_b }),
            ),
            ("get_project_timeline", json!({ "projectId": f.project_b })),
            ("list_project_notes", json!({ "projectId": f.project_b })),
            (
                "add_project_repo",
                json!({ "projectId": f.project_b, "githubRepo": "a/b" }),
            ),
            (
                "add_project_branch",
                json!({ "projectId": f.project_b, "projectRepoId": "r", "branchName": "b" }),
            ),
            ("get_branch_timeline", json!({ "branchId": f.branch_b })),
            (
                "start_branch_session",
                json!({ "branchId": f.branch_b, "prompt": "go", "imageIds": [f.image_a, f.image_b] }),
            ),
            (
                "start_project_session",
                json!({ "projectId": f.project_b, "prompt": "go", "imageIds": [f.image_b] }),
            ),
            ("get_session", json!({ "sessionId": f.session_b })),
            ("cancel_session", json!({ "sessionId": f.session_b })),
            (
                "create_image",
                json!({ "branchId": f.branch_b, "projectId": f.project_b, "filePath": "/tmp/x.png" }),
            ),
            (
                "set_project_group_tag",
                json!({ "projectId": f.project_b, "groupId": "g", "tagId": "t" }),
            ),
            (
                "set_project_tag_assigned",
                json!({ "projectId": f.project_b, "tagId": "t", "assigned": true }),
            ),
            // The tag catalog: any tag, assigned anywhere or nowhere.
            ("create_tag", json!({ "name": "q4" })),
            ("create_tag", json!({ "name": "q4", "groupId": "g" })),
            (
                "create_tag",
                json!({ "name": "q4", "assignProjectId": f.project_b }),
            ),
        ] {
            check_with_store(cmd, &args, &g, &f.store)
                .unwrap_or_else(|e| panic!("{cmd} {args} on a project not its own: {e}"));
        }
        for (cmd, args) in catalog_writes() {
            check_with_store(cmd, &args, &g, &f.store)
                .unwrap_or_else(|e| panic!("{cmd} {args}: {e}"));
        }

        // Notes move and copy between two projects, neither the session's.
        let notes = Notes::in_fixture(&f);
        for (cmd, id_arg) in note_transfers() {
            let (in_a, in_b) = notes.of(id_arg);
            for (note_id, target) in [
                (in_b, by_other.project.as_str()),
                (in_b, f.project_a.as_str()),
                (in_a, f.project_b.as_str()),
            ] {
                check_with_store(cmd, &transfer(id_arg, note_id, target), &g, &f.store)
                    .unwrap_or_else(|e| panic!("{cmd} {note_id} -> {target}: {e}"));
            }
        }
    }

    /// What a session's grant is still refused, and why each is not a matter
    /// of reach: `open_project` is refused to the actor, and the pair
    /// `create_image` takes must agree for every caller.
    #[test]
    fn a_session_grant_is_still_refused_what_does_not_turn_on_reach() {
        let f = fixture();
        let g = session_credential(&f.session_a);
        for project in [&f.project_a, &f.project_b] {
            assert_denied(
                check_with_store(
                    "open_project",
                    &json!({ "projectId": project }),
                    &g,
                    &f.store,
                ),
                "spawned session may not",
            );
        }
        assert_denied(
            check_with_store(
                "create_image",
                &json!({ "branchId": f.branch_b, "projectId": f.project_a, "filePath": "/tmp/x" }),
                &g,
                &f.store,
            ),
            "belongs to project",
        );
        assert_denied(
            check_with_store("no_such_command", &json!({}), &g, &f.store),
            "no control scope rule",
        );
        // Every other row passes it: the session is told apart from an
        // unconfined app in `open_project` alone.
        let all = ControlGrant::test_all_projects();
        for (cmd, key, _) in CONTROL_SCOPE {
            if *key == ScopeKey::OpenProject {
                continue;
            }
            let args = json!({
                "projectId": f.project_b, "branchId": f.branch_b, "sessionId": f.session_b,
                "filePath": "/tmp/x", "noteId": "n", "projectNoteId": "n",
                "targetProjectId": f.project_b, "name": "x",
            });
            assert_eq!(
                check_with_store(cmd, &args, &g, &f.store),
                check_with_store(cmd, &args, &all, &f.store),
                "{cmd}"
            );
            check_with_store(cmd, &args, &g, &f.store).unwrap_or_else(|e| panic!("{cmd}: {e}"));
        }
    }

    /// Every reach refusal a confined credential meets says what it does
    /// cover: the one project it was approved for.
    #[test]
    fn refusals_name_the_one_project_a_confined_credential_covers() {
        let f = fixture();
        let g = scoped(&f.project_a);
        let covers = format!("this credential covers project {} only", f.project_a);
        let mut refusals = vec![
            ("list_project_repos", json!({ "projectId": f.project_b })),
            ("get_branch_timeline", json!({ "branchId": f.branch_b })),
            ("get_session", json!({ "sessionId": f.session_b })),
            (
                "start_project_session",
                json!({ "projectId": f.project_a, "imageIds": [f.image_b] }),
            ),
            (
                "create_image",
                json!({ "branchId": f.branch_b, "projectId": f.project_b, "filePath": "/tmp/x" }),
            ),
            ("create_tag", json!({ "name": "q4" })),
            ("create_tag", json!({ "name": "q4", "groupId": "g" })),
            (
                "create_tag",
                json!({ "name": "q4", "assignProjectId": f.project_b }),
            ),
        ];
        refusals.extend(catalog_writes());
        for (cmd, args) in refusals {
            let err = check_with_store(cmd, &args, &g, &f.store)
                .expect_err(&format!("{cmd} {args} should be refused"));
            assert!(err.contains(&covers), "{cmd} {args}: {err}");
            assert!(
                !err.contains("it created"),
                "{cmd} {args} still says created projects are covered: {err}"
            );
        }
    }

    // -------------------------------------------------------------------
    // Access and scope breadth
    // -------------------------------------------------------------------

    #[test]
    fn read_only_grants_are_refused_the_writing_commands_only() {
        let f = fixture();
        let g = grant(Scope::Project(f.project_a.clone()), Access::ReadOnly);
        let mut writes = vec![
            ("create_project", json!({ "name": "gamma" })),
            (
                "add_project_repo",
                json!({ "projectId": f.project_a, "githubRepo": "acme/widgets" }),
            ),
            (
                "add_project_branch",
                json!({ "projectId": f.project_a, "projectRepoId": "r", "branchName": "b" }),
            ),
            ("open_project", json!({ "projectId": f.project_a })),
            ("start_branch_session", json!({ "branchId": f.branch_a })),
            ("start_project_session", json!({ "projectId": f.project_a })),
            ("cancel_session", json!({ "sessionId": f.session_a })),
            (
                "create_image",
                json!({ "branchId": f.branch_a, "projectId": f.project_a, "filePath": "/tmp/x" }),
            ),
            (
                "set_project_group_tag",
                json!({ "projectId": f.project_a, "groupId": "g", "tagId": "t" }),
            ),
            (
                "set_project_tag_assigned",
                json!({ "projectId": f.project_a, "tagId": "t", "assigned": true }),
            ),
            (
                "create_tag",
                json!({ "name": "q4", "assignProjectId": f.project_a }),
            ),
        ];
        writes.extend(catalog_writes());
        writes
            .extend(note_transfers().map(|(cmd, id_arg)| {
                (cmd, json!({ id_arg: "n", "targetProjectId": f.project_a }))
            }));
        for (cmd, args) in &writes {
            assert_denied(check_with_store(cmd, args, &g, &f.store), "read-only");
        }
        // The same holds for an unconfined read-only grant: the catalog
        // edits it could otherwise make are writes.
        let all_read = grant(Scope::AllProjects, Access::ReadOnly);
        for (cmd, args) in &writes {
            assert_denied(
                check_with_store(cmd, args, &all_read, &f.store),
                "read-only",
            );
        }
        let writing: Vec<&str> = CONTROL_SCOPE
            .iter()
            .filter(|(_, _, access)| *access == Access::ReadWrite)
            .map(|(name, ..)| *name)
            .collect();
        let expected: Vec<&str> = writes.iter().map(|(cmd, _)| *cmd).collect();
        assert_eq!(writing, expected, "the write set is exactly these commands");
        // Reads on the own project still pass.
        check_with_store(
            "get_session",
            &json!({ "sessionId": f.session_a }),
            &g,
            &f.store,
        )
        .unwrap();
        check_with_store("list_projects", &json!({}), &g, &f.store).unwrap();
        check_with_store("get_tag_state", &json!({}), &g, &f.store).unwrap();
        check_with_store("get_tag_state", &json!({}), &all_read, &f.store).unwrap();
    }

    #[test]
    fn an_all_projects_grant_skips_the_identifier_checks() {
        let f = fixture();
        let g = ControlGrant::test_all_projects();
        check_with_store(
            "list_project_repos",
            &json!({ "projectId": f.project_b }),
            &g,
            &f.store,
        )
        .unwrap();
        check_with_store(
            "get_branch_timeline",
            &json!({ "branchId": f.branch_b }),
            &g,
            &f.store,
        )
        .unwrap();
        check_with_store(
            "cancel_session",
            &json!({ "sessionId": f.session_b }),
            &g,
            &f.store,
        )
        .unwrap();
        // Unknown ids are the arm's problem to report, not a scope matter.
        check_with_store(
            "get_branch_timeline",
            &json!({ "branchId": "nope" }),
            &g,
            &f.store,
        )
        .unwrap();
        check_with_store(
            "start_branch_session",
            &json!({ "branchId": f.branch_b, "imageIds": [f.image_a, f.image_b] }),
            &g,
            &f.store,
        )
        .unwrap();
    }

    // -------------------------------------------------------------------
    // Note transfers
    // -------------------------------------------------------------------

    /// The four transfers, each with the argument that names its note.
    fn note_transfers() -> [(&'static str, &'static str); 4] {
        [
            ("move_note_to_project", "noteId"),
            ("copy_note_to_project", "noteId"),
            ("move_project_note_to_project", "projectNoteId"),
            ("copy_project_note_to_project", "projectNoteId"),
        ]
    }

    /// A branch note and a project note in each of the fixture's projects.
    struct Notes {
        branch_a: String,
        branch_b: String,
        project_a: String,
        project_b: String,
    }

    impl Notes {
        fn in_fixture(f: &Fixture) -> Self {
            let branch_note = |branch_id: &str| {
                let note = Note::new_standalone(branch_id, "Findings", "body");
                f.store.create_note(&note).unwrap();
                note.id
            };
            let project_note = |project_id: &str| {
                let note = ProjectNote::new(project_id, "Plan", "body");
                f.store.create_project_note(&note).unwrap();
                note.id
            };
            Self {
                branch_a: branch_note(&f.branch_a),
                branch_b: branch_note(&f.branch_b),
                project_a: project_note(&f.project_a),
                project_b: project_note(&f.project_b),
            }
        }

        /// The note of `cmd`'s kind in project A, then the one in B.
        fn of(&self, id_arg: &str) -> (&str, &str) {
            match id_arg {
                "noteId" => (&self.branch_a, &self.branch_b),
                _ => (&self.project_a, &self.project_b),
            }
        }
    }

    fn transfer(id_arg: &str, note_id: &str, target_project_id: &str) -> serde_json::Value {
        json!({ id_arg: note_id, "targetProjectId": target_project_id })
    }

    /// A confined grant reaches one project, so the one transfer the check
    /// lets it make is within that project: a duplicate for a copy, and the
    /// transfer's own "already in" refusal for a move.
    #[test]
    fn note_transfers_by_a_confined_grant_pass_within_its_own_project() {
        let f = fixture();
        let notes = Notes::in_fixture(&f);
        for g in [scoped(&f.project_a), app_grant("g1", &f.project_a)] {
            for (cmd, id_arg) in note_transfers() {
                let (own, _) = notes.of(id_arg);
                check_with_store(cmd, &transfer(id_arg, own, &f.project_a), &g, &f.store)
                    .unwrap_or_else(|e| panic!("{cmd} {own} within the own project: {e}"));
            }
        }
    }

    #[test]
    fn note_transfers_are_refused_when_the_note_is_in_a_project_out_of_reach() {
        let f = fixture();
        let notes = Notes::in_fixture(&f);
        let created = create_project_by(&f, "gamma", CALLER);
        let g = scoped(&f.project_a);
        for (cmd, id_arg) in note_transfers() {
            let (_, foreign) = notes.of(id_arg);
            // Into the caller's own project, into one that names it as
            // creator, and back into the note's own: wherever it would land,
            // the note is not the caller's to take or to copy.
            for target in [&f.project_a, &created.project, &f.project_b] {
                assert_denied(
                    check_with_store(cmd, &transfer(id_arg, foreign, target), &g, &f.store),
                    "belongs to another project",
                );
            }
            assert_denied(
                check_with_store(cmd, &transfer(id_arg, "nope", &f.project_a), &g, &f.store),
                "not found",
            );
        }
    }

    #[test]
    fn note_transfers_are_refused_when_the_destination_is_out_of_reach() {
        let f = fixture();
        let notes = Notes::in_fixture(&f);
        // A project a session created, or one that names the caller as its
        // creator, is no nearer than one the user made.
        let theirs = create_project_by(&f, "delta", "session:other");
        let named = create_project_by(&f, "gamma", CALLER);
        let g = scoped(&f.project_a);
        for (cmd, id_arg) in note_transfers() {
            let (own, _) = notes.of(id_arg);
            for target in [
                f.project_b.as_str(),
                theirs.project.as_str(),
                named.project.as_str(),
                "nope",
            ] {
                assert_denied(
                    check_with_store(cmd, &transfer(id_arg, own, target), &g, &f.store),
                    "the destination is a project outside this credential's reach",
                );
            }
        }
    }

    /// Reach is the grant's own: an app approved for another project
    /// reaches neither this one's project nor a third, as source or as
    /// destination.
    #[test]
    fn note_transfers_follow_the_callers_own_reach() {
        let f = fixture();
        let notes = Notes::in_fixture(&f);
        let created = create_project_by(&f, "gamma", CALLER);
        let other = app_grant("other", &f.project_b);
        for (cmd, id_arg) in note_transfers() {
            let (in_a, in_b) = notes.of(id_arg);
            assert_denied(
                check_with_store(cmd, &transfer(id_arg, in_a, &f.project_b), &other, &f.store),
                "belongs to another project",
            );
            assert_denied(
                check_with_store(
                    cmd,
                    &transfer(id_arg, in_b, &created.project),
                    &other,
                    &f.store,
                ),
                "the destination is a project outside this credential's reach",
            );
            // And the other way round, from an app approved for project A.
            let app = app_grant("grant-1", &f.project_a);
            assert_denied(
                check_with_store(cmd, &transfer(id_arg, in_a, &f.project_b), &app, &f.store),
                "the destination is a project outside this credential's reach",
            );
        }
    }

    #[test]
    fn note_transfers_by_an_unconfined_grant_skip_the_lookups() {
        let f = fixture();
        let notes = Notes::in_fixture(&f);
        let g = ControlGrant::test_all_projects();
        for (cmd, id_arg) in note_transfers() {
            let (in_a, in_b) = notes.of(id_arg);
            for (note_id, target) in [
                (in_a, f.project_b.as_str()),
                (in_b, f.project_a.as_str()),
                // Unknown ids are the transfer's to report.
                ("nope", f.project_a.as_str()),
                (in_a, "nope"),
            ] {
                check_with_store(cmd, &transfer(id_arg, note_id, target), &g, &f.store)
                    .unwrap_or_else(|e| panic!("{cmd} {note_id} -> {target}: {e}"));
            }
        }
    }

    /// Both arguments are read before anything is looked up, for every
    /// grant, so a request that names no destination never reaches the arm.
    #[test]
    fn note_transfers_need_both_arguments() {
        let f = fixture();
        let notes = Notes::in_fixture(&f);
        for g in [scoped(&f.project_a), ControlGrant::test_all_projects()] {
            for (cmd, id_arg) in note_transfers() {
                let (own, _) = notes.of(id_arg);
                let err = check_with_store(cmd, &json!({ id_arg: own }), &g, &f.store).unwrap_err();
                assert!(
                    err.contains("missing argument: targetProjectId"),
                    "{cmd}: {err}"
                );
                let err = check_with_store(
                    cmd,
                    &json!({ "targetProjectId": f.project_a }),
                    &g,
                    &f.store,
                )
                .unwrap_err();
                assert!(
                    err.contains(&format!("missing argument: {id_arg}")),
                    "{cmd}: {err}"
                );
            }
        }
    }

    /// A branch note is found through `noteId` only and a project note
    /// through `projectNoteId` only: the two live in different tables, and a
    /// request that names the other kind's id must not be let through on it.
    #[test]
    fn note_transfers_look_the_note_up_in_its_own_table() {
        let f = fixture();
        let notes = Notes::in_fixture(&f);
        let g = scoped(&f.project_a);
        for cmd in ["move_note_to_project", "copy_note_to_project"] {
            assert_denied(
                check_with_store(
                    cmd,
                    &transfer("noteId", &notes.project_a, &f.project_a),
                    &g,
                    &f.store,
                ),
                "not found",
            );
        }
        for cmd in [
            "move_project_note_to_project",
            "copy_project_note_to_project",
        ] {
            assert_denied(
                check_with_store(
                    cmd,
                    &transfer("projectNoteId", &notes.branch_a, &f.project_a),
                    &g,
                    &f.store,
                ),
                "not found",
            );
        }
    }

    // -------------------------------------------------------------------
    // The media a transferred note embeds
    // -------------------------------------------------------------------

    fn embedding(image_ids: &[&str]) -> String {
        image_ids
            .iter()
            .map(|id| format!("![shot](staged-media://{id}.png)"))
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// A branch note and a project note in project A whose bodies are
    /// `body`, as (`cmd`, id argument, note id) for each of the four
    /// transfers.
    fn notes_embedding(f: &Fixture, body: &str) -> Vec<(&'static str, &'static str, String)> {
        let branch_note = Note::new_standalone(&f.branch_a, "Findings", body);
        f.store.create_note(&branch_note).unwrap();
        let project_note = ProjectNote::new(&f.project_a, "Plan", body);
        f.store.create_project_note(&project_note).unwrap();
        note_transfers()
            .into_iter()
            .map(|(cmd, id_arg)| {
                let id = match id_arg {
                    "noteId" => branch_note.id.clone(),
                    _ => project_note.id.clone(),
                };
                (cmd, id_arg, id)
            })
            .collect()
    }

    /// The transfer puts every image a note's body embeds in the
    /// destination, whichever project the image is in. One from a project
    /// out of reach would ride along, so it is refused, as an attached
    /// `imageIds` entry is.
    #[test]
    fn note_transfers_are_refused_for_embedded_media_from_a_project_out_of_reach() {
        let f = fixture();
        let g = scoped(&f.project_a);
        // In reach beside it, so the refusal is for the one that is not.
        let body = embedding(&[&f.image_a, &f.image_b]);
        for (cmd, id_arg, note_id) in notes_embedding(&f, &body) {
            // Into the note's own project, the one transfer a confined grant
            // can make: the image would be duplicated where the caller
            // reaches it.
            let err =
                check_with_store(cmd, &transfer(id_arg, &note_id, &f.project_a), &g, &f.store)
                    .expect_err("should be denied");
            let whose = match id_arg {
                "noteId" => "the note",
                _ => "the project note",
            };
            assert_eq!(
                err,
                format!(
                    "{SCOPE_DENIED_PREFIX}{whose} embeds media {}, which belongs to another \
                     project; this credential covers project {} only",
                    f.image_b, f.project_a
                ),
                "{cmd}"
            );
            // The destination is judged first, in its own words.
            assert_denied(
                check_with_store(cmd, &transfer(id_arg, &note_id, &f.project_b), &g, &f.store),
                "the destination is a project outside this credential's reach",
            );
            // An unconfined grant carries what it likes, where it likes.
            for target in [&f.project_a, &f.project_b] {
                check_with_store(
                    cmd,
                    &transfer(id_arg, &note_id, target),
                    &ControlGrant::test_all_projects(),
                    &f.store,
                )
                .unwrap_or_else(|e| panic!("{cmd} by an unconfined grant: {e}"));
            }
        }
        // Media of a project that names the caller as creator is no nearer.
        let named = create_project_by(&f, "gamma", CALLER);
        for (cmd, id_arg, note_id) in notes_embedding(&f, &embedding(&[&named.image])) {
            assert_denied(
                check_with_store(cmd, &transfer(id_arg, &note_id, &f.project_a), &g, &f.store),
                &format!(
                    "embeds media {}, which belongs to another project",
                    named.image
                ),
            );
        }
    }

    /// Media of the caller's own project is within reach. A reference with
    /// no row carries nothing, and the transfer leaves it as it is.
    #[test]
    fn note_transfers_carry_embedded_media_that_is_within_reach() {
        let f = fixture();
        let g = scoped(&f.project_a);
        // A well-formed id with no row. Anything else is not a reference to
        // stored media at all, and would never reach the row lookup.
        let dangling = uuid::Uuid::new_v4().to_string();
        assert_eq!(f.store.get_image(&dangling).unwrap().map(|i| i.id), None);
        let body = embedding(&[&f.image_a, &dangling]);
        assert!(
            refs::media_ids(&body).contains(&dangling),
            "the dangling reference must be one the check looks up"
        );
        for (cmd, id_arg, note_id) in notes_embedding(&f, &body) {
            check_with_store(cmd, &transfer(id_arg, &note_id, &f.project_a), &g, &f.store)
                .unwrap_or_else(|e| panic!("{cmd}: {e}"));
        }
    }

    /// A moved project note takes its child notes along, bodies and media
    /// included, so a child's media is held to the same rule. A copy leaves
    /// the children behind and is not.
    #[test]
    fn a_project_note_move_is_refused_for_media_a_child_note_embeds() {
        let f = fixture();
        let g = scoped(&f.project_a);
        let parent = ProjectNote::new(&f.project_a, "Plan", "body");
        f.store.create_project_note(&parent).unwrap();
        let fine = Note::new_standalone(&f.branch_a, "Fine", &embedding(&[&f.image_a]))
            .with_parent_project_note(&parent.id);
        let carrier = Note::new_standalone(&f.branch_a, "Carrier", &embedding(&[&f.image_b]))
            .with_parent_project_note(&parent.id);
        f.store.create_note(&fine).unwrap();
        f.store.create_note(&carrier).unwrap();
        // Within the own project, the one destination a confined grant
        // reaches. The children are read ahead of the transfer's own
        // refusal of a move that goes nowhere.
        let args = transfer("projectNoteId", &parent.id, &f.project_a);

        let err = check_with_store("move_project_note_to_project", &args, &g, &f.store)
            .expect_err("should be denied");
        assert_eq!(
            err,
            format!(
                "{SCOPE_DENIED_PREFIX}its child note #note:{} embeds media {}, which belongs to \
                 another project; this credential covers project {} only",
                carrier.id, f.image_b, f.project_a
            )
        );
        check_with_store("copy_project_note_to_project", &args, &g, &f.store)
            .expect("a copy takes no child along");
        check_with_store(
            "move_project_note_to_project",
            &transfer("projectNoteId", &parent.id, &f.project_b),
            &ControlGrant::test_all_projects(),
            &f.store,
        )
        .expect("an unconfined grant is not held to reach");
    }

    #[test]
    fn a_command_without_a_scope_row_is_refused() {
        let f = fixture();
        assert_denied(
            check_with_store(
                "delete_project",
                &json!({ "projectId": f.project_a }),
                &ControlGrant::test_all_projects(),
                &f.store,
            ),
            "no control scope rule",
        );
    }
}
