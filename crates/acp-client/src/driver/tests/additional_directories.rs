//! A session that works in a second directory: the driver's additional
//! directories on `session/new` and `session/load`, gated on the agent's
//! capability, and the per-harness tables for independent commit sessions.
//!
//! The two-directory test here runs against a fake agent that keeps to the
//! directories it is given, through [`AcpDriver::connect`] as a session
//! would. The same test against the installed harnesses, which decides the
//! tables, is in `real_bridge/two_directories.rs`.

use super::real_bridge::{install_logger, logged};
use super::*;
use crate::driver::{integration_session_mode, session_reload_settle_time};
use crate::types::{supports_independent_sessions, KNOWN_AGENTS};

/// An ACP agent in `sh` that writes only where its session may: the working
/// directory and the additional directories of the latest `session/new` or
/// `session/load`, as a harness with a sandbox does. A prompt `write <path>`
/// writes the file and answers `WROTE <path>`, or leaves it and answers
/// `REFUSED <path>`. Every `session/new` and `session/load` line it reads is
/// logged to `$1` as it came off the wire. `$2` is `no-capability` for an
/// agent that does not advertise additional directories and takes none.
#[cfg(unix)]
const FAKE_AGENT: &str = r#"
log=$1; mode=$2
reply() { printf '{"jsonrpc":"2.0","id":"%s","result":%s}\n' "$1" "$2"; }
say() {
  printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$1"
}
caps='{"loadSession":true,"sessionCapabilities":{"additionalDirectories":{}}}'
[ "$mode" = no-capability ] && caps='{"loadSession":true}'
roots=
set_roots() {
  cwd=$(printf '%s' "$1" | sed -n 's/^.*"cwd":"\([^"]*\)".*$/\1/p')
  extra=
  [ "$mode" = no-capability ] || extra=$(printf '%s' "$1" \
    | sed -n 's/^.*"additionalDirectories":\[\([^]]*\)\].*$/\1/p' | tr ',' '\n' | tr -d '"')
  roots=$(printf '%s\n%s' "$cwd" "$extra")
}
allowed() {
  printf '%s\n' "$roots" | while IFS= read -r root; do
    [ -n "$root" ] || continue
    case "$1" in "$root"/*) echo yes; break ;; esac
  done
}
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^.*"id":"\([^"]*\)".*$/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      reply "$id" "{\"protocolVersion\":1,\"agentCapabilities\":$caps}" ;;
    *'"method":"session/new"'*)
      printf '%s\n' "$line" >> "$log"; set_roots "$line"
      reply "$id" '{"sessionId":"sess-1"}' ;;
    *'"method":"session/load"'*)
      printf '%s\n' "$line" >> "$log"; set_roots "$line"
      reply "$id" '{}' ;;
    *'"method":"session/prompt"'*)
      target=$(printf '%s' "$line" | sed -n 's/^.*"text":"write \([^"]*\)".*$/\1/p')
      if [ "$(allowed "$target")" = yes ]; then
        printf 'written by the agent\n' > "$target"
        say "WROTE $target"
      else
        say "REFUSED $target"
      fi
      reply "$id" '{"stopReason":"end_turn"}' ;;
  esac
done
"#;

#[cfg(unix)]
mod fake_agent {
    use super::*;

    const TURN_TIMEOUT: Duration = Duration::from_secs(30);

    /// Scratch directories for one test: the session's working directory,
    /// a second directory beside it, and a third nothing is ever granted.
    pub(super) struct Dirs {
        root: PathBuf,
        pub(super) side: PathBuf,
        pub(super) main: PathBuf,
        pub(super) git_dir: PathBuf,
        pub(super) elsewhere: PathBuf,
        log: PathBuf,
    }

    impl Dirs {
        pub(super) fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "acp-additional-directories-{label}-{}-{nanos}",
                std::process::id()
            ));
            let dirs = Self {
                side: root.join("independent/session-1"),
                main: root.join("worktree"),
                git_dir: root.join("clone/.git"),
                elsewhere: root.join("elsewhere"),
                log: root.join("agent.log"),
                root,
            };
            for dir in [&dirs.side, &dirs.main, &dirs.git_dir, &dirs.elsewhere] {
                std::fs::create_dir_all(dir).expect("create a scratch directory");
            }
            dirs
        }

        /// What an integration turn is granted: the branch's worktree and
        /// the clone's git directory.
        pub(super) fn grant(&self) -> Vec<PathBuf> {
            vec![self.main.clone(), self.git_dir.clone()]
        }

        /// The `session/new` and `session/load` requests the agent read, in
        /// order, as `(method, params)`.
        pub(super) fn setup_requests(&self) -> Vec<(String, serde_json::Value)> {
            std::fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .map(|line| {
                    let request: serde_json::Value =
                        serde_json::from_str(line).expect("the agent logs whole requests");
                    (
                        request["method"]
                            .as_str()
                            .expect("a request has a method")
                            .to_string(),
                        request["params"].clone(),
                    )
                })
                .collect()
        }
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn driver(dirs: &Dirs, mode: &str) -> AcpDriver {
        AcpDriver {
            binary_path: PathBuf::from("/bin/sh"),
            acp_args: vec![
                "-c".to_string(),
                FAKE_AGENT.to_string(),
                "fake-agent".to_string(),
                dirs.log.display().to_string(),
                mode.to_string(),
            ],
            agent_label: "FakeAgent".to_string(),
            is_remote: false,
            extra_env: vec![],
            // Spawned directly, not through the user's login shell.
            env_snapshot: Some(std::env::vars().collect()),
            interpreter_env_snapshot: None,
            mcp_servers: vec![],
            remote_working_dir: None,
            background_hold: None,
            background_hold_observer: None,
            agent_process_observer: None,
            steering_disabled: false,
            unattended_session_mode: None,
            setup_step_timeout: crate::driver::ACP_SETUP_STEP_TIMEOUT,
            setup_gate: crate::driver::SetupGate::for_new_driver(),
            additional_directories: Vec::new(),
            blox_process: None,
        }
    }

    /// One connection and one turn in `dirs.side`: a new session, or a load
    /// of `agent_session_id`, with `additional_directories` on the driver.
    /// Returns what the agent answered.
    pub(super) async fn turn(
        dirs: &Dirs,
        mode: &str,
        agent_session_id: Option<&str>,
        additional_directories: Vec<PathBuf>,
        prompt: &str,
    ) -> String {
        let driver = driver(dirs, mode).with_additional_directories(additional_directories);
        let writer = Arc::new(BasicMessageWriter::new());
        let dyn_writer: Arc<dyn MessageWriter> = Arc::clone(&writer) as Arc<dyn MessageWriter>;
        let store: Arc<dyn Store> = Arc::new(RecordingStore::default());
        let cancel = CancellationToken::new();
        let mut connection = driver
            .connect(
                "two-directories",
                &dirs.side,
                &store,
                &dyn_writer,
                &cancel,
                agent_session_id,
                &[],
                None,
            )
            .await
            .expect("the fake agent spawns");
        let outcome = tokio::time::timeout(TURN_TIMEOUT, connection.prompt(prompt, &[]))
            .await
            .expect("the turn ends");
        assert_eq!(outcome, Ok(AgentRunOutcome::Completed));
        writer.get_text().await
    }

    pub(super) fn write_prompt(path: &Path) -> String {
        format!("write {}", path.display())
    }

    pub(super) fn paths(value: &serde_json::Value) -> Vec<PathBuf> {
        value
            .as_array()
            .expect("additionalDirectories is a list")
            .iter()
            .map(|path| PathBuf::from(path.as_str().expect("a path is a string")))
            .collect()
    }
}

/// The two-directory test: a session implements in its own directory, and a
/// later turn of the same conversation, loaded in that same directory with
/// a second directory granted, writes there. The grant is on that load
/// alone: the turns before and after it are held to the working directory.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_loaded_session_writes_in_a_second_directory_only_while_it_is_granted() {
    use fake_agent::{paths, turn, write_prompt, Dirs};
    tokio::task::LocalSet::new()
        .run_until(async {
            let dirs = Dirs::new("two-turns");

            // The implementation turn: a new session with no grant.
            let own = dirs.side.join("implemented.txt");
            let reply = turn(&dirs, "", None, vec![], &write_prompt(&own)).await;
            assert_eq!(reply, format!("WROTE {}", own.display()));
            assert!(own.is_file());
            let early = dirs.main.join("too-early.txt");
            let reply = turn(&dirs, "", Some("sess-1"), vec![], &write_prompt(&early)).await;
            assert_eq!(reply, format!("REFUSED {}", early.display()));
            assert!(!early.exists(), "the second directory is out of reach");

            // The integration turn: the same session, loaded where it was
            // created, with the second directory and the git directory.
            let landed = dirs.main.join("landed.txt");
            let reply = turn(
                &dirs,
                "",
                Some("sess-1"),
                dirs.grant(),
                &write_prompt(&landed),
            )
            .await;
            assert_eq!(reply, format!("WROTE {}", landed.display()));
            assert_eq!(
                std::fs::read_to_string(&landed).expect("the file landed"),
                "written by the agent\n"
            );
            let object = dirs.git_dir.join("object");
            let reply = turn(
                &dirs,
                "",
                Some("sess-1"),
                dirs.grant(),
                &write_prompt(&object),
            )
            .await;
            assert_eq!(reply, format!("WROTE {}", object.display()));
            let stray = dirs.elsewhere.join("stray.txt");
            let reply = turn(
                &dirs,
                "",
                Some("sess-1"),
                dirs.grant(),
                &write_prompt(&stray),
            )
            .await;
            assert_eq!(reply, format!("REFUSED {}", stray.display()));
            assert!(!stray.exists(), "the grant is the two directories only");

            // A later load without the list withdraws it.
            let late = dirs.main.join("too-late.txt");
            let reply = turn(&dirs, "", Some("sess-1"), vec![], &write_prompt(&late)).await;
            assert_eq!(reply, format!("REFUSED {}", late.display()));
            assert!(!late.exists());

            let requests = dirs.setup_requests();
            let methods: Vec<&str> = requests.iter().map(|(method, _)| method.as_str()).collect();
            assert_eq!(
                methods,
                [
                    "session/new",
                    "session/load",
                    "session/load",
                    "session/load",
                    "session/load",
                    "session/load"
                ]
            );
            for (method, params) in &requests {
                assert_eq!(
                    params["cwd"].as_str().map(PathBuf::from),
                    Some(dirs.side.clone()),
                    "every turn runs in the session's own directory ({method})"
                );
            }
            let granted: Vec<bool> = requests
                .iter()
                .map(|(_, params)| params.get("additionalDirectories").is_some())
                .collect();
            assert_eq!(
                granted,
                [false, false, true, true, true, false],
                "the field is on the integration loads only: {requests:#?}"
            );
            assert_eq!(paths(&requests[2].1["additionalDirectories"]), dirs.grant());
        })
        .await;
}

/// A session can be given its additional directories from the start.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_new_session_is_sent_its_additional_directories() {
    use fake_agent::{paths, turn, write_prompt, Dirs};
    tokio::task::LocalSet::new()
        .run_until(async {
            let dirs = Dirs::new("new");
            let landed = dirs.main.join("landed.txt");
            let reply = turn(&dirs, "", None, dirs.grant(), &write_prompt(&landed)).await;
            assert_eq!(reply, format!("WROTE {}", landed.display()));

            let requests = dirs.setup_requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].0, "session/new");
            assert_eq!(paths(&requests[0].1["additionalDirectories"]), dirs.grant());
        })
        .await;
}

/// An agent that does not advertise the capability is sent no list, on a
/// new session or a load, and the session still runs.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn an_agent_without_the_capability_is_sent_no_additional_directories() {
    use fake_agent::{turn, write_prompt, Dirs};
    tokio::task::LocalSet::new()
        .run_until(async {
            install_logger();
            let dirs = Dirs::new("no-capability");
            let own = dirs.side.join("implemented.txt");
            let reply = turn(
                &dirs,
                "no-capability",
                None,
                dirs.grant(),
                &write_prompt(&own),
            )
            .await;
            assert_eq!(reply, format!("WROTE {}", own.display()));
            let landed = dirs.main.join("landed.txt");
            let reply = turn(
                &dirs,
                "no-capability",
                Some("sess-1"),
                dirs.grant(),
                &write_prompt(&landed),
            )
            .await;
            assert_eq!(reply, format!("REFUSED {}", landed.display()));

            let requests = dirs.setup_requests();
            assert_eq!(requests.len(), 2);
            for (method, params) in &requests {
                assert!(
                    params.get("additionalDirectories").is_none(),
                    "{method} carried the field: {params:#?}"
                );
            }
            assert!(logged(
                "FakeAgent: agent does not advertise additional directories"
            ));
        })
        .await;
}

fn capabilities(additional_directories: bool) -> AgentCapabilities {
    use agent_client_protocol::schema::v1::{
        SessionAdditionalDirectoriesCapabilities, SessionCapabilities,
    };
    let session = SessionCapabilities::new();
    AgentCapabilities::default().session_capabilities(if additional_directories {
        session.additional_directories(SessionAdditionalDirectoriesCapabilities::new())
    } else {
        session
    })
}

#[test]
fn additional_directories_go_only_to_an_agent_that_advertises_them() {
    let wanted = vec![PathBuf::from("/worktree"), PathBuf::from("/clone/.git")];

    assert_eq!(
        additional_directories_to_send(&wanted, &capabilities(true), "Test"),
        wanted
    );
    assert!(additional_directories_to_send(&wanted, &capabilities(false), "Test").is_empty());
    assert!(additional_directories_to_send(&[], &capabilities(true), "Test").is_empty());
}

/// A relative path would be resolved against wherever the agent process
/// happens to run, so it is never sent.
#[test]
fn relative_additional_directories_are_left_out() {
    let wanted = vec![
        PathBuf::from("worktree"),
        PathBuf::from("/clone/.git"),
        PathBuf::from("../elsewhere"),
    ];

    assert_eq!(
        additional_directories_to_send(&wanted, &capabilities(true), "Test"),
        [PathBuf::from("/clone/.git")]
    );
}

/// An empty list is left off the request altogether, which is what a load
/// that withdraws an earlier grant sends.
#[test]
fn no_additional_directories_leaves_the_field_off_the_request() {
    let new = serde_json::to_value(NewSessionRequest::new("/side").additional_directories(vec![]))
        .expect("a request serializes");
    let load = serde_json::to_value(
        LoadSessionRequest::new("sess-1", "/side").additional_directories(vec![]),
    )
    .expect("a request serializes");
    assert!(new.get("additionalDirectories").is_none(), "{new}");
    assert!(load.get("additionalDirectories").is_none(), "{load}");

    let granted = serde_json::to_value(
        LoadSessionRequest::new("sess-1", "/side")
            .additional_directories(vec![PathBuf::from("/worktree")]),
    )
    .expect("a request serializes");
    assert_eq!(
        granted["additionalDirectories"],
        serde_json::json!(["/worktree"])
    );
}

#[test]
fn a_driver_has_no_additional_directories_until_it_is_given_some() {
    let local = AcpDriver::from_agent(&crate::types::AcpAgent {
        binary_path: PathBuf::from("/usr/local/bin/codex-acp"),
        acp_args: vec![],
        label: "Codex".to_string(),
    });
    assert!(local.additional_directories().is_empty());

    let wanted = vec![PathBuf::from("/worktree"), PathBuf::from("/clone/.git")];
    let granted = local.with_additional_directories(wanted.clone());
    assert_eq!(granted.additional_directories(), wanted);
    assert!(granted
        .with_additional_directories(Vec::new())
        .additional_directories()
        .is_empty());
}

/// The tables name harnesses Staged knows, and a harness that needs a mode
/// for its integration turn is one the mode is offered for.
#[test]
fn the_independent_session_tables_agree() {
    let known: Vec<&str> = KNOWN_AGENTS.iter().map(|agent| agent.id).collect();
    for id in &known {
        if integration_session_mode(id).is_some() {
            assert!(
                supports_independent_sessions(id),
                "{id} has an integration mode but is not offered independent sessions"
            );
        }
    }
    assert!(!supports_independent_sessions("unknown-harness"));
    assert_eq!(integration_session_mode("unknown-harness"), None);
    for id in crate::types::INDEPENDENT_SESSION_PROVIDERS {
        assert!(known.contains(id), "{id} is not a known agent");
        assert!(supports_independent_sessions(id));
    }
    // Not run against the real harness, so not offered.
    for id in ["pi", "amp"] {
        assert!(!supports_independent_sessions(id), "{id}");
        assert_eq!(integration_session_mode(id), None, "{id}");
    }
}

/// A wait before a conversation is loaded again is for the harness that was
/// seen refusing the load, and covers the longest it was seen refusing for.
#[test]
fn only_codex_waits_before_its_conversation_is_loaded_again() {
    for agent in KNOWN_AGENTS.iter() {
        match agent.id {
            "codex" => assert!(
                session_reload_settle_time(agent.id) > Some(Duration::from_secs(7)),
                "codex's app-server was seen outliving its bridge by seven seconds"
            ),
            id => assert_eq!(session_reload_settle_time(id), None, "{id}"),
        }
    }
    assert_eq!(session_reload_settle_time("unknown-harness"), None);
}
