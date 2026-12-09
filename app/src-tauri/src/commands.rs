//! Tauri commands: thin wrappers over ccr-core. Each opens its own store connection, and
//! anything that can wait on locks runs on the blocking pool.

use ccr_core::doctor::{self, Check};
use ccr_core::history::{self, AccountHistory};
use ccr_core::profiles::{self, FoundProfile};
use ccr_core::resets;
use ccr_core::scheduler::Reason;
use ccr_core::snapshot::{self, ProjectUsage, Snapshot};
use ccr_core::store::{
    AccountState, Event, HourlyCost, ResetKind, Sample, WeeklyLimitSetting, kind,
};
use ccr_core::swap::{self, SwapOutcome, SwapRequest};
use ccr_core::usage_check::{self, CheckOutcome, Trigger};
use ccr_core::{Paths, Store};
use serde::Serialize;
use tauri::AppHandle;
use tauri_plugin_autostart::ManagerExt;

pub type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    format!("{e:#}")
}

pub fn with_store<T>(f: impl FnOnce(&Store, &Paths) -> anyhow::Result<T>) -> CmdResult<T> {
    let (store, paths) = ccr_core::open(None).map_err(err)?;
    f(&store, &paths).map_err(|e| format!("{e:#}"))
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce(&Store, &Paths) -> anyhow::Result<T> + Send + 'static,
) -> CmdResult<T> {
    tauri::async_runtime::spawn_blocking(move || with_store(f))
        .await
        .map_err(err)?
}

#[tauri::command]
pub async fn snapshot() -> CmdResult<Snapshot> {
    blocking(snapshot::snapshot).await
}

#[tauri::command]
pub async fn series(since_ms: i64) -> CmdResult<Vec<Sample>> {
    blocking(move |s, _| snapshot::series(s, since_ms)).await
}

/// The swaps since `since_ms`, for the usage chart's markers.
#[tauri::command]
pub async fn swaps(since_ms: i64) -> CmdResult<Vec<Event>> {
    blocking(move |s, _| snapshot::swaps(s, since_ms)).await
}

/// What each account's use would have cost at API prices, hour by hour, for the cost chart.
#[tauri::command]
pub async fn costs(since_ms: i64) -> CmdResult<Vec<HourlyCost>> {
    blocking(move |s, _| snapshot::costs(s, since_ms)).await
}

/// API value by the folder Claude Code was launched in, and the sessions that reported one,
/// from `since_ms` on.
#[tauri::command]
pub async fn project_usage(since_ms: i64) -> CmdResult<ProjectUsage> {
    blocking(move |s, _| snapshot::project_usage(s, since_ms)).await
}

#[tauri::command]
pub async fn events(limit: usize) -> CmdResult<Vec<Event>> {
    blocking(move |s, _| snapshot::recent_events(s, limit)).await
}

/// Weeks of history "Recent weeks" in the account dialog shows, besides the current one.
const RECENT_WEEKS: usize = 4;

/// An account's usage over the last weeks, for "Recent weeks" in its dialog. Read-only.
#[tauri::command]
pub async fn usage_history(id: i64) -> CmdResult<AccountHistory> {
    blocking(move |s, _| {
        let now = ccr_core::time::now_ms();
        let weeks = history::local_weeks(now / 1000, RECENT_WEEKS + 1);
        history::account_report(s, id, now, &weeks)
    })
    .await
}

#[tauri::command]
pub async fn swap_now(to: Option<i64>) -> CmdResult<SwapOutcome> {
    blocking(move |s, p| {
        swap::run(
            s,
            p,
            &SwapRequest {
                from: None,
                to,
                reason: Reason::Manual,
                wait: true,
            },
        )
    })
    .await
}

/// Read an account's usage now with Claude Code's `/usage`.
#[tauri::command]
pub async fn check_usage(id: i64) -> CmdResult<CheckOutcome> {
    blocking(move |s, p| usage_check::check(s, p, id, Trigger::Manual)).await
}

#[tauri::command]
pub async fn set_paused(id: i64, paused: bool) -> CmdResult<()> {
    blocking(move |s, _| {
        let account = s
            .account(id)?
            .ok_or_else(|| anyhow::anyhow!("That account no longer exists."))?;
        let next = match (account.state, paused) {
            (AccountState::Active, true) => {
                anyhow::bail!("Swap to another account before pausing {}.", account.label)
            }
            (AccountState::Parked, true) => AccountState::Paused,
            (AccountState::Paused, false) => AccountState::Parked,
            (state, _) => state,
        };
        if next != account.state {
            s.set_state(id, next)?;
            s.log_event(kind::STATE, Some(id), None, Some(next.as_str()), None)?;
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn remove_account(id: i64) -> CmdResult<()> {
    blocking(move |s, p| {
        let account = s
            .account(id)?
            .ok_or_else(|| anyhow::anyhow!("That account no longer exists."))?;
        if account.state == AccountState::Active {
            anyhow::bail!("Swap to another account before removing {}.", account.label);
        }
        usage_check::remove_account(s, p, id)?;
        s.log_event(
            kind::STATE,
            Some(id),
            None,
            Some("removed"),
            Some(serde_json::json!({ "label": account.label })),
        )?;
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn rename_account(id: i64, label: String) -> CmdResult<()> {
    blocking(move |s, _| s.rename_account(id, &label)).await
}

/// The order accounts are used in: `ids` first, in that order, then any others.
#[tauri::command]
pub async fn set_order(ids: Vec<i64>) -> CmdResult<()> {
    blocking(move |s, _| {
        s.set_order(&ids)?;
        let labels: Vec<String> = s.accounts()?.into_iter().map(|a| a.label).collect();
        s.log_event(
            kind::STATE,
            None,
            None,
            Some("order"),
            Some(serde_json::json!({ "order": labels })),
        )?;
        Ok(())
    })
    .await
}

/// Whether an account has a weekly limit: `auto` (detect it), `yes` or `no`.
#[tauri::command]
pub async fn set_weekly_limit(id: i64, value: String) -> CmdResult<()> {
    blocking(move |s, _| {
        let setting: WeeklyLimitSetting = value.parse()?;
        let account = s
            .account(id)?
            .ok_or_else(|| anyhow::anyhow!("That account no longer exists."))?;
        s.set_weekly_limit(id, setting)?;
        s.log_event(
            kind::STATE,
            Some(id),
            None,
            Some("weekly_limit"),
            Some(serde_json::json!({ "label": account.label, "weekly_limit": setting.as_str() })),
        )?;
        Ok(())
    })
    .await
}

/// Rotation stops using the account at this weekly usage (percent); `None` uses the setting.
#[tauri::command]
pub async fn set_weekly_cap(id: i64, cap: Option<f64>) -> CmdResult<()> {
    blocking(move |s, _| {
        let account = s
            .account(id)?
            .ok_or_else(|| anyhow::anyhow!("That account no longer exists."))?;
        s.set_weekly_cap(id, cap)?;
        s.log_event(
            kind::STATE,
            Some(id),
            None,
            Some("weekly_cap"),
            Some(serde_json::json!({ "label": account.label, "weekly_cap": cap })),
        )?;
        Ok(())
    })
    .await
}

/// Whether the account moves ahead when its weekly budget would reset unused.
#[tauri::command]
pub async fn set_use_expiring(id: i64, on: bool) -> CmdResult<()> {
    blocking(move |s, _| {
        let account = s
            .account(id)?
            .ok_or_else(|| anyhow::anyhow!("That account no longer exists."))?;
        s.set_use_expiring(id, on)?;
        s.log_event(
            kind::STATE,
            Some(id),
            None,
            Some("use_expiring"),
            Some(serde_json::json!({ "label": account.label, "use_expiring": on })),
        )?;
        Ok(())
    })
    .await
}

/// Whether cc-rotate keeps the account's 5-hour window running (spec section 22).
#[tauri::command]
pub async fn set_keep_running(id: i64, on: bool) -> CmdResult<()> {
    blocking(move |s, _| {
        let account = s
            .account(id)?
            .ok_or_else(|| anyhow::anyhow!("That account no longer exists."))?;
        s.set_keep_running(id, on)?;
        s.log_event(
            kind::STATE,
            Some(id),
            None,
            Some("keep_running"),
            Some(serde_json::json!({ "label": account.label, "keep_running": on })),
        )?;
        Ok(())
    })
    .await
}

/// The most limit resets one Add records, so a slip of the keyboard can't fill the store.
const MAX_HELD_RESETS: u32 = 20;

/// A moment the user picked, as `resets::parse_until` reads it, that is still ahead.
fn future_time(text: &str, now_s: i64) -> anyhow::Result<i64> {
    let t = resets::parse_until(text, now_s)?;
    if t <= now_s {
        anyhow::bail!("That time has already passed. Pick a later one.");
    }
    Ok(t)
}

/// Record `count` limit resets of `kind` (`full`, `weekly`, `fable` or `five_hour`) that the
/// account holds until `until` (`2026-12-15`, the end of that day, or `2026-12-15 18:00`).
#[tauri::command]
pub async fn add_held_resets(id: i64, kind: String, until: String, count: u32) -> CmdResult<()> {
    blocking(move |s, _| {
        let account = s
            .account(id)?
            .ok_or_else(|| anyhow::anyhow!("That account no longer exists."))?;
        let reset_kind: ResetKind = kind.parse()?;
        if !(1..=MAX_HELD_RESETS).contains(&count) {
            anyhow::bail!("Give a count from 1 to {MAX_HELD_RESETS}.");
        }
        let now_s = ccr_core::time::now_s();
        let valid_until = future_time(&until, now_s)?;
        s.add_held_resets(id, reset_kind, valid_until, count as usize)?;
        s.log_event(
            kind::STATE,
            Some(id),
            None,
            Some("held_resets"),
            Some(serde_json::json!({
                "label": account.label, "added": count, "reset_kind": reset_kind.as_str(),
                "valid_until": valid_until,
            })),
        )?;
        Ok(())
    })
    .await
}

/// Forget the account's limit reset of `kind` (any kind if `None`) that expires first, after
/// the user used it with `/limit-reset`: Claude Code uses the one that expires first.
#[tauri::command]
pub async fn use_held_reset(id: i64, kind: Option<String>) -> CmdResult<()> {
    blocking(move |s, _| {
        let account = s
            .account(id)?
            .ok_or_else(|| anyhow::anyhow!("That account no longer exists."))?;
        let reset_kind: Option<ResetKind> = kind.as_deref().map(str::parse).transpose()?;
        let Some(used) = s.remove_held_reset(id, reset_kind, ccr_core::time::now_s())? else {
            anyhow::bail!(
                "{} holds no {}limit reset.",
                account.label,
                reset_kind
                    .map(|k| format!("{} ", k.label()))
                    .unwrap_or_default()
            );
        };
        s.log_event(
            kind::STATE,
            Some(id),
            None,
            Some("held_resets"),
            Some(serde_json::json!({
                "label": account.label, "used": 1, "reset_kind": used.kind.as_str(),
                "valid_until": used.valid_until,
            })),
        )?;
        Ok(())
    })
    .await
}

/// Forget every limit reset the account holds.
#[tauri::command]
pub async fn clear_held_resets(id: i64) -> CmdResult<()> {
    blocking(move |s, _| {
        let account = s
            .account(id)?
            .ok_or_else(|| anyhow::anyhow!("That account no longer exists."))?;
        let n = s.clear_held_resets(id)?;
        if n > 0 {
            s.log_event(
                kind::STATE,
                Some(id),
                None,
                Some("held_resets"),
                Some(serde_json::json!({ "label": account.label, "cleared": n })),
            )?;
        }
        Ok(())
    })
    .await
}

/// Use the account before every other until `until` (as `add_held_resets` reads it); `None`
/// or an empty text puts it back in its usual place.
#[tauri::command]
pub async fn set_burn_first(id: i64, until: Option<String>) -> CmdResult<()> {
    blocking(move |s, _| {
        let account = s
            .account(id)?
            .ok_or_else(|| anyhow::anyhow!("That account no longer exists."))?;
        let value = match until.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            Some(text) => Some(future_time(text, ccr_core::time::now_s())?),
            None => None,
        };
        s.set_burn_first_until(id, value)?;
        s.log_event(
            kind::STATE,
            Some(id),
            None,
            Some("burn_first"),
            Some(serde_json::json!({ "label": account.label, "until": value })),
        )?;
        Ok(())
    })
    .await
}

/// Other Claude Code profiles on this computer, with the account each belongs to.
#[tauri::command]
pub async fn other_profiles() -> CmdResult<Vec<FoundProfile>> {
    blocking(profiles::discover).await
}

#[tauri::command]
pub async fn doctor() -> CmdResult<Vec<Check>> {
    blocking(|s, p| Ok(doctor::run(s, p))).await
}

/// The settings the app's Settings page changes. The others name programs to run or where the
/// login is written (`claude_path`, `statusline_downstream`, `profile_dir`), or tune internals,
/// and are set with `cc-rotate-ctl config` only: nothing running in the window may change them.
const APP_SETTINGS: &[&str] = &[
    "swap_threshold_5h",
    "swap_threshold_7d",
    "swap_cooldown_s",
    "prefer_no_weekly_limit",
    "strict_order",
    "use_expiring_weekly",
    "avoid_extra_usage",
    "usage_checks",
    "usage_check_interval_s",
    "usage_check_max_age_s",
    "login_warning_days",
];

#[tauri::command]
pub async fn set_setting(key: String, value: Option<String>) -> CmdResult<()> {
    if !APP_SETTINGS.contains(&key.as_str()) {
        return Err(format!("{key} can only be set with cc-rotate-ctl config."));
    }
    blocking(move |s, _| s.set_setting(&key, value.as_deref().filter(|v| !v.is_empty()))).await
}

#[derive(Serialize)]
pub struct AppInfo {
    version: &'static str,
    claude_version: Option<String>,
    tested_versions: &'static [&'static str],
    profile_dir: String,
    data_dir: String,
}

#[tauri::command]
pub async fn app_info() -> CmdResult<AppInfo> {
    blocking(|s, p| {
        Ok(AppInfo {
            version: env!("CARGO_PKG_VERSION"),
            claude_version: doctor::claude_version(s),
            tested_versions: doctor::TESTED_CLAUDE_VERSIONS,
            profile_dir: p.profile_dir.display().to_string(),
            data_dir: p.data_dir.display().to_string(),
        })
    })
    .await
}

#[tauri::command]
pub fn autostart_enabled(app: AppHandle) -> CmdResult<bool> {
    app.autolaunch().is_enabled().map_err(err)
}

#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> CmdResult<()> {
    let launcher = app.autolaunch();
    if enabled {
        launcher.enable()
    } else {
        launcher.disable()
    }
    .map_err(err)?;
    // Which copy it now starts, so an installed copy launched later points it at itself.
    if enabled
        && let Some(exe) = crate::autostart_exe()
        && let Ok((store, _)) = ccr_core::open(None)
    {
        let _ = store.set_meta(crate::META_AUTOSTART_PATH, exe.display());
    }
    Ok(())
}
