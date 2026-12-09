//! Limit resets an account holds (Claude Code's `/limit-reset`), as the user records them, and
//! until when the user wants an account used first. The scheduler and the weekly budget
//! planner use them (`scheduler::Candidate::held_resets`, `budget::due_resets`).

use anyhow::{Result, bail};
use chrono::{Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};

use crate::store::{HeldReset, ResetKind};
use crate::time;

/// A moment the user typed, as epoch seconds: a date (`2026-12-15`, the end of that day in
/// local time), a local date and time (`2026-12-15 18:00` or `2026-12-15T18:00`), an RFC 3339
/// time, or a span from now (`36h`, `7d`).
pub fn parse_until(text: &str, now_s: i64) -> Result<i64> {
    let text = text.trim();
    if let Some(span) = parse_span(text) {
        return Ok(now_s + span);
    }
    if let Some(t) = time::parse_rfc3339(text) {
        return Ok(t);
    }
    let local = |dt: NaiveDateTime| {
        Local
            .from_local_datetime(&dt)
            .earliest()
            .map(|t| t.timestamp())
    };
    for format in ["%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(text, format)
            && let Some(t) = local(dt)
        {
            return Ok(t);
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        let end = NaiveTime::from_hms_opt(23, 59, 59).expect("a valid time");
        if let Some(t) = local(date.and_time(end)) {
            return Ok(t);
        }
    }
    bail!(
        "Give a date like 2026-12-15, a date and time like \"2026-12-15 18:00\", or a span like 36h or 7d, not {text:?}."
    )
}

/// `36h` or `7d` in seconds.
fn parse_span(text: &str) -> Option<i64> {
    let (number, unit) = text.split_at(text.len().checked_sub(1)?);
    let n: i64 = number.parse().ok().filter(|&n| n > 0 && n <= 3650)?;
    match unit {
        "h" => Some(n * 3600),
        "d" => Some(n * 86_400),
        _ => None,
    }
}

/// The resets in a sentence, by kind in the order Claude Code lists them, each with the time
/// left on the first to expire: "1 full limit reset, use within 6d 2h; 2 Fable, the first within
/// 3d 1h". `None` without any.
pub fn describe(resets: &[&HeldReset], now_s: i64) -> Option<String> {
    let mut parts = Vec::new();
    for kind in ResetKind::ALL {
        let of_kind: Vec<&&HeldReset> = resets.iter().filter(|r| r.kind == kind).collect();
        let Some(first) = of_kind.iter().map(|r| r.valid_until).min() else {
            continue;
        };
        let within = time::span(first - now_s);
        parts.push(match of_kind.len() {
            1 => format!("1 {} limit reset, use within {within}", kind.label()),
            n => format!(
                "{n} {} limit resets, the first to use within {within}",
                kind.label()
            ),
        });
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn spans_dates_and_times() {
        assert_eq!(parse_until("36h", NOW).unwrap(), NOW + 36 * 3600);
        assert_eq!(parse_until(" 7d ", NOW).unwrap(), NOW + 7 * 86_400);
        assert_eq!(
            parse_until("2026-12-15T10:00:00Z", NOW).unwrap(),
            time::parse_rfc3339("2026-12-15T10:00:00Z").unwrap()
        );
        let day_end = parse_until("2026-12-15", NOW).unwrap();
        let evening = parse_until("2026-12-15 18:00", NOW).unwrap();
        assert_eq!(parse_until("2026-12-15T18:00", NOW).unwrap(), evening);
        assert_eq!(day_end - evening, 5 * 3600 + 59 * 60 + 59);
        for bad in ["", "soon", "0d", "12x", "2026-13-01", "-3d"] {
            assert!(parse_until(bad, NOW).is_err(), "{bad}");
        }
    }

    #[test]
    fn describes_by_kind() {
        let held = |id, kind, days: i64| HeldReset {
            id,
            account_id: 1,
            kind,
            valid_until: NOW + days * 86_400,
        };
        let resets = [
            held(1, ResetKind::Fable, 3),
            held(2, ResetKind::Full, 6),
            held(3, ResetKind::Fable, 9),
        ];
        let refs: Vec<&HeldReset> = resets.iter().collect();
        assert_eq!(
            describe(&refs, NOW).unwrap(),
            "1 full limit reset, use within 6d 0h; 2 Fable limit resets, the first to use within 3d 0h"
        );
        assert_eq!(describe(&[], NOW), None);
    }
}
