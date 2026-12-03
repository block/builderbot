//! The limit on concurrent local setups ([`crate::driver::setup_gate`]) end
//! to end through `AcpDriver::connect`, against fake agents that say when
//! they were spawned: what a session past the limit launches (nothing), what
//! the wait costs its setup deadlines (nothing), and when a slot is given
//! back (when setup ends, however it ends).

use super::*;
use crate::driver::{SessionConnection, SetupFailure, SetupGate};
use crate::types::AcpAgent;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::task::LocalSet;

const WAIT: Duration = Duration::from_secs(30);

/// A local ACP agent in `sh`. It creates `$2` as soon as it runs, then
/// answers `initialize`, `session/new` and `session/prompt`, except that as
/// `$1`
/// - `hang-new` it never answers `session/new`;
/// - `hold-new` it answers `session/new` only once `$2.release` exists.
///
/// Request ids are the SDK's UUID strings.
const FAKE_AGENT: &str = r#"
mode=$1
spawned=$2
: > "$spawned"
reply() { printf '{"jsonrpc":"2.0","id":"%s","result":%s}\n' "$1" "$2"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^.*"id":"\([^"]*\)".*$/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      reply "$id" '{"protocolVersion":1,"agentCapabilities":{}}' ;;
    *'"method":"session/new"'*)
      [ "$mode" = hang-new ] && continue
      if [ "$mode" = hold-new ]; then
        while [ ! -e "$spawned.release" ]; do sleep 0.02; done
      fi
      reply "$id" '{"sessionId":"sess-1"}' ;;
    *'"method":"session/prompt"'*)
      reply "$id" '{"stopReason":"end_turn"}' ;;
  esac
done
"#;

/// One fake agent and the session that launches it.
struct Launch {
    driver: AcpDriver,
    /// Created by the agent when it is spawned.
    spawned: PathBuf,
    cancel: CancellationToken,
}

impl Launch {
    /// A session whose agent runs in `mode`, admitted through `gate`.
    fn new(gate: &Arc<SetupGate>, mode: &str) -> Self {
        Self::build(gate, mode, |driver| driver)
    }

    /// [`Self::new`], with `timeout` for each of its setup steps.
    fn with_setup_step_timeout(gate: &Arc<SetupGate>, mode: &str, timeout: Duration) -> Self {
        Self::build(gate, mode, |driver| driver.with_setup_step_timeout(timeout))
    }

    fn build(
        gate: &Arc<SetupGate>,
        mode: &str,
        configure: impl FnOnce(AcpDriver) -> AcpDriver,
    ) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let spawned = std::env::temp_dir().join(format!(
            "acp-setup-gate-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&spawned);
        let _ = std::fs::remove_file(Self::release_path(&spawned));
        let driver = AcpDriver::from_agent(&AcpAgent {
            binary_path: PathBuf::from("/bin/sh"),
            acp_args: vec![
                "-c".to_string(),
                FAKE_AGENT.to_string(),
                "fake-agent".to_string(),
                mode.to_string(),
                spawned.display().to_string(),
            ],
            label: "Fake".to_string(),
        })
        // Spawned directly, not through the user's login shell.
        .with_env_snapshot(vec![("PATH".to_string(), "/usr/bin:/bin".to_string())])
        .with_setup_gate(Arc::clone(gate));
        Self {
            driver: configure(driver),
            spawned,
            cancel: CancellationToken::new(),
        }
    }

    fn release_path(spawned: &Path) -> PathBuf {
        PathBuf::from(format!("{}.release", spawned.display()))
    }

    /// Whether the agent process was ever started.
    fn spawned(&self) -> bool {
        self.spawned.exists()
    }

    /// Let a `hold-new` agent answer `session/new`.
    fn release(&self) {
        std::fs::write(Self::release_path(&self.spawned), b"").expect("release the agent");
    }

    async fn connect(&self) -> Result<SessionConnection, String> {
        let store: Arc<dyn Store> = Arc::new(RecordingStore::default());
        let writer: Arc<dyn MessageWriter> = Arc::new(BasicMessageWriter::new());
        self.driver
            .connect(
                "local-session",
                &std::env::temp_dir(),
                &store,
                &writer,
                &self.cancel,
                None,
                &[],
                None,
            )
            .await
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.spawned);
        let _ = std::fs::remove_file(Self::release_path(&self.spawned));
    }
}

/// How a connection's one turn and the connection itself ended.
struct Ended {
    turn: Result<AgentRunOutcome, String>,
    settled: SessionSettled,
}

/// Prompt `connection` once and wait for it to settle.
async fn finish(mut connection: SessionConnection) -> Ended {
    let settled_rx = connection.take_settled_receiver().expect("settled rx");
    let turn = tokio::time::timeout(WAIT, connection.prompt("go", &[]))
        .await
        .expect("the turn ends");
    let settled = tokio::time::timeout(WAIT, settled_rx)
        .await
        .expect("the connection settles in time")
        .expect("the connection settles");
    Ended { turn, settled }
}

async fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !ready() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Run `connect` for `during`, expecting it to still be waiting at the end.
async fn assert_waits<T>(
    connect: &mut (impl std::future::Future<Output = T> + Unpin),
    during: Duration,
) {
    tokio::select! {
        biased;
        _ = connect => panic!("expected the launch to wait for a setup slot"),
        _ = tokio::time::sleep(during) => {}
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_launch_past_the_limit_spawns_nothing_until_a_setup_ends() {
    LocalSet::new()
        .run_until(async {
            let gate = SetupGate::new(2);
            let first = Launch::new(&gate, "hold-new");
            let second = Launch::new(&gate, "hold-new");
            let third = Launch::new(&gate, "ok");

            let first_connection = first.connect().await.expect("the first agent spawns");
            let second_connection = second.connect().await.expect("the second agent spawns");
            wait_until("the first two agents run", || {
                first.spawned() && second.spawned()
            })
            .await;
            assert_eq!((gate.in_setup(), gate.waiting()), (2, 0));

            let third_connect = third.connect();
            tokio::pin!(third_connect);
            assert_waits(&mut third_connect, Duration::from_millis(500)).await;
            assert!(
                !third.spawned(),
                "the third agent must not be spawned while two sessions are setting up"
            );
            assert_eq!((gate.in_setup(), gate.waiting()), (2, 1));

            // One setup finishing is what lets the third launch.
            first.release();
            let third_connection = tokio::time::timeout(WAIT, third_connect)
                .await
                .expect("admitted once a setup ends")
                .expect("the third agent spawns");
            wait_until("the third agent runs", || third.spawned()).await;
            assert_eq!(
                finish(third_connection).await.turn,
                Ok(AgentRunOutcome::Completed)
            );

            second.release();
            assert_eq!(
                finish(first_connection).await.turn,
                Ok(AgentRunOutcome::Completed)
            );
            assert_eq!(
                finish(second_connection).await.turn,
                Ok(AgentRunOutcome::Completed)
            );
            assert_eq!((gate.in_setup(), gate.waiting()), (0, 0));
        })
        .await;
}

/// The setup deadline is counted from the launch, not from the request: a
/// session that waits for a slot for several times its setup step's timeout
/// still has all of it once it is admitted.
#[tokio::test(flavor = "current_thread")]
async fn time_spent_waiting_for_a_slot_is_not_charged_to_setup() {
    LocalSet::new()
        .run_until(async {
            let gate = SetupGate::new(1);
            let held = gate
                .admit("another-session", &CancellationToken::new())
                .await
                .expect("the only slot");
            let step_timeout = Duration::from_millis(300);
            let launch = Launch::with_setup_step_timeout(&gate, "ok", step_timeout);

            let connect = launch.connect();
            tokio::pin!(connect);
            assert_waits(&mut connect, step_timeout * 4).await;
            assert!(!launch.spawned(), "nothing is launched before admission");

            drop(held);
            let connection = tokio::time::timeout(WAIT, connect)
                .await
                .expect("admitted once the slot is free")
                .expect("the agent spawns");
            let ended = finish(connection).await;

            assert_eq!(ended.turn, Ok(AgentRunOutcome::Completed));
            assert_eq!(ended.settled.setup_failure, None);
        })
        .await;
}

/// The same deadline still applies from the launch on: admission does not
/// switch it off.
#[tokio::test(flavor = "current_thread")]
async fn a_setup_admitted_after_a_wait_still_times_out_on_a_stalled_step() {
    LocalSet::new()
        .run_until(async {
            let gate = SetupGate::new(1);
            let held = gate
                .admit("another-session", &CancellationToken::new())
                .await
                .expect("the only slot");
            let step_timeout = Duration::from_millis(300);
            let launch = Launch::with_setup_step_timeout(&gate, "hang-new", step_timeout);

            let connect = launch.connect();
            tokio::pin!(connect);
            assert_waits(&mut connect, step_timeout * 2).await;
            drop(held);
            let connection = tokio::time::timeout(WAIT, connect)
                .await
                .expect("admitted once the slot is free")
                .expect("the agent spawns");
            let ended = finish(connection).await;

            ended.turn.expect_err("session/new never answers");
            assert_eq!(ended.settled.setup_failure, Some(SetupFailure::TimedOut));
        })
        .await;
}

/// A slot covers setup, not the session: a connection that is set up and
/// still open holds none.
#[tokio::test(flavor = "current_thread")]
async fn a_slot_is_given_back_when_setup_completes_while_the_session_goes_on() {
    LocalSet::new()
        .run_until(async {
            let gate = SetupGate::new(1);
            let first = Launch::new(&gate, "ok");
            let second = Launch::new(&gate, "ok");

            // Connected and never prompted: set up, with its turn still ahead.
            let first_connection = first.connect().await.expect("the first agent spawns");
            wait_until("the first session's setup ends", || gate.in_setup() == 0).await;

            let second_connection = tokio::time::timeout(WAIT, second.connect())
                .await
                .expect("admitted while the first session is still open")
                .expect("the second agent spawns");
            assert_eq!(
                finish(second_connection).await.turn,
                Ok(AgentRunOutcome::Completed)
            );
            // The first session was live all along.
            assert_eq!(
                finish(first_connection).await.turn,
                Ok(AgentRunOutcome::Completed)
            );
            assert_eq!(gate.in_setup(), 0);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_setup_that_times_out_gives_its_slot_to_the_next_launch() {
    LocalSet::new()
        .run_until(async {
            let gate = SetupGate::new(1);
            let stalled =
                Launch::with_setup_step_timeout(&gate, "hang-new", Duration::from_millis(300));
            let next = Launch::new(&gate, "ok");

            let stalled_connection = stalled.connect().await.expect("the stalled agent spawns");
            // Queued behind the stalled setup, and admitted by its timeout
            // alone: nothing here prompts or drops the stalled connection.
            let next_connection = tokio::time::timeout(WAIT, next.connect())
                .await
                .expect("admitted once the stalled setup times out")
                .expect("the next agent spawns");

            assert_eq!(
                finish(next_connection).await.turn,
                Ok(AgentRunOutcome::Completed)
            );
            let stalled = finish(stalled_connection).await;
            assert_eq!(stalled.settled.setup_failure, Some(SetupFailure::TimedOut));
            assert_eq!((gate.in_setup(), gate.waiting()), (0, 0));
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_stopped_during_setup_gives_its_slot_back() {
    LocalSet::new()
        .run_until(async {
            let gate = SetupGate::new(1);
            // The default 90s step timeout: only the Stop ends this setup.
            let launch = Launch::new(&gate, "hang-new");

            let connection = launch.connect().await.expect("the agent spawns");
            wait_until("the agent runs", || launch.spawned()).await;
            assert_eq!(gate.in_setup(), 1);

            launch.cancel.cancel();
            let ended = finish(connection).await;

            assert_eq!(ended.turn, Ok(AgentRunOutcome::Cancelled));
            assert_eq!(ended.settled.reason, SessionSettleReason::Cancelled);
            assert_eq!(gate.in_setup(), 0);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_launch_that_fails_to_spawn_gives_its_slot_back() {
    LocalSet::new()
        .run_until(async {
            let gate = SetupGate::new(1);
            let mut launch = Launch::new(&gate, "ok");
            launch.driver = AcpDriver::from_agent(&AcpAgent {
                binary_path: PathBuf::from("/nonexistent/acp-setup-gate-agent"),
                acp_args: vec![],
                label: "Missing".to_string(),
            })
            .with_env_snapshot(vec![("PATH".to_string(), "/usr/bin:/bin".to_string())])
            .with_setup_gate(Arc::clone(&gate));

            let error = launch
                .connect()
                .await
                .err()
                .expect("there is no such binary");

            assert!(error.starts_with("Failed to spawn Missing"), "{error}");
            assert_eq!((gate.in_setup(), gate.waiting()), (0, 0));
        })
        .await;
}

/// A session stopped while it waits is let go at once, without ever
/// launching its agent, and settles as one stopped during setup does.
#[tokio::test(flavor = "current_thread")]
async fn a_session_stopped_while_waiting_never_launches_and_settles_cancelled() {
    LocalSet::new()
        .run_until(async {
            let gate = SetupGate::new(1);
            let held = gate
                .admit("another-session", &CancellationToken::new())
                .await
                .expect("the only slot");
            let launch = Launch::new(&gate, "ok");

            let connect = launch.connect();
            tokio::pin!(connect);
            assert_waits(&mut connect, Duration::from_millis(200)).await;
            assert_eq!(gate.waiting(), 1);

            launch.cancel.cancel();
            // The slot is still held: the Stop alone ends the wait.
            let connection = tokio::time::timeout(WAIT, connect)
                .await
                .expect("a Stop ends the wait")
                .expect("a stopped launch is a connection that settles cancelled");
            assert!(
                !connection.turn_control_handle().is_connection_alive(),
                "nothing serves a message for a session that never launched"
            );
            let ended = finish(connection).await;

            assert_eq!(ended.turn, Ok(AgentRunOutcome::Cancelled));
            assert_eq!(ended.settled.reason, SessionSettleReason::Cancelled);
            assert_eq!(ended.settled.setup_failure, None);
            assert!(!launch.spawned(), "the agent must never be spawned");
            // It took no slot and left the queue.
            assert_eq!((gate.in_setup(), gate.waiting()), (1, 0));
            drop(held);
            assert_eq!(gate.in_setup(), 0);
        })
        .await;
}
