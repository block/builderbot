//! Harness access for a run that writes outside its working directory.
//!
//! The turn that lands an independent commit session runs in the session's
//! side worktree and writes, by absolute path, in the branch's own worktree
//! and in the clone's git directory. A harness that confines a session to
//! its working directory has to be told about the other two, and one or two
//! need a session mode besides. Both are set on the driver here, from the
//! [`IntegrationTurn`](super::integration::IntegrationTurn) on
//! [`SessionConfig::integration`], so a run without one (every other run,
//! the same session's implementation turn included) is given neither. A
//! turn can only be built by [`super::integration`], which is what keeps
//! every other start from asking for a second directory.
//!
//! - The directories go to the harness as ACP `additionalDirectories` on
//!   `session/load` ([`AcpDriver::with_additional_directories`]). ACP reads
//!   the list on a load as the session's whole list, so the next load
//!   without it takes the grant back.
//! - The session mode is the harness's entry in
//!   [`acp_client::integration_session_mode`], if it has one.
//!
//! Which harnesses an independent session is offered for at all is
//! [`acp_client::supports_independent_sessions`].

use std::path::PathBuf;

use super::SessionConfig;
use crate::agent::AcpDriver;

/// What a run that writes in a second directory needs from its harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SecondDirectoryAccess {
    /// The directories the harness is told the session may work in.
    pub(super) directories: Vec<PathBuf>,
    /// The session mode the harness is switched to for the run, where the
    /// directories alone are not enough for it.
    pub(super) session_mode: Option<&'static str>,
}

/// The access `config`'s run needs, or `None` for a run that stays in its
/// working directory.
///
/// A remote session gets none, whatever its list says: the paths are this
/// machine's, and its driver already carries the mode a workstation agent
/// runs in.
pub(super) fn access_for(
    config: &SessionConfig,
    provider_id: Option<&str>,
) -> Option<SecondDirectoryAccess> {
    let turn = config.integration.as_ref()?;
    if config.workspace_name.is_some() {
        log::warn!(
            "Session {}: additional directories are for local sessions; ignored on a remote one",
            config.session_id
        );
        return None;
    }
    Some(SecondDirectoryAccess {
        directories: turn.additional_directories(),
        session_mode: provider_id.and_then(acp_client::integration_session_mode),
    })
}

impl SecondDirectoryAccess {
    /// Set the access on `driver`, for the connections it opens.
    pub(super) fn grant(self, driver: AcpDriver) -> AcpDriver {
        let driver = driver.with_additional_directories(self.directories);
        match self.session_mode {
            Some(mode) => driver.with_unattended_session_mode(Some(mode.to_string())),
            None => driver,
        }
    }
}

#[cfg(test)]
mod tests;
