//! The reset time a Claude usage-limit message prints, for a failure that
//! reported no structured one.
//!
//! A turn refused by a freshly started agent process never reaches the API,
//! so the SDK sends no `rate_limit_event` and the bridge has no
//! `rateLimit` to put on the error: the error is a bare
//! `{ errorKind: "rate_limit" }`. That is every message sent to an idle
//! session while over the limit and every refused auto-resume, since each
//! starts a new process. The CLI's message still names the reset, in the
//! account's zone:
//!
//! - `You've hit your 5-hour limit · resets 4:10pm (Australia/Melbourne)`:
//!   a time of day, the next occurrence of it in that zone;
//! - `You've hit your weekly limit · resets Dec 3 at 2am (Australia/Melbourne)`:
//!   a date and a time, with no year.
//!
//! The date may also be followed by a comma instead of `at`
//! (`resets Jun 30, 7pm (UTC)`).

use std::sync::OnceLock;

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::Timestamp;

/// How far in the past a printed reset may sit and still be read as that
/// reset rather than as its next occurrence.
///
/// The CLI refuses a prompt only while its saved reset is ahead, so a
/// printed reset is in the past only by its truncation to the minute, clock
/// skew, or the time the error took to be handled. A just-passed reset
/// leaves the pause on the minute-scale backoff, since its window is due to
/// have reopened, where the next day's occurrence would park it for a day.
///
/// A reset further past than this (the CLI's clock more than an hour behind
/// Staged's, say on a workstation, or its saved state stale) is rolled to
/// its next occurrence, and the two formats then fail differently:
///
/// - a date (`Dec 3 at 2am`) rolls a year ahead, past any allowance, so the
///   reset is dropped and the pause takes the slow schedule a usage limit
///   with no reset gets (40–50 min);
/// - a time of day (`4:10pm`) rolls a day ahead, which is within the
///   allowance, and would park the pause for about 22 hours. So a time of
///   day more than [`TIME_OF_DAY_MAX_LEAD_MS`] ahead is dropped the same
///   way, unless the message names a long window (see
///   [`names_a_long_window`]). This fails closed: any wording not known to
///   be a weekly or model-specific limit (`5-hour`, `session`, a bare
///   `You've hit your limit`, a future rewording) is held to the five-hour
///   window, so a wording miss costs the slow schedule's extra attempts,
///   not a day. The cost runs the other way for a long window printed with a
///   time alone: a weekly limit cannot be told from its next-day occurrence
///   and keeps the day's wait, and one in a wording not recognised as long,
///   6–24 hours ahead, takes the slow schedule instead of its reset.
///
/// A wider grace would keep more of those past resets, but would also read
/// a time-of-day reset that is genuinely almost a day ahead as just passed.
const JUST_PASSED_GRACE_MS: i64 = 60 * 60_000;

/// The furthest ahead a time-of-day reset is trusted unless the message
/// names a long window: the five-hour window, with an hour to spare for
/// clock skew and DST. Further than this it is taken for a past reset
/// rolled to the next day (see [`JUST_PASSED_GRACE_MS`]).
const TIME_OF_DAY_MAX_LEAD_MS: i64 = 6 * 60 * 60_000;

/// A printed reset is truncated to the minute, so the real one can fall up
/// to a minute after it (`4:10pm` for 16:10:45). The reset is taken as the
/// end of its printed minute, so a retry scheduled just after it cannot land
/// before the window reopens; a CLI that rounds instead costs the wait at
/// most a minute.
const PRINTED_MINUTE_MS: i64 = 60_000;

/// The reset `message` prints, as UTC millis, when it has one in either
/// format and names a zone the timezone database knows.
///
/// That is the end of the printed minute (see [`PRINTED_MINUTE_MS`]) of the
/// instant [`printed_reset`] reads. A time of day more than
/// [`TIME_OF_DAY_MAX_LEAD_MS`] ahead gives `None` unless the message names a
/// long window, as does anything [`printed_reset`] cannot read.
/// The caller still checks the result against the allowance for the limit's
/// kind.
pub(super) fn reset_millis_from_usage_limit_message(message: &str, now_millis: i64) -> Option<i64> {
    let printed = printed_reset(message, now_millis)?;
    let reset_millis = printed.millis.checked_add(PRINTED_MINUTE_MS)?;
    let implausibly_far = !printed.has_date
        && !names_a_long_window(message)
        && reset_millis.saturating_sub(now_millis) > TIME_OF_DAY_MAX_LEAD_MS;
    (!implausibly_far).then_some(reset_millis)
}

/// A reset as printed, to the minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrintedReset {
    /// The instant the printed wall-clock time names, in UTC millis.
    millis: i64,
    /// Whether the message printed a date, not a time of day alone.
    has_date: bool,
}

/// The instant the reset in `message` names, when it has one in either
/// format and names a zone the timezone database knows.
///
/// Of the instants the printed wall-clock time can mean (the day before,
/// that day or the day after for a time of day; the year before, that year
/// or the year after for a date), the earliest one no more than
/// [`JUST_PASSED_GRACE_MS`] in the past is taken: the next occurrence, or
/// one that has only just passed. A time that falls in a DST gap is moved
/// forward by the gap, and one that is repeated takes its first occurrence
/// (jiff's `compatible` disambiguation).
///
/// `None` for text with no reset in these formats, an impossible time or
/// date, or an unknown zone.
fn printed_reset(message: &str, now_millis: i64) -> Option<PrintedReset> {
    let captures = reset_pattern().captures(message)?;
    let hour12: i8 = captures.name("hour")?.as_str().parse().ok()?;
    let minute: i8 = captures
        .name("minute")
        .map_or(Some(0), |minute| minute.as_str().parse().ok())?;
    if !(1..=12).contains(&hour12) || !(0..=59).contains(&minute) {
        return None;
    }
    let pm = captures
        .name("meridiem")?
        .as_str()
        .eq_ignore_ascii_case("pm");
    let hour = hour12 % 12 + if pm { 12 } else { 0 };
    let zone = TimeZone::get(captures.name("zone")?.as_str()).ok()?;

    let now = Timestamp::from_millisecond(now_millis).ok()?;
    let today = now.to_zoned(zone.clone()).date();
    let has_date = captures.name("month").is_some() && captures.name("day").is_some();
    let candidate_dates: Vec<Date> = match (captures.name("month"), captures.name("day")) {
        (Some(month), Some(day)) => {
            let month = month_number(month.as_str())?;
            let day: i8 = day.as_str().parse().ok()?;
            [-1, 0, 1]
                .into_iter()
                .filter_map(|offset| Date::new(today.year().checked_add(offset)?, month, day).ok())
                .collect()
        }
        _ => [today.yesterday().ok(), Some(today), today.tomorrow().ok()]
            .into_iter()
            .flatten()
            .collect(),
    };

    let earliest_accepted = now_millis.saturating_sub(JUST_PASSED_GRACE_MS);
    candidate_dates
        .into_iter()
        .filter_map(|date| {
            let wall_clock: DateTime = date.at(hour, minute, 0, 0);
            wall_clock.to_zoned(zone.clone()).ok()
        })
        .map(|zoned| zoned.timestamp().as_millisecond())
        .filter(|millis| *millis >= earliest_accepted)
        .min()
        .map(|millis| PrintedReset { millis, has_date })
}

/// Whether `message` names a limit whose window runs longer than a day, so
/// a time-of-day reset up to a day ahead is plausible: the weekly limit
/// (`You've hit your weekly limit`, `7-day`) or a model-specific one
/// (`... your Opus limit`, `... your Sonnet limit`), both seven-day windows.
///
/// Anything else, a 5-hour or session limit or a wording not listed here, is
/// treated as the five-hour window (see [`JUST_PASSED_GRACE_MS`]).
fn names_a_long_window(message: &str) -> bool {
    let message = message.to_lowercase();
    [
        "week",
        "7-day",
        "7 day",
        "seven-day",
        "seven day",
        "opus",
        "sonnet",
    ]
    .iter()
    .any(|wording| message.contains(wording))
}

/// `resets`, then an optional `<Mon> <d>` followed by a comma or `at`, a
/// 12-hour time with optional minutes, and the IANA zone in parentheses.
fn reset_pattern() -> &'static regex::Regex {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        regex::Regex::new(
            r"(?ix)
            \bresets\s+
            (?:
                (?P<month>jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?\s+
                (?P<day>\d{1,2})(?:st|nd|rd|th)?
                (?:\s*,\s*|\s+)(?:at\s+)?
            )?
            (?P<hour>\d{1,2})(?::(?P<minute>\d{2}))?\s*(?P<meridiem>am|pm)
            \s*\(\s*(?P<zone>[A-Za-z0-9_+\-/]+)\s*\)",
        )
        .expect("the reset pattern compiles")
    })
}

fn month_number(name: &str) -> Option<i8> {
    let prefix = name.get(..3)?.to_ascii_lowercase();
    let index = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ]
    .iter()
    .position(|month| *month == prefix)?;
    i8::try_from(index + 1).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A UTC instant in millis.
    fn utc(text: &str) -> i64 {
        text.parse::<Timestamp>().unwrap().as_millisecond()
    }

    fn rfc3339(millis: i64) -> String {
        Timestamp::from_millisecond(millis).unwrap().to_string()
    }

    /// The instant the reset `message` prints names at `now`, as an RFC3339
    /// UTC instant.
    fn reset_at(message: &str, now: &str) -> Option<String> {
        printed_reset(message, utc(now)).map(|reset| rfc3339(reset.millis))
    }

    /// The reset `message` gives at `now` once rounded up and checked, as an
    /// RFC3339 UTC instant.
    fn rounded_reset_at(message: &str, now: &str) -> Option<String> {
        reset_millis_from_usage_limit_message(message, utc(now)).map(rfc3339)
    }

    const MELBOURNE_LIMIT: &str =
        "Internal error: You've hit your 5-hour limit · resets 4:10pm (Australia/Melbourne)";

    #[test]
    fn a_time_of_day_is_its_next_occurrence_in_the_zone() {
        // 16:02:55 AEDT (UTC+11) on 2026-12-03, as in the support report.
        assert_eq!(
            reset_at(MELBOURNE_LIMIT, "2026-12-03T05:02:55Z").as_deref(),
            Some("2026-12-03T05:10:00Z")
        );
    }

    #[test]
    fn a_time_of_day_without_minutes_is_on_the_hour() {
        assert_eq!(
            reset_at(
                "You've hit your 5-hour limit · resets 4pm (Australia/Melbourne)",
                "2026-12-03T02:00:00Z"
            )
            .as_deref(),
            Some("2026-12-03T05:00:00Z")
        );
    }

    #[test]
    fn twelve_am_is_midnight_and_twelve_pm_is_noon() {
        let now = "2026-06-24T08:00:00Z";
        assert_eq!(
            reset_at("resets 12pm (UTC)", now).as_deref(),
            Some("2026-06-24T12:00:00Z")
        );
        assert_eq!(
            reset_at("resets 12:30pm (UTC)", now).as_deref(),
            Some("2026-06-24T12:30:00Z")
        );
        assert_eq!(
            reset_at("resets 12am (UTC)", now).as_deref(),
            Some("2026-06-25T00:00:00Z")
        );
        assert_eq!(
            reset_at("resets 12:10am (UTC)", now).as_deref(),
            Some("2026-06-25T00:10:00Z")
        );
        assert_eq!(
            reset_at("resets 11:59am (UTC)", now).as_deref(),
            Some("2026-06-24T11:59:00Z")
        );
        assert_eq!(
            reset_at("resets 1am (UTC)", "2026-06-24T00:30:00Z").as_deref(),
            Some("2026-06-24T01:00:00Z")
        );
    }

    #[test]
    fn a_time_of_day_already_past_is_the_next_day() {
        // 23:30 in Melbourne: a 12:10am reset is the next calendar day there.
        assert_eq!(
            reset_at(
                "You've hit your 5-hour limit · resets 12:10am (Australia/Melbourne)",
                "2026-12-03T12:30:00Z"
            )
            .as_deref(),
            Some("2026-12-03T13:10:00Z")
        );
        // Well past today's 4:10pm: tomorrow's.
        assert_eq!(
            reset_at(MELBOURNE_LIMIT, "2026-12-03T08:00:00Z").as_deref(),
            Some("2026-12-04T05:10:00Z")
        );
    }

    #[test]
    fn a_time_of_day_that_just_passed_stays_today() {
        // Three minutes after the reset: the window is due to have reopened,
        // not to reset again tomorrow.
        assert_eq!(
            reset_at(MELBOURNE_LIMIT, "2026-12-03T05:13:00Z").as_deref(),
            Some("2026-12-03T05:10:00Z")
        );
    }

    #[test]
    fn the_grace_for_a_just_passed_reset_is_an_hour_for_either_form() {
        // 4:10pm AEDT is 05:10Z. 59 minutes past it is still that reset;
        // 61 minutes past it is the next occurrence.
        const DATED: &str =
            "You've hit your weekly limit · resets Dec 3 at 4:10pm (Australia/Melbourne)";
        let within = "2026-12-03T06:09:00Z";
        let beyond = "2026-12-03T06:11:00Z";

        assert_eq!(
            reset_at(MELBOURNE_LIMIT, within).as_deref(),
            Some("2026-12-03T05:10:00Z")
        );
        assert_eq!(
            reset_at(MELBOURNE_LIMIT, beyond).as_deref(),
            Some("2026-12-04T05:10:00Z")
        );

        assert_eq!(
            reset_at(DATED, within).as_deref(),
            Some("2026-12-03T05:10:00Z")
        );
        assert_eq!(
            reset_at(DATED, beyond).as_deref(),
            Some("2027-12-03T05:10:00Z")
        );
    }

    #[test]
    fn a_reset_is_taken_as_the_end_of_its_printed_minute() {
        // `4:10pm` may stand for 16:10:45: the retry must not land before
        // that, so the reset is 16:11:00.
        assert_eq!(
            rounded_reset_at(MELBOURNE_LIMIT, "2026-12-03T05:02:55Z").as_deref(),
            Some("2026-12-03T05:11:00Z")
        );
        assert_eq!(
            rounded_reset_at(
                "You've hit your weekly limit · resets Dec 4 at 2am (Australia/Melbourne)",
                "2026-12-03T05:02:55Z"
            )
            .as_deref(),
            Some("2026-12-03T15:01:00Z")
        );
        // A just-passed reset is rounded too, and may land a moment ahead.
        assert_eq!(
            rounded_reset_at(MELBOURNE_LIMIT, "2026-12-03T05:10:30Z").as_deref(),
            Some("2026-12-03T05:11:00Z")
        );
    }

    #[test]
    fn a_time_of_day_more_than_six_hours_ahead_is_dropped() {
        // More than an hour past, today's 4:10pm rolls to tomorrow's. The
        // five-hour window never resets that far ahead, so it is dropped
        // rather than parking the pause for a day: for a 5-hour or session
        // limit, and for any wording that does not name a long window.
        let now = "2026-12-03T06:11:00Z";
        for message in [
            MELBOURNE_LIMIT,
            "You've hit your session limit · resets 4:10pm (Australia/Melbourne)",
            "You've hit your limit · resets 4:10pm (Australia/Melbourne)",
            "You've hit your limit · resets 4pm (Australia/Melbourne)",
            "You're out of extra usage · resets 4:10pm (Australia/Melbourne)",
        ] {
            assert_eq!(rounded_reset_at(message, now), None, "{message}");
        }
        // Six hours ahead once rounded is kept; a minute more is not.
        assert_eq!(
            rounded_reset_at(MELBOURNE_LIMIT, "2026-12-02T23:11:00Z").as_deref(),
            Some("2026-12-03T05:11:00Z")
        );
        assert_eq!(
            rounded_reset_at(MELBOURNE_LIMIT, "2026-12-02T23:10:00Z"),
            None
        );
    }

    #[test]
    fn a_bare_limit_time_of_day_within_six_hours_is_kept() {
        // The cap only drops a reset implausibly far ahead; a bare wording's
        // reset an hour ahead is read as usual.
        assert_eq!(
            rounded_reset_at(
                "You've hit your limit · resets 4pm (Australia/Melbourne)",
                "2026-12-03T04:00:00Z"
            )
            .as_deref(),
            Some("2026-12-03T05:01:00Z")
        );
    }

    #[test]
    fn a_long_window_time_of_day_is_not_held_to_six_hours() {
        let now = "2026-12-03T06:11:00Z";
        // A weekly or model-specific limit printed with a time alone keeps
        // the next day's.
        for message in [
            "You've hit your weekly limit · resets 4:10pm (Australia/Melbourne)",
            "You've hit your Opus limit · resets 4:10pm (Australia/Melbourne)",
            "You've hit your Sonnet limit · resets 4:10pm (Australia/Melbourne)",
        ] {
            assert_eq!(
                rounded_reset_at(message, now).as_deref(),
                Some("2026-12-04T05:11:00Z"),
                "{message}"
            );
        }
        // A session limit printed with a date is not a rolled time of day.
        assert_eq!(
            rounded_reset_at(
                "You've hit your session limit · resets Dec 4 at 4:10pm (Australia/Melbourne)",
                now
            )
            .as_deref(),
            Some("2026-12-04T05:11:00Z")
        );
    }

    #[test]
    fn a_date_and_time_is_read_in_the_zone() {
        assert_eq!(
            reset_at(
                "You've hit your weekly limit · resets Dec 3 at 2am (Australia/Melbourne)",
                "2026-11-28T00:00:00Z"
            )
            .as_deref(),
            Some("2026-12-02T15:00:00Z")
        );
        assert_eq!(
            reset_at(
                "You've hit your weekly limit · resets Dec 3 at 2:30pm (Australia/Melbourne)",
                "2026-11-28T00:00:00Z"
            )
            .as_deref(),
            Some("2026-12-03T03:30:00Z")
        );
        // The comma form, and a full month name.
        assert_eq!(
            reset_at(
                "You've hit your weekly limit · resets Jun 30, 7pm (UTC)",
                "2026-06-24T15:00:00Z"
            )
            .as_deref(),
            Some("2026-06-30T19:00:00Z")
        );
        assert_eq!(
            reset_at("resets June 30 at 7pm (UTC)", "2026-06-24T15:00:00Z").as_deref(),
            Some("2026-06-30T19:00:00Z")
        );
    }

    #[test]
    fn a_date_takes_the_year_of_its_nearest_occurrence_across_new_year() {
        // Late December: a January reset is next year's.
        assert_eq!(
            reset_at("resets Jan 2 at 2am (UTC)", "2026-12-30T10:00:00Z").as_deref(),
            Some("2027-01-02T02:00:00Z")
        );
        // Early January: a reset on Dec 31 that just passed is last year's,
        // not the one almost a year ahead.
        assert_eq!(
            reset_at("resets Dec 31 at 11:30pm (UTC)", "2027-01-01T00:10:00Z").as_deref(),
            Some("2026-12-31T23:30:00Z")
        );
        // And one still ahead in the same December is this year's.
        assert_eq!(
            reset_at("resets Dec 31 at 11:30pm (UTC)", "2026-12-28T00:00:00Z").as_deref(),
            Some("2026-12-31T23:30:00Z")
        );
    }

    #[test]
    fn a_time_in_a_dst_gap_moves_forward_by_the_gap() {
        // Melbourne skipped 2am–3am on 2026-10-04 (AEST to AEDT).
        assert_eq!(
            reset_at(
                "resets Oct 4 at 2:30am (Australia/Melbourne)",
                "2026-10-01T00:00:00Z"
            )
            .as_deref(),
            Some("2026-10-03T16:30:00Z")
        );
        // And repeated 2am–3am on 2026-04-05 (AEDT to AEST): the first one.
        assert_eq!(
            reset_at(
                "resets Apr 5 at 2:30am (Australia/Melbourne)",
                "2026-04-01T00:00:00Z"
            )
            .as_deref(),
            Some("2026-04-04T15:30:00Z")
        );
    }

    #[test]
    fn an_unknown_zone_gives_no_reset() {
        assert_eq!(
            reset_at(
                "You've hit your 5-hour limit · resets 4:10pm (Mars/Olympus_Mons)",
                "2026-12-03T05:02:55Z"
            ),
            None
        );
    }

    #[test]
    fn text_without_a_reset_in_these_formats_gives_none() {
        let now = "2026-12-03T05:02:55Z";
        for message in [
            "",
            "You've hit your 5-hour limit",
            "You've hit your 5-hour limit · resets 4:10pm",
            "You've hit your 5-hour limit · resets 16:10 (Australia/Melbourne)",
            "You've hit your 5-hour limit · resets soon (Australia/Melbourne)",
            "Claude usage limit reached. Your limit will reset at 3pm (UTC).",
            "resets 13pm (UTC)",
            "resets 0am (UTC)",
            "resets 4:75pm (UTC)",
            "resets Feb 30 at 2am (UTC)",
            "resets Foo 3 at 2am (UTC)",
            "presets 4pm (UTC)",
            "\u{1F4A5} resets \u{00B7}\u{00B7} (\u{00B7})",
        ] {
            assert_eq!(reset_at(message, now), None, "{message}");
        }
    }
}
