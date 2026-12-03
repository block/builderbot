//! What `rate_limit_recovery_details` makes of the limits that need a wait
//! of hours or days, and of the failures that must not be given one:
//!
//! - a weekly limit, whose reset is days ahead;
//! - a subscription usage limit that reports no reset and no limit type,
//!   known only by its wording, and the reset its message prints;
//! - an API 429 or an overloaded provider, which keep their own kind
//!   whatever rate-limit info the turn left behind, and wait for no reset
//!   more than 48 hours ahead;
//! - a usage limit that only a person can clear, which is not waited out.
//!
//! The prompt errors are shaped as claude-agent-acp 0.109.0 builds them
//! (`turnErrorData`) around the SDK's `SDKRateLimitInfo`, and the messages
//! are the wordings the CLI and the provider APIs are known to use. None is
//! captured from a live limit.

use super::*;

/// 2026-06-30T19:00:00Z in epoch seconds: six days and four hours after
/// [`RESET_TEST_NOW_MILLIS`].
const WEEKLY_RESETS_AT_SECS: i64 = 1_782_846_000;

const API_429_MESSAGE: &str = r#"Internal error: API Error: 429 {"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed your organization's rate limit of 400,000 input tokens per minute."}}"#;
const OVERLOADED_MESSAGE: &str = r#"Internal error: API Error: 529 {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;

fn rejected_weekly_limit() -> serde_json::Value {
    serde_json::json!({
        "status": "rejected",
        "resetsAt": WEEKLY_RESETS_AT_SECS,
        "rateLimitType": "seven_day",
        "overageStatus": "rejected",
        "overageDisabledReason": "org_level_disabled",
        "isUsingOverage": false,
    })
}

/// The five-hour window while it is still open: what a `usage_update` earlier
/// in the turn carries when the account is close to its limit, not over it.
fn open_five_hour_window() -> serde_json::Value {
    serde_json::json!({
        "status": "allowed_warning",
        "resetsAt": 1_782_315_900,
        "rateLimitType": "five_hour",
        "utilization": 0.93,
    })
}

/// Provider metadata for a prompt that failed with `message` and the
/// bridge's `error_kind`, with no rate-limit info.
fn prompt_error(error_kind: &str, message: &str) -> serde_json::Value {
    serde_json::json!({ "acp": { "promptError": {
        "code": -32603,
        "message": message,
        "data": { "errorKind": error_kind },
    } } })
}

fn recovery(error: &str, metadata: Option<&serde_json::Value>) -> RateLimitRecovery {
    rate_limit_recovery_details(error, metadata, RESET_TEST_NOW_MILLIS)
}

#[test]
fn a_weekly_reset_days_ahead_is_kept() {
    // More than the 48 hours any other kind is trusted for.
    let metadata = claude_limit_metadata(Some(rejected_weekly_limit()), None);
    let error = "Prompt failed: You've hit your weekly limit · resets Jun 30, 7pm (UTC)";
    assert!(is_rate_limit_error(error, Some(&metadata)));

    let details = recovery(error, Some(&metadata));

    assert_eq!(
        details.resets_at.as_deref(),
        Some("2026-06-30T19:00:00.000Z")
    );
    assert_eq!(details.kind.as_deref(), Some("seven_day"));
}

#[test]
fn a_weekly_limit_with_no_reset_keeps_its_limit_type() {
    // `resetsAt` is optional in `SDKRateLimitInfo`. The limit type the
    // bridge names is more exact than the wording, so it stands; the reset
    // the message prints fills in the one the info left out.
    let mut metadata = claude_limit_metadata(
        Some(serde_json::json!({ "status": "rejected", "rateLimitType": "seven_day_opus" })),
        None,
    );

    let details = recovery("Prompt failed", Some(&metadata));

    assert_eq!(
        details.resets_at.as_deref(),
        Some("2026-06-24T15:46:00.000Z")
    );
    assert_eq!(details.kind.as_deref(), Some("seven_day_opus"));

    // With no reset printed either, there is none.
    metadata["acp"]["promptError"]["message"] =
        serde_json::json!("Internal error: You've hit your Opus limit");
    let details = recovery("Prompt failed", Some(&metadata));
    assert_eq!(details.resets_at, None);
    assert_eq!(details.kind.as_deref(), Some("seven_day_opus"));
}

#[test]
fn the_wording_of_a_reached_usage_limit_names_the_kind() {
    // With the reset each prints, where it prints one this reads, as the
    // end of its printed minute.
    for (message, resets_at) in [
        (
            "Internal error: You've hit your session limit · resets 3:45pm (UTC)",
            Some("2026-06-24T15:46:00.000Z"),
        ),
        (
            "Internal error: You've hit your weekly limit · resets Jun 30, 7pm (UTC)",
            Some("2026-06-30T19:01:00.000Z"),
        ),
        (
            "Internal error: You've hit your Opus limit · resets Jun 30, 7pm (UTC)",
            Some("2026-06-30T19:01:00.000Z"),
        ),
        ("Internal error: You\u{2019}ve hit your session limit", None),
        ("Internal error: You've reached your weekly limit", None),
        (
            "Internal error: You're out of extra usage · resets 3:45pm (UTC)",
            Some("2026-06-24T15:46:00.000Z"),
        ),
        (
            "Internal error: Claude usage limit reached. Your limit will reset at 3pm (UTC).",
            None,
        ),
    ] {
        let metadata = prompt_error("rate_limit", message);
        let details = recovery("Prompt failed", Some(&metadata));
        assert_eq!(details.resets_at.as_deref(), resets_at, "{message}");
        assert_eq!(details.kind.as_deref(), Some("usage_limit"), "{message}");
    }
}

#[test]
fn the_printed_reset_of_a_bare_error_is_read_in_its_zone() {
    // The two formats a freshly started Claude process refuses a prompt
    // with, captured on 2026-12-03 (16:02:55 AEDT). Each reset is the end
    // of its printed minute.
    const NOW_MILLIS: i64 = 1_796_274_175_896;
    for (message, resets_at) in [
        (
            "Internal error: You've hit your 5-hour limit · resets 4:10pm (Australia/Melbourne)",
            "2026-12-03T05:11:00.000Z",
        ),
        (
            "Internal error: You've hit your weekly limit · resets Dec 4 at 2am (Australia/Melbourne)",
            "2026-12-03T15:01:00.000Z",
        ),
    ] {
        let metadata = prompt_error("rate_limit", message);
        let details = rate_limit_recovery_details("Prompt failed", Some(&metadata), NOW_MILLIS);
        assert_eq!(details.resets_at.as_deref(), Some(resets_at), "{message}");
        assert_eq!(details.kind.as_deref(), Some("usage_limit"), "{message}");
    }
}

#[test]
fn a_structured_reset_wins_over_the_printed_one() {
    // The message prints 5pm; the info the turn left behind says 15:45.
    let message = "Internal error: You've hit your session limit · resets 5pm (UTC)";
    let reported = serde_json::json!({
        "status": "rejected",
        "resetsAt": 1_782_315_900,
        "rateLimitType": "five_hour",
    });

    // On the prompt error, and on the usage update alone.
    for metadata in [
        claude_limit_metadata(Some(reported.clone()), None),
        claude_limit_metadata(None, Some(reported.clone())),
    ] {
        let mut metadata = metadata;
        metadata["acp"]["promptError"]["message"] = serde_json::json!(message);
        let details = recovery("Prompt failed", Some(&metadata));
        assert_eq!(
            details.resets_at.as_deref(),
            Some("2026-06-24T15:45:00.000Z")
        );
        assert_eq!(details.kind.as_deref(), Some("five_hour"));
    }

    // And a reset on the error's own data.
    let mut metadata = prompt_error("rate_limit", message);
    metadata["acp"]["promptError"]["data"]["resetsAt"] = serde_json::json!(1_782_315_900);
    let details = recovery("Prompt failed", Some(&metadata));
    assert_eq!(
        details.resets_at.as_deref(),
        Some("2026-06-24T15:45:00.000Z")
    );
}

#[test]
fn a_structured_reset_already_past_gives_way_to_a_printed_one_ahead() {
    // A stale `rejected` info whose reset (14:30) is half an hour past,
    // with a message printing a reset still ahead (5pm).
    let stale = serde_json::json!({
        "status": "rejected",
        "resetsAt": 1_782_311_400,
        "rateLimitType": "five_hour",
    });
    let with_message = |message: &str| {
        let mut metadata = claude_limit_metadata(Some(stale.clone()), None);
        metadata["acp"]["promptError"]["message"] = serde_json::json!(message);
        metadata
    };

    let metadata = with_message("Internal error: You've hit your session limit · resets 5pm (UTC)");
    let details = recovery("Prompt failed", Some(&metadata));
    assert_eq!(
        details.resets_at.as_deref(),
        Some("2026-06-24T17:01:00.000Z")
    );
    // The info's limit type went stale with its reset, so the kind is the
    // wording's.
    assert_eq!(details.kind.as_deref(), Some("usage_limit"));

    // A printed reset that has passed too, or none that can be read, leaves
    // the structured one.
    for message in [
        "Internal error: You've hit your session limit · resets 2:30pm (UTC)",
        "Internal error: You've hit your session limit · resets 5pm (Nowhere/Special)",
        "Internal error: You've hit your session limit",
    ] {
        let metadata = with_message(message);
        let details = recovery("Prompt failed", Some(&metadata));
        assert_eq!(
            details.resets_at.as_deref(),
            Some("2026-06-24T14:30:00.000Z"),
            "{message}"
        );
        // Kept with its reset, the info's limit type stands too.
        assert_eq!(details.kind.as_deref(), Some("five_hour"), "{message}");
    }
}

#[test]
fn a_printed_reset_replacing_a_stale_one_does_not_take_the_stale_limit_type() {
    // A stale five-hour info (its 14:30 reset half an hour past) beside a
    // message printing the weekly reset: the reset is the printed one, and
    // the kind must not name the five-hour window it no longer belongs to.
    let stale = serde_json::json!({
        "status": "rejected",
        "resetsAt": 1_782_311_400,
        "rateLimitType": "five_hour",
    });
    // On the prompt error, and on the usage update alone.
    for metadata in [
        claude_limit_metadata(Some(stale.clone()), None),
        claude_limit_metadata(None, Some(stale.clone())),
    ] {
        let mut metadata = metadata;
        metadata["acp"]["promptError"]["message"] = serde_json::json!(
            "Internal error: You've hit your weekly limit · resets Jun 30, 7pm (UTC)"
        );
        let details = recovery("Prompt failed", Some(&metadata));
        assert_eq!(
            details.resets_at.as_deref(),
            Some("2026-06-30T19:01:00.000Z")
        );
        assert_eq!(details.kind.as_deref(), Some("usage_limit"));
    }
}

#[test]
fn the_grace_boundary_of_a_printed_reset_falls_back_safely() {
    // 59 minutes after the printed 2pm (UTC), either form is still that
    // reset, as the end of its minute; the scheduler sends it to the
    // minute-scale backoff.
    const WITHIN: i64 = RESET_TEST_NOW_MILLIS - 60_000;
    // 61 minutes after it, either form rolls to its next occurrence, and
    // both are dropped: the date a year ahead is past any allowance, and the
    // time of day a day ahead is further than a session limit resets.
    const BEYOND: i64 = RESET_TEST_NOW_MILLIS + 60_000;
    for message in [
        "Internal error: You've hit your session limit · resets 2pm (UTC)",
        "Internal error: You've hit your weekly limit · resets Jun 24 at 2pm (UTC)",
    ] {
        let metadata = prompt_error("rate_limit", message);

        let details = rate_limit_recovery_details("Prompt failed", Some(&metadata), WITHIN);
        assert_eq!(
            details.resets_at.as_deref(),
            Some("2026-06-24T14:01:00.000Z"),
            "{message}"
        );

        let details = rate_limit_recovery_details("Prompt failed", Some(&metadata), BEYOND);
        assert_eq!(details.resets_at, None, "{message}");
        assert_eq!(details.kind.as_deref(), Some("usage_limit"), "{message}");
    }
}

#[test]
fn a_printed_reset_that_cannot_be_used_falls_back_to_none() {
    for message in [
        // A zone the database does not know.
        "Internal error: You've hit your session limit · resets 3:45pm (Nowhere/Special)",
        // Not a time.
        "Internal error: You've hit your session limit · resets soon (UTC)",
        // A date two weeks past is next year's, far beyond any allowance.
        "Internal error: You've hit your weekly limit · resets Jun 10 at 7pm (UTC)",
    ] {
        let metadata = prompt_error("rate_limit", message);
        let details = recovery("Prompt failed", Some(&metadata));
        assert_eq!(details.resets_at, None, "{message}");
        assert_eq!(details.kind.as_deref(), Some("usage_limit"), "{message}");
    }

    // An overloaded provider is never a usage limit, so its text is not
    // read for a reset either.
    let metadata = prompt_error(
        "overloaded",
        "Internal error: You've hit your session limit · resets 3:45pm (UTC)",
    );
    let details = recovery("Prompt failed", Some(&metadata));
    assert_eq!(details.resets_at, None);
    assert_eq!(details.kind.as_deref(), Some("overloaded"));
}

#[test]
fn a_bare_status_gives_way_to_the_wording() {
    // Rate-limit info with neither a limit type nor a reset: the message is
    // the better name for the kind.
    let metadata = claude_limit_metadata(Some(serde_json::json!({ "status": "rejected" })), None);

    let details = recovery("Prompt failed", Some(&metadata));

    assert_eq!(
        details.resets_at.as_deref(),
        Some("2026-06-24T15:46:00.000Z")
    );
    assert_eq!(details.kind.as_deref(), Some("usage_limit"));
}

#[test]
fn an_api_rate_limit_keeps_its_own_kind() {
    let metadata = prompt_error("rate_limit", API_429_MESSAGE);
    let error = format!("Prompt failed: {API_429_MESSAGE}");
    assert!(is_rate_limit_error(&error, Some(&metadata)));

    let details = recovery(&error, Some(&metadata));

    assert_eq!(details.resets_at, None);
    assert_eq!(details.kind.as_deref(), Some("rate_limit"));
}

#[test]
fn an_overloaded_provider_keeps_its_own_kind() {
    let metadata = prompt_error("overloaded", OVERLOADED_MESSAGE);
    let error = format!("Prompt failed: {OVERLOADED_MESSAGE}");
    assert!(is_rate_limit_error(&error, Some(&metadata)));

    let details = recovery(&error, Some(&metadata));
    assert_eq!(details.resets_at, None);
    assert_eq!(details.kind.as_deref(), Some("overloaded"));

    // The bridge's kind stands even against usage-limit wording.
    let metadata = prompt_error(
        "overloaded",
        "Internal error: You've hit your session limit",
    );
    let details = recovery("Prompt failed", Some(&metadata));
    assert_eq!(details.kind.as_deref(), Some("overloaded"));
}

#[test]
fn the_info_of_a_window_still_open_gives_no_reset_and_no_kind() {
    // The turn sent a usage update while the five-hour window was close to
    // its limit, then failed on something else. That window's end is not
    // when an overloaded provider or an API 429 clears.
    for (error_kind, message) in [
        ("overloaded", OVERLOADED_MESSAGE),
        ("rate_limit", API_429_MESSAGE),
    ] {
        let mut metadata = prompt_error(error_kind, message);
        metadata["acp"]["usageUpdate"] = serde_json::json!({
            "sessionUpdate": "usage_update",
            "used": 51_234,
            "size": 200_000,
            "_meta": { "_claude/rateLimit": open_five_hour_window() },
        });

        let details = recovery("Prompt failed", Some(&metadata));

        assert_eq!(details.resets_at, None, "{error_kind}");
        assert_eq!(details.kind.as_deref(), Some(error_kind), "{error_kind}");
    }

    // The same info on the prompt error itself, and with `allowed`.
    for status in ["allowed", "allowed_warning"] {
        let mut open = open_five_hour_window();
        open["status"] = serde_json::json!(status);
        let mut metadata = prompt_error("rate_limit", API_429_MESSAGE);
        metadata["acp"]["promptError"]["data"]["rateLimit"] = open;

        let details = recovery("Prompt failed", Some(&metadata));

        assert_eq!(details.resets_at, None, "{status}");
        assert_eq!(details.kind.as_deref(), Some("rate_limit"), "{status}");
    }
}

/// The weekly window of an account drawing on extra usage: the base window
/// stays `rejected` while the account's turns run. The CLI sets
/// `isUsingOverage` from the other two fields (0.3.328), so they agree.
fn weekly_window_on_extra_usage() -> serde_json::Value {
    let mut window = rejected_weekly_limit();
    window["overageStatus"] = serde_json::json!("allowed");
    window["isUsingOverage"] = serde_json::json!(true);
    window
}

fn usage_update_with(rate_limit: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "sessionUpdate": "usage_update",
        "used": 51_234,
        "size": 200_000,
        "_meta": { "_claude/rateLimit": rate_limit },
    })
}

#[test]
fn the_info_of_an_account_on_extra_usage_gives_no_reset_and_no_kind() {
    // The turn ran on extra usage and died on an API 429 or a 529. The base
    // window's end, six days on, is not when either clears.
    for (error_kind, message) in [
        ("rate_limit", API_429_MESSAGE),
        ("overloaded", OVERLOADED_MESSAGE),
    ] {
        let mut metadata = prompt_error(error_kind, message);
        metadata["acp"]["usageUpdate"] = usage_update_with(weekly_window_on_extra_usage());

        let details = recovery("Prompt failed", Some(&metadata));

        assert_eq!(details.resets_at, None, "{error_kind}");
        assert_eq!(details.kind.as_deref(), Some(error_kind), "{error_kind}");
    }

    // The same info on the prompt error itself.
    let mut metadata = prompt_error("rate_limit", API_429_MESSAGE);
    metadata["acp"]["promptError"]["data"]["rateLimit"] = weekly_window_on_extra_usage();

    let details = recovery("Prompt failed", Some(&metadata));

    assert_eq!(details.resets_at, None);
    assert_eq!(details.kind.as_deref(), Some("rate_limit"));
}

#[test]
fn a_refusal_flagged_overage_in_use_keeps_its_reset_and_limit_type() {
    // `overageInUse` is the provider's raw header, sent on only when true.
    // With `isUsingOverage` false and the extra usage itself `rejected`,
    // nothing is letting the request through: the turn was refused, and its
    // reset is the one to wait for.
    let mut refused = rejected_weekly_limit();
    refused["overageInUse"] = serde_json::json!(true);
    let metadata = claude_limit_metadata(Some(refused), None);

    let details = recovery("Prompt failed", Some(&metadata));

    assert_eq!(
        details.resets_at.as_deref(),
        Some("2026-06-30T19:00:00.000Z")
    );
    assert_eq!(details.kind.as_deref(), Some("seven_day"));
}

#[test]
fn an_overloaded_prompt_reads_nothing_from_the_usage_update() {
    // A usage update that says the weekly limit was reached, with no sign
    // of extra usage. The bridge failed the prompt as overloaded, and a 529
    // does not clear when a subscription window ends.
    let mut metadata = prompt_error("overloaded", OVERLOADED_MESSAGE);
    metadata["acp"]["usageUpdate"] = usage_update_with(rejected_weekly_limit());
    let error = format!("Prompt failed: {OVERLOADED_MESSAGE}");

    let details = recovery(&error, Some(&metadata));

    assert_eq!(details.resets_at, None);
    assert_eq!(details.kind.as_deref(), Some("overloaded"));

    // For a `rate_limit` failure the same usage update is the limit.
    let mut metadata = prompt_error("rate_limit", "Internal error");
    metadata["acp"]["usageUpdate"] = usage_update_with(rejected_weekly_limit());

    let details = recovery("Prompt failed", Some(&metadata));

    assert_eq!(
        details.resets_at.as_deref(),
        Some("2026-06-30T19:00:00.000Z")
    );
    assert_eq!(details.kind.as_deref(), Some("seven_day"));
}

#[test]
fn info_with_no_status_is_not_a_reached_limit() {
    // Nothing says the window was closed, so its reset and limit type are
    // not read, on the prompt error or the usage update.
    let no_status = serde_json::json!({
        "resetsAt": WEEKLY_RESETS_AT_SECS,
        "rateLimitType": "seven_day",
    });
    for status in [None, Some(""), Some("  ")] {
        let mut info = no_status.clone();
        if let Some(status) = status {
            info["status"] = serde_json::json!(status);
        }
        let mut metadata = prompt_error("rate_limit", API_429_MESSAGE);
        metadata["acp"]["promptError"]["data"]["rateLimit"] = info.clone();
        metadata["acp"]["usageUpdate"] = usage_update_with(info);

        let details = recovery("Prompt failed", Some(&metadata));

        assert_eq!(details.resets_at, None, "{status:?}");
        assert_eq!(details.kind.as_deref(), Some("rate_limit"), "{status:?}");
    }
}

#[test]
fn a_reset_days_ahead_is_kept_only_for_a_usage_limit() {
    // The reset at the top level of the prompt error's data is read for
    // every kind. Six days on, an API 429 and an overloaded provider do not
    // keep it: nothing would wait for it.
    for (error_kind, message) in [
        ("rate_limit", API_429_MESSAGE),
        ("overloaded", OVERLOADED_MESSAGE),
    ] {
        for field in ["resetsAt", "retryAt"] {
            let mut metadata = prompt_error(error_kind, message);
            metadata["acp"]["promptError"]["data"][field] =
                serde_json::json!(WEEKLY_RESETS_AT_SECS);
            let details = recovery("Prompt failed", Some(&metadata));
            assert_eq!(details.resets_at, None, "{error_kind} {field}");
            assert_eq!(details.kind.as_deref(), Some(error_kind));

            // As an RFC3339 string, which is stored as written.
            metadata["acp"]["promptError"]["data"][field] =
                serde_json::json!("2026-06-30T19:00:00Z");
            let details = recovery("Prompt failed", Some(&metadata));
            assert_eq!(details.resets_at, None, "{error_kind} {field}");

            // Within 48 hours it stands, as it did.
            metadata["acp"]["promptError"]["data"][field] = serde_json::json!(1_782_315_900);
            let details = recovery("Prompt failed", Some(&metadata));
            assert_eq!(
                details.resets_at.as_deref(),
                Some("2026-06-24T15:45:00.000Z"),
                "{error_kind} {field}"
            );
        }
    }

    // A usage limit known by its wording keeps the same reset.
    let mut metadata = prompt_error(
        "rate_limit",
        "Internal error: You've hit your weekly limit · resets Jun 30, 7pm (UTC)",
    );
    metadata["acp"]["promptError"]["data"]["resetsAt"] = serde_json::json!(WEEKLY_RESETS_AT_SECS);
    let details = recovery("Prompt failed", Some(&metadata));
    assert_eq!(
        details.resets_at.as_deref(),
        Some("2026-06-30T19:00:00.000Z")
    );
    assert_eq!(details.kind.as_deref(), Some("usage_limit"));
}

#[test]
fn a_usage_limit_that_needs_a_person_is_not_named_one() {
    // The rest of the SDK's `USAGE_LIMIT_ERROR_PREFIXES` (0.3.328): credits
    // to buy or a setting an admin has to change. Waiting clears none of
    // them, so they keep the kind and the backoff they had.
    for message in [
        "You're out of usage credits",
        "Your org is out of usage · add funds to continue",
        "Your org is out of usage · contact your admin",
        "Your seat type doesn't include usage credits",
        "Your seat type doesn't include usage",
        "Your usage allocation has been disabled by your admin",
        "Your group's usage limit is set to $0",
        "Your group\u{2019}s usage limit is set to $0",
        "Fable 5 requires usage credits",
        "Your seat type doesn't include extra usage",
    ] {
        let metadata = prompt_error("rate_limit", &format!("Internal error: {message}"));
        let details = recovery("Prompt failed", Some(&metadata));
        assert_eq!(details.kind.as_deref(), Some("rate_limit"), "{message}");

        // And as text alone.
        assert_ne!(
            recovery(message, None).kind.as_deref(),
            Some("usage_limit"),
            "{message}"
        );
    }
}

#[test]
fn api_wording_behind_a_usage_limit_phrase_is_still_an_api_limit() {
    for message in [
        "You've hit your rate limit. Please try again later.",
        "You've reached your rate limit for requests per minute",
        "Rate limit reached for requests",
        "5-hour limit reached ∙ resets 3pm",
    ] {
        let metadata = prompt_error("rate_limit", &format!("Internal error: {message}"));
        let details = recovery("Prompt failed", Some(&metadata));
        assert_eq!(details.kind.as_deref(), Some("rate_limit"), "{message}");
    }
}

#[test]
fn a_reached_limit_is_read_past_the_info_of_an_open_window() {
    // The prompt error still describes the five-hour window as open; the
    // usage update is the one that says the weekly limit was reached.
    let metadata =
        claude_limit_metadata(Some(open_five_hour_window()), Some(rejected_weekly_limit()));

    let details = recovery("Prompt failed", Some(&metadata));

    assert_eq!(
        details.resets_at.as_deref(),
        Some("2026-06-30T19:00:00.000Z")
    );
    assert_eq!(details.kind.as_deref(), Some("seven_day"));
}

#[test]
fn the_wording_is_read_from_the_prompt_error_not_the_text_around_it() {
    // The driver error can carry agent stderr and model output. An API 429
    // in a session that happens to be talking about usage limits is still
    // an API 429.
    let metadata = prompt_error("rate_limit", API_429_MESSAGE);
    let error = format!(
        "Prompt failed: {API_429_MESSAGE}\nstderr: test \"You've hit your session limit\" passed"
    );

    let details = recovery(&error, Some(&metadata));

    assert_eq!(details.kind.as_deref(), Some("rate_limit"));
}

#[test]
fn with_no_metadata_the_wording_is_read_from_the_innermost_sentence() {
    // No prompt error was recorded, as for Codex and any agent that fails
    // with text alone. The driver error is the SDK error's `Debug` with the
    // agent's stderr after it, where a session working on limit code quotes
    // the wording. What failed is an API 429.
    let quoting = concat!(
        r#"ACP protocol failed: Error { code: -32603, message: "Internal error", "#,
        r#"data: Some(String("Prompt failed: Error { code: -32000, "#,
        r#"message: \"stream error: HTTP 429 Too Many Requests\", data: None }")) }"#,
        "\nstderr: test \"You've hit your session limit\" passed\n",
        "assistant: the usage limit copy now reads \"You've reached your weekly limit\"",
    );
    assert!(is_rate_limit_error(quoting, None));
    assert_eq!(
        innermost_error_sentence(quoting).as_deref(),
        Some("stream error: HTTP 429 Too Many Requests")
    );

    let details = recovery(quoting, None);

    assert_eq!(details.resets_at, None);
    assert_eq!(details.kind.as_deref(), Some("rate_limit"));

    // The same error with the usage limit as what failed.
    let reached = concat!(
        r#"ACP protocol failed: Error { code: -32603, message: "Internal error", "#,
        r#"data: Some(String("Prompt failed: Error { code: -32000, "#,
        r#"message: \"You've hit your usage limit. Try again at 12:58 PM.\", data: None }")) }"#,
        "\nstderr: HTTP 429 Too Many Requests",
    );
    assert_eq!(recovery(reached, None).kind.as_deref(), Some("usage_limit"));

    // A prompt error recorded without a message is read the same way.
    let no_message = serde_json::json!({ "acp": { "promptError": {
        "code": -32603,
        "data": { "errorKind": "rate_limit" },
    } } });
    assert_eq!(
        recovery(quoting, Some(&no_message)).kind.as_deref(),
        Some("rate_limit")
    );
    assert_eq!(
        recovery(reached, Some(&no_message)).kind.as_deref(),
        Some("usage_limit")
    );
}

#[test]
fn an_error_with_no_metadata_is_named_by_its_text() {
    // Codex reports a subscription limit as text alone.
    let codex =
        "You've hit your usage limit. Upgrade to Pro or try again at Jul 12th, 2026 12:58 PM.";
    assert_eq!(recovery(codex, None).kind.as_deref(), Some("usage_limit"));
    assert_eq!(recovery(codex, None).resets_at, None);

    // API wordings are not usage limits, "quota" included.
    for api in [
        "HTTP 429 returned by provider",
        "Too many requests",
        "You exceeded your current quota",
        "RESOURCE_EXHAUSTED: Quota exceeded for requests per minute",
    ] {
        assert!(is_rate_limit_error(api, None), "{api}");
        assert_eq!(
            recovery(api, None).kind.as_deref(),
            Some("rate_limit"),
            "{api}"
        );
    }
    assert_eq!(
        recovery("provider overloaded, usage limit unknown", None)
            .kind
            .as_deref(),
        Some("overloaded")
    );
}
