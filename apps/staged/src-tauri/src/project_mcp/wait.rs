use std::future::Future;
use std::time::Duration;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub(super) fn duration(seconds: u64, has_progress_token: bool) -> Duration {
    // Sessionless HTTP holds response headers until the first message. A
    // caller without a progress token gets a bounded polling response.
    Duration::from_secs(if has_progress_token {
        seconds
    } else {
        seconds.min(30)
    })
}

/// Whether waiting longer cannot change what `payload` reports: the session
/// has ended, or it is paused and Staged has decided not to resume it by
/// itself (`will_auto_resume` false with a `manual_resume_reason`, both from
/// `repo_session_payload`). The second stays paused until the caller or a
/// person resumes it, so holding the call open would only delay telling the
/// caller that.
///
/// A paused session with `will_auto_resume` false and no reason has no retry
/// bookkeeping yet. The scheduler writes it on its next tick and may well
/// resume the session, so that one is still worth waiting for.
fn nothing_left_to_wait_for(payload: &Value) -> bool {
    let state = payload
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("failed");
    match state {
        "completed" | "cancelled" | "failed" => true,
        "paused" => {
            payload.get("will_auto_resume").and_then(Value::as_bool) == Some(false)
                && payload.get("manual_resume_reason").is_some()
        }
        _ => false,
    }
}

/// Poll `read_payload` until the session is terminal, the wait runs out, or
/// either token is cancelled. The reader is async so a store read can run on
/// the blocking pool rather than on the runtime worker serving the request.
pub(super) async fn wait_for_completion<F, Fut>(
    wait: Duration,
    request_ct: &CancellationToken,
    parent_ct: &CancellationToken,
    mut read_payload: F,
) -> String
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Value, String>>,
{
    let started = tokio::time::Instant::now();
    loop {
        match read_payload().await {
            Ok(payload) => {
                if nothing_left_to_wait_for(&payload) || started.elapsed() >= wait {
                    return payload.to_string();
                }
            }
            Err(e) => return e,
        }

        // Subtraction also handles u64::MAX without overflowing an Instant,
        // and a short requested wait does not round up to the polling interval.
        tokio::select! {
            _ = tokio::time::sleep(wait.saturating_sub(started.elapsed()).min(Duration::from_secs(2))) => {}
            _ = request_ct.cancelled() => break,
            _ = parent_ct.cancelled() => break,
        }
    }
    match read_payload().await {
        Ok(payload) => payload.to_string(),
        Err(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn waits_respect_requested_duration_and_cap_without_progress() {
        for (seconds, token, expected) in [
            (0, false, 0),
            (1, true, 1),
            (u64::MAX, false, 30),
            (330, true, 330),
        ] {
            let started = tokio::time::Instant::now();
            let result = wait_for_completion(
                duration(seconds, token),
                &CancellationToken::new(),
                &CancellationToken::new(),
                || std::future::ready(Ok(json!({"state": "running"}))),
            )
            .await;
            assert_eq!(result, r#"{"state":"running"}"#);
            assert_eq!(started.elapsed(), Duration::from_secs(expected));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_states_and_errors_return_immediately() {
        for payload in [
            Ok(json!({"state":"completed"})),
            Ok(json!({"state":"cancelled"})),
            Ok(json!({"state":"failed"})),
            Err("missing session".into()),
        ] {
            let started = tokio::time::Instant::now();
            let expected = payload.clone().map(|v| v.to_string()).unwrap_or_else(|e| e);
            let result = wait_for_completion(
                duration(u64::MAX, true),
                &CancellationToken::new(),
                &CancellationToken::new(),
                || std::future::ready(payload.clone()),
            )
            .await;
            assert_eq!(result, expected);
            assert_eq!(started.elapsed(), Duration::ZERO);
        }
    }

    /// A paused session Staged has decided not to resume stays paused however
    /// long the caller waits, so the wait reports it at once, whatever the
    /// reason. One Staged will resume is waited out like a running one, and
    /// so is one whose bookkeeping the scheduler has yet to write.
    #[tokio::test(start_paused = true)]
    async fn a_pause_that_needs_a_manual_resume_returns_immediately() {
        let manual = |reason: &str| json!({"state":"paused", "will_auto_resume": false, "manual_resume_reason": reason});
        for (payload, expected_secs) in [
            (manual("gave_up_retrying"), 0),
            (manual("tool_call_may_have_been_running"), 0),
            (manual("no_agent_session"), 0),
            (json!({"state":"paused", "will_auto_resume": true}), 240),
            // No bookkeeping yet: the next scheduler tick decides.
            (json!({"state":"paused", "will_auto_resume": false}), 240),
            // Not a shape the tool builds; without the answer, keep waiting.
            (json!({"state":"paused"}), 240),
            (
                json!({"state":"running", "will_auto_resume": false, "manual_resume_reason": "gave_up_retrying"}),
                240,
            ),
        ] {
            let started = tokio::time::Instant::now();
            let result = wait_for_completion(
                duration(240, true),
                &CancellationToken::new(),
                &CancellationToken::new(),
                || std::future::ready(Ok(payload.clone())),
            )
            .await;
            assert_eq!(result, payload.to_string());
            assert_eq!(
                started.elapsed(),
                Duration::from_secs(expected_secs),
                "{payload}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn request_and_parent_cancellation_return_the_latest_payload() {
        for cancel_parent in [false, true] {
            let request = CancellationToken::new();
            let parent = CancellationToken::new();
            let mut reads = 0;
            let result = wait_for_completion(duration(u64::MAX, true), &request, &parent, || {
                reads += 1;
                if cancel_parent {
                    parent.cancel();
                } else {
                    request.cancel();
                }
                std::future::ready(Ok(json!({"state":"running", "reads": reads})))
            })
            .await;
            assert_eq!(
                serde_json::from_str::<Value>(&result).unwrap(),
                json!({"state":"running", "reads":2})
            );
        }
    }
}
