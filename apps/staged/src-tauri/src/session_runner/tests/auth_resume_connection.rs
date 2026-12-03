//! The resume after `auth_required` end to end: real connections to a fake
//! local agent go through the runner's connection turn (`connection_turn`)
//! and its resume decision, wait, confirmation and prompt row
//! (`auth_resume::AuthResumes`), the way `start_session`'s turn loop runs
//! them, against a real store.
//!
//! What a unit test of the decision cannot show: that the driver's flag and
//! the prompt error the writer stores really are what a refused prompt
//! leaves behind, that a tool call the agent made is what puts the turn
//! under way, and what shows another session's credential works, that the
//! resume loads the agent's session on a fresh process and sends the resume
//! prompt, and that a resume that is not confirmed, or a second refusal,
//! ends the run with the message the first refusal would have.

use super::*;
use crate::session_runner::auth_resume::{
    Asking, AuthResume, AuthResumes, Confirmed, EndedTurn, AUTH_RESUME_PROMPT,
};
use crate::session_runner::connection_turn::{run_connection_turn, ConnectionTurnRequest};
use crate::session_runner::startup_backoff::{BackoffEnd, RetryBackoff};

/// A local ACP agent in `sh`. Logs `SPAWN <pid>` to `$1` as it starts, and
/// which requests it answered. `session/new` and `session/load` both answer
/// for session `sess-1`. What it does with a prompt depends on mode `$2`:
///
/// - `answer`: one text chunk, then `end_turn`.
/// - `refuse-first`: on its first spawn it makes a tool call and then
///   answers the prompt with ACP `auth_required`; later spawns answer.
/// - `refuse-always`: every spawn makes a tool call and refuses.
/// - `refuse-when-told`: an agent that is signed out part-way through its
///   turn. Its first spawn makes a tool call, waits (a minute at most) for
///   the file `$1.go` to exist, and refuses. Later spawns refuse at once,
///   as a fresh agent with no credential does.
/// - `blip`: an agent whose credential fails for a moment. Its first spawn
///   is `refuse-when-told`'s; later spawns make a tool call and answer.
/// - `late-answer`: an agent whose response was on its way when the
///   credential went. As `refuse-when-told`, but told to go it makes a
///   second tool call first, and refuses once `$1.go2` exists.
/// - `refuse-at-once`: every spawn refuses with nothing done first.
/// - `refuse-load`: an agent that checks its credential during setup. Its
///   first spawn is `refuse-when-told`'s; later spawns answer
///   `session/load` with `auth_required`, logged `LOADREFUSED`, and are
///   never sent a prompt.
/// - `error-once`: an agent whose provider fails once for a reason that is
///   not the credential. Its first spawn is `refuse-when-told`'s. The
///   first later spawn of any session to be sent a prompt (the first to
///   make the directory `$3`) answers it with an internal error, logged
///   `ERRORED`; every one after that makes a tool call and answers.
///
/// A prompt that carries the resume prompt is logged `RESUMED`, any other
/// `PROMPT`. Request ids are the SDK's UUID strings.
const FAKE_AGENT: &str = r#"
log=$1; mode=$2; once=$3
echo "SPAWN $$" >> "$log"
spawn=$(grep -c '^SPAWN' "$log")
reply() { printf '{"jsonrpc":"2.0","id":"%s","result":%s}\n' "$1" "$2"; }
fail() { printf '{"jsonrpc":"2.0","id":"%s","error":%s}\n' "$1" "$2"; }
update() { printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":%s}}\n' "$1"; }
tool_call() { update "{\"sessionUpdate\":\"tool_call\",\"toolCallId\":\"tool-$$-$1\",\"title\":\"Run the tests\",\"status\":\"pending\"}"; }
told() {
  polls=0
  while [ ! -e "$1" ] && [ "$polls" -lt 1200 ]; do
    sleep 0.05
    polls=$((polls + 1))
  done
}
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^.*"id":"\([^"]*\)".*$/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      reply "$id" '{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}' ;;
    *'"method":"session/new"'*)
      echo "NEW $$" >> "$log"
      reply "$id" '{"sessionId":"sess-1"}' ;;
    *'"method":"session/load"'*)
      echo "LOAD $$" >> "$log"
      if [ "$mode" = refuse-load ] && [ "$spawn" != 1 ]; then
        echo "LOADREFUSED $$" >> "$log"
        fail "$id" '{"code":-32000,"message":"Authentication required"}'
      else
        reply "$id" '{}'
      fi ;;
    *'"method":"session/prompt"'*)
      case "$line" in
        *'cut off by an authentication error'*) echo "RESUMED $$" >> "$log" ;;
        *) echo "PROMPT $$" >> "$log" ;;
      esac
      refuse=no
      case "$mode" in
        refuse-always|refuse-when-told|late-answer|refuse-at-once|refuse-load) refuse=yes ;;
        refuse-first|blip|error-once) [ "$spawn" = 1 ] && refuse=yes ;;
      esac
      if [ "$refuse" = yes ]; then
        case "$mode" in
          refuse-first|refuse-always) tool_call 1 ;;
          refuse-when-told|blip|late-answer|refuse-load|error-once)
            if [ "$spawn" = 1 ]; then
              tool_call 1
              told "$log.go"
              if [ "$mode" = late-answer ]; then
                tool_call 2
                told "$log.go2"
              fi
            fi ;;
        esac
        echo "REFUSED $$" >> "$log"
        fail "$id" '{"code":-32000,"message":"Authentication required"}'
      elif [ "$mode" = error-once ] && mkdir "$once" 2>/dev/null; then
        echo "ERRORED $$" >> "$log"
        fail "$id" '{"code":-32603,"message":"Internal error","data":"the model fell over"}'
      else
        case "$mode" in blip|error-once) tool_call 1 ;; esac
        update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}'
        reply "$id" '{"stopReason":"end_turn"}'
      fi ;;
  esac
done
"#;

const PROMPT: &str = "do the thing";

/// What the row of a session whose agent refuses its prompt has always
/// shown: the driver's sentence, its last period trimmed by
/// `innermost_error_sentence`.
const AUTH_ERROR: &str =
    "ACP authentication is required to run the prompt. Sign this agent in, then retry";

/// The wait before a resume in these runs, unless a test asks for another:
/// long enough to tell from none, short enough to sit through.
const BACKOFF: RetryBackoff = RetryBackoff {
    min: Duration::from_millis(300),
    max: Duration::from_millis(600),
};

/// How a confirmation asks in these runs, unless a test asks otherwise:
/// often, and for long enough that a probe's fresh agent has started and
/// been answered on a busy machine well before the time runs out.
const ASKING: Asking = Asking {
    every: Duration::from_millis(50),
    within: Duration::from_secs(60),
    last_read: Duration::from_secs(5),
};

fn log_path(mode: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "staged-auth-resume-{}-{mode}-{nanos}.log",
        std::process::id()
    ))
}

/// The directory the `error-once` agents of this process share: whichever
/// makes it is the one whose prompt fails. One test at a time uses a mode,
/// and removes the directory before and after.
fn once_marker(mode: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "staged-auth-resume-{}-{mode}.once",
        std::process::id()
    ))
}

/// The fake agent, started by `shell`: `/bin/sh`, or a launcher of the
/// test's that a later spawn may find gone ([`launcher`]).
fn fake_agent_driver(shell: &std::path::Path, log: &std::path::Path, mode: &str) -> AcpDriver {
    AcpDriver::from_agent(&acp_client::AcpAgent {
        binary_path: shell.to_path_buf(),
        acp_args: vec![
            "-c".to_string(),
            FAKE_AGENT.to_string(),
            "fake-agent".to_string(),
            log.display().to_string(),
            mode.to_string(),
            once_marker(mode).display().to_string(),
        ],
        label: "Fake".to_string(),
    })
    // Spawned directly, not through the user's login shell.
    .with_env_snapshot(vec![("PATH".to_string(), "/usr/bin:/bin".to_string())])
}

struct Run {
    result: Result<AgentRunOutcome, String>,
    /// Each failed connection's resume decision, in order.
    decisions: Vec<Option<AuthResume>>,
    /// How the wait before each resume ended, and how long it took.
    waits: Vec<(BackoffEnd, Duration)>,
    /// How the confirmation of each resume whose wait ran out ended.
    confirmed: Vec<Confirmed>,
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

/// The turn loop of `start_session`, cut down to what a resume after
/// `auth_required` touches: the prompt row is stored once, before the loop;
/// each pass makes one connection on a fresh writer, waits for the store's
/// queue, and asks the runner's own decision whether to resume, with the
/// settle's `prompt_failed` and the times the connection began and ended; a
/// resume sits out the runner's own wait, asks the runner's own confirmation
/// and, if that agrees, stores the runner's prompt row and connects again to
/// load the agent session the decision named. A resume that is not confirmed
/// ends the run with the turn's error, and one stopped while it asked ends
/// the run cancelled.
struct TurnLoop<'a> {
    /// The fake agent's mode; see [`FAKE_AGENT`].
    mode: &'a str,
    /// Where the fake logs. Removed when the run ends.
    log: PathBuf,
    backoff: RetryBackoff,
    asking: Asking,
    /// The gate the agent is launched through; the driver's own when `None`.
    setup_gate: Option<Arc<acp_client::SetupGate>>,
    /// The session's Stop.
    stop: CancellationToken,
    /// Told as each wait before a resume begins.
    waiting: Option<std::sync::mpsc::Sender<()>>,
    /// Whether this process has a run for another session (the registry's
    /// answer, which these runs have no registry to give).
    others_run: bool,
    /// A session whose agent makes a tool call as each wait begins: one the
    /// agent's provider goes on answering after this run's turn failed.
    answered_meanwhile: Option<String>,
    /// Waited on between the wait and the confirmation, when a test has
    /// something to put in the store before the run first asks.
    before_asking: Option<std::sync::mpsc::Receiver<()>>,
    /// What starts the agent in place of `/bin/sh` ([`launcher`]): a file
    /// the test can take away, so that the next agent cannot be spawned.
    launcher: Option<PathBuf>,
    /// Whether a run that fails writes its row's end, as the runner does
    /// when its loop returns ([`end_failed_row`]). The other sessions read
    /// a failed run off its row, so a test of what they make of one needs
    /// it there; the rest leave their rows `running`.
    ends_its_row: bool,
}

impl<'a> TurnLoop<'a> {
    fn new(mode: &'a str) -> Self {
        Self {
            mode,
            log: log_path(mode),
            backoff: BACKOFF,
            asking: ASKING,
            setup_gate: None,
            stop: CancellationToken::new(),
            waiting: None,
            others_run: true,
            answered_meanwhile: None,
            before_asking: None,
            launcher: None,
            ends_its_row: false,
        }
    }

    /// The loop for a run whose agent's credential goes on working for
    /// `other_session_id`, which shows it during the run's wait.
    fn beside_a_working_session(mode: &'a str, other_session_id: &str) -> Self {
        Self {
            answered_meanwhile: Some(other_session_id.to_string()),
            ..Self::new(mode)
        }
    }

    fn run(self, store: &Arc<Store>, session_id: &str) -> Run {
        store
            .add_session_message_with_images(session_id, MessageRole::User, PROMPT, &[])
            .expect("prompt row");
        let shell = self
            .launcher
            .clone()
            .unwrap_or_else(|| PathBuf::from("/bin/sh"));
        let mut driver = fake_agent_driver(&shell, &self.log, self.mode);
        if let Some(gate) = &self.setup_gate {
            driver = driver.with_setup_gate(Arc::clone(gate));
        }
        let stop = &self.stop;
        let waiting = &self.waiting;
        let others_run = self.others_run;
        let answered_meanwhile = &self.answered_meanwhile;
        let before_asking = &self.before_asking;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let local = tokio::task::LocalSet::new();
        let (result, decisions, waits, confirmed) = local.block_on(&runtime, async {
            let mut agent_session_id: Option<String> = None;
            let mut prompt = PROMPT.to_string();
            let mut auth_resumes = AuthResumes::for_run(false, None)
                .with_backoff(self.backoff)
                .with_asking(self.asking);
            let mut decisions = Vec::new();
            let mut waits = Vec::new();
            let mut confirmed = Vec::new();
            loop {
                assert!(decisions.len() < 4, "the run keeps resuming");
                let writer = Arc::new(MessageWriter::new(
                    session_id.to_string(),
                    Arc::clone(store),
                ));
                let store_trait: Arc<dyn acp_client::Store> = store.clone();
                let writer_trait: Arc<dyn acp_client::MessageWriter> = writer;
                // The connection observes a child of the session's token,
                // as the runner's does.
                let cancel = stop.child_token();
                let began_at = crate::store::now_timestamp();
                let turn = tokio::time::timeout(
                    Duration::from_secs(60),
                    run_connection_turn(
                        &driver,
                        ConnectionTurnRequest {
                            session_id,
                            working_dir: &std::env::temp_dir(),
                            store: &store_trait,
                            writer: &writer_trait,
                            cancel: &cancel,
                            agent_session_id: agent_session_id.as_deref(),
                            config_options: &[],
                            prompt: &prompt,
                            images: &[],
                        },
                        |_| {},
                        None::<std::future::Pending<()>>,
                        |()| {},
                    ),
                )
                .await
                .expect("the connection ends");
                let ended_at = crate::store::now_timestamp();
                store.flush_writes().await;
                let prompt_failed = turn
                    .settled
                    .as_ref()
                    .is_some_and(|settled| settled.prompt_failed);
                let turn_result = turn.result;
                if turn_result.is_ok() {
                    return (turn_result, decisions, waits, confirmed);
                }
                let resume = auth_resumes.after_turn(
                    store,
                    session_id,
                    EndedTurn {
                        result: &turn_result,
                        prompt_failed,
                        began_at,
                        ended_at,
                        ruled_out: stop.is_cancelled(),
                    },
                    |_| others_run,
                );
                decisions.push(resume.clone());
                let Some(resume) = resume else {
                    return (turn_result, decisions, waits, confirmed);
                };
                if let Some(waiting) = waiting {
                    let _ = waiting.send(());
                }
                if let Some(other_session_id) = answered_meanwhile {
                    store
                        .add_session_message(other_session_id, MessageRole::ToolCall, "List files")
                        .expect("the other session's tool call");
                }
                let waiting_since = std::time::Instant::now();
                let end = auth_resumes.wait_before(session_id, stop).await;
                waits.push((end, waiting_since.elapsed()));
                if end == BackoffEnd::Stopped {
                    return (Ok(AgentRunOutcome::Cancelled), decisions, waits, confirmed);
                }
                if let Some(before_asking) = before_asking {
                    before_asking
                        .recv_timeout(Duration::from_secs(60))
                        .expect("the test lets the run ask");
                }
                let resume_confirmed = auth_resumes
                    .confirm(store, session_id, &resume, |_| others_run, stop)
                    .await;
                confirmed.push(resume_confirmed);
                match resume_confirmed {
                    Confirmed::Resume { .. } => {}
                    Confirmed::Declined => return (turn_result, decisions, waits, confirmed),
                    Confirmed::Stopped => {
                        return (Ok(AgentRunOutcome::Cancelled), decisions, waits, confirmed);
                    }
                }
                prompt = auth_resumes
                    .store_prompt(store, session_id)
                    .expect("resume prompt row")
                    .to_string();
                agent_session_id = Some(resume.agent_session_id);
            }
        });
        if self.ends_its_row && result.is_err() {
            end_failed_row(store, session_id, &result);
        }
        let log_text = std::fs::read_to_string(&self.log).unwrap_or_default();
        let _ = std::fs::remove_file(&self.log);
        Run {
            result,
            decisions,
            waits,
            confirmed,
            log: log_text,
        }
    }
}

/// A `running` session of the fake's provider.
fn new_session(store: &Store) -> String {
    let session = crate::store::Session::new_running(PROMPT, std::path::Path::new("/tmp"))
        .with_provider("fake");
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

/// The message a failed run's row shows, as `finish_session_run` words it.
fn row_message(result: &Result<AgentRunOutcome, String>) -> String {
    let error = result.as_ref().expect_err("the run failed");
    innermost_error_sentence(error).unwrap_or_else(|| error.clone())
}

/// How a run that failed with `result` is recorded, by the decision
/// `finish_session_run` makes.
fn failed_run_status(
    store: &Store,
    session_id: &str,
    result: &Result<AgentRunOutcome, String>,
) -> &'static str {
    let session = store.get_session(session_id).expect("read").expect("row");
    failed_run::decide_failed_run(
        Some(&session),
        None,
        result.as_ref().expect_err("the run failed"),
        true,
        crate::store::now_timestamp(),
    )
    .status()
}

/// End the row of a run that failed with `result`, with the status and
/// message `finish_session_run` gives it.
fn end_failed_row(store: &Store, session_id: &str, result: &Result<AgentRunOutcome, String>) {
    let status = match failed_run_status(store, session_id, result) {
        "error" => crate::store::SessionStatus::Error,
        other => panic!("a failed run of the fake agent ends in error, not {other}"),
    };
    store
        .update_session_status(session_id, status, Some(&row_message(result)), None)
        .expect("the run's end is written");
}

/// A file that starts the fake agent as `/bin/sh` does, for a test to
/// remove: an agent spawned after that fails to start.
fn launcher(log: &std::path::Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = PathBuf::from(format!("{}.launcher", log.display()));
    std::fs::write(&path, "#!/bin/sh\nexec /bin/sh \"$@\"\n").expect("launcher");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("launcher mode");
    path
}

/// The agent refuses its prompt part-way through the turn while another
/// session of the same agent is running, and that session's agent goes on
/// making tool calls: the run waits, then loads the agent's session on a
/// fresh process, sends the resume prompt, and completes.
#[test]
fn a_clustered_mid_turn_auth_required_is_resumed_once_and_completes() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);
    let other_session_id = new_session(&store);

    let run = TurnLoop::beside_a_working_session("refuse-first", &other_session_id)
        .run(&store, &session_id);

    assert_eq!(run.result, Ok(AgentRunOutcome::Completed), "{}", run.log);
    let [Some(resume)] = run.decisions.as_slice() else {
        panic!("one resume decided: {:?}\n{}", run.decisions, run.log);
    };
    assert_eq!(resume.agent_session_id, "sess-1");
    assert_eq!(resume.provider, "fake");
    assert_eq!(resume.others_working, vec![other_session_id.clone()]);
    assert_eq!(
        run.confirmed,
        vec![Confirmed::Resume { probe: false }],
        "{}",
        run.log
    );
    let spawned = run.spawned();
    assert_eq!(spawned.len(), 2, "{}", run.log);
    // The first process took the prompt and refused it; the second loaded
    // the same agent session and got the resume prompt, nothing else.
    assert_eq!(run.lines("NEW"), vec![spawned[0]], "{}", run.log);
    assert_eq!(run.lines("PROMPT"), vec![spawned[0]], "{}", run.log);
    assert_eq!(run.lines("REFUSED"), vec![spawned[0]], "{}", run.log);
    assert_eq!(run.lines("LOAD"), vec![spawned[1]], "{}", run.log);
    assert_eq!(run.lines("RESUMED"), vec![spawned[1]], "{}", run.log);
    // The resume came after the wait.
    assert_eq!(run.waits.len(), 1, "{:?}", run.waits);
    let (end, waited) = run.waits[0];
    assert_eq!(end, BackoffEnd::Elapsed);
    assert!(waited >= BACKOFF.min, "waited {waited:?}");
    // The transcript: the turn's prompt, then the resume's.
    assert_eq!(
        rows(&store, &session_id, MessageRole::User),
        vec![PROMPT, AUTH_RESUME_PROMPT]
    );
    assert!(
        rows(&store, &session_id, MessageRole::Assistant).contains(&"done".to_string()),
        "the resumed turn's answer is stored"
    );
}

/// The second `auth_required` is the session's error: one resume, no third
/// agent, and the row gets the status and message a session that was never
/// resumed gets.
#[test]
fn a_second_auth_required_fails_the_session_with_the_same_message() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);
    let other_session_id = new_session(&store);

    let run = TurnLoop::beside_a_working_session("refuse-always", &other_session_id)
        .run(&store, &session_id);

    assert!(run.result.is_err(), "{}", run.log);
    assert_eq!(run.decisions.len(), 2, "{}", run.log);
    assert!(run.decisions[0].is_some(), "{}", run.log);
    assert_eq!(run.decisions[1], None, "{}", run.log);
    assert_eq!(
        run.confirmed,
        vec![Confirmed::Resume { probe: false }],
        "{}",
        run.log
    );
    assert_eq!(run.spawned().len(), 2, "{}", run.log);
    assert_eq!(run.lines("REFUSED").len(), 2, "{}", run.log);
    assert_eq!(run.waits.len(), 1, "{:?}", run.waits);
    assert_eq!(row_message(&run.result), AUTH_ERROR);
    assert_eq!(failed_run_status(&store, &session_id, &run.result), "error");

    // The session that is alone, and so never resumed, ends the same way.
    let alone = Arc::new(Store::in_memory().expect("store"));
    let alone_id = new_session(&alone);
    let unresumed = TurnLoop::new("refuse-always").run(&alone, &alone_id);
    assert_eq!(unresumed.decisions, vec![None], "{}", unresumed.log);
    assert_eq!(unresumed.spawned().len(), 1, "{}", unresumed.log);
    assert!(unresumed.waits.is_empty(), "{:?}", unresumed.waits);
    assert_eq!(row_message(&unresumed.result), row_message(&run.result));
    assert_eq!(
        failed_run_status(&alone, &alone_id, &unresumed.result),
        "error"
    );
    assert_eq!(rows(&alone, &alone_id, MessageRole::User), vec![PROMPT]);
}

/// A later run of a session that was resumed once is not resumed again: the
/// transcript remembers, across runs.
#[test]
fn a_session_resumed_in_an_earlier_run_is_not_resumed_again() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);
    let other_session_id = new_session(&store);
    let first = TurnLoop::beside_a_working_session("refuse-first", &other_session_id)
        .run(&store, &session_id);
    assert_eq!(
        first.result,
        Ok(AgentRunOutcome::Completed),
        "{}",
        first.log
    );

    let second = TurnLoop::beside_a_working_session("refuse-always", &other_session_id)
        .run(&store, &session_id);

    assert_eq!(second.decisions, vec![None], "{}", second.log);
    assert_eq!(second.spawned().len(), 1, "{}", second.log);
    assert!(second.waits.is_empty(), "{:?}", second.waits);
    assert_eq!(row_message(&second.result), AUTH_ERROR);
}

/// The clustering condition, on real connections: the same refusal with no
/// other session of the agent running, or with only rows no run stands
/// behind, fails at once.
#[test]
fn an_auth_required_outside_a_cluster_fails_at_once() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);

    let alone = TurnLoop::new("refuse-first").run(&store, &session_id);

    assert_eq!(alone.decisions, vec![None], "{}", alone.log);
    assert_eq!(alone.spawned().len(), 1, "{}", alone.log);
    assert_eq!(row_message(&alone.result), AUTH_ERROR);

    // Another row is `running`, but this process runs nothing for it.
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);
    new_session(&store);
    let stale = TurnLoop {
        others_run: false,
        ..TurnLoop::new("refuse-first")
    }
    .run(&store, &session_id);

    assert_eq!(stale.decisions, vec![None], "{}", stale.log);
    assert_eq!(stale.spawned().len(), 1, "{}", stale.log);
    assert_eq!(row_message(&stale.result), AUTH_ERROR);
}

/// An agent that refuses the prompt with nothing done in the turn is signed
/// out as far as anyone can tell: no wait, no resume, whatever else runs.
#[test]
fn an_auth_required_on_a_turns_first_request_fails_at_once() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);
    new_session(&store);

    let run = TurnLoop::new("refuse-at-once").run(&store, &session_id);

    assert_eq!(run.decisions, vec![None], "{}", run.log);
    assert_eq!(run.spawned().len(), 1, "{}", run.log);
    assert!(run.waits.is_empty(), "{:?}", run.waits);
    assert_eq!(row_message(&run.result), AUTH_ERROR);
    assert_eq!(rows(&store, &session_id, MessageRole::User), vec![PROMPT]);
}

/// Run a `mode` agent's turn for each of `sessions`, each on its own thread
/// as the app runs them, and refuse them together: every agent has made
/// its tool call before any is told to refuse, so each session's tool call
/// is older than the others' failures.
fn refused_together(store: &Arc<Store>, sessions: &[String], mode: &'static str) -> Vec<Run> {
    refused_together_as(store, sessions, mode, false)
}

/// [`refused_together`] with every run writing its row's end when it
/// fails, as the app's runs do. With `agent_goes`, each agent is started
/// through a launcher that is removed as the agents are told to refuse:
/// the agent has gone from the machine by the time a session is resumed,
/// and the resume's spawn fails.
fn refused_together_as(
    store: &Arc<Store>,
    sessions: &[String],
    mode: &'static str,
    agent_goes: bool,
) -> Vec<Run> {
    let ends_its_row = agent_goes || matches!(mode, "refuse-load" | "error-once");
    let loops: Vec<TurnLoop<'static>> = sessions
        .iter()
        .map(|_| {
            let turn_loop = TurnLoop::new(mode);
            TurnLoop {
                launcher: agent_goes.then(|| launcher(&turn_loop.log)),
                ends_its_row,
                ..turn_loop
            }
        })
        .collect();
    let launchers: Vec<PathBuf> = loops
        .iter()
        .filter_map(|turn_loop| turn_loop.launcher.clone())
        .collect();
    let told: Vec<PathBuf> = loops
        .iter()
        .map(|turn_loop| PathBuf::from(format!("{}.go", turn_loop.log.display())))
        .collect();
    let runs: Vec<_> = loops
        .into_iter()
        .zip(sessions)
        .map(|(turn_loop, session_id)| {
            let store = Arc::clone(store);
            let session_id = session_id.clone();
            std::thread::spawn(move || turn_loop.run(&store, &session_id))
        })
        .collect();

    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while sessions
        .iter()
        .any(|session_id| rows(store, session_id, MessageRole::ToolCall).is_empty())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "every agent makes its tool call"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // Every agent is running by now: it has made its tool call.
    for path in &launchers {
        std::fs::remove_file(path).expect("the agent goes");
    }
    for path in &told {
        std::fs::write(path, "").expect("tell the agent to refuse");
    }

    let runs: Vec<Run> = runs
        .into_iter()
        .map(|run| run.join().expect("the run ends"))
        .collect();
    for path in &told {
        let _ = std::fs::remove_file(path);
    }
    runs
}

/// A sign-out, as far as Staged can see one: two sessions of the agent are
/// mid-turn, each with a tool call behind it, and the agent then refuses
/// both. Each sees the other still `running` and waits, and neither makes a
/// request that could show the other anything. One of them, the one refused
/// first, is resumed to find out: its fresh agent is refused at once, and
/// that is its session's error. The other waited for that answer and fails
/// on it with no second agent, no resume prompt and its resume unspent. Two
/// sessions, one agent launch between them, and both rows end with the
/// refusal's own message and status.
#[test]
fn a_sign_out_of_every_session_together_starts_one_agent_to_find_out() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let sessions = [new_session(&store), new_session(&store)];

    let runs = refused_together(&store, &sessions, "refuse-when-told");

    for (run, session_id) in runs.iter().zip(&sessions) {
        // The refusal qualified, with the other session as its cluster,
        // and the wait was sat out.
        let Some(Some(resume)) = run.decisions.first() else {
            panic!("a resume decided: {:?}\n{}", run.decisions, run.log);
        };
        assert_eq!(resume.others_working.len(), 1, "{}", run.log);
        assert_ne!(&resume.others_working[0], session_id);
        assert_eq!(run.waits.len(), 1, "{:?}", run.waits);
        assert_eq!(run.waits[0].0, BackoffEnd::Elapsed);
        // Either way the session fails as one that was never held back
        // does.
        assert_eq!(row_message(&run.result), AUTH_ERROR);
        assert_eq!(failed_run_status(&store, session_id, &run.result), "error");
    }
    let (probes, followers): (Vec<_>, Vec<_>) = runs
        .iter()
        .zip(&sessions)
        .partition(|(run, _)| run.confirmed == vec![Confirmed::Resume { probe: true }]);
    let [(probe, probe_id)] = probes.as_slice() else {
        panic!(
            "one session finds out: {:?}",
            runs.iter().map(|run| &run.confirmed).collect::<Vec<_>>()
        );
    };
    let [(follower, follower_id)] = followers.as_slice() else {
        unreachable!("two runs");
    };

    // The probe: one fresh agent, which loaded the session, was sent the
    // resume prompt and refused it with nothing done. That second refusal
    // is not resumed.
    let spawned = probe.spawned();
    assert_eq!(spawned.len(), 2, "{}", probe.log);
    assert_eq!(probe.lines("LOAD"), vec![spawned[1]], "{}", probe.log);
    assert_eq!(probe.lines("RESUMED"), vec![spawned[1]], "{}", probe.log);
    assert_eq!(probe.lines("REFUSED"), spawned, "{}", probe.log);
    assert_eq!(probe.decisions.len(), 2, "{}", probe.log);
    assert_eq!(probe.decisions[1], None, "{}", probe.log);
    assert_eq!(
        rows(&store, probe_id, MessageRole::User),
        vec![PROMPT, AUTH_RESUME_PROMPT]
    );

    // The other: it was not confirmed, and started nothing.
    assert_eq!(
        follower.confirmed,
        vec![Confirmed::Declined],
        "{}",
        follower.log
    );
    assert_eq!(follower.spawned().len(), 1, "{}", follower.log);
    assert!(follower.lines("LOAD").is_empty(), "{}", follower.log);
    assert!(follower.lines("RESUMED").is_empty(), "{}", follower.log);
    assert_eq!(rows(&store, follower_id, MessageRole::User), vec![PROMPT]);
    assert!(!store
        .session_has_user_message(follower_id, AUTH_RESUME_PROMPT)
        .expect("read"));
}

/// What three sessions refused together cost when the probe's fresh agent
/// is refused before it is sent a prompt: one agent launch. `runs` are
/// theirs, in the order of `sessions`. Returns the probe's run and its
/// session.
///
/// The probe's run fails with the agent's own second prompt refused in no
/// transcript, so it is the run's error, the driver's `auth_required`
/// sentence, that says the fresh agent was refused again. The two that
/// waited for it fail on that with the refusal's own message, having
/// started nothing, and neither takes the probe's place: read as one more
/// session that was refused, the failed probe would make the session
/// refused next the probe, and its agent would be launched as well, and
/// then the third's.
fn assert_one_launch_finds_out_for_all<'a>(
    store: &Store,
    sessions: &'a [String],
    runs: &'a [Run],
) -> (&'a Run, &'a String) {
    let confirmed: Vec<_> = runs.iter().map(|run| run.confirmed.clone()).collect();
    let (probes, followers): (Vec<_>, Vec<_>) = runs
        .iter()
        .zip(sessions)
        .partition(|(run, _)| run.confirmed == vec![Confirmed::Resume { probe: true }]);
    let [(probe, probe_id)] = probes.as_slice() else {
        panic!("one session finds out: {confirmed:?}");
    };
    assert_eq!(followers.len(), 2);

    // The probe: resumed once, and its second connection failed before
    // any prompt. Its one refusal is the first agent's.
    assert_eq!(
        rows(store, probe_id, MessageRole::User),
        vec![PROMPT, AUTH_RESUME_PROMPT]
    );
    assert_eq!(probe.lines("REFUSED").len(), 1, "{}", probe.log);
    assert!(probe.lines("RESUMED").is_empty(), "{}", probe.log);
    assert!(probe.result.is_err(), "{:?}", probe.result);
    assert_eq!(probe.decisions.len(), 2, "{}", probe.log);
    assert_eq!(probe.decisions[1], None, "a setup failure is not resumed");
    let probe_row = store.get_session(probe_id).expect("read").expect("row");
    assert_eq!(probe_row.status, crate::store::SessionStatus::Error);

    // The others: neither was confirmed, neither started anything, and
    // each row ends as a refused session's always has.
    for (follower, follower_id) in &followers {
        assert_eq!(
            follower.confirmed,
            vec![Confirmed::Declined],
            "{confirmed:?}\n{}",
            follower.log
        );
        assert_eq!(follower.spawned().len(), 1, "{}", follower.log);
        assert!(follower.lines("LOAD").is_empty(), "{}", follower.log);
        assert_eq!(rows(store, follower_id, MessageRole::User), vec![PROMPT]);
        assert_eq!(row_message(&follower.result), AUTH_ERROR);
        let row = store.get_session(follower_id).expect("read").expect("row");
        assert_eq!(row.status, crate::store::SessionStatus::Error);
        assert_eq!(row.error_message.as_deref(), Some(AUTH_ERROR));
    }
    (*probe, *probe_id)
}

/// A sign-out, with an agent that checks its credential during setup:
/// three sessions are mid-turn and refused together, and the fresh agent
/// the probe is resumed on is refused at `session/load`. That is a setup
/// failure: no prompt was sent, so the driver stores no prompt error, and
/// the probe's transcript ends at its resume prompt. Four agents in all:
/// the three that were refused, and the probe's second.
#[test]
fn a_probe_refused_during_setup_is_the_only_agent_started_to_find_out() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let sessions = [
        new_session(&store),
        new_session(&store),
        new_session(&store),
    ];

    let runs = refused_together_as(&store, &sessions, "refuse-load", false);

    let (probe, _) = assert_one_launch_finds_out_for_all(&store, &sessions, &runs);
    let spawned = probe.spawned();
    assert_eq!(spawned.len(), 2, "{}", probe.log);
    assert_eq!(
        probe.lines("LOADREFUSED"),
        vec![spawned[1]],
        "{}",
        probe.log
    );
    assert_eq!(
        runs.iter().map(|run| run.spawned().len()).sum::<usize>(),
        4,
        "three agents refused, and one started to find out"
    );
}

/// The probe's fresh agent cannot be started at all: the agent has gone
/// from the machine since the sessions began. That says nothing of the
/// credential, so the sessions that waited are not failed on it, and the
/// one refused next is resumed in the probe's place. Its agent cannot be
/// started either, and that is where it ends: the two sessions still
/// waiting fail with the refusal's own message and are not resumed to try
/// the same launch. Four sessions, two launches tried, not four.
#[test]
fn a_probe_whose_agent_cannot_be_started_is_followed_by_one_more_and_no_further() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let sessions = [
        new_session(&store),
        new_session(&store),
        new_session(&store),
        new_session(&store),
    ];

    let runs = refused_together_as(&store, &sessions, "refuse-when-told", true);

    let confirmed: Vec<_> = runs.iter().map(|run| run.confirmed.clone()).collect();
    let (probes, followers): (Vec<_>, Vec<_>) = runs
        .iter()
        .zip(&sessions)
        .partition(|(run, _)| run.confirmed == vec![Confirmed::Resume { probe: true }]);
    assert_eq!(probes.len(), 2, "two sessions find out: {confirmed:?}");

    // The probes: each was resumed, and its second agent never started.
    for (probe, probe_id) in &probes {
        assert_eq!(
            rows(&store, probe_id, MessageRole::User),
            vec![PROMPT, AUTH_RESUME_PROMPT]
        );
        assert_eq!(probe.spawned().len(), 1, "{}", probe.log);
        assert!(probe.lines("LOAD").is_empty(), "{}", probe.log);
        assert!(probe.result.is_err(), "{:?}", probe.result);
        assert_ne!(row_message(&probe.result), AUTH_ERROR);
        assert_eq!(probe.decisions.len(), 2, "{}", probe.log);
        assert_eq!(probe.decisions[1], None, "a spawn failure is not resumed");
        let row = store.get_session(probe_id).expect("read").expect("row");
        assert_eq!(row.status, crate::store::SessionStatus::Error);
    }

    // The others: neither was confirmed, neither started anything, and
    // each row ends as a refused session's always has.
    for (follower, follower_id) in &followers {
        assert_eq!(
            follower.confirmed,
            vec![Confirmed::Declined],
            "{confirmed:?}\n{}",
            follower.log
        );
        assert_eq!(follower.spawned().len(), 1, "{}", follower.log);
        assert_eq!(rows(&store, follower_id, MessageRole::User), vec![PROMPT]);
        assert_eq!(row_message(&follower.result), AUTH_ERROR);
        let row = store.get_session(follower_id).expect("read").expect("row");
        assert_eq!(row.status, crate::store::SessionStatus::Error);
        assert_eq!(row.error_message.as_deref(), Some(AUTH_ERROR));
        assert!(!store
            .session_has_user_message(follower_id, AUTH_RESUME_PROMPT)
            .expect("read"));
    }
}

/// The probe's fresh agent takes the resume prompt and the prompt fails on
/// an error that is not `auth_required`: the provider fell over, once.
/// Three sessions are mid-turn and refused together. The probe's run
/// fails, with an internal error in its transcript and on its row, and the
/// two that waited for it are not failed on that: it showed nothing of the
/// credential. The one refused next is resumed in the probe's place, its
/// fresh agent is answered, and the third is resumed on that answer. Two
/// of the three turns complete. Before, the failed probe failed them both.
#[test]
fn a_probe_whose_prompt_failed_on_another_error_is_followed_by_one_that_resumes_the_rest() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let sessions = [
        new_session(&store),
        new_session(&store),
        new_session(&store),
    ];
    let once = once_marker("error-once");
    let _ = std::fs::remove_dir(&once);

    let runs = refused_together(&store, &sessions, "error-once");
    let _ = std::fs::remove_dir(&once);

    let confirmed: Vec<_> = runs.iter().map(|run| run.confirmed.clone()).collect();
    let (failed, completed): (Vec<_>, Vec<_>) = runs
        .iter()
        .zip(&sessions)
        .partition(|(run, _)| run.result.is_err());
    let [(first_probe, first_probe_id)] = failed.as_slice() else {
        panic!(
            "one run fails: {:?}",
            runs.iter().map(|run| &run.result).collect::<Vec<_>>()
        );
    };

    // The first probe: its fresh agent loaded the session, took the resume
    // prompt and failed it on the internal error. Not `auth_required`, so
    // nothing to resume from, and not what its row says.
    assert_eq!(
        first_probe.confirmed,
        vec![Confirmed::Resume { probe: true }],
        "{confirmed:?}"
    );
    let spawned = first_probe.spawned();
    assert_eq!(spawned.len(), 2, "{}", first_probe.log);
    assert_eq!(first_probe.lines("RESUMED"), vec![spawned[1]]);
    assert_eq!(first_probe.lines("ERRORED"), vec![spawned[1]]);
    assert_eq!(first_probe.lines("REFUSED"), vec![spawned[0]]);
    assert_eq!(first_probe.decisions.len(), 2, "{}", first_probe.log);
    assert_eq!(first_probe.decisions[1], None);
    let row = store
        .get_session(first_probe_id)
        .expect("read")
        .expect("row");
    assert_eq!(row.status, crate::store::SessionStatus::Error);
    assert!(
        !row.error_message
            .as_deref()
            .unwrap_or_default()
            .contains("authentication"),
        "{:?}",
        row.error_message
    );

    // The other two: one found out in its place, the other was resumed on
    // what that one found, and both turns completed on a second agent.
    let mut others: Vec<_> = completed
        .iter()
        .map(|(run, _)| run.confirmed.clone())
        .collect();
    others.sort_by_key(|confirmed| confirmed == &vec![Confirmed::Resume { probe: true }]);
    assert_eq!(
        others,
        vec![
            vec![Confirmed::Resume { probe: false }],
            vec![Confirmed::Resume { probe: true }]
        ],
        "{confirmed:?}"
    );
    for (run, session_id) in &completed {
        assert_eq!(run.result, Ok(AgentRunOutcome::Completed), "{}", run.log);
        let spawned = run.spawned();
        assert_eq!(spawned.len(), 2, "{}", run.log);
        assert_eq!(run.lines("RESUMED"), vec![spawned[1]], "{}", run.log);
        assert!(run.lines("ERRORED").is_empty(), "{}", run.log);
        assert_eq!(
            rows(&store, session_id, MessageRole::User),
            vec![PROMPT, AUTH_RESUME_PROMPT]
        );
    }
}

/// A credential that fails for a moment, for every session at once: two
/// sessions of the agent are mid-turn and both are refused, with no third
/// session to show either of them anything. The one refused first is
/// resumed to find out, and its fresh agent is answered; the other is
/// resumed on that answer. Both turns complete, each on a second agent that
/// loaded its session and got the resume prompt.
#[test]
fn a_transient_refusal_of_every_session_together_ends_with_every_session_resumed() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let sessions = [new_session(&store), new_session(&store)];

    let runs = refused_together(&store, &sessions, "blip");

    for (run, session_id) in runs.iter().zip(&sessions) {
        assert_eq!(run.result, Ok(AgentRunOutcome::Completed), "{}", run.log);
        let [Some(_)] = run.decisions.as_slice() else {
            panic!("one resume decided: {:?}\n{}", run.decisions, run.log);
        };
        let spawned = run.spawned();
        assert_eq!(spawned.len(), 2, "{}", run.log);
        assert_eq!(run.lines("REFUSED"), vec![spawned[0]], "{}", run.log);
        assert_eq!(run.lines("LOAD"), vec![spawned[1]], "{}", run.log);
        assert_eq!(run.lines("RESUMED"), vec![spawned[1]], "{}", run.log);
        assert_eq!(
            rows(&store, session_id, MessageRole::User),
            vec![PROMPT, AUTH_RESUME_PROMPT]
        );
        assert!(
            rows(&store, session_id, MessageRole::Assistant).contains(&"done".to_string()),
            "the resumed turn's answer is stored"
        );
    }
    // One found out, and the other was resumed on what it found.
    let mut confirmed: Vec<_> = runs.iter().map(|run| run.confirmed.clone()).collect();
    confirmed.sort_by_key(|confirmed| confirmed == &vec![Confirmed::Resume { probe: true }]);
    assert_eq!(
        confirmed,
        vec![
            vec![Confirmed::Resume { probe: false }],
            vec![Confirmed::Resume { probe: true }]
        ]
    );
}

/// An answer that was on its way when the credential went. One session is
/// refused; a second, whose response was asked for before that, makes a
/// tool call after it and is refused on its next request. A third works on
/// with nothing recorded, so the two are not a cluster refused whole and
/// nobody is resumed to find out. The tool call is newer than the first
/// session's failure, and the session that made it was refused after it:
/// it confirms nothing. The first session asks for as long as it may and
/// fails with the refusal's message, having started one agent.
#[test]
fn a_tool_call_its_session_was_refused_after_resumes_nobody() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let first_id = new_session(&store);
    let late_id = new_session(&store);
    // Still working, as far as its row and the registry say.
    new_session(&store);
    let asking = Asking {
        every: Duration::from_millis(50),
        within: Duration::from_secs(1),
        last_read: Duration::from_secs(5),
    };
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let (ask_tx, ask_rx) = std::sync::mpsc::channel();
    let first = TurnLoop {
        asking,
        waiting: Some(waiting_tx),
        before_asking: Some(ask_rx),
        ..TurnLoop::new("refuse-when-told")
    };
    let late = TurnLoop {
        asking,
        ..TurnLoop::new("late-answer")
    };
    let first_go = PathBuf::from(format!("{}.go", first.log.display()));
    let late_go = PathBuf::from(format!("{}.go", late.log.display()));
    let late_go2 = PathBuf::from(format!("{}.go2", late.log.display()));
    let run_on_thread = |turn_loop: TurnLoop<'static>, session_id: &str| {
        let store = Arc::clone(&store);
        let session_id = session_id.to_string();
        std::thread::spawn(move || turn_loop.run(&store, &session_id))
    };
    let first_run = run_on_thread(first, &first_id);
    let late_run = run_on_thread(late, &late_id);
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let tool_calls = |session_id: &str| rows(&store, session_id, MessageRole::ToolCall).len();
    let refused = |session_id: &str| {
        store
            .credential_signs(&[session_id.to_string()], -32000, AUTH_RESUME_PROMPT)
            .expect("read")[0]
            .refused
            .is_some()
    };

    until("both turns get under way", &|| {
        tool_calls(&first_id) == 1 && tool_calls(&late_id) == 1
    });
    // The first session is refused, and waits.
    std::fs::write(&first_go, "").expect("refuse the first");
    waiting_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the first session waits to resume");
    // The second makes its tool call after that, and is then refused.
    std::fs::write(&late_go, "").expect("the late tool call");
    until("the late tool call is stored", &|| {
        tool_calls(&late_id) == 2
    });
    std::fs::write(&late_go2, "").expect("refuse the second");
    until("the second refusal is stored", &|| refused(&late_id));
    // Only now does the first session ask.
    ask_tx.send(()).expect("let the first session ask");

    let first_run = first_run.join().expect("the first run ends");
    let late_run = late_run.join().expect("the second run ends");
    for path in [&first_go, &late_go, &late_go2] {
        let _ = std::fs::remove_file(path);
    }

    let Some(Some(resume)) = first_run.decisions.first() else {
        panic!("a resume decided: {:?}", first_run.decisions);
    };
    assert!(resume.others_working.contains(&late_id));
    assert_eq!(
        first_run.confirmed,
        vec![Confirmed::Declined],
        "{}",
        first_run.log
    );
    assert_eq!(first_run.spawned().len(), 1, "{}", first_run.log);
    assert_eq!(row_message(&first_run.result), AUTH_ERROR);
    assert_eq!(
        failed_run_status(&store, &first_id, &first_run.result),
        "error"
    );
    assert_eq!(rows(&store, &first_id, MessageRole::User), vec![PROMPT]);
    // Nor is the second, which has the third still working beside it.
    assert_eq!(
        late_run.confirmed,
        vec![Confirmed::Declined],
        "{}",
        late_run.log
    );
    assert_eq!(late_run.spawned().len(), 1, "{}", late_run.log);
    assert_eq!(row_message(&late_run.result), AUTH_ERROR);
}

/// How many agent processes have logged a spawn to `log` so far.
fn spawns_so_far(log: &std::path::Path) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("SPAWN"))
        .count()
}

/// A run waiting to resume holds no setup slot and no agent: through a gate
/// that admits one setup at a time, another session launches and finishes
/// its turn meanwhile. Stopped there, the run ends cancelled without sitting
/// the wait out; no second agent is launched, no resume prompt is stored,
/// and the session's one resume is not spent.
#[test]
fn a_run_stopped_while_it_waits_to_resume_holds_no_slot_and_launches_nothing_more() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = new_session(&store);
    let other_session_id = new_session(&store);
    let gate = acp_client::SetupGate::new(1);
    let stop = CancellationToken::new();
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    // The wait the app uses: half a minute at the least, which the test
    // never sits through unless the Stop fails to end it.
    let turn_loop = TurnLoop {
        backoff: RetryBackoff::DEFAULT,
        setup_gate: Some(Arc::clone(&gate)),
        stop: stop.clone(),
        waiting: Some(waiting_tx),
        ..TurnLoop::new("refuse-first")
    };
    let log = turn_loop.log.clone();
    let waiting_run = std::thread::spawn({
        let store = Arc::clone(&store);
        let session_id = session_id.clone();
        move || turn_loop.run(&store, &session_id)
    });
    waiting_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the agent refuses the prompt and the run waits to resume");

    // No slot is held for the whole wait: the gate's only one goes to
    // another session.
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

    // Still waiting, with nothing launched beyond the agent that refused.
    assert!(!waiting_run.is_finished());
    assert_eq!(spawns_so_far(&log), 1);

    stop.cancel();
    let run = waiting_run.join().expect("the waiting run ends");

    assert_eq!(run.result, Ok(AgentRunOutcome::Cancelled), "{}", run.log);
    assert_eq!(run.waits.len(), 1, "{:?}", run.waits);
    let (end, waited) = run.waits[0];
    assert_eq!(end, BackoffEnd::Stopped);
    assert!(waited < RetryBackoff::DEFAULT.min, "waited {waited:?}");
    assert_eq!(run.spawned().len(), 1, "no resume: {}", run.log);
    assert!(run.lines("RESUMED").is_empty(), "{}", run.log);
    assert_eq!(rows(&store, &session_id, MessageRole::User), vec![PROMPT]);
    assert!(!store
        .session_has_user_message(&session_id, AUTH_RESUME_PROMPT)
        .expect("read"));
    assert_eq!(gate.in_setup(), 0);
    assert_eq!(gate.waiting(), 0);
}

/// The turn loop itself needs an `AppHandle`, so its use of the above is
/// pinned by source text: one call site, fed the settle's `prompt_failed`,
/// the times the connection began and ended and the same "not a failure"
/// reading the startup restart gets, with the registry as the answer to "is
/// a run behind that row"; then the wait on the session's own token, ending
/// the run cancelled on a Stop; then the confirmation, asked on the same
/// token with the same registry and ending the run the same way on a Stop,
/// and only inside its `Resume` arm the prompt row and the agent session to
/// load, in that order. A resume that is not confirmed reaches the turn's
/// error.
#[test]
fn the_turn_loop_resumes_through_the_decision_the_wait_the_confirmation_and_the_prompt_row() {
    let source = include_str!("../../session_runner.rs");
    let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let (before, call) = source
        .split_once("auth_resumes.after_turn(")
        .expect("the turn loop asks AuthResumes::after_turn");
    assert!(!call.contains("auth_resumes.after_turn("), "one call site");
    let (call, _) = call
        .split_once("if !should_validate_pikchr_after_turn(")
        .expect("the resume is decided before the turn's result is acted on");
    let (before, call) = (flat(before), flat(call));

    // The turn's start is read before its connection is made, and the
    // failure is ruled out by a Stop, a reattach or a quit.
    let began = before
        .find("let turn_began_at = crate::store::now_timestamp();")
        .expect("the turn's start is recorded");
    let connected = before
        .find("connection_turn::run_connection_turn(")
        .expect("the connection turn");
    assert!(began < connected);
    // The turn's end is read as its connection turn returns, before the
    // settle is looked at or anything else is awaited.
    let ended = before
        .find("let turn_ended_at = crate::store::now_timestamp();")
        .expect("the turn's end is recorded");
    let settle_read = before
        .find("let setup_failure = turn.setup_failure();")
        .expect("the settle is read");
    assert!(connected < ended && ended < settle_read);
    assert!(
        !before[connected..ended].contains("pick_up_detached_turn("),
        "the end is the connection's, not a reattached turn's"
    );
    assert!(
        before.contains(
            "let failure_ruled_out = cancel_token.is_cancelled() || reattached.get() || \
             crate::app_lifecycle::is_quitting(&app_handle);"
        ),
        "{before}"
    );

    assert!(
        call.contains(
            "auth_resume::EndedTurn { result: &turn_result, prompt_failed: \
             prompt_failed.get(), began_at: turn_began_at, ended_at: turn_ended_at, \
             ruled_out: failure_ruled_out, }, |session_id| registry.is_running(session_id),"
        ),
        "{call}"
    );
    let waited = call
        .find(
            "if auth_resumes .wait_before(&config.session_id, &cancel_token) .await == \
             startup_backoff::BackoffEnd::Stopped { return Ok(AgentRunOutcome::Cancelled); }",
        )
        .unwrap_or_else(|| panic!("the wait, ended by a Stop: {call}"));
    // The confirmation asks with the registry's answer and on the
    // session's own token, and a Stop there ends the run cancelled. The
    // prompt row, the agent session and the next connection are all inside
    // its `Resume` arm: a resume that is not confirmed leaves the block
    // with nothing stored and goes on to the turn's error.
    let confirmed = call
        .find(
            "match auth_resumes .confirm( &store, &config.session_id, &resume, |session_id| \
             registry.is_running(session_id), &cancel_token, ) .await { \
             auth_resume::Confirmed::Stopped => { return Ok(AgentRunOutcome::Cancelled); } \
             auth_resume::Confirmed::Resume { .. } => { prompt = auth_resumes \
             .store_prompt(&store, &config.session_id)? .to_string(); agent_session_id = \
             Some(resume.agent_session_id); continue; } auth_resume::Confirmed::Declined => {} \
             } }",
        )
        .unwrap_or_else(|| panic!("the confirmation around the resume: {call}"));
    assert!(waited < confirmed, "{call}");
    assert_eq!(call.matches("store_prompt(").count(), 1, "{call}");
    assert_eq!(call.matches("continue;").count(), 1, "{call}");
}
