//! The startup restart end to end: real connections to a fake local agent go
//! through the runner's connection turn (`connection_turn`) and its
//! failed-connection decision (`StartupRestarts::after_turn`), the way
//! `start_session`'s turn loop runs them, against a real store.
//!
//! The defect this guards against: the decision matched the error text with
//! `starts_with`, but a setup timeout reaches the runner wrapped by the SDK
//! ("ACP protocol failed: Error { … data: Some(String(\"Timed out …\")) }").
//! No timeout was ever retried, and sessions whose agent would have answered
//! a second process at once ended in `error`.
//!
//! The retry of a timed-out setup waits first (`startup_backoff`). The loop
//! here sits that wait out through the runner's own
//! `StartupRestarts::wait_before`, shortened to [`RETRY_BACKOFF`], and the
//! last test stops a run in the middle of the full-length one.

use super::*;
use crate::session_runner::connection_turn::{run_connection_turn, ConnectionTurnRequest};
use crate::session_runner::startup_backoff::{BackoffEnd, RetryBackoff};
use crate::session_runner::startup_restart::{StartupRestart, StartupRestarts};

/// A local ACP agent in `sh`. Logs `SPAWN <pid>` to `$1` as it starts, and
/// which requests it answered. On its first spawn in mode `hang-first-new`,
/// and on every spawn in `hang-new`, it never answers `session/new`. In
/// `load-not-found` it refuses every `session/load` with -32002. In
/// `hang-first-effort` its `session/new` offers a model and an effort option
/// ([`CONFIG_OPTIONS`]); it accepts every model selection, and never answers
/// the effort selection on its first spawn. A prompt is answered with one
/// text chunk. Request ids are the SDK's UUID strings.
const FAKE_AGENT: &str = r#"
log=$1; mode=$2; options=$3
echo "SPAWN $$" >> "$log"
spawn=$(grep -c '^SPAWN' "$log")
reply() { printf '{"jsonrpc":"2.0","id":"%s","result":%s}\n' "$1" "$2"; }
fail() { printf '{"jsonrpc":"2.0","id":"%s","error":%s}\n' "$1" "$2"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^.*"id":"\([^"]*\)".*$/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      reply "$id" '{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}' ;;
    *'"method":"session/new"'*)
      if [ "$mode" = hang-new ] || { [ "$mode" = hang-first-new ] && [ "$spawn" = 1 ]; }; then
        echo "HUNG $$" >> "$log"; continue
      fi
      echo "NEW $$" >> "$log"
      if [ "$mode" = hang-first-effort ]; then
        reply "$id" "{\"sessionId\":\"sess-$$\",\"configOptions\":$options}"
      else
        reply "$id" "{\"sessionId\":\"sess-$$\"}"
      fi ;;
    *'"configId":"effort"'*)
      if [ "$spawn" = 1 ]; then
        echo "HUNG $$" >> "$log"; continue
      fi
      echo "EFFORT $$" >> "$log"
      reply "$id" "{\"configOptions\":$options}" ;;
    *'"method":"session/set_config_option"'*)
      echo "MODEL $$" >> "$log"
      reply "$id" "{\"configOptions\":$options}" ;;
    *'"method":"session/load"'*)
      echo "LOAD $$" >> "$log"
      fail "$id" '{"code":-32002,"message":"Resource not found"}' ;;
    *'"method":"session/prompt"'*)
      echo "PROMPT $$" >> "$log"
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}\n' "$$"
      reply "$id" '{"stopReason":"end_turn"}' ;;
  esac
done
"#;

const PROMPT: &str = "do the thing";

/// What the fake offers in `hang-first-effort`: a model list without the
/// model [`config_selections`] asks for (only its renamed successor), and
/// an effort.
const CONFIG_OPTIONS: &str = r#"[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"opus[1m]","options":[{"value":"claude-fable-5-1[1m]","name":"Fable"},{"value":"opus[1m]","name":"Opus"}]},{"id":"effort","name":"Effort","category":"thought_level","type":"select","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]"#;

/// A model the fake no longer lists under that id, so setup substitutes its
/// successor and announces it, then an effort.
fn config_selections() -> Vec<acp_client::AcpSessionConfigOptionSelection> {
    use agent_client_protocol::schema::v1::SessionConfigOptionCategory;
    vec![
        acp_client::AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-fable-5[1m]".to_string(),
        },
        acp_client::AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::ThoughtLevel,
            config_id: "effort".to_string(),
            value_id: "high".to_string(),
        },
    ]
}

fn log_path(mode: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "staged-startup-restart-{}-{mode}-{nanos}.log",
        std::process::id()
    ))
}

/// The wait before a retry in these runs, unless a test asks for another:
/// long enough to tell from none, short enough to sit through.
const RETRY_BACKOFF: RetryBackoff = RetryBackoff {
    min: Duration::from_millis(300),
    max: Duration::from_millis(600),
};

fn fake_agent_driver(log: &std::path::Path, mode: &str) -> AcpDriver {
    AcpDriver::from_agent(&acp_client::AcpAgent {
        binary_path: PathBuf::from("/bin/sh"),
        acp_args: vec![
            "-c".to_string(),
            FAKE_AGENT.to_string(),
            "fake-agent".to_string(),
            log.display().to_string(),
            mode.to_string(),
            CONFIG_OPTIONS.to_string(),
        ],
        label: "Fake".to_string(),
    })
    // Spawned directly, not through the user's login shell.
    .with_env_snapshot(vec![("PATH".to_string(), "/usr/bin:/bin".to_string())])
    // A setup step's 90s, shortened so the first spawn times out quickly,
    // but long enough for a step that does answer: a `sh` agent forking
    // `sed` per request, and the store's write queue for the agent session
    // id, with many other tests running.
    .with_setup_step_timeout(Duration::from_secs(2))
}

struct Run {
    result: Result<AgentRunOutcome, String>,
    /// Each failed connection's start-over decision, in order.
    decisions: Vec<Option<StartupRestart>>,
    /// How the wait before each start over ended, and how long it took.
    waits: Vec<(BackoffEnd, Duration)>,
    /// The fake's log: what each spawned process did.
    log: String,
}

impl Run {
    /// The pid of each agent process spawned, in order.
    fn spawned(&self) -> Vec<&str> {
        self.lines("SPAWN")
    }

    /// The pids that logged `event`, in order.
    fn lines(&self, event: &str) -> Vec<&str> {
        self.log
            .lines()
            .filter_map(|line| line.strip_prefix(event)?.strip_prefix(' '))
            .collect()
    }
}

/// The turn loop of `start_session`, cut down to what a startup restart
/// touches: the prompt row is stored once, before the loop; each pass makes
/// one connection on a fresh writer, waits for the store's queue, and asks
/// the runner's own decision whether to start over, then sits out the
/// runner's own wait before it does. The writer's config fallback notices go
/// through [`StartupRestarts`] exactly as the runner's do.
struct TurnLoop<'a> {
    /// The fake agent's mode; see [`FAKE_AGENT`].
    mode: &'a str,
    /// Where the fake logs. Removed when the run ends.
    log: PathBuf,
    stored_agent_session_id: Option<&'a str>,
    config_options: &'a [acp_client::AcpSessionConfigOptionSelection],
    retry_backoff: RetryBackoff,
    /// The gate the agent is launched through; the driver's own when `None`.
    setup_gate: Option<Arc<acp_client::SetupGate>>,
    /// The session's Stop.
    stop: CancellationToken,
    /// Told as each wait before a start over begins.
    waiting: Option<std::sync::mpsc::Sender<()>>,
}

impl<'a> TurnLoop<'a> {
    fn new(mode: &'a str) -> Self {
        Self {
            mode,
            log: log_path(mode),
            stored_agent_session_id: None,
            config_options: &[],
            retry_backoff: RETRY_BACKOFF,
            setup_gate: None,
            stop: CancellationToken::new(),
            waiting: None,
        }
    }

    fn run(self, store: &Arc<Store>, session_id: &str) -> Run {
        store
            .add_session_message_with_images(session_id, MessageRole::User, PROMPT, &[])
            .expect("prompt row");
        let mut driver = fake_agent_driver(&self.log, self.mode);
        if let Some(gate) = &self.setup_gate {
            driver = driver.with_setup_gate(Arc::clone(gate));
        }
        let config_options = self.config_options;
        let stop = &self.stop;
        let waiting = &self.waiting;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let local = tokio::task::LocalSet::new();
        let (result, decisions, waits) = local.block_on(&runtime, async {
            let mut agent_session_id = self.stored_agent_session_id.map(str::to_string);
            let mut startup_restarts =
                StartupRestarts::for_driver(&driver).with_retry_backoff(self.retry_backoff);
            let mut decisions = Vec::new();
            let mut waits = Vec::new();
            loop {
                assert!(decisions.len() < 4, "the run keeps starting over");
                let writer = Arc::new(startup_restarts.connection_writer(session_id, store));
                let store_trait: Arc<dyn acp_client::Store> = store.clone();
                let writer_trait: Arc<dyn acp_client::MessageWriter> = writer;
                // The connection observes a child of the session's token,
                // as the runner's does.
                let cancel = stop.child_token();
                let turn = tokio::time::timeout(
                    Duration::from_secs(30),
                    run_connection_turn(
                        &driver,
                        ConnectionTurnRequest {
                            session_id,
                            working_dir: &std::env::temp_dir(),
                            store: &store_trait,
                            writer: &writer_trait,
                            cancel: &cancel,
                            agent_session_id: agent_session_id.as_deref(),
                            config_options,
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
                let setup_failure = turn.setup_failure();
                let turn_result = turn.result;
                if turn_result.is_ok() {
                    return (turn_result, decisions, waits);
                }
                let restart = startup_restarts.after_turn(
                    session_id,
                    &turn_result,
                    setup_failure,
                    stop.is_cancelled(),
                    &mut agent_session_id,
                    store,
                );
                decisions.push(restart);
                let Some(restart) = restart else {
                    return (turn_result, decisions, waits);
                };
                if let Some(waiting) = waiting {
                    let _ = waiting.send(());
                }
                let waiting_since = std::time::Instant::now();
                let end = startup_restarts
                    .wait_before(restart, session_id, stop)
                    .await;
                waits.push((end, waiting_since.elapsed()));
                if end == BackoffEnd::Stopped {
                    return (Ok(AgentRunOutcome::Cancelled), decisions, waits);
                }
            }
        });
        let log_text = std::fs::read_to_string(&self.log).unwrap_or_default();
        let _ = std::fs::remove_file(&self.log);
        Run {
            result,
            decisions,
            waits,
            log: log_text,
        }
    }
}

fn run_turn_loop(
    store: &Arc<Store>,
    session_id: &str,
    mode: &str,
    stored_agent_session_id: Option<&str>,
) -> Run {
    run_turn_loop_with_config(store, session_id, mode, stored_agent_session_id, &[])
}

fn run_turn_loop_with_config(
    store: &Arc<Store>,
    session_id: &str,
    mode: &str,
    stored_agent_session_id: Option<&str>,
    config_options: &[acp_client::AcpSessionConfigOptionSelection],
) -> Run {
    TurnLoop {
        stored_agent_session_id,
        config_options,
        ..TurnLoop::new(mode)
    }
    .run(store, session_id)
}

fn new_session(store: &Store) -> String {
    let session = crate::store::Session::new_running(PROMPT, std::path::Path::new("/tmp"));
    store.create_session(&session).expect("create session");
    session.id
}

/// The rows of `session_id` with `role`, by content.
fn rows(store: &Store, session_id: &str, role: MessageRole) -> Vec<String> {
    store
        .get_session_messages(session_id)
        .expect("transcript")
        .into_iter()
        .filter(|message| message.role == role)
        .map(|message| message.content)
        .collect()
}

#[test]
fn a_timed_out_setup_is_retried_once_on_a_fresh_process() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);

    let run = run_turn_loop(&store, &session_id, "hang-first-new", None);

    assert_eq!(run.result, Ok(AgentRunOutcome::Completed), "{}", run.log);
    assert_eq!(
        run.decisions,
        vec![Some(StartupRestart::RetryTimedOutSetup)],
        "{}",
        run.log
    );
    let spawned = run.spawned();
    assert_eq!(spawned.len(), 2, "one retry: {}", run.log);
    assert_ne!(spawned[0], spawned[1], "on a fresh process: {}", run.log);
    // The retry came after the backoff, not at once.
    assert_eq!(run.waits.len(), 1, "{:?}", run.waits);
    let (end, waited) = run.waits[0];
    assert_eq!(end, BackoffEnd::Elapsed);
    assert!(waited >= RETRY_BACKOFF.min, "waited {waited:?}");
    assert_eq!(run.lines("HUNG"), vec![spawned[0]], "{}", run.log);
    // Only the retry's process got the prompt.
    assert_eq!(run.lines("PROMPT"), vec![spawned[1]], "{}", run.log);
    // The prompt row is the one stored before the loop; the retry wrote no
    // second one.
    assert_eq!(rows(&store, &session_id, MessageRole::User), vec![PROMPT]);
    assert_eq!(
        rows(&store, &session_id, MessageRole::Assistant),
        vec!["done"]
    );
    // The timed-out setup stored no agent session id; the retry's did.
    let session = store.get_session(&session_id).unwrap().unwrap();
    assert_eq!(
        session.agent_id.as_deref(),
        Some(format!("sess-{}", spawned[1]).as_str())
    );
}

/// The config fallback notices in `session_id`'s transcript.
fn fallback_notices(store: &Store, session_id: &str) -> Vec<String> {
    store
        .get_session_messages(session_id)
        .expect("transcript")
        .into_iter()
        .filter(|message| {
            message.acp.acp_event_kind.as_deref()
                == Some(crate::agent::writer::CONFIG_OPTION_FALLBACK_EVENT)
        })
        .map(|message| message.content)
        .collect()
}

/// The first attempt gets as far as substituting the model, and says so in
/// the transcript, before its effort selection stalls. The retry substitutes
/// the same model again and must not say it a second time: the notices the
/// first connection showed reach the retry's writer through
/// `StartupRestarts`.
#[test]
fn a_retry_does_not_repeat_the_first_attempts_fallback_notice() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);

    let run = run_turn_loop_with_config(
        &store,
        &session_id,
        "hang-first-effort",
        None,
        &config_selections(),
    );

    assert_eq!(run.result, Ok(AgentRunOutcome::Completed), "{}", run.log);
    assert_eq!(
        run.decisions,
        vec![Some(StartupRestart::RetryTimedOutSetup)],
        "{}",
        run.log
    );
    let spawned = run.spawned();
    assert_eq!(spawned.len(), 2, "one retry: {}", run.log);
    // Both attempts had the substitute accepted, which is when the notice
    // is announced; only the first one's effort selection stalled.
    assert_eq!(run.lines("MODEL"), spawned, "{}", run.log);
    assert_eq!(run.lines("HUNG"), vec![spawned[0]], "{}", run.log);
    assert_eq!(run.lines("EFFORT"), vec![spawned[1]], "{}", run.log);
    assert_eq!(run.lines("PROMPT"), vec![spawned[1]], "{}", run.log);
    assert_eq!(
        fallback_notices(&store, &session_id),
        vec![
            "Selected model claude-fable-5[1m] was not available, falling back to \
             claude-fable-5-1[1m] (Fable)."
        ],
        "{}",
        run.log
    );
    assert_eq!(rows(&store, &session_id, MessageRole::User), vec![PROMPT]);
}

/// A connection that was not started over shares nothing with the one
/// before it: the set a restart carried is handed out once.
#[test]
fn only_the_connection_after_a_restart_inherits_shown_notices() {
    let store = Store::in_memory().expect("store");
    let session_id = new_session(&store);
    let mut restarts = StartupRestarts::default();

    // A turn that completed, or failed without a restart, carries nothing.
    for (result, setup_failure) in [
        (Ok(AgentRunOutcome::Completed), None),
        (Err("the agent crashed".to_string()), None),
    ] {
        let shown = restarts.take_shown_config_fallbacks();
        shown.lock().unwrap().insert("notice".to_string());
        let restart = restarts.after_turn(
            &session_id,
            &result,
            setup_failure,
            false,
            &mut None,
            &store,
        );
        assert_eq!(restart, None);
    }
    assert!(restarts
        .take_shown_config_fallbacks()
        .lock()
        .unwrap()
        .is_empty());

    let first = restarts.take_shown_config_fallbacks();
    first.lock().unwrap().insert("notice".to_string());
    let restart = restarts.after_turn(
        &session_id,
        &Err("timed out".to_string()),
        Some(acp_client::SetupFailure::TimedOut),
        false,
        &mut None,
        &store,
    );
    assert_eq!(restart, Some(StartupRestart::RetryTimedOutSetup));
    let retry = restarts.take_shown_config_fallbacks();
    assert!(Arc::ptr_eq(&first, &retry));
    assert!(retry.lock().unwrap().contains("notice"));
    // The connection after the retry starts empty again.
    assert!(restarts
        .take_shown_config_fallbacks()
        .lock()
        .unwrap()
        .is_empty());
}

#[test]
fn a_second_setup_timeout_is_the_runs_error() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);

    let run = run_turn_loop(&store, &session_id, "hang-new", None);

    let error = run.result.clone().expect_err("every session/new hangs");
    assert!(
        error.contains("Timed out waiting for ACP protocol startup: session/new did not answer"),
        "{error}"
    );
    assert_eq!(
        run.decisions,
        vec![Some(StartupRestart::RetryTimedOutSetup), None],
        "{}",
        run.log
    );
    assert_eq!(run.spawned().len(), 2, "{}", run.log);
    // One wait, before the one retry; the second timeout ends the run at
    // once.
    assert_eq!(run.waits.len(), 1, "{:?}", run.waits);
    assert!(run.lines("PROMPT").is_empty(), "{}", run.log);
    assert_eq!(rows(&store, &session_id, MessageRole::User), vec![PROMPT]);
    let session = store.get_session(&session_id).unwrap().unwrap();
    assert_eq!(session.agent_id, None);
}

/// The same wrapping hid the agent refusing a stored id that it never kept:
/// the run starts a fresh agent session on a new process, with the same
/// prompt row.
#[test]
fn a_refused_load_with_no_agent_output_starts_fresh_once() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);
    store
        .set_agent_session_id(&session_id, "never-prompted")
        .expect("stored id");

    let run = run_turn_loop(
        &store,
        &session_id,
        "load-not-found",
        Some("never-prompted"),
    );

    assert_eq!(run.result, Ok(AgentRunOutcome::Completed), "{}", run.log);
    assert_eq!(
        run.decisions,
        vec![Some(StartupRestart::StartFresh)],
        "{}",
        run.log
    );
    let spawned = run.spawned();
    assert_eq!(spawned.len(), 2, "{}", run.log);
    assert_eq!(run.lines("LOAD"), vec![spawned[0]], "{}", run.log);
    assert_eq!(run.lines("NEW"), vec![spawned[1]], "{}", run.log);
    assert_eq!(run.lines("PROMPT"), vec![spawned[1]], "{}", run.log);
    assert_eq!(rows(&store, &session_id, MessageRole::User), vec![PROMPT]);
    let session = store.get_session(&session_id).unwrap().unwrap();
    assert_eq!(
        session.agent_id.as_deref(),
        Some(format!("sess-{}", spawned[1]).as_str())
    );
}

/// How many agent processes have logged a spawn to `log` so far.
fn spawns_so_far(log: &std::path::Path) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("SPAWN"))
        .count()
}

/// A run waiting to retry holds no setup slot and no agent: through a gate
/// that admits one setup at a time, another session launches and finishes
/// its turn meanwhile. Stopped there, the run ends cancelled without sitting
/// the wait out, and its retry is never launched.
#[test]
fn a_run_stopped_while_it_waits_to_retry_holds_no_slot_and_launches_nothing_more() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);
    let other_session_id = new_session(&store);
    let gate = acp_client::SetupGate::new(1);
    let stop = CancellationToken::new();
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    // The wait the app uses: half a minute at the least, which the test
    // never sits through unless the Stop fails to end it.
    let turn_loop = TurnLoop {
        retry_backoff: RetryBackoff::DEFAULT,
        setup_gate: Some(Arc::clone(&gate)),
        stop: stop.clone(),
        waiting: Some(waiting_tx),
        ..TurnLoop::new("hang-first-new")
    };
    let log = turn_loop.log.clone();
    let waiting_run = std::thread::spawn({
        let store = Arc::clone(&store);
        let session_id = session_id.clone();
        move || turn_loop.run(&store, &session_id)
    });
    waiting_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the first setup times out and the run waits to retry");

    // The slot the timed-out setup held is back, and stays back for the
    // whole wait: the gate's only one goes to another session.
    assert_eq!(gate.in_setup(), 0);
    let other = TurnLoop {
        setup_gate: Some(Arc::clone(&gate)),
        ..TurnLoop::new("answer")
    }
    .run(&store, &other_session_id);
    assert_eq!(
        other.result,
        Ok(AgentRunOutcome::Completed),
        "{}",
        other.log
    );
    assert_eq!(other.spawned().len(), 1, "{}", other.log);
    assert!(other.decisions.is_empty(), "{:?}", other.decisions);

    // Still waiting, with nothing launched beyond the agent that timed out.
    assert!(!waiting_run.is_finished());
    assert_eq!(spawns_so_far(&log), 1);

    stop.cancel();
    let run = waiting_run.join().expect("the waiting run ends");

    assert_eq!(run.result, Ok(AgentRunOutcome::Cancelled), "{}", run.log);
    assert_eq!(
        run.decisions,
        vec![Some(StartupRestart::RetryTimedOutSetup)],
        "{}",
        run.log
    );
    assert_eq!(run.waits.len(), 1, "{:?}", run.waits);
    let (end, waited) = run.waits[0];
    assert_eq!(end, BackoffEnd::Stopped);
    assert!(waited < RetryBackoff::DEFAULT.min, "waited {waited:?}");
    assert_eq!(run.spawned().len(), 1, "no retry: {}", run.log);
    assert!(run.lines("PROMPT").is_empty(), "{}", run.log);
    assert_eq!(gate.in_setup(), 0);
    assert_eq!(gate.waiting(), 0);
}

/// An agent started through the user's login shell that times out is the
/// run's error on the first timeout: no wait, and no second shell.
#[test]
fn a_setup_timeout_through_the_login_shell_is_the_runs_error() {
    let store = Store::in_memory().expect("store");
    let session_id = new_session(&store);
    // A local driver given no env starts its agent through the login shell.
    let driver = AcpDriver::from_agent(&acp_client::AcpAgent {
        binary_path: PathBuf::from("/bin/sh"),
        acp_args: Vec::new(),
        label: "Fake".to_string(),
    });
    assert!(driver.launches_through_login_shell());
    let mut restarts = StartupRestarts::for_driver(&driver);

    let restart = restarts.after_turn(
        &session_id,
        &Err("timed out".to_string()),
        Some(acp_client::SetupFailure::TimedOut),
        false,
        &mut None,
        &store,
    );

    assert_eq!(restart, None);
    // Nothing is carried to a next connection either.
    assert!(restarts
        .take_shown_config_fallbacks()
        .lock()
        .unwrap()
        .is_empty());
}
