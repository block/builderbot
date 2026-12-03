//! The environment a local session's agent process starts with.
//!
//! Normally that is the working directory's captured interactive-login-shell
//! env, the one pipeline steps and git ops use, so the agent and every shell
//! it spawns resolve the same toolchain. This module decides what stands in
//! for it when the capture fails.
//!
//! A capture that **timed out** means the directory's rc files are too slow
//! to sit through right now. The driver's own fallback is to start the agent
//! through `$SHELL -ils`, which runs those same rc files again, this time
//! inside the 90 s the agent has to answer `initialize`. On 2026-12-02 every
//! session that took that path timed out, and so did its retry. So after a
//! timeout the agent is spawned directly with home's env instead: it starts
//! at once, without the directory's shell hooks (Hermit activation, say).
//!
//! Any other capture failure (the shell wouldn't start, or exited with an
//! error) says nothing about how long the rc files take, so it keeps the
//! login-shell launch, which may still get the directory's env.

use std::io;
use std::path::Path;

use crate::agent::AcpDriver;
use crate::shell_env::{is_capture_timeout, ShellEnv, ShellEnvCache};

/// What a local session's agent starts with.
#[derive(Debug, PartialEq)]
pub(super) enum AgentEnv {
    /// The working directory's captured env.
    Captured(Vec<(String, String)>),
    /// Home's env, because the working directory's capture timed out.
    HomeFallback(Vec<(String, String)>),
    /// No env to give: the driver starts the agent through the user's
    /// interactive login shell.
    LoginShell,
}

impl AgentEnv {
    /// Look up `working_dir`'s env in `cache`, waiting for its capture, and
    /// settle what the agent of `session_id` starts with.
    ///
    /// `home_env` is what
    /// [`home_env_vars_with_extended_path`](crate::shell_env::home_env_vars_with_extended_path)
    /// returned: home's own capture, or Staged's inherited env when that
    /// isn't there either. Each is a whole environment, so the fallback is
    /// applied the way a captured one is, to a cleared env.
    pub(super) async fn resolve(
        cache: &ShellEnvCache,
        working_dir: &Path,
        home_env: &[(String, String)],
        session_id: &str,
    ) -> Self {
        Self::from_capture(
            cache.get(working_dir).await,
            working_dir,
            home_env,
            session_id,
        )
    }

    fn from_capture(
        captured: io::Result<ShellEnv>,
        working_dir: &Path,
        home_env: &[(String, String)],
        session_id: &str,
    ) -> Self {
        match captured {
            Ok(snapshot) => Self::Captured(snapshot.vars().into_owned()),
            Err(error) if is_capture_timeout(&error) => {
                log::warn!(
                    "Session {session_id}: shell env capture for {} timed out; starting the \
                     agent directly with home's env rather than through an interactive login \
                     shell, which would run the same rc files inside the agent's startup \
                     timeout. Its commands won't see this directory's shell hooks: {error}",
                    working_dir.display()
                );
                Self::HomeFallback(home_env.to_vec())
            }
            Err(error) => {
                log::warn!(
                    "Session {session_id}: failed to capture shell env snapshot for {} \
                     (falling back to interactive-login-shell spawn): {error}",
                    working_dir.display()
                );
                Self::LoginShell
            }
        }
    }

    /// Give `driver` this env, after `shape` has made its additions to it.
    /// With no env to give, the driver is left to its login-shell launch.
    pub(super) fn apply_to(
        self,
        driver: AcpDriver,
        shape: impl FnOnce(&mut Vec<(String, String)>),
    ) -> AcpDriver {
        match self {
            Self::Captured(mut vars) | Self::HomeFallback(mut vars) => {
                shape(&mut vars);
                driver.with_env_snapshot(vars)
            }
            Self::LoginShell => driver,
        }
    }
}
