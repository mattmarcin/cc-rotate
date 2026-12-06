//! Human-readable output for the terminal.

use std::fmt::Write;

use ccr_core::doctor::{Check, Status};
use ccr_core::history::{AccountHistory, HistoryKind};
use ccr_core::scheduler::{WeeklyLimit, WindowKind, WindowUsage};
use ccr_core::snapshot::{AccountView, Snapshot};
use ccr_core::store::{AccountState, Event, Store};
use ccr_core::time;

const DIM: &str = "\x1b[2m";
const YELLOW: &str = "\x1b[33m";
const RESET: &str = "\x1b[0m";

pub fn statusline_prefix(label: &str, pool_exhausted: bool) -> String {
    if pool_exhausted {
        format!("{YELLOW}[{label}: pool empty]{RESET}")
    } else {
        format!("{DIM}[{label}]{RESET}")
    }
}

/// "3h 12m", "45m", "2d 4h" until `at_s`, or "now" when it has passed.
pub fn until(at_s: i64) -> String {
    time::span(at_s - time::now_s())
}

fn ago(ts_ms: i64) -> String {
    let secs = (time::now_ms() - ts_ms) / 1000;
    match secs {
        s if s < 60 => format!("{s}s ago"),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

fn state_label(a: &AccountView) -> &'static str {
    match a.account.state {
        AccountState::Active => "in use",
        AccountState::Parked if a.eligible => "ready",
        AccountState::Parked => "resting",
        AccountState::NeedsLogin => "signed out",
        AccountState::Paused => "paused",
    }
}

fn reset(at: Option<i64>) -> String {
    at.filter(|&t| t > time::now_s())
        .map(until)
        .unwrap_or_else(|| "-".into())
}

/// The weekly column: the reading, "none" for an account without a weekly limit, "-" without
/// a reading.
fn weekly_cells(a: &AccountView) -> (String, String) {
    let week = a
        .windows
        .iter()
        .find(|w| w.kind == WindowKind::Weekly && w.model.is_none());
    match (week, a.weekly.effective) {
        (Some(w), _) => (format!("{:.0}%", w.pct), reset(w.resets_at)),
        (None, WeeklyLimit::None) => ("none".into(), "-".into()),
        (None, _) => ("-".into(), "-".into()),
    }
}

/// Windows other than the 5-hour and weekly ones on all models, such as one model's weekly
/// limit: "Opus weekly 40% (resets in 2d 3h)".
fn other_windows(a: &AccountView) -> Vec<&WindowUsage> {
    a.windows
        .iter()
        .filter(|w| w.model.is_some() || w.kind == WindowKind::Other)
        .collect()
}

pub fn status(snap: &Snapshot) -> String {
    let mut out = String::new();
    if snap.accounts.is_empty() {
        let _ = writeln!(out, "No accounts yet. Add one with `cc-rotate-ctl login`.");
        return out;
    }
    let width = snap
        .accounts
        .iter()
        .map(|a| a.account.label.len())
        .max()
        .unwrap_or(5)
        .max(5);
    let plan_width = snap
        .accounts
        .iter()
        .filter_map(|a| a.plan.as_ref().map(String::len))
        .max()
        .unwrap_or(4)
        .max(4);
    let _ = writeln!(
        out,
        "{:>2}  {:<width$}  {:<plan_width$}  {:<11}  {:>5}  {:<9}  {:>5}  {:<9}  email",
        "#", "label", "plan", "state", "5h", "resets", "week", "resets"
    );
    for (i, a) in snap.accounts.iter().enumerate() {
        let five = a
            .windows
            .iter()
            .find(|w| w.kind == WindowKind::Session && w.model.is_none());
        let (week, week_reset) = weekly_cells(a);
        let _ = writeln!(
            out,
            "{:>2}  {:<width$}  {:<plan_width$}  {:<11}  {:>5}  {:<9}  {:>5}  {:<9}  {}",
            i + 1,
            a.account.label,
            a.plan.as_deref().unwrap_or("-"),
            state_label(a),
            five.map_or("-".into(), |w| format!("{:.0}%", w.pct)),
            reset(five.and_then(|w| w.resets_at)),
            week,
            week_reset,
            a.account.email.as_deref().unwrap_or("-"),
        );
        if let Some(extra) = a.extra_usage.as_ref().filter(|e| e.usage.enabled) {
            let _ = writeln!(
                out,
                "{:>2}  {:<width$}  {DIM}extra usage {}{RESET}",
                "",
                "",
                ccr_core::extra_usage::describe(&extra.usage),
            );
        }
        for w in other_windows(a) {
            let _ = writeln!(
                out,
                "{:>2}  {:<width$}  {DIM}{} {:.0}%{}{}{RESET}",
                "",
                "",
                w.label,
                w.pct,
                w.resets_at
                    .filter(|&t| t > time::now_s())
                    .map(|t| format!(", resets in {}", until(t)))
                    .unwrap_or_default(),
                if w.applies {
                    ""
                } else {
                    ", not for the model in use"
                },
            );
        }
    }
    let p = &snap.pool;
    let _ = writeln!(out);
    if p.weekly_limited > 0 {
        let _ = write!(
            out,
            "Weekly usage left: {:.1} of {} accounts",
            p.weekly_accounts_left, p.weekly_limited
        );
        if p.no_weekly_limit > 0 {
            let _ = write!(out, ", plus {} without a weekly limit", p.no_weekly_limit);
        }
    } else {
        let _ = write!(out, "{} accounts, none with a weekly limit", p.usable);
    }
    let _ = writeln!(out, ", {} ready, {} swaps in 24h.", p.eligible, p.swaps_24h);
    if let Some(next) = &snap.next {
        let _ = writeln!(out, "Next: {} - {}", next.label, next.reason);
    }
    if let Some(f) = &snap.forecast {
        let now_s = snap.now_ms / 1000;
        match (f.runs_out_at, f.free_again_at) {
            (Some(out_at), free) => {
                let _ = write!(
                    out,
                    "{YELLOW}At this pace, every account is at a limit in {}",
                    time::span(out_at - now_s)
                );
                if let Some(free) = free {
                    let _ = write!(
                        out,
                        ", and one frees up {} later",
                        time::span(free - out_at)
                    );
                }
                let _ = writeln!(out, ".{RESET}");
            }
            (None, _) => {
                let _ = writeln!(out, "At this pace, there's room for the next 24 hours.");
            }
        }
    }
    if p.exhausted {
        let next = p
            .next_available_at
            .map(until)
            .unwrap_or_else(|| "unknown".into());
        let _ = writeln!(
            out,
            "{YELLOW}No other account is ready. The next one frees up in {next}.{RESET}"
        );
    }
    if p.sessions_waiting > 0 {
        let _ = writeln!(
            out,
            "{} at a usage limit, waiting for an account with room.",
            if p.sessions_waiting == 1 {
                "1 session is".to_string()
            } else {
                format!("{} sessions are", p.sessions_waiting)
            }
        );
    }
    let ending: Vec<String> = snap
        .accounts
        .iter()
        .filter(|a| a.sign_in_ends_soon)
        .filter_map(|a| {
            a.refresh_expires_at
                .map(|t| format!("{} in {}", a.account.label, until(t / 1000)))
        })
        .collect();
    if !ending.is_empty() {
        let _ = writeln!(
            out,
            "{YELLOW}Sign-ins ending: {}. Sign in again with `cc-rotate-ctl login --relogin <label>`.{RESET}",
            ending.join(", ")
        );
    }
    if !p.needs_login.is_empty() {
        let _ = writeln!(
            out,
            "{YELLOW}Signed out: {}. Sign in again with `cc-rotate-ctl login --relogin <label>`.{RESET}",
            p.needs_login.join(", ")
        );
    }
    out
}

/// `next`: the account the next swap would pick, and with `explain`, every account in the
/// order the scheduler would use them.
pub fn next(snap: &Snapshot, explain: bool) -> String {
    let mut out = String::new();
    match &snap.next {
        Some(n) => {
            let _ = writeln!(out, "{} - {}", n.label, n.reason);
        }
        None if snap.accounts.is_empty() => {
            let _ = writeln!(out, "No accounts yet. Add one with `cc-rotate-ctl login`.");
            return out;
        }
        None => {
            let _ = writeln!(
                out,
                "None: every other account is near a limit, paused or signed out"
            );
        }
    }
    if !explain {
        return out;
    }
    let width = snap
        .ranking
        .iter()
        .map(|r| r.label.len())
        .max()
        .unwrap_or(5)
        .max(5);
    let _ = writeln!(out);
    for r in &snap.ranking {
        let view = snap.accounts.iter().find(|a| a.account.id == r.account_id);
        let state = view.map(state_label).unwrap_or("-");
        let place = r.rank.map_or("-".to_string(), |n| n.to_string());
        let marker = if snap
            .next
            .as_ref()
            .is_some_and(|n| n.account_id == r.account_id)
        {
            "  <- next"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "{place:>2}  {:<width$}  {state:<11}  {}{marker}",
            r.label, r.reason
        );
    }
    let s = &snap.settings;
    let order = pick_order(
        s.prefer_no_weekly_limit,
        s.use_expiring_weekly,
        s.strict_order,
    );
    let _ = writeln!(out, "\n{DIM}Order: {order}{RESET}");
    out
}

/// The order picks follow, as the settings make it: the groups, then the order within each.
fn pick_order(prefer_no_weekly_limit: bool, use_expiring_weekly: bool, strict: bool) -> String {
    let mut groups: Vec<&str> = Vec::new();
    if prefer_no_weekly_limit {
        groups.push("accounts without a weekly limit");
    }
    if use_expiring_weekly {
        groups.push("accounts included in weekly optimization");
    }
    if prefer_no_weekly_limit {
        groups.push("accounts whose weekly limit is not known yet");
        groups.push("accounts with a weekly limit");
    } else if !groups.is_empty() {
        groups.push("every other account");
    }
    let mut within: Vec<&str> = Vec::new();
    if use_expiring_weekly {
        within.push("earlier weekly resets for included accounts");
    }
    if !strict {
        within.push("the account in use");
        within.push("accounts whose 5-hour window is already running, the soonest reset first");
    }
    within.push("your order");
    if !strict {
        within.push("running windows close to a limit");
    }
    within.push("the most room");
    let within = within.join(", then ");
    if groups.is_empty() {
        format!("{within}.")
    } else {
        format!("{}. Within each: {within}.", groups.join(", then "))
    }
}

/// How an event kind is shown: the app account's kinds keep their stored names (`relay_mode`,
/// `relay_resend`, `relay_error`) in the store and in `events --json`, but are shown by what they
/// mean.
fn event_kind(kind: &str) -> &str {
    match kind {
        ccr_core::store::kind::RELAY_MODE => "app_account",
        ccr_core::store::kind::RELAY_RESEND => "resend",
        ccr_core::store::kind::RELAY_ERROR => "proxy_error",
        other => other,
    }
}

/// The sentence an app account event is shown with, `None` for other kinds.
fn app_account_event(e: &Event, label: &dyn Fn(Option<i64>) -> String) -> Option<String> {
    use ccr_core::store::kind;
    let detail = |key: &str| e.detail.as_ref().and_then(|d| d.get(key));
    let text = match e.kind.as_str() {
        kind::RELAY_MODE => {
            let mut text = match detail("home").and_then(|v| v.as_i64()) {
                Some(home) if e.reason.as_deref() == Some("on") => {
                    format!("App account turned on ({})", label(Some(home)))
                }
                _ if e.reason.as_deref() == Some("on") => "App account turned on".to_string(),
                _ => "App account turned off".to_string(),
            };
            if let Some(why) = detail("why").and_then(|v| v.as_str()) {
                text = format!("{text}: {why}");
            }
            text
        }
        kind::RELAY_RESEND => format!(
            "Resent on {} after {} was refused at a limit",
            label(e.account_to),
            label(e.account_from)
        ),
        kind::RELAY_ERROR => match detail("kind").and_then(|v| v.as_str()) {
            Some(why) => format!("The local proxy could not reach Anthropic ({why})"),
            None => "The local proxy could not reach Anthropic".to_string(),
        },
        _ => return None,
    };
    Some(text)
}

pub fn events(store: &Store, events: &[Event]) -> String {
    let label = |id: Option<i64>| {
        id.and_then(|i| store.account(i).ok().flatten())
            .map(|a| a.label)
            .unwrap_or_else(|| "-".into())
    };
    let mut out = String::new();
    for e in events.iter().rev() {
        let detail = app_account_event(e, &label)
            .or_else(|| {
                e.detail.as_ref().and_then(|d| {
                    d.get("why")
                        .or_else(|| d.get("message"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or_else(|| {
                            d.get("session").and_then(|v| v.as_str()).map(|s| {
                                format!("session {}", s.chars().take(8).collect::<String>())
                            })
                        })
                        .or_else(|| {
                            d.get("version")
                                .and_then(|v| v.as_str())
                                .map(|v| format!("Claude Code {v}"))
                        })
                })
            })
            .map(|s| format!("  {DIM}{s}{RESET}"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "{:>8}  {:<14} {:<19} {} -> {}{}",
            ago(e.ts),
            event_kind(&e.kind),
            e.reason.as_deref().unwrap_or(""),
            label(e.account_from),
            label(e.account_to),
            detail
        );
    }
    out
}

/// "the last week", "the last 4 weeks".
fn last_weeks(weeks: usize) -> String {
    if weeks == 1 {
        "the last week".into()
    } else {
        format!("the last {weeks} weeks")
    }
}

/// " 2 weeks had few readings, so the real numbers may be higher."
fn thin_note(thin: usize) -> String {
    match thin {
        0 => String::new(),
        1 => " 1 week had few readings, so the real numbers may be higher.".into(),
        n => format!(" {n} weeks had few readings, so the real numbers may be higher."),
    }
}

/// One line on how much use an account got in the last `weeks` weeks.
pub fn report_summary(h: &AccountHistory, weeks: usize) -> String {
    let label = &h.label;
    let period = last_weeks(weeks);
    match h.kind {
        HistoryKind::Weekly => {
            let n = h.weekly.len();
            let Some(avg) = h.average_weekly_peak() else {
                return format!("{label}: no readings of a weekly window that ended in {period}.");
            };
            let thin = h.weekly.iter().filter(|w| w.thin).count();
            let used = if n == 1 && weeks == 1 {
                format!("used {avg:.0}% of its weekly limit in {period}.")
            } else if n >= weeks {
                format!("used {avg:.0}% of its weekly limit on average over {period}.")
            } else if n == 1 {
                format!(
                    "used {avg:.0}% of its weekly limit in the only week with data in {period}."
                )
            } else {
                format!(
                    "used {avg:.0}% of its weekly limit on average over the {n} weeks with data in {period}."
                )
            };
            format!("{label}: {used}{}", thin_note(thin))
        }
        HistoryKind::FiveHour => {
            let known: Vec<_> = h
                .weeks
                .iter()
                .filter(|w| w.windows_used.is_some())
                .collect();
            if known.is_empty() {
                return format!("{label}: no usage recorded in {period}.");
            }
            let used: usize = known.iter().filter_map(|w| w.windows_used).sum();
            let at_limit: usize = known.iter().filter_map(|w| w.windows_at_limit).sum();
            let main = match (used, at_limit) {
                (0, _) => format!("didn't use a single 5-hour window in {period}."),
                (1, 0) => format!("its only 5-hour window in {period} didn't reach the limit."),
                (1, _) => format!("its only 5-hour window in {period} reached the limit."),
                (u, 0) => {
                    format!("none of its 5-hour windows reached the limit in {period} ({u} used).")
                }
                (u, r) if r == u => {
                    format!("all {u} of its 5-hour windows reached the limit in {period}.")
                }
                (u, r) => {
                    format!("{r} of its 5-hour windows reached the limit in {period} ({u} used).")
                }
            };
            let missing = h.weeks.len() - known.len();
            let missing = match missing {
                0 => String::new(),
                1 => " No data for 1 of those weeks.".into(),
                m => format!(" No data for {m} of those weeks."),
            };
            let thin = known.iter().filter(|w| w.thin).count();
            format!("{label}: {main}{missing}{}", thin_note(thin))
        }
    }
}

/// "$12.40", or "$123" from $100 up.
pub fn dollars(usd: f64) -> String {
    if usd >= 100.0 {
        format!("${usd:.0}")
    } else {
        format!("${usd:.2}")
    }
}

/// "API value: $12.40 this week so far, $85 over the last 4 weeks", when cc-rotate counted any.
fn value_line(h: &AccountHistory, weeks: usize) -> Option<String> {
    let total = h.api_value_usd()?;
    let this_week = h
        .weeks
        .first()
        .filter(|w| w.in_progress)
        .map(|w| w.api_value_usd.unwrap_or(0.0));
    Some(match this_week {
        Some(now) if weeks > 1 => format!(
            "API value: {} this week so far, {} over {}",
            dollars(now),
            dollars(total),
            last_weeks(weeks)
        ),
        Some(now) => format!("API value: {} this week so far", dollars(now)),
        None => format!("API value: {} over {}", dollars(total), last_weeks(weeks)),
    })
}

/// `report`: a table per account, then a one-line summary per account.
pub fn report(histories: &[AccountHistory], weeks: usize) -> String {
    let mut out = String::new();
    if histories.is_empty() {
        let _ = writeln!(out, "No accounts yet. Add one with `cc-rotate-ctl login`.");
        return out;
    }
    let mut any_thin = false;
    for h in histories {
        let kind = match h.kind {
            HistoryKind::Weekly => "weekly limit",
            HistoryKind::FiveHour if h.weekly_limit == WeeklyLimit::None => "no weekly limit",
            HistoryKind::FiveHour => "weekly limit not known yet",
        };
        let about = [h.plan.as_deref(), Some(kind)]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "{}  {DIM}{about}{RESET}", h.label);
        match h.kind {
            HistoryKind::Weekly if h.weekly.is_empty() => {
                let _ = writeln!(
                    out,
                    "  {DIM}No readings of a weekly window that ended in {}.{RESET}",
                    last_weeks(weeks)
                );
            }
            HistoryKind::Weekly => {
                let _ = writeln!(out, "  {:<12}  {:>5}  {:>8}", "reset", "peak", "readings");
                for w in &h.weekly {
                    any_thin |= w.thin;
                    let _ = writeln!(
                        out,
                        "  {:<12}  {:>5}  {:>8}{}",
                        time::local(w.resets_at, "%a %b %-d"),
                        format!("{:.0}%", w.peak_pct),
                        w.samples,
                        if w.thin {
                            format!("  {YELLOW}few readings{RESET}")
                        } else {
                            String::new()
                        },
                    );
                }
            }
            HistoryKind::FiveHour => {
                let _ = writeln!(
                    out,
                    "  {:<12}  {:>14}  {:>12}  {:>8}",
                    "week of", "5-hour windows", "at the limit", "readings"
                );
                for w in &h.weeks {
                    let count = |n: Option<usize>| n.map_or("-".to_string(), |n| n.to_string());
                    let note = match (w.windows_used, w.in_progress, w.thin) {
                        (None, _, _) => format!("  {DIM}no data{RESET}"),
                        (_, in_progress, true) => {
                            any_thin = true;
                            let so_far = if in_progress { "so far, " } else { "" };
                            format!("  {YELLOW}{so_far}few readings{RESET}")
                        }
                        (_, true, false) => format!("  {DIM}so far{RESET}"),
                        _ => String::new(),
                    };
                    let _ = writeln!(
                        out,
                        "  {:<12}  {:>14}  {:>12}  {:>8}{note}",
                        time::local(w.starts_at, "%a %b %-d"),
                        count(w.windows_used),
                        count(w.windows_at_limit),
                        w.samples,
                    );
                }
            }
        }
        if let Some(line) = value_line(h, weeks) {
            let _ = writeln!(out, "  {line}");
        }
        let _ = writeln!(out);
    }
    for h in histories {
        let _ = writeln!(out, "{}", report_summary(h, weeks));
    }
    if any_thin {
        let _ = writeln!(
            out,
            "\n{DIM}Few readings: cc-rotate saw little of that week, so the real numbers may be higher.{RESET}"
        );
    }
    out
}

pub fn doctor(checks: &[Check]) -> String {
    let width = checks
        .iter()
        .map(|c| c.name.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for c in checks {
        let mark = match c.status {
            Status::Ok => "\x1b[32mok  \x1b[0m",
            Status::Warn => "\x1b[33mwarn\x1b[0m",
            Status::Fail => "\x1b[31mfail\x1b[0m",
        };
        let _ = writeln!(out, "{mark}  {:<width$}  {}", c.name, c.detail);
    }
    out
}

/// What `cc-rotate-ctl app-account` shows (relay spec 4).
#[derive(Debug, Clone)]
pub struct RelayView {
    /// The app account's label while it is on.
    pub home: Option<String>,
    /// The relay's port, from `relay.json`, when it is there.
    pub port: Option<u16>,
    pub answers: bool,
    pub service: ccr_core::relay_service::ServiceState,
    /// Sessions whose status line ran without the relay's address in the last 10 minutes.
    pub bypassing: usize,
}

/// `cc-rotate-ctl app-account`: the local proxy's address, never its secret.
pub fn relay(v: &RelayView) -> String {
    use ccr_core::relay_service::ServiceState;
    let mut out = String::new();
    match &v.home {
        Some(home) => {
            let _ = writeln!(out, "App account: {home}");
            let _ = writeln!(
                out,
                "Sessions act as {home} (the desktop app's account); usage still rotates across the pool."
            );
        }
        None => {
            let _ = writeln!(out, "App account: off");
        }
    }
    match v.port {
        Some(port) => {
            let _ = writeln!(out, "Local proxy: 127.0.0.1:{port}");
            let answers = if v.answers { "yes" } else { "no" };
            let _ = writeln!(out, "Answering: {answers}");
        }
        None => {
            let _ = writeln!(out, "Local proxy: none (relay.json is not there)");
        }
    }
    let service = match v.service {
        ServiceState::Installed => "installed",
        ServiceState::Missing => "not installed",
    };
    let _ = writeln!(out, "Service: {service}");
    let _ = writeln!(
        out,
        "Sessions not going through the local proxy (last 10 minutes): {}",
        v.bypassing
    );
    if let Some(home) = &v.home
        && v.bypassing > 0
    {
        let _ = writeln!(
            out,
            "Those run as {home} directly, off the pool: restart them to move them onto the local proxy."
        );
    }
    out
}

/// `cc-rotate-ctl desktop` (spec section 24.2). `relay_home` is the app account's label while it
/// is on (relay spec, section 1).
pub fn desktop(
    setup: &ccr_core::desktop::Setup,
    ctl: &std::path::Path,
    relay_home: Option<&str>,
    proxy: Option<&ccr_core::desktop_proxy::State>,
) -> String {
    use ccr_core::desktop::{self, Launcher, Platform, Policy};
    use std::fmt::Write as _;
    let mut out = String::new();
    if setup.platform == Platform::Unsupported {
        out.push_str(
            "The Claude desktop app's Code sessions can run on the pool on macOS and Windows only.\n",
        );
        return out;
    }
    let managed = |foreign: bool| {
        if foreign {
            ", set by device management"
        } else {
            ""
        }
    };
    let policy = match &setup.policy {
        Policy::On => "on".to_string(),
        Policy::Off => "not set".to_string(),
        Policy::Disabled => "off".to_string(),
        Policy::Unknown(why) => format!("unknown ({why})"),
    };
    let _ = writeln!(
        out,
        "The app's policy {} ({}): {policy}{}",
        desktop::POLICY_KEY,
        desktop::policy_location(setup.platform),
        managed(setup.policy_foreign)
    );
    let launcher = match &setup.launcher {
        Launcher::Ours => "cc-rotate's (this cc-rotate-ctl)".to_string(),
        Launcher::None => "none".to_string(),
        Launcher::Other(v) => format!("another program: {v}"),
        Launcher::Unreadable(why) => format!("unreadable ({why})"),
    };
    let file = desktop::settings_file(setup.platform).unwrap_or_default();
    let _ = writeln!(
        out,
        "Claude Code's launcher (processWrapper in {}): {launcher}{}\n",
        file.display(),
        managed(setup.launcher_foreign)
    );
    let shell = match setup.platform {
        Platform::Windows => "in PowerShell run as administrator",
        _ => "in Terminal",
    };
    let list = |out: &mut String, commands: &[String]| {
        for c in commands {
            let _ = writeln!(out, "  {c}");
        }
    };
    if setup.on() {
        out.push_str("Desktop sessions run on the pool.\n");
        let off = desktop::off_commands(setup);
        if off.is_empty() {
            out.push_str(
                "Device management set this up, so turning it off is for its administrator.\n",
            );
        } else {
            let _ = writeln!(
                out,
                "To turn this off, run these {shell}, then quit and reopen the Claude app:"
            );
            list(&mut out, &off);
            if setup.platform == Platform::MacOs {
                let _ = writeln!(
                    out,
                    "(Or remove \"{}\" in System Settings > General > Device Management.)",
                    desktop::PROFILE_NAME
                );
            }
        }
    } else {
        out.push_str("Desktop sessions run on the account the Claude app is signed in to.\n");
        let on = desktop::on_commands(setup, ctl);
        if !on.is_empty() {
            if matches!(setup.launcher, Launcher::Other(_)) && !setup.launcher_foreign {
                out.push_str("Turning this on replaces that launcher.\n");
            }
            let _ = writeln!(
                out,
                "To run them on the pool, run these {shell}, then quit and reopen the Claude app:"
            );
            list(&mut out, &on);
            if setup.platform == Platform::MacOs
                && setup.policy != Policy::On
                && !setup.policy_foreign
            {
                let _ = writeln!(
                    out,
                    "In System Settings, open General > Device Management, double-click \"{}\" and install it (it needs your password).",
                    desktop::PROFILE_NAME
                );
            }
        }
        for note in desktop::admin_notes(setup, ctl) {
            let _ = writeln!(out, "{note}");
        }
    }
    match relay_home {
        Some(home) => {
            let _ = writeln!(
                out,
                "\nThe app account is {home}: sessions act as {home} (the desktop app's account), so artifacts open in the app's artifact pane when the app is signed in to {home}; usage still rotates across the pool."
            );
        }
        None => out.push_str(
            "\nThe app account is off: artifacts published while another account is in use don't open in the app's artifact pane.\n\
             To have every session act as the app's account, run `cc-rotate-ctl app-account <the account the app is signed in to>`.\n",
        ),
    }
    out.push_str(&desktop_proxy_note(proxy, relay_home.is_some()));
    out
}

/// The part of `desktop` about the local proxy as the desktop sessions' HTTPS proxy.
fn desktop_proxy_note(proxy: Option<&ccr_core::desktop_proxy::State>, app_account: bool) -> String {
    use ccr_core::desktop_proxy::State;
    let on = "`cc-rotate-ctl desktop --proxy on`";
    let off = "`cc-rotate-ctl desktop --proxy off`";
    let text = match proxy {
        None => return String::new(),
        Some(State::On) if app_account => format!(
            "The local proxy for desktop sessions is on: sessions the Claude app starts send their model requests on the pool account in use, whether or not the app uses the launcher. Turn it off with {off}."
        ),
        Some(State::On) => format!(
            "The local proxy for desktop sessions is on, but the app account is off, so it only forwards, and sessions get connection errors once it has left. Turn the app account on, or run {off}."
        ),
        Some(State::Stale) => format!(
            "The Claude app's profile names a cc-rotate proxy that is not this one (another port, secret or certificate), so its sessions get connection errors. Run {on} to set it again, or {off}."
        ),
        Some(State::Off) => format!(
            "An app that ignores the launcher (the Windows app 18.35363, signed in to claude.ai, does) still runs its sessions on its own account. {on} sends their model requests through the local proxy instead; it needs the app account."
        ),
        Some(State::Foreign(name)) => format!(
            "The Claude app's profile sets {name} to something that is not cc-rotate's, so the local proxy cannot be used for desktop sessions."
        ),
        Some(State::Unreadable(why)) => {
            format!("The Claude app's settings could not be read ({why}).")
        }
    };
    format!("\n{text}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_order_names_the_groups_then_the_order_within_each() {
        assert_eq!(
            pick_order(true, true, false),
            "accounts without a weekly limit, then accounts included in weekly optimization, \
             then accounts whose weekly limit is not known yet, then accounts with a weekly limit. \
             Within each: earlier weekly resets for included accounts, then the account in use, then accounts whose 5-hour window is already \
             running, the soonest reset first, then your order, then running windows close to a \
             limit, then the most room."
        );
        assert_eq!(
            pick_order(false, true, true),
            "accounts included in weekly optimization, then every other account. Within each: \
             earlier weekly resets for included accounts, then your order, then the most room."
        );
        assert_eq!(
            pick_order(false, false, true),
            "your order, then the most room."
        );
    }

    /// Every detail starts in the same column, however long the longest check's name is.
    #[test]
    fn doctor_details_line_up() {
        let check = |name: &str| Check {
            name: name.into(),
            status: Status::Ok,
            detail: "detail".into(),
        };
        let out = doctor(&[check("Profile"), check("Claude Code login storage")]);
        let columns: Vec<usize> = out.lines().map(|l| l.find("detail").unwrap()).collect();
        assert_eq!(columns[0], columns[1], "{out}");
    }

    use ccr_core::history::{CalendarWeek, WeeklyWindow};

    fn history(label: &str, kind: HistoryKind) -> AccountHistory {
        AccountHistory {
            account_id: 1,
            label: label.into(),
            plan: Some("Max 5x".into()),
            weekly_limit: match kind {
                HistoryKind::Weekly => WeeklyLimit::Has,
                HistoryKind::FiveHour => WeeklyLimit::None,
            },
            kind,
            weekly: Vec::new(),
            weeks: Vec::new(),
            threshold_5h: 98.0,
        }
    }

    fn window(peak_pct: f64, thin: bool) -> WeeklyWindow {
        WeeklyWindow {
            resets_at: 1_792_368_000,
            peak_pct,
            samples: 50,
            last_sample_at: 1_792_368_000_000,
            thin,
        }
    }

    fn week(used: Option<usize>, at_limit: Option<usize>, thin: bool) -> CalendarWeek {
        CalendarWeek {
            starts_at: 1_792_368_000,
            ends_at: 1_792_972_800,
            in_progress: false,
            samples: if used.is_some() { 100 } else { 0 },
            windows_used: used,
            windows_at_limit: at_limit,
            thin,
            api_value_usd: None,
        }
    }

    #[test]
    fn weekly_summaries() {
        let mut h = history("main", HistoryKind::Weekly);
        assert_eq!(
            report_summary(&h, 4),
            "main: no readings of a weekly window that ended in the last 4 weeks."
        );
        h.weekly = vec![
            window(10.0, false),
            window(14.0, false),
            window(3.0, false),
            window(21.0, false),
        ];
        assert_eq!(
            report_summary(&h, 4),
            "main: used 12% of its weekly limit on average over the last 4 weeks."
        );
        h.weekly = vec![window(30.0, false), window(1.0, true)];
        assert_eq!(
            report_summary(&h, 4),
            "main: used 16% of its weekly limit on average over the 2 weeks with data in the last 4 weeks. 1 week had few readings, so the real numbers may be higher."
        );
        h.weekly = vec![window(1.0, false)];
        assert_eq!(
            report_summary(&h, 4),
            "main: used 1% of its weekly limit in the only week with data in the last 4 weeks."
        );
        assert_eq!(
            report_summary(&h, 1),
            "main: used 1% of its weekly limit in the last week."
        );
    }

    #[test]
    fn five_hour_summaries() {
        let mut h = history("account3", HistoryKind::FiveHour);
        h.weeks = vec![week(None, None, true); 4];
        assert_eq!(
            report_summary(&h, 4),
            "account3: no usage recorded in the last 4 weeks."
        );
        h.weeks = vec![
            week(Some(12), Some(9), false),
            week(Some(19), Some(0), false),
        ];
        assert_eq!(
            report_summary(&h, 2),
            "account3: 9 of its 5-hour windows reached the limit in the last 2 weeks (31 used)."
        );
        h.weeks = vec![week(Some(9), Some(9), false)];
        assert_eq!(
            report_summary(&h, 1),
            "account3: all 9 of its 5-hour windows reached the limit in the last week."
        );
        h.weeks = vec![
            week(Some(4), Some(0), false),
            week(Some(0), Some(0), true),
            week(None, None, true),
        ];
        assert_eq!(
            report_summary(&h, 3),
            "account3: none of its 5-hour windows reached the limit in the last 3 weeks (4 used). No data for 1 of those weeks. 1 week had few readings, so the real numbers may be higher."
        );
        h.weeks = vec![week(Some(1), Some(1), false), week(None, None, true)];
        assert_eq!(
            report_summary(&h, 2),
            "account3: its only 5-hour window in the last 2 weeks reached the limit. No data for 1 of those weeks."
        );
        h.weeks = vec![week(Some(1), Some(0), false)];
        assert_eq!(
            report_summary(&h, 1),
            "account3: its only 5-hour window in the last week didn't reach the limit."
        );
        h.weeks = vec![week(Some(0), Some(0), false)];
        assert_eq!(
            report_summary(&h, 1),
            "account3: didn't use a single 5-hour window in the last week."
        );
    }

    #[test]
    fn api_value_lines() {
        let mut h = history("main", HistoryKind::FiveHour);
        assert_eq!(value_line(&h, 4), None);
        h.weeks = vec![week(Some(3), Some(1), false), week(Some(2), Some(0), false)];
        h.weeks[0].in_progress = true;
        h.weeks[0].api_value_usd = Some(12.4);
        h.weeks[1].api_value_usd = Some(140.0);
        assert_eq!(
            value_line(&h, 4).unwrap(),
            "API value: $12.40 this week so far, $152 over the last 4 weeks"
        );
        assert_eq!(dollars(0.0), "$0.00");
    }

    #[test]
    fn report_lists_every_account_then_the_summaries() {
        let mut main = history("main", HistoryKind::Weekly);
        main.weekly = vec![window(34.0, false), window(12.0, true)];
        let mut other = history("account3", HistoryKind::FiveHour);
        other.weeks = vec![week(Some(3), Some(1), false), week(None, None, true)];
        let out = report(&[main, other], 2);
        let main_at = out.find("main  ").unwrap();
        let other_at = out.find("account3  ").unwrap();
        let summary_at = out.find("main: used 23%").unwrap();
        assert!(main_at < other_at && other_at < summary_at, "{out}");
        assert!(out.contains("34%") && out.contains("few readings") && out.contains("no data"));
        assert!(!out.contains('\u{2014}'), "no em dashes");
        assert_eq!(
            report(&[], 4),
            "No accounts yet. Add one with `cc-rotate-ctl login`.\n"
        );
    }

    #[test]
    fn app_account_on_names_it_and_sessions_off_the_local_proxy() {
        let text = relay(&RelayView {
            home: Some("work".into()),
            port: Some(50123),
            answers: true,
            service: ccr_core::relay_service::ServiceState::Installed,
            bypassing: 2,
        });
        assert_eq!(
            text,
            "App account: work\n\
             Sessions act as work (the desktop app's account); usage still rotates across the pool.\n\
             Local proxy: 127.0.0.1:50123\nAnswering: yes\n\
             Service: installed\nSessions not going through the local proxy (last 10 minutes): 2\n\
             Those run as work directly, off the pool: restart them to move them onto the local proxy.\n"
        );
        assert!(!text.contains('\u{2014}'), "no em dashes");
        assert!(!text.to_lowercase().contains("relay mode"), "{text}");
    }

    #[test]
    fn app_account_events_are_shown_by_what_they_mean() {
        use ccr_core::store::{AccountIdentity, kind};
        use serde_json::json;
        let store = Store::open_in_memory().unwrap();
        let a = store
            .insert_account("a", &AccountIdentity::default(), AccountState::Active)
            .unwrap();
        let b = store
            .insert_account("b", &AccountIdentity::default(), AccountState::Parked)
            .unwrap();
        let on = Some(json!({ "home": a }));
        let off = Some(json!({ "home": null }));
        let failure = Some(json!({ "kind": "connect" }));
        store
            .log_event(kind::RELAY_MODE, Some(a), Some(a), Some("on"), on)
            .unwrap();
        store
            .log_event(kind::RELAY_RESEND, Some(a), Some(b), None, None)
            .unwrap();
        store
            .log_event(kind::RELAY_ERROR, None, None, None, failure)
            .unwrap();
        store
            .log_event(kind::RELAY_MODE, Some(a), Some(a), Some("off"), off)
            .unwrap();
        let out = events(&store, &store.events(10).unwrap());
        assert!(out.contains("app_account"), "{out}");
        assert!(out.contains("App account turned on (a)"), "{out}");
        assert!(out.contains("resend"), "{out}");
        assert!(
            out.contains("Resent on b after a was refused at a limit"),
            "{out}"
        );
        assert!(out.contains("proxy_error"), "{out}");
        assert!(
            out.contains("The local proxy could not reach Anthropic (connect)"),
            "{out}"
        );
        assert!(out.contains("App account turned off"), "{out}");
        assert!(!out.contains("relay"), "{out}");
    }

    #[test]
    fn app_account_off_says_off() {
        let text = relay(&RelayView {
            home: None,
            port: None,
            answers: false,
            service: ccr_core::relay_service::ServiceState::Missing,
            bypassing: 0,
        });
        assert_eq!(
            text,
            "App account: off\nLocal proxy: none (relay.json is not there)\nService: not installed\n\
             Sessions not going through the local proxy (last 10 minutes): 0\n"
        );
    }

    #[test]
    fn desktop_names_the_app_account() {
        use ccr_core::desktop::{Launcher, Platform, Policy, Setup};
        let setup = Setup {
            platform: Platform::MacOs,
            policy: Policy::On,
            policy_foreign: false,
            launcher: Launcher::Ours,
            launcher_foreign: false,
        };
        let ctl = std::path::Path::new("/usr/local/bin/cc-rotate-ctl");
        let on = desktop(&setup, ctl, Some("work"), None);
        assert!(
            on.contains(
                "The app account is work: sessions act as work (the desktop app's account)"
            ),
            "{on}"
        );
        assert!(
            on.contains("open in the app's artifact pane when the app is signed in to work"),
            "{on}"
        );
        assert!(!on.contains("don't open"), "{on}");

        let off = desktop(&setup, ctl, None, None);
        assert!(off.contains("The app account is off"), "{off}");
        assert!(
            off.contains("don't open in the app's artifact pane"),
            "{off}"
        );
        assert!(
            off.contains("cc-rotate-ctl app-account <the account the app is signed in to>"),
            "{off}"
        );
        for text in [&on, &off] {
            assert!(!text.contains('\u{2014}'), "no em dashes");
            assert!(!text.to_lowercase().contains("relay"), "{text}");
        }
    }
}
