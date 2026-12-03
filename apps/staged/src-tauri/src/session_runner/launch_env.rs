//! The environment a local session's agent process starts with.
//!
//! Normally that is the working directory's captured interactive-login-shell
//! env, the one pipeline steps and git ops use, so the agent and every shell
//! it spawns resolve the same toolchain. This module decides how long a
//! session start waits for it, and what stands in for it when the capture
//! fails or is not there in time.
//!
//! A capture that **timed out** means the directory's rc files are too slow
//! to sit through right now. The driver's own fallback is to start the agent
//! through `$SHELL -ils`, which runs those same rc files again, this time
//! inside the 90 s the agent has to answer `initialize`. On 2026-12-02 every
//! session that took that path timed out, and so did its retry. So after a
//! timeout the agent is spawned directly with home's env instead: it starts
//! at once, without the directory's shell hooks (Hermit activation, say).
//!
//! A capture that is **still running** once its shell has had
//! [`CAPTURE_WAIT`] is treated the same way, without waiting for the
//! timeout to say so. The session start used to wait for the capture however
//! long it took: its time queued for a slot, then up to the 90 s capture
//! timeout, with no way for a Stop to end the wait. Now it stops waiting,
//! starts the agent directly with home's env, and leaves the capture running
//! to fill the cache for the sessions after it.
//!
//! Any other capture failure (the shell wouldn't start, or exited with an
//! error) says nothing about how long the rc files take, so it keeps the
//! login-shell launch, which may still get the directory's env.
//!
//! A Stop, or a quit, ends the waits at once: for home's env, for a slot in
//! the capture queue and for the capture's shell alike
//! ([`LaunchEnv::resolve`]). No agent is started, and the run ends as one
//! stopped before it launched anything.

use std::future::Future;
use std::io;
use std::path::Path;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::agent::AcpDriver;
use crate::shell_env::{is_capture_timeout, ShellBounded, ShellEnvCache};

/// How long a session start waits for its working directory's capture once
/// the capture's shell is running. Time the capture spends queued for a slot
/// comes on top: it is spent waiting on other directories' shells, and says
/// nothing about this one's.
///
/// The same 30 s a caller waits for home's env. One shell measured about 9 s
/// on its own and about 12 s with another running, and a cold first one 23 s,
/// so this covers a shell that is going to finish, and stops waiting on one
/// that is a third of the way into the 90 s it has before it is killed.
pub(super) const CAPTURE_WAIT: Duration = Duration::from_secs(30);

/// The two envs a local session start hands its driver.
#[derive(Debug, PartialEq)]
pub(super) struct LaunchEnv {
    /// Home's env, which the agent bridge's interpreter is looked up in.
    pub(super) home: Vec<(String, String)>,
    /// What the agent process starts with.
    pub(super) agent: AgentEnv,
}

impl LaunchEnv {
    /// Wait for `home_env`, then settle what the agent of `session_id`
    /// starts with ([`AgentEnv::resolve`]), unless `cancel` fires first.
    ///
    /// `None` means the session was stopped while it waited, or before it
    /// began to: nothing more is looked up, and a capture this call started
    /// is left to finish for later sessions.
    ///
    /// `home_env` is
    /// [`home_env_vars_with_extended_path`](crate::shell_env::home_env_vars_with_extended_path):
    /// home's own capture, or Staged's inherited env when that isn't there
    /// within its own bound.
    pub(super) async fn resolve(
        cache: &ShellEnvCache,
        working_dir: &Path,
        home_env: impl Future<Output = Vec<(String, String)>>,
        session_id: &str,
        capture_wait: Duration,
        cancel: &CancellationToken,
    ) -> Option<Self> {
        let waiting_since = tokio::time::Instant::now();
        let lookups = async {
            let home = home_env.await;
            let agent =
                AgentEnv::resolve(cache, working_dir, &home, session_id, capture_wait).await;
            Self { home, agent }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                log::info!(
                    "Session {session_id}: stopped {:.1}s into the wait for its shell env; no \
                     agent is started",
                    waiting_since.elapsed().as_secs_f64()
                );
                None
            }
            env = lookups => Some(env),
        }
    }
}

/// What a local session's agent starts with.
#[derive(Debug, PartialEq)]
pub(super) enum AgentEnv {
    /// The working directory's captured env.
    Captured(Vec<(String, String)>),
    /// Home's env, because the working directory's capture timed out, or
    /// was still running when the session's wait for it ran out.
    HomeFallback(Vec<(String, String)>),
    /// No env to give: the driver starts the agent through the user's
    /// interactive login shell.
    LoginShell,
}

impl AgentEnv {
    /// Look up `working_dir`'s env in `cache` and settle what the agent of
    /// `session_id` starts with. This waits for the capture while it is
    /// queued, and then until its shell has run for `capture_wait`.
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
        capture_wait: Duration,
    ) -> Self {
        Self::from_capture(
            cache
                .get_within_shell_bound(working_dir, capture_wait)
                .await,
            working_dir,
            home_env,
            session_id,
        )
    }

    fn from_capture(
        captured: io::Result<ShellBounded>,
        working_dir: &Path,
        home_env: &[(String, String)],
        session_id: &str,
    ) -> Self {
        match captured {
            Ok(ShellBounded::Ready(snapshot)) => Self::Captured(snapshot.vars().into_owned()),
            Ok(ShellBounded::StillCapturing { shell_ran }) => {
                log::warn!(
                    "Session {session_id}: shell env capture for {} has had its shell running \
                     for {:.1}s; not waiting longer, and starting the agent directly with \
                     home's env. Its commands won't see this directory's shell hooks. The \
                     capture carries on for later sessions.",
                    working_dir.display(),
                    shell_ran.as_secs_f64()
                );
                Self::HomeFallback(home_env.to_vec())
            }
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
