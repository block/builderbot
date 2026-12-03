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
use crate::session_runner::auth_resume::{AuthResume, AuthResumes, EndedTurn, AUTH_RESUME_PROMPT};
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
/// - `refuse-when-told`: as `refuse-always`, but between the tool call and
///   the refusal it waits (a minute at most) for the file `$1.go` to exist.
/// - `refuse-at-once`: every spawn refuses with nothing done first.
///
/// A prompt that carries the resume prompt is logged `RESUMED`, any other
/// `PROMPT`. Request ids are the SDK's UUID strings.
const FAKE_AGENT: &str = r#"
log=$1; mode=$2
echo "SPAWN $$" >> "$log"
spawn=$(grep -c '^SPAWN' "$log")
reply() { printf '{"jsonrpc":"2.0","id":"%s","result":%s}\n' "$1" "$2"; }
fail() { printf '{"jsonrpc":"2.0","id":"%s","error":%s}\n' "$1" "$2"; }
update() { printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":%s}}\n' "$1"; }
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
      reply "$id" '{}' ;;
    *'"method":"session/prompt"'*)
      case "$line" in
        *'cut off by an authentication error'*) echo "RESUMED $$" >> "$log" ;;
        *) echo "PROMPT $$" >> "$log" ;;
      esac
      refuse=no
      case "$mode" in
        refuse-always|refuse-when-told|refuse-at-once) refuse=yes ;;
        refuse-first) [ "$spawn" = 1 ] && refuse=yes ;;
      esac
      if [ "$refuse" = yes ]; then
        if [ "$mode" != refuse-at-once ]; then
          update "{\"sessionUpdate\":\"tool_call\",\"toolCallId\":\"tool-$$\",\"title\":\"Run the tests\",\"status\":\"pending\"}"
        fi
        if [ "$mode" = refuse-when-told ]; then
          polls=0
          while [ ! -e "$log.go" ] && [ "$polls" -lt 1200 ]; do
            sleep 0.05
            polls=$((polls + 1))
          done
        fi
        echo "REFUSED $$" >> "$log"
        fail "$id" '{"code":-32000,"message":"Authentication required"}'
      else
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

fn fake_agent_driver(log: &std::path::Path, mode: &str) -> AcpDriver {
    AcpDriver::from_agent(&acp_client::AcpAgent {
        binary_path: PathBuf::from("/bin/sh"),
        acp_args: vec![
            "-c".to_string(),
            FAKE_AGENT.to_string(),
            "fake-agent".to_string(),
            log.display().to_string(),
            mode.to_string(),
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
    /// Whether each resume whose wait ran out was confirmed, and so made.
    confirmed: Vec<bool>,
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
/// ends the run with the turn's error.
struct TurnLoop<'a> {
    /// The fake agent's mode; see [`FAKE_AGENT`].
    mode: &'a str,
    /// Where the fake logs. Removed when the run ends.
    log: PathBuf,
    backoff: RetryBackoff,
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
}

impl<'a> TurnLoop<'a> {
    fn new(mode: &'a str) -> Self {
        Self {
            mode,
            log: log_path(mode),
            backoff: BACKOFF,
            setup_gate: None,
            stop: CancellationToken::new(),
            waiting: None,
            others_run: true,
            answered_meanwhile: None,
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
        let mut driver = fake_agent_driver(&self.log, self.mode);
        if let Some(gate) = &self.setup_gate {
            driver = driver.with_setup_gate(Arc::clone(gate));
        }
        let stop = &self.stop;
        let waiting = &self.waiting;
        let others_run = self.others_run;
        let answered_meanwhile = &self.answered_meanwhile;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let local = tokio::task::LocalSet::new();
        let (result, decisions, waits, confirmed) = local.block_on(&runtime, async {
            let mut agent_session_id: Option<String> = None;
            let mut prompt = PROMPT.to_string();
            let mut auth_resumes = AuthResumes::for_run(false, None).with_backoff(self.backoff);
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
                let resume_confirmed = auth_resumes.confirm(store, session_id, &resume);
                confirmed.push(resume_confirmed);
                if !resume_confirmed {
                    return (turn_result, decisions, waits, confirmed);
                }
                prompt = auth_resumes
                    .store_prompt(store, session_id)
                    .expect("resume prompt row")
                    .to_string();
                agent_session_id = Some(resume.agent_session_id);
            }
        });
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
    assert_eq!(run.confirmed, vec![true], "{}", run.log);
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
    assert_eq!(run.confirmed, vec![true], "{}", run.log);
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

/// A sign-out, as far as Staged can see one: two sessions of the agent are
/// mid-turn, each with a tool call behind it, and the agent then refuses
/// both. Each sees the other still `running` and waits. Neither is answered
/// by its provider again, so neither resume is made: each run ends with the
/// refusal's own message and status, having started one agent, and with its
/// one resume unspent.
#[test]
fn a_refusal_of_every_session_together_starts_no_second_agent() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let sessions = [new_session(&store), new_session(&store)];
    let loops = [(); 2].map(|()| TurnLoop::new("refuse-when-told"));
    let told: Vec<PathBuf> = loops
        .iter()
        .map(|turn_loop| PathBuf::from(format!("{}.go", turn_loop.log.display())))
        .collect();
    let runs: Vec<_> = loops
        .into_iter()
        .zip(&sessions)
        .map(|(turn_loop, session_id)| {
            let store = Arc::clone(&store);
            let session_id = session_id.clone();
            std::thread::spawn(move || turn_loop.run(&store, &session_id))
        })
        .collect();

    // Both turns are under way before either is refused, so each session's
    // tool call is older than the other's failure.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while sessions
        .iter()
        .any(|session_id| rows(&store, session_id, MessageRole::ToolCall).is_empty())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "both agents make their tool call"
        );
        std::thread::sleep(Duration::from_millis(20));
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

    for (run, session_id) in runs.iter().zip(&sessions) {
        // The refusal qualified, with the other session as its cluster...
        let [Some(resume)] = run.decisions.as_slice() else {
            panic!("one resume decided: {:?}\n{}", run.decisions, run.log);
        };
        assert_eq!(resume.others_working.len(), 1, "{}", run.log);
        assert_ne!(&resume.others_working[0], session_id);
        // ...and the wait was sat out, but the resume was not made.
        assert_eq!(run.waits.len(), 1, "{:?}", run.waits);
        assert_eq!(run.waits[0].0, BackoffEnd::Elapsed);
        assert_eq!(run.confirmed, vec![false], "{}", run.log);
        assert_eq!(run.spawned().len(), 1, "no second agent: {}", run.log);
        assert!(run.lines("LOAD").is_empty(), "{}", run.log);
        assert!(run.lines("RESUMED").is_empty(), "{}", run.log);
        // The session fails as one that was never held back does.
        assert_eq!(row_message(&run.result), AUTH_ERROR);
        assert_eq!(failed_run_status(&store, session_id, &run.result), "error");
        assert_eq!(rows(&store, session_id, MessageRole::User), vec![PROMPT]);
        assert!(!store
            .session_has_user_message(session_id, AUTH_RESUME_PROMPT)
            .expect("read"));
    }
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
/// the run cancelled on a Stop; then the confirmation, and only inside it
/// the prompt row and the agent session to load, in that order. A resume
/// that is not confirmed reaches the turn's error.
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
    // The prompt row, the agent session and the next connection are all
    // inside the confirmation: a resume that is not confirmed leaves the
    // block with nothing stored and goes on to the turn's error.
    let confirmed = call
        .find(
            "if auth_resumes.confirm(&store, &config.session_id, &resume) { prompt = \
             auth_resumes .store_prompt(&store, &config.session_id)? .to_string(); \
             agent_session_id = Some(resume.agent_session_id); continue; } }",
        )
        .unwrap_or_else(|| panic!("the confirmation around the resume: {call}"));
    assert!(waited < confirmed, "{call}");
    assert_eq!(call.matches("store_prompt(").count(), 1, "{call}");
    assert_eq!(call.matches("continue;").count(), 1, "{call}");
}
