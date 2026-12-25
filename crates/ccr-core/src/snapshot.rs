//! A read-only view of the pool for `status` and the desktop app.

use std::collections::HashMap;

use anyhow::Result;
use serde::Serialize;

use crate::paths::Paths;
use crate::scheduler::{self, Ranked, WeeklyLimit, WindowUsage};
use crate::store::{
    Account, AccountState, Event, HourlyCost, ProjectSpend, ProjectTouch, Sample, Settings, Store,
    WeeklyLimitSetting, kind,
};
use crate::swap::{self, META_PROFILE_MODEL};
use crate::usage_check::{self, CheckState};
use crate::{plan, time};

#[derive(Debug, Clone, Serialize)]
pub struct AccountView {
    #[serde(flatten)]
    pub account: Account,
    /// "Max 5x", "Max 20x", "Team 5x", "Pro", or the raw subscription type.
    pub plan: Option<String>,
    /// Every window of the latest reading, as it stands now (0 once a window has reset).
    pub windows: Vec<WindowUsage>,
    pub weekly: WeeklyLimitView,
    /// When the latest reading was taken (epoch ms).
    pub last_sample_at: Option<i64>,
    /// Where it came from: `rotate` (the rotation profile's status line), `check` (a usage
    /// check), or the folder name of another profile (`.claude-work`) whose status line or
    /// cached usage reported it.
    pub last_sample_source: Option<String>,
    /// The account's usage checks.
    pub usage_check: CheckState,
    pub login_expires_at: Option<i64>,
    pub login_updated_at: Option<i64>,
    /// When the account's sign-in ends: after it, the account needs a new sign-in.
    pub refresh_expires_at: Option<i64>,
    /// The sign-in ends within `login_warning_days`.
    pub sign_in_ends_soon: bool,
    /// The account's extra usage, as its latest usage report gave it.
    pub extra_usage: Option<ExtraUsageView>,
    /// Parked and below every threshold that applies: the scheduler may pick it.
    pub eligible: bool,
    /// When this account is usable again, if a window keeps it from being used now.
    pub available_at: Option<i64>,
    /// Place in the pick order (from 1) among the accounts usable now.
    pub rank: Option<usize>,
    /// Why the account is where it is in the pick order.
    pub reason: String,
    /// Its weekly budget would reset unused unless it is used now (`budget::expiring`).
    pub expiring: Option<crate::budget::Expiring>,
    /// The limit resets it holds that can still be used, the soonest to expire first.
    pub held_resets: Vec<crate::store::HeldReset>,
    /// The user wants it used before every other account now (until
    /// `Account::burn_first_until`).
    pub burn_first: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExtraUsageView {
    #[serde(flatten)]
    pub usage: crate::store::ExtraUsage,
    /// When the report was read (epoch ms).
    pub read_at: i64,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct WeeklyLimitView {
    /// The user's setting: detect it, or say it has one or not.
    pub setting: WeeklyLimitSetting,
    pub detected: WeeklyLimit,
    /// What the scheduler uses: the setting, or what was detected.
    pub effective: WeeklyLimit,
}

#[derive(Debug, Clone, Serialize)]
pub struct NextPick {
    pub account_id: i64,
    pub label: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PoolSummary {
    /// Weekly budget left across the usable accounts that have a weekly limit, in units of one
    /// account.
    pub weekly_accounts_left: f64,
    /// Usable accounts with a weekly limit (or one not known yet).
    pub weekly_limited: usize,
    /// Usable accounts without a weekly limit.
    pub no_weekly_limit: usize,
    pub usable: usize,
    pub eligible: usize,
    pub exhausted: bool,
    /// Earliest time an account that is over a threshold becomes usable again (epoch seconds).
    pub next_available_at: Option<i64>,
    pub swaps_24h: usize,
    pub needs_login: Vec<String>,
    /// Accounts whose sign-in ends within `login_warning_days`.
    pub sign_ins_ending: Vec<String>,
    /// Sessions stopped at a usage limit, waiting for an account with room (`waiting`).
    pub sessions_waiting: usize,
    /// A swap stopped half way and is not settled yet (`swap::finish_dead_swap`).
    pub swap_unsettled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub now_ms: i64,
    pub active_id: Option<i64>,
    /// In the user's order.
    pub accounts: Vec<AccountView>,
    /// Every account in the order the scheduler would use them, with a reason for each.
    pub ranking: Vec<Ranked>,
    /// The account the next swap would pick.
    pub next: Option<NextPick>,
    /// The model the rotation profile's sessions last used.
    pub model: Option<String>,
    pub pool: PoolSummary,
    pub settings: Settings,
    pub profile_dir: String,
    pub data_dir: String,
    pub last_event_id: i64,
    /// How long the pool lasts at the account in use's current pace, while it is being used.
    pub forecast: Option<crate::forecast::Forecast>,
    /// Why warm-ups stopped until the user turns keeping a window running on again (spec
    /// section 23), if they did.
    pub warm_ups_blocked: Option<String>,
    /// Why warm-ups do not run now, if they don't (`usage_check::warm_ups_paused`).
    pub warm_ups_paused: Option<String>,
}

pub fn snapshot(store: &Store, paths: &Paths) -> Result<Snapshot> {
    snapshot_at(store, paths, time::now_ms())
}

pub fn snapshot_at(store: &Store, paths: &Paths, now_ms: i64) -> Result<Snapshot> {
    let now_s = now_ms / 1000;
    let settings = store.settings()?;
    let (pool, policy) = swap::load_pool(store, now_s)?;
    let ranking = scheduler::ranking(&pool, policy, now_s);
    let active_id = pool
        .iter()
        .find(|c| c.account.state == AccountState::Active)
        .map(|c| c.account.id);
    let next = scheduler::pick(&pool, policy, active_id, now_s).map(|c| NextPick {
        account_id: c.account.id,
        label: c.account.label.clone(),
        reason: ranking
            .iter()
            .find(|r| r.account_id == c.account.id)
            .map(|r| r.reason.clone())
            .unwrap_or_default(),
    });

    let mut accounts = Vec::new();
    for c in &pool {
        let meta = store.credential_meta(c.account.id)?;
        let last = store.last_sample(c.account.id)?;
        let ranked = ranking.iter().find(|r| r.account_id == c.account.id);
        accounts.push(AccountView {
            plan: plan::label(
                c.account.subscription_type.as_deref(),
                c.account.rate_limit_tier.as_deref(),
            ),
            windows: c.windows.clone(),
            weekly: WeeklyLimitView {
                setting: c.account.weekly_limit,
                detected: c.weekly_detected,
                effective: c.weekly_limit,
            },
            last_sample_at: last.as_ref().map(|s| s.ts),
            last_sample_source: last.map(|s| s.profile),
            usage_check: usage_check::state(store, c.account.id)?,
            login_expires_at: meta.as_ref().and_then(|m| m.expires_at),
            refresh_expires_at: meta.as_ref().and_then(|m| m.refresh_expires_at),
            sign_in_ends_soon: c.account.state != AccountState::NeedsLogin
                && meta
                    .as_ref()
                    .and_then(|m| m.refresh_expires_at)
                    .is_some_and(|t| {
                        crate::health::sign_in_ends_soon(t, settings.login_warning_days, now_ms)
                    }),
            login_updated_at: meta.as_ref().map(|m| m.updated_at),
            extra_usage: store
                .extra_usage(c.account.id)?
                .map(|(usage, read_at)| ExtraUsageView { usage, read_at }),
            eligible: c.eligible(),
            available_at: c.blocked_until(),
            rank: ranked.and_then(|r| r.rank),
            reason: ranked.map(|r| r.reason.clone()).unwrap_or_default(),
            expiring: policy.expiring(c).copied(),
            held_resets: c.held_resets.clone(),
            burn_first: c.burn_first(now_ms / 1000),
            account: c.account.clone(),
        });
    }

    let usable: Vec<&scheduler::Candidate> = pool.iter().filter(|c| c.usable()).collect();
    let limited: Vec<&&scheduler::Candidate> = usable
        .iter()
        .filter(|c| c.weekly_limit != WeeklyLimit::None)
        .collect();
    // Up to each account's cap: the rest of a capped week is the user's, not the pool's.
    let weekly_accounts_left = limited
        .iter()
        .map(|c| {
            let limit = c.account.weekly_cap.map_or(100.0, |cap| cap.min(100.0));
            (limit - c.weekly().map_or(0.0, |w| w.pct)).max(0.0) / 100.0
        })
        .sum::<f64>();
    let eligible = pool.iter().filter(|c| c.eligible()).count();
    let active = pool
        .iter()
        .find(|c| c.account.state == AccountState::Active);
    let active_blocked = active.is_some_and(|c| c.blocking().is_some());
    let next_available_at = usable.iter().filter_map(|c| c.blocked_until()).min();
    let day_ago = now_ms - 86_400_000;
    let swaps_24h = store
        .events_of_kind_since(kind::SWAP, day_ago)?
        .iter()
        // A swap with no outgoing account is the first activation, not a rotation.
        .filter(|e| e.account_from.is_some())
        .count();

    let forecast = match active_id {
        Some(_) => {
            let rates = crate::budget::cached_rates(store)?;
            let promoted = crate::budget::promoted(store, &pool)?;
            // Windows are kept running only while warm-ups run.
            let mut pool = pool.clone();
            if crate::usage_check::warm_ups_paused(store, paths)?.is_some() {
                for c in &mut pool {
                    c.account.keep_running = false;
                }
            }
            crate::forecast::pace(store, &rates, now_ms)?
                .map(|pace| {
                    crate::forecast::forecast(&pool, policy, &rates, &promoted, pace, now_s)
                })
                // Already out: the pool summary says so, with when one frees up.
                .filter(|f| f.runs_out_at.is_none_or(|t| t > now_s))
        }
        None => None,
    };
    Ok(Snapshot {
        now_ms,
        active_id,
        pool: PoolSummary {
            weekly_accounts_left,
            weekly_limited: limited.len(),
            no_weekly_limit: usable.len() - limited.len(),
            usable: usable.len(),
            eligible,
            exhausted: eligible == 0 && (active_blocked || active.is_none()),
            next_available_at,
            swaps_24h,
            needs_login: pool
                .iter()
                .filter(|c| c.account.state == AccountState::NeedsLogin)
                .map(|c| c.account.label.clone())
                .collect(),
            sign_ins_ending: accounts
                .iter()
                .filter(|a| a.sign_in_ends_soon)
                .map(|a| a.account.label.clone())
                .collect(),
            sessions_waiting: store
                .open_waiting_sessions()?
                .iter()
                .filter(|w| w.state == crate::store::WaitingState::Waiting)
                .count(),
            swap_unsettled: swap::pending_swap(store)?.is_some()
                && !crate::lock::is_held(&paths.swap_lock(), crate::lock::CLAUDE_STALE),
        },
        accounts,
        ranking,
        next,
        model: store.meta(META_PROFILE_MODEL)?,
        settings,
        profile_dir: paths.profile_dir.display().to_string(),
        data_dir: paths.data_dir.display().to_string(),
        last_event_id: store.events(1)?.first().map(|e| e.id).unwrap_or(0),
        forecast,
        warm_ups_blocked: crate::usage_check::warm_ups_blocked(store)?,
        warm_ups_paused: crate::usage_check::warm_ups_paused(store, paths)?,
    })
}

pub fn recent_events(store: &Store, limit: usize) -> Result<Vec<Event>> {
    store.events(limit)
}

/// The samples taken at or after `since_ms`, oldest first, after each account's usage just
/// before it (`Store::current_usage_until`): the reading in force when a chart's range starts.
/// Each window is at the account's usage as of the reading (`Store::usage_since`), so an idle
/// session repeating older numbers does not pull the line down. A reading that repeats what its
/// account's line already shows is left out (`changes_only`).
pub fn series(store: &Store, since_ms: i64) -> Result<Vec<Sample>> {
    let mut out = Vec::new();
    for account in store.accounts()? {
        out.extend(store.current_usage_until(account.id, since_ms - 1)?);
    }
    out.sort_by_key(|s| s.ts);
    out.extend(store.usage_since(since_ms)?);
    Ok(changes_only(out))
}

/// The readings (oldest first) that change a window's usage or reset time from the account's
/// reading before. A chart holds each value until the next one, so the rest draw nothing: every
/// open session repeats its numbers twice a minute.
fn changes_only(mut samples: Vec<Sample>) -> Vec<Sample> {
    type Shown = (f64, Option<i64>);
    let mut shown: HashMap<(i64, String), Shown> = HashMap::new();
    samples.retain(|s| {
        let mut changed = false;
        for w in &s.windows {
            // A window that had already reset when it was read counts as unused.
            let now: Shown = match w.resets_at {
                Some(r) if r * 1000 <= s.ts => (0.0, None),
                resets_at => (w.pct, resets_at),
            };
            let last = shown.insert((s.account_id, w.name.clone()), now);
            changed |= last != Some(now);
        }
        changed
    });
    samples
}

/// The swaps at or after `since_ms`, oldest first, for the usage chart's markers.
pub fn swaps(store: &Store, since_ms: i64) -> Result<Vec<Event>> {
    store.events_of_kind_since(kind::SWAP, since_ms)
}

/// What each account's use would have cost at API prices, per hour from the hour holding
/// `since_ms` on, for the app's cost chart.
pub fn costs(store: &Store, since_ms: i64) -> Result<Vec<HourlyCost>> {
    store.hourly_costs_since(since_ms)
}

/// Launch-folder API value and the sessions that reported a folder, from `since_ms` on.
/// Read-only. The Projects page asks for the last 30 days and filters shorter spans itself.
#[derive(Debug, Serialize)]
pub struct ProjectUsage {
    pub costs: Vec<ProjectSpend>,
    pub touches: Vec<ProjectTouch>,
}

pub fn project_usage(store: &Store, since_ms: i64) -> Result<ProjectUsage> {
    Ok(ProjectUsage {
        costs: store.project_spend_since(since_ms)?,
        touches: store.project_touches_since(since_ms)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{AccountIdentity, SampleWindow};

    /// `cc-rotate-ctl watch` redraws from snapshots every few seconds, so building one must never
    /// write to the store or touch the profile.
    #[test]
    fn a_snapshot_never_writes() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(root.path().join("data"), root.path().join("profile"));
        let store = Store::open(&paths.data_dir.join("store.db")).unwrap();
        let now = time::now_ms();
        for (i, state) in [
            AccountState::Active,
            AccountState::Parked,
            AccountState::Paused,
        ]
        .into_iter()
        .enumerate()
        {
            let id = store
                .insert_account(
                    &format!("a{i}"),
                    &AccountIdentity {
                        account_uuid: Some(format!("u{i}")),
                        ..Default::default()
                    },
                    state,
                )
                .unwrap();
            store
                .record_sample(&Sample {
                    ts: now - 60_000,
                    account_id: id,
                    profile: "rotate".into(),
                    session_id: None,
                    model: None,
                    windows: vec![SampleWindow {
                        name: "five_hour".into(),
                        pct: 99.0,
                        resets_at: Some(now / 1000 + 3600),
                    }],
                })
                .unwrap();
            store
                .log_event(kind::SWAP, None, Some(id), Some("manual"), None)
                .unwrap();
        }
        let before = store.conn().total_changes();
        let snap = snapshot(&store, &paths).unwrap();
        recent_events(&store, 10).unwrap();
        assert_eq!(snap.accounts.len(), 3);
        assert_eq!(store.conn().total_changes(), before, "no row written");
        assert!(!paths.profile_dir.exists(), "the profile is left alone");
    }

    fn reading(account_id: i64, ts: i64, pct: f64) -> Sample {
        Sample {
            ts,
            account_id,
            profile: "rotate".into(),
            session_id: None,
            model: None,
            windows: vec![SampleWindow {
                name: "seven_day".into(),
                pct,
                resets_at: Some(ts / 1000 + 86_400),
            }],
        }
    }

    /// A chart's lines start at the reading in force when its range starts, so `series` leads
    /// with each account's last sample before the range, and nothing older.
    #[test]
    fn series_starts_with_each_accounts_reading_before_the_range() {
        let store = Store::open_in_memory().unwrap();
        let ident = |u: &str| AccountIdentity {
            account_uuid: Some(u.into()),
            ..Default::default()
        };
        let a = store
            .insert_account("a", &ident("u1"), AccountState::Active)
            .unwrap();
        let b = store
            .insert_account("b", &ident("u2"), AccountState::Parked)
            .unwrap();
        let c = store
            .insert_account("c", &ident("u3"), AccountState::Parked)
            .unwrap();
        let since = 1_800_000_000_000;
        for s in [
            reading(a, since - 7_200_000, 10.0),
            reading(a, since - 3_600_000, 20.0),
            reading(b, since - 86_400_000, 50.0),
            reading(a, since, 30.0),
            reading(b, since + 60_000, 55.0),
            reading(c, since + 120_000, 5.0),
        ] {
            store.record_sample(&s).unwrap();
        }
        let got: Vec<(i64, i64, f64)> = series(&store, since)
            .unwrap()
            .iter()
            .map(|s| (s.account_id, s.ts, s.windows[0].pct))
            .collect();
        assert_eq!(
            got,
            vec![
                (b, since - 86_400_000, 50.0),
                (a, since - 3_600_000, 20.0),
                (a, since, 30.0),
                (b, since + 60_000, 55.0),
                (c, since + 120_000, 5.0),
            ]
        );
    }

    /// An idle session repeating older numbers does not pull a chart's line down, before the
    /// range or in it.
    #[test]
    fn series_holds_each_windows_highest_reading() {
        let store = Store::open_in_memory().unwrap();
        let a = store
            .insert_account(
                "a",
                &AccountIdentity {
                    account_uuid: Some("u1".into()),
                    ..Default::default()
                },
                AccountState::Active,
            )
            .unwrap();
        let since = 1_800_000_000_000;
        let at = |ts: i64, pct: f64| {
            let mut s = reading(a, ts, pct);
            s.windows[0].resets_at = Some(since / 1000 + 86_400);
            s
        };
        for s in [
            at(since - 120_000, 40.0),
            at(since - 60_000, 20.0),
            at(since, 45.0),
            at(since + 60_000, 30.0),
        ] {
            store.record_sample(&s).unwrap();
        }
        let got: Vec<(i64, f64)> = series(&store, since)
            .unwrap()
            .iter()
            .map(|s| (s.ts, s.windows[0].pct))
            .collect();
        assert_eq!(
            got,
            vec![(since - 60_000, 40.0), (since, 45.0)],
            "the reading that changes nothing is left out"
        );
    }

    /// Readings that repeat their account's line are left out; a new value, a new reset time and
    /// a window read after its reset are kept, each account and window on its own.
    #[test]
    fn a_series_keeps_only_the_changes() {
        let at = |account_id: i64, ts_s: i64, windows: &[(&str, f64, i64)]| Sample {
            ts: ts_s * 1000,
            account_id,
            profile: "rotate".into(),
            session_id: None,
            model: None,
            windows: windows
                .iter()
                .map(|&(name, pct, resets)| SampleWindow {
                    name: name.into(),
                    pct,
                    resets_at: Some(resets),
                })
                .collect(),
        };
        let kept: Vec<(i64, i64)> = changes_only(vec![
            at(1, 10, &[("five_hour", 5.0, 100), ("seven_day", 1.0, 900)]),
            at(1, 20, &[("five_hour", 5.0, 100), ("seven_day", 1.0, 900)]),
            at(2, 30, &[("five_hour", 5.0, 100)]),
            at(1, 40, &[("seven_day", 1.0, 900)]),
            at(1, 50, &[("five_hour", 5.0, 100), ("seven_day", 2.0, 900)]),
            at(2, 60, &[("five_hour", 5.0, 200)]),
            at(1, 110, &[("five_hour", 5.0, 100)]),
            at(1, 120, &[("five_hour", 5.0, 100)]),
            at(1, 130, &[("five_hour", 5.0, 300)]),
        ])
        .iter()
        .map(|s| (s.account_id, s.ts / 1000))
        .collect();
        assert_eq!(
            kept,
            vec![(1, 10), (2, 30), (1, 50), (2, 60), (1, 110), (1, 130)]
        );
    }

    #[test]
    fn swaps_are_the_swap_events_in_the_range() {
        let store = Store::open_in_memory().unwrap();
        let since = 1_800_000_000_000;
        for (ts, kind) in [
            (since - 1, kind::SWAP),
            (since, kind::SWAP),
            (since + 10, "sync"),
            (since + 20, kind::SWAP),
        ] {
            store
                .conn()
                .execute(
                    "INSERT INTO events (ts, kind) VALUES (?1, ?2)",
                    rusqlite::params![ts, kind],
                )
                .unwrap();
        }
        let got: Vec<(i64, String)> = swaps(&store, since)
            .unwrap()
            .into_iter()
            .map(|e| (e.ts, e.kind))
            .collect();
        assert_eq!(
            got,
            vec![(since, kind::SWAP.into()), (since + 20, kind::SWAP.into())]
        );
    }

    #[test]
    fn swaps_24h_is_not_pushed_out_by_other_events() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(root.path().join("data"), root.path().join("profile"));
        let store = Store::open_in_memory().unwrap();
        let a = store
            .insert_account("a", &AccountIdentity::default(), AccountState::Active)
            .unwrap();
        let b = store
            .insert_account("b", &AccountIdentity::default(), AccountState::Parked)
            .unwrap();
        let now = 1_800_000_000_000;
        let day = 86_400_000;
        store
            .immediate(|s| {
                // One rotation within 24h, one first activation (excluded), and one older swap.
                for (ts, from, to) in [
                    (now - 2 * day, Some(a), Some(b)),
                    (now - 3_600_000, None, Some(a)),
                    (now - 3_600_000, Some(a), Some(b)),
                ] {
                    s.conn().execute(
                        "INSERT INTO events (ts, kind, account_from, account_to) VALUES (?1, ?2, ?3, ?4)",
                        rusqlite::params![ts, kind::SWAP, from, to],
                    )?;
                }
                // More than 500 newer non-swap events push the swaps out of `store.events(500)`.
                for i in 0..550 {
                    s.conn().execute(
                        "INSERT INTO events (ts, kind) VALUES (?1, ?2)",
                        rusqlite::params![now - 1_000 + i, kind::SYNC],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        let snap = snapshot_at(&store, &paths, now).unwrap();
        assert_eq!(snap.pool.swaps_24h, 1);
    }
}
