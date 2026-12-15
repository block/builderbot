//! `stagedctl` — command-line control for a running Staged app.
//!
//! Library layout (the `stagedctl` binary is a thin wrapper over this):
//! - [`cli`]: the clap tree and all help prose (byte-pinned by tests)
//! - [`client`]: discovery file, ping handshake, HTTP transport, exit codes
//! - [`commands`]: verb implementations and output rendering, with
//!   `project get`'s stack order and stack fields in `commands::project_get`
//! - [`launch`]: starts Staged for `project open` when no instance is
//!   running: the decision, the bundle path, the wait, and the one spawn
//! - [`notes`]: the `note move` and `note copy` writes: the `<NOTE>`
//!   reference, the request, and the rendering of where the note landed
//! - [`open`]: `project open`: finds the project, by name, id or the current
//!   directory, asks a window to show it and words what the window did
//! - [`projects`]: the `project create`, `project add-repo` and
//!   `project add-branch` writes: their request mapping, re-reads and
//!   renderers
//! - [`tags`]: the `tag` noun and `project tags`: tag wire shapes, `<tag>`
//!   and `<group>` resolution, and their renderers
//!
//! The CLI is a dumb flag→JSON mapper. The app's control server
//! (`src-tauri/src/control_server.rs`) is the trust boundary: it allowlists
//! exactly its command table, so nothing this crate could send reaches a
//! destructive operation.

pub mod cli;
pub mod client;
pub mod commands;
pub mod grants;
pub mod launch;
pub mod notes;
pub mod open;
pub mod projects;
pub mod tags;
