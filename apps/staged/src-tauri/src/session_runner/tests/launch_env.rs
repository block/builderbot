//! What a local session's agent starts with when its working directory's
//! shell env capture fails or is not there in time (`launch_env`), from the
//! capture to the spawn: real captures through a fake `$SHELL`, and a real
//! connection to a fake local agent.
//!
//! The defects this guards against:
//!
//! - After a capture that timed out, the driver was left to start the agent
//!   through `$SHELL -ils`. That ran the rc files that had just taken longer
//!   than the capture timeout a second time, now inside the agent's
//!   `initialize` timeout, so the session failed, and its retry with it.
//! - The session start waited for the capture however long it took, up to
//!   the capture timeout once its shell was running, and a Stop did not end
//!   the wait.

use super::*;
use crate::session_runner::connection_turn::{run_connection_turn, ConnectionTurnRequest};
use crate::session_runner::launch_env::{AgentEnv, LaunchEnv, CAPTURE_WAIT};
use crate::shell_env::CaptureTimeouts;
use crate::test_utils::write_fake_shell;

/// A `$SHELL` whose rc files never finish. It `exec`s the sleep, so the
/// kill at the capture timeout leaves nothing running.
const HUNG_SHELL: &str = "#!/bin/sh\nexec /bin/sleep 30\n";

/// A `$SHELL` that fails at once.
const FAILING_SHELL: &str = "#!/bin/sh\nexit 1\n";

/// A `$SHELL` whose rc files set up the directory's env.
const WORKING_SHELL: &str = "#!/bin/sh\nPATH=/usr/bin:/bin\nSTAGED_TEST_ENV=dir\n\
                             export PATH STAGED_TEST_ENV\nexec /bin/sh -s\n";

/// A `$SHELL` whose rc files take [`SLOW_SHELL_TAKES`] and then set up the
/// directory's env. Each start is logged to [`SHELL_STARTS`] in the
/// directory it runs in.
const SLOW_SHELL: &str = "#!/bin/sh\necho started >> shell-starts.log\n/bin/sleep 3\n\
                          PATH=/usr/bin:/bin\nSTAGED_TEST_ENV=dir\n\
                          export PATH STAGED_TEST_ENV\nexec /bin/sh -s\n";
const SHELL_STARTS: &str = "shell-starts.log";
const SLOW_SHELL_TAKES: Duration = Duration::from_secs(3);

/// A wait no capture here outlasts: the hung shell's is killed at one second.
const AMPLE_WAIT: Duration = Duration::from_secs(30);

/// A wait that runs out well inside [`SLOW_SHELL_TAKES`].
const SHORT_WAIT: Duration = Duration::from_millis(300);

const SESSION: &str = "session-1";
const PROMPT: &str = "do the thing";

/// A local ACP agent in `sh` that logs the env it started with to `$1`,
/// then answers `initialize`, `session/new` and one prompt. Request ids are
/// the SDK's UUID strings.
const FAKE_AGENT: &str = r#"
log=$1
echo "ENV ${STAGED_TEST_ENV-unset} ${STAGED_TEST_SHAPED-unset}" >> "$log"
reply() { printf '{"jsonrpc":"2.0","id":"%s","result":%s}\n' "$1" "$2"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^.*"id":"\([^"]*\)".*$/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      reply "$id" '{"protocolVersion":1,"agentCapabilities":{}}' ;;
    *'"method":"session/new"'*)
      reply "$id" "{\"sessionId\":\"sess-$$\"}" ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}\n' "$$"
      reply "$id" '{"stopReason":"end_turn"}' ;;
  esac
done
"#;

/// What `home_env_vars_with_extended_path` hands a session start: home's
/// whole env.
fn home_env() -> Vec<(String, String)> {
    vec![
        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
        ("STAGED_TEST_ENV".to_string(), "home".to_string()),
    ]
}

/// A cache that captures through `shell`, with `scratch` standing in for
/// `$HOME` so the env-root walk stays inside it. The capture timeout is
/// short; the timed-out mark outlasts the test.
fn cache_with(shell: &str, scratch: &std::path::Path) -> (ShellEnvCache, tempfile::TempPath) {
    cache_with_capture_timeout(shell, scratch, Duration::from_secs(1))
}

/// [`cache_with`], killing a capture's shell at `capture_timeout`.
fn cache_with_capture_timeout(
    shell: &str,
    scratch: &std::path::Path,
    capture_timeout: Duration,
) -> (ShellEnvCache, tempfile::TempPath) {
    let shell = write_fake_shell(shell);
    let cache = ShellEnvCache::with_shell_and_ttl(shell.to_path_buf(), Duration::from_secs(3600))
        .with_home(scratch)
        .with_capture_timeouts(CaptureTimeouts {
            shell: capture_timeout,
            group: capture_timeout + Duration::from_secs(1),
            retry_after: Duration::from_secs(600),
        });
    (cache, shell)
}

/// A cache whose captures take [`SLOW_SHELL_TAKES`] and then land: the
/// capture timeout is far off.
fn slow_cache(scratch: &std::path::Path) -> (ShellEnvCache, tempfile::TempPath) {
    cache_with_capture_timeout(SLOW_SHELL, scratch, Duration::from_secs(60))
}

/// How many shells have started in `dir`, by [`SLOW_SHELL`]'s log.
fn shell_starts(dir: &std::path::Path) -> usize {
    std::fs::read_to_string(dir.join(SHELL_STARTS))
        .unwrap_or_default()
        .lines()
        .count()
}

fn has_dir_env(env: &AgentEnv) -> bool {
    matches!(
        env,
        AgentEnv::Captured(vars)
            if vars.contains(&("STAGED_TEST_ENV".to_string(), "dir".to_string()))
    )
}

fn worktree(scratch: &std::path::Path) -> PathBuf {
    let dir = scratch.join("wt");
    std::fs::create_dir(&dir).expect("worktree dir");
    dir
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

fn fake_agent_driver(log: &std::path::Path) -> AcpDriver {
    AcpDriver::from_agent(&acp_client::AcpAgent {
        binary_path: PathBuf::from("/bin/sh"),
        acp_args: vec![
            "-c".to_string(),
            FAKE_AGENT.to_string(),
            "fake-agent".to_string(),
            log.display().to_string(),
        ],
        label: "Fake".to_string(),
    })
}

/// The session start's own shaping of the agent's env, standing in for the
/// managed-tools and stagedctl PATH entries.
fn shape(vars: &mut Vec<(String, String)>) {
    vars.push(("STAGED_TEST_SHAPED".to_string(), "yes".to_string()));
}

/// Both ways a session start meets a timeout give it home's env: the
/// capture it waited on being killed at the timeout, and the lookups after
/// that, which fail at once behind the timed-out mark. Neither leaves the
/// driver to its login shell.
#[test]
fn a_capture_timeout_gives_the_agent_homes_env_not_a_login_shell() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let (cache, _shell) = cache_with(HUNG_SHELL, scratch.path());
    let dir = worktree(scratch.path());
    let runtime = runtime();

    let waited_out = runtime.block_on(AgentEnv::resolve(
        &cache,
        &dir,
        &home_env(),
        SESSION,
        AMPLE_WAIT,
    ));
    assert_eq!(waited_out, AgentEnv::HomeFallback(home_env()));

    let behind_the_mark = runtime.block_on(AgentEnv::resolve(
        &cache,
        &dir,
        &home_env(),
        SESSION,
        AMPLE_WAIT,
    ));
    assert_eq!(behind_the_mark, AgentEnv::HomeFallback(home_env()));

    let driver =
        behind_the_mark.apply_to(fake_agent_driver(std::path::Path::new("/dev/null")), shape);
    assert!(!driver.launches_through_login_shell());
}

/// A shell that fails outright says nothing about how long the rc files
/// take, so the driver keeps its login-shell launch, which may still get
/// the directory's env. Nothing is added to an env that isn't there.
#[test]
fn a_capture_that_fails_outright_keeps_the_login_shell_launch() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let (cache, _shell) = cache_with(FAILING_SHELL, scratch.path());
    let dir = worktree(scratch.path());

    let env = runtime().block_on(AgentEnv::resolve(
        &cache,
        &dir,
        &home_env(),
        SESSION,
        AMPLE_WAIT,
    ));
    assert_eq!(env, AgentEnv::LoginShell);

    let driver = env.apply_to(fake_agent_driver(std::path::Path::new("/dev/null")), |_| {
        panic!("no env to shape")
    });
    assert!(driver.launches_through_login_shell());
}

/// The usual case is unchanged: the directory's own env, not home's.
#[test]
fn a_captured_env_is_what_the_agent_starts_with() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let (cache, _shell) = cache_with(WORKING_SHELL, scratch.path());
    let dir = worktree(scratch.path());

    let env = runtime().block_on(AgentEnv::resolve(
        &cache,
        &dir,
        &home_env(),
        SESSION,
        AMPLE_WAIT,
    ));
    let AgentEnv::Captured(vars) = &env else {
        panic!("not the captured env: {env:?}");
    };
    assert!(
        vars.contains(&("STAGED_TEST_ENV".to_string(), "dir".to_string())),
        "{vars:?}"
    );

    let driver = env.apply_to(fake_agent_driver(std::path::Path::new("/dev/null")), shape);
    assert!(!driver.launches_through_login_shell());
}

/// What one turn of a session left behind: how it ended, the fake agent's
/// log, and the replies in the transcript.
struct Turn {
    result: Result<AgentRunOutcome, String>,
    agent_log: String,
    replies: Vec<String>,
}

/// Start a session in a fresh worktree whose captures go through `shell`,
/// killed at `capture_timeout`: settle its env as the session start does,
/// waiting `capture_wait` on the capture's shell, then connect to a fake
/// agent and run one turn.
fn turn_of_a_session(shell: &str, capture_timeout: Duration, capture_wait: Duration) -> Turn {
    let scratch = tempfile::tempdir().expect("tempdir");
    let (cache, _shell) = cache_with_capture_timeout(shell, scratch.path(), capture_timeout);
    let dir = worktree(scratch.path());
    let log = scratch.path().join("agent.log");
    let store = Arc::new(Store::in_memory().expect("store"));
    let session = crate::store::Session::new_running(PROMPT, &dir);
    store.create_session(&session).expect("create session");
    store
        .add_session_message_with_images(&session.id, MessageRole::User, PROMPT, &[])
        .expect("prompt row");

    let runtime = runtime();
    let local = tokio::task::LocalSet::new();
    let result = local.block_on(&runtime, async {
        let cancel = CancellationToken::new();
        let env = LaunchEnv::resolve(
            &cache,
            &dir,
            async { home_env() },
            &session.id,
            capture_wait,
            &cancel,
        )
        .await
        .expect("the session is not stopped");
        assert_eq!(env.home, home_env());
        let driver = env
            .agent
            .apply_to(fake_agent_driver(&log), shape)
            // Long enough for a `sh` agent forking `sed` per request with
            // many other tests running; far short of the hung shell's 30 s.
            .with_setup_step_timeout(Duration::from_secs(10));
        assert!(!driver.launches_through_login_shell());

        let store_trait: Arc<dyn acp_client::Store> = store.clone();
        let writer_trait: Arc<dyn acp_client::MessageWriter> = Arc::new(
            crate::agent::MessageWriter::new(session.id.clone(), Arc::clone(&store)),
        );
        let turn = tokio::time::timeout(
            Duration::from_secs(30),
            run_connection_turn(
                &driver,
                ConnectionTurnRequest {
                    session_id: &session.id,
                    working_dir: &dir,
                    store: &store_trait,
                    writer: &writer_trait,
                    cancel: &cancel,
                    agent_session_id: None,
                    config_options: &[],
                    prompt: PROMPT,
                    images: &[],
                },
                |_| {},
                None::<std::future::Pending<()>>,
                |()| {},
            ),
        )
        .await
        .expect("the connection ends");
        store.flush_writes().await;
        turn.result
    });

    Turn {
        result,
        agent_log: std::fs::read_to_string(&log).unwrap_or_default(),
        replies: store
            .get_session_messages(&session.id)
            .expect("transcript")
            .into_iter()
            .filter(|message| message.role == MessageRole::Assistant)
            .map(|message| message.content)
            .collect(),
    }
}

impl Turn {
    /// One agent process, started with home's env as the session shaped it,
    /// answered the turn.
    fn assert_answered_with_homes_env(&self) {
        assert_eq!(
            self.result,
            Ok(AgentRunOutcome::Completed),
            "{}",
            self.agent_log
        );
        assert_eq!(
            self.agent_log.lines().collect::<Vec<_>>(),
            vec!["ENV home yes"],
            "one agent process, started with home's env as the session shaped it"
        );
        assert_eq!(self.replies, vec!["done"]);
    }
}

/// End to end: a session whose capture timed out connects to its agent,
/// which was spawned directly with home's env and the session start's
/// additions to it. A whole turn, setup included, fits in a setup timeout
/// that an rc file as slow as the capture's would have used up.
#[test]
fn after_a_capture_timeout_the_agent_starts_directly_and_answers() {
    turn_of_a_session(HUNG_SHELL, Duration::from_secs(1), AMPLE_WAIT)
        .assert_answered_with_homes_env();
}

/// End to end: a session whose wait for the capture ran out connects to its
/// agent the same way, with the capture's shell still running beside it.
#[test]
fn after_its_wait_runs_out_the_agent_starts_directly_and_answers() {
    turn_of_a_session(SLOW_SHELL, Duration::from_secs(60), SHORT_WAIT)
        .assert_answered_with_homes_env();
}

/// The wait runs out on a capture that is still running: the agent gets
/// home's env, as after a capture timeout, without the session sitting
/// through the shell, and is not left to a login shell. The capture is not
/// stopped: the session after it joins the same shell and starts with the
/// directory's env.
#[test]
fn a_capture_still_running_when_the_wait_runs_out_gives_the_agent_homes_env() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let (cache, _shell) = slow_cache(scratch.path());
    let dir = worktree(scratch.path());
    let runtime = runtime();

    let started = Instant::now();
    let env = runtime.block_on(AgentEnv::resolve(
        &cache,
        &dir,
        &home_env(),
        SESSION,
        SHORT_WAIT,
    ));
    let waited = started.elapsed();
    assert_eq!(env, AgentEnv::HomeFallback(home_env()));
    assert!(waited >= SHORT_WAIT, "gave up early: {waited:?}");
    assert!(
        waited < SLOW_SHELL_TAKES - Duration::from_secs(1),
        "sat through the shell: {waited:?}"
    );
    let driver = env.apply_to(fake_agent_driver(std::path::Path::new("/dev/null")), shape);
    assert!(!driver.launches_through_login_shell());

    let later = runtime.block_on(AgentEnv::resolve(
        &cache,
        &dir,
        &home_env(),
        SESSION,
        AMPLE_WAIT,
    ));
    assert!(has_dir_env(&later), "{later:?}");
    assert_eq!(
        shell_starts(&dir),
        1,
        "the later session joined the capture"
    );
}

/// A Stop while the session waits on the capture's shell ends the wait at
/// once, with the wait itself nowhere near over. The capture it was waiting
/// on carries on, and a later session has both envs from it.
#[test]
fn a_stop_ends_the_wait_for_the_capture_at_once() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let (cache, _shell) = slow_cache(scratch.path());
    let dir = worktree(scratch.path());
    let runtime = runtime();
    let cancel = CancellationToken::new();

    let started = Instant::now();
    let stopped = runtime.block_on(async {
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stop.cancel();
        });
        LaunchEnv::resolve(
            &cache,
            &dir,
            async { home_env() },
            SESSION,
            AMPLE_WAIT,
            &cancel,
        )
        .await
    });
    let waited = started.elapsed();
    assert_eq!(stopped, None);
    assert!(
        waited < SLOW_SHELL_TAKES - Duration::from_secs(1),
        "the stop did not end the wait: {waited:?}"
    );
    assert_eq!(shell_starts(&dir), 1, "the capture had started");

    let later = runtime
        .block_on(LaunchEnv::resolve(
            &cache,
            &dir,
            async { home_env() },
            SESSION,
            AMPLE_WAIT,
            &CancellationToken::new(),
        ))
        .expect("not stopped");
    assert_eq!(later.home, home_env());
    assert!(has_dir_env(&later.agent), "{:?}", later.agent);
    assert_eq!(shell_starts(&dir), 1, "and it was left to land");
}

/// The wait for home's env comes first and a Stop ends that too. The
/// session never gets as far as asking for the directory's env, so no
/// capture is started for it.
#[test]
fn a_stop_ends_the_wait_for_homes_env_before_any_capture_starts() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let (cache, _shell) = slow_cache(scratch.path());
    let dir = worktree(scratch.path());
    let cancel = CancellationToken::new();

    let started = Instant::now();
    let stopped = runtime().block_on(async {
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop.cancel();
        });
        LaunchEnv::resolve(
            &cache,
            &dir,
            std::future::pending(),
            SESSION,
            AMPLE_WAIT,
            &cancel,
        )
        .await
    });
    assert_eq!(stopped, None);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(shell_starts(&dir), 0);
}

/// A session stopped before it got here looks nothing up at all.
#[test]
fn a_session_already_stopped_looks_nothing_up() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let (cache, _shell) = slow_cache(scratch.path());
    let dir = worktree(scratch.path());
    let cancel = CancellationToken::new();
    cancel.cancel();

    let stopped = runtime().block_on(LaunchEnv::resolve(
        &cache,
        &dir,
        async { panic!("home's env is not asked for") },
        SESSION,
        AMPLE_WAIT,
        &cancel,
    ));
    assert_eq!(stopped, None);
    assert_eq!(shell_starts(&dir), 0);
}

/// The wait the session start passes is one that can run out: it is shorter
/// than the capture timeout, which is what ended the wait before.
#[test]
fn the_session_starts_wait_is_shorter_than_the_capture_timeout() {
    assert!(CAPTURE_WAIT < CaptureTimeouts::default().shell);
}

/// The session start itself needs an `AppHandle`, so its use of the above
/// is pinned by source text: it settles both envs through
/// `LaunchEnv::resolve` with `CAPTURE_WAIT` and its own cancel token, ends
/// the run cancelled when that says the session was stopped, and has no
/// other lookup of the working directory's env that could wait unbounded.
#[test]
fn the_session_start_bounds_its_wait_and_ends_on_a_stop() {
    let source = include_str!("../../session_runner.rs");
    let (before, call) = source
        .split_once("launch_env::LaunchEnv::resolve(")
        .expect("the session start settles its env through LaunchEnv::resolve");
    assert!(
        !call.contains("launch_env::LaunchEnv::resolve("),
        "one call site"
    );
    let (call, _) = call
        .split_once("apply_managed_tools_env")
        .expect("the env is shaped after it is settled");
    let call: String = call.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        call.contains("launch_env::CAPTURE_WAIT, &cancel_token, )"),
        "{call}"
    );
    assert!(
        call.contains(".await else { return Ok(AgentRunOutcome::Cancelled); };"),
        "{call}"
    );
    for unbounded in ["AgentEnv::resolve(", ".get(&config.working_dir)"] {
        assert!(!before.contains(unbounded) && !call.contains(unbounded));
    }
}
