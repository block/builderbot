//! What a local session's agent starts with when its working directory's
//! shell env capture fails (`launch_env`), from the capture to the spawn:
//! real captures through a fake `$SHELL`, and a real connection to a fake
//! local agent.
//!
//! The defect this guards against: after a capture that timed out, the
//! driver was left to start the agent through `$SHELL -ils`. That ran the rc
//! files that had just taken longer than the capture timeout a second time,
//! now inside the agent's `initialize` timeout, so the session failed, and
//! its retry with it.

use super::*;
use crate::session_runner::connection_turn::{run_connection_turn, ConnectionTurnRequest};
use crate::session_runner::launch_env::AgentEnv;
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
    let shell = write_fake_shell(shell);
    let cache = ShellEnvCache::with_shell_and_ttl(shell.to_path_buf(), Duration::from_secs(3600))
        .with_home(scratch)
        .with_capture_timeouts(CaptureTimeouts {
            shell: Duration::from_secs(1),
            group: Duration::from_secs(2),
            retry_after: Duration::from_secs(600),
        });
    (cache, shell)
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

    let waited_out = runtime.block_on(AgentEnv::resolve(&cache, &dir, &home_env(), SESSION));
    assert_eq!(waited_out, AgentEnv::HomeFallback(home_env()));

    let behind_the_mark = runtime.block_on(AgentEnv::resolve(&cache, &dir, &home_env(), SESSION));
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

    let env = runtime().block_on(AgentEnv::resolve(&cache, &dir, &home_env(), SESSION));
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

    let env = runtime().block_on(AgentEnv::resolve(&cache, &dir, &home_env(), SESSION));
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

/// End to end: a session whose capture timed out connects to its agent,
/// which was spawned directly with home's env and the session start's
/// additions to it. A whole turn, setup included, fits in a setup timeout
/// that an rc file as slow as the capture's would have used up.
#[test]
fn after_a_capture_timeout_the_agent_starts_directly_and_answers() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let (cache, _shell) = cache_with(HUNG_SHELL, scratch.path());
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
        let env = AgentEnv::resolve(&cache, &dir, &home_env(), &session.id).await;
        let driver = env
            .apply_to(fake_agent_driver(&log), shape)
            // Long enough for a `sh` agent forking `sed` per request with
            // many other tests running; far short of the hung shell's 30 s.
            .with_setup_step_timeout(Duration::from_secs(10));
        assert!(!driver.launches_through_login_shell());

        let store_trait: Arc<dyn acp_client::Store> = store.clone();
        let writer_trait: Arc<dyn acp_client::MessageWriter> = Arc::new(
            crate::agent::MessageWriter::new(session.id.clone(), Arc::clone(&store)),
        );
        let cancel = CancellationToken::new();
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

    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(result, Ok(AgentRunOutcome::Completed), "{log_text}");
    assert_eq!(
        log_text.lines().collect::<Vec<_>>(),
        vec!["ENV home yes"],
        "one agent process, started with home's env as the session shaped it"
    );
    let replies: Vec<String> = store
        .get_session_messages(&session.id)
        .expect("transcript")
        .into_iter()
        .filter(|message| message.role == MessageRole::Assistant)
        .map(|message| message.content)
        .collect();
    assert_eq!(replies, vec!["done"]);
}
