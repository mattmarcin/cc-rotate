// Typed wrappers over the Tauri commands in app/src-tauri/src/commands.rs and login_flow.rs.
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export type AccountState = "active" | "parked" | "needs_login" | "paused";

export type WindowKind = "session" | "weekly" | "other";

/** One usage window of an account's latest reading, as it stands now. */
export interface WindowUsage {
  name: string;
  /** Mid-sentence name: "5-hour", "weekly", "Opus weekly". */
  label: string;
  kind: WindowKind;
  /** The model family the window is limited to; null for all models. */
  model: string | null;
  /** The last reading, or 0 once the window has reset. */
  pct: number;
  resets_at: number | null;
  threshold: number;
  /** Whether the window limits the model the rotation profile is using. */
  applies: boolean;
}

export type WeeklyLimit = "none" | "unknown" | "has";

/** What a limit reset refills when it's used with Claude Code's `/limit-reset`. */
export type ResetKind = "full" | "weekly" | "fable" | "five_hour";

/** One limit reset an account holds, as the user recorded it. */
export interface HeldReset {
  id: number;
  account_id: number;
  kind: ResetKind;
  /** The last moment it can be used (epoch seconds). */
  valid_until: number;
}
export type WeeklyLimitSetting = "auto" | "yes" | "no";

export interface SampleWindow {
  name: string;
  pct: number;
  resets_at: number | null;
}

export interface Sample {
  ts: number;
  account_id: number;
  profile: string;
  session_id: string | null;
  model: string | null;
  windows: SampleWindow[];
}

/** What an account's use in one hour would have cost at API prices, as Claude Code estimates it. */
export interface HourlyCost {
  account_id: number;
  /** When the hour starts (epoch ms). */
  ts: number;
  usd: number;
}

/** The same estimate for one hour, filed under the folder Claude Code was launched in. */
export interface ProjectSpend {
  path: string;
  account_id: number;
  /** When the hour starts (epoch ms). */
  ts: number;
  usd: number;
}

/** A session that reported a launch folder. */
export interface ProjectTouch {
  path: string;
  seen_ms: number;
}

export interface ProjectUsage {
  costs: ProjectSpend[];
  touches: ProjectTouch[];
}

export interface Account {
  id: number;
  label: string;
  email: string | null;
  account_uuid: string | null;
  org_uuid: string | null;
  org_name: string | null;
  subscription_type: string | null;
  rate_limit_tier: string | null;
  state: AccountState;
  /** Place in the user's order: lower is used first. */
  position: number;
  weekly_limit: WeeklyLimitSetting;
  /** Rotation stops using the account at this weekly usage (percent); null uses the setting. */
  weekly_cap: number | null;
  /** The account moves ahead when its weekly budget would reset unused. */
  use_expiring: boolean;
  /** cc-rotate starts its next 5-hour window with a short request as soon as one ends while it's not in use. */
  keep_running: boolean;
  /** Until when (epoch seconds) the user wants it used before every other account. */
  burn_first_until: number | null;
  added_at: number;
  last_login_at: number | null;
}

/** What cc-rotate remembers about an account's usage checks (Claude Code's `/usage`). */
export interface CheckState {
  last_attempt_at: number | null;
  last_read_at: number | null;
  /** No automatic check before this (epoch ms). */
  not_before: number | null;
  /** Why the last check failed. */
  problem: string | null;
  /** Not used until a check settles whether its login still works. */
  held_back: boolean;
  /** When a warm-up last started the account's 5-hour window (epoch ms). */
  warmed_at: number | null;
  /** When the last warm-up started (epoch ms). */
  warm_attempt_at: number | null;
  /** Why the last warm-up's request didn't go through. */
  warm_problem: string | null;
}

export type CheckOutcome =
  | { outcome: "read"; windows: SampleWindow[] }
  | { outcome: "skipped"; why: string }
  | { outcome: "rate_limited"; until: number }
  | { outcome: "login_rejected" }
  | { outcome: "failed"; why: string };

export interface AccountView extends Account {
  /** "Max 5x", "Max 20x", "Team 5x", "Pro", or the raw subscription type. */
  plan: string | null;
  windows: WindowUsage[];
  weekly: { setting: WeeklyLimitSetting; detected: WeeklyLimit; effective: WeeklyLimit };
  last_sample_at: number | null;
  /** `rotate`, `check`, or the folder of another profile (`.claude-work`) that reported the reading. */
  last_sample_source: string | null;
  usage_check: CheckState;
  login_expires_at: number | null;
  login_updated_at: number | null;
  /** When the account's sign-in ends: after it, the account needs a new sign-in. */
  refresh_expires_at: number | null;
  /** The sign-in ends within the warning period in Settings. */
  sign_in_ends_soon: boolean;
  /** As the account's latest usage report gave it. */
  extra_usage: ExtraUsage | null;
  eligible: boolean;
  available_at: number | null;
  /** Place in the pick order among the accounts usable now. */
  rank: number | null;
  reason: string;
  /** Its weekly budget would reset unused unless it is used now. */
  expiring: {
    left: number;
    /** Limit resets planned into this week, each a week's budget more. */
    refills: number;
    /** When the budget left has to be spent by: the weekly reset, or the end of the first refill planned into this week. */
    deadline: number;
    hours_needed: number;
    hours_available: number;
    resets_at: number;
  } | null;
  /** The limit resets it holds that can still be used, the soonest to expire first. */
  held_resets: HeldReset[];
  /** The user wants it used before every other account now. */
  burn_first: boolean;
}

/** A weekly window that has closed, with the highest usage recorded for it. */
export interface PastWeeklyWindow {
  resets_at: number;
  peak_pct: number;
  samples: number;
  last_sample_at: number;
  /** Few readings, or none in the days before the reset: it may have gone higher. */
  thin: boolean;
}

/** One calendar week (Monday to Monday, local time) of an account's 5-hour windows. */
export interface CalendarWeek {
  starts_at: number;
  ends_at: number;
  in_progress: boolean;
  samples: number;
  /** Null without a single reading that week. */
  windows_used: number | null;
  windows_at_limit: number | null;
  thin: boolean;
  /** What the week's use would have cost at API prices, as Claude Code estimates it; null when none was counted. */
  api_value_usd: number | null;
}

/** An account's extra usage (overage), amounts in minor units of `currency` (cents for USD). */
export interface ExtraUsage {
  /** False while extra usage can't cover requests: turned off, or its limit reached. */
  enabled: boolean;
  monthly_limit: number | null;
  used: number | null;
  utilization: number | null;
  currency: string | null;
  disabled_reason: string | null;
  read_at: number;
}

/** An account's usage over the last weeks (ccr-core's `history`). */
export interface AccountHistory {
  account_id: number;
  label: string;
  plan: string | null;
  weekly_limit: WeeklyLimit;
  /** Which history describes the account: its weekly windows, or its 5-hour windows per week. */
  kind: "weekly" | "five_hour";
  /** Newest first. */
  weekly: PastWeeklyWindow[];
  /** Newest first; the first is the current week. */
  weeks: CalendarWeek[];
  threshold_5h: number;
}

export interface Ranked {
  account_id: number;
  label: string;
  rank: number | null;
  eligible: boolean;
  reason: string;
}

export interface Settings {
  swap_threshold_5h: number;
  swap_threshold_7d: number;
  swap_cooldown_s: number;
  prefer_no_weekly_limit: boolean;
  use_expiring_weekly: boolean;
  /** Go by the user's order alone, switching back up it as soon as an account is ready. */
  strict_order: boolean;
  /** Warn this many days before an account's sign-in ends; 0 turns the warning off. */
  login_warning_days: number;
  /** When every account is at a limit, move off an account that would bill extra usage. */
  avoid_extra_usage: boolean;
  lock_timeout_ms: number;
  sample_retention_days: number;
  statusline_downstream: string | null;
  profile_dir: string | null;
  claude_path: string | null;
  usage_checks: boolean;
  usage_check_interval_s: number;
  usage_check_max_age_s: number;
}

/** One stretch of the forecast's plan: an account in use from `from` to `to` (epoch seconds). */
export interface Turn {
  account_id: number;
  from: number;
  to: number;
  /** The turn ends at a limit, rather than giving way to an account without a weekly limit or the horizon. */
  at_limit: boolean;
  /** After a turn at a limit, when the account is usable again (epoch seconds), if known. */
  rests_until: number | null;
}

/** The pool played forward at the current pace (ccr-core's `forecast`). Times are epoch seconds. */
export interface Forecast {
  pace: number;
  /** When every account would be at a limit, within the next 24 hours. */
  runs_out_at: number | null;
  /** When the first account frees up again after that. */
  free_again_at: number | null;
  /** Which account is in use when, oldest first. Gaps are times no account is left. */
  plan: Turn[];
}

export interface Snapshot {
  now_ms: number;
  active_id: number | null;
  /** In the user's order. */
  accounts: AccountView[];
  ranking: Ranked[];
  next: { account_id: number; label: string; reason: string } | null;
  model: string | null;
  pool: {
    weekly_accounts_left: number;
    weekly_limited: number;
    no_weekly_limit: number;
    usable: number;
    eligible: number;
    exhausted: boolean;
    next_available_at: number | null;
    swaps_24h: number;
    needs_login: string[];
    /** Accounts whose sign-in ends within the warning period. */
    sign_ins_ending: string[];
    /** Sessions stopped at a usage limit, waiting for an account with room. */
    sessions_waiting: number;
    /** A swap stopped half way and is not settled yet. */
    swap_unsettled: boolean;
  };
  settings: Settings;
  profile_dir: string;
  data_dir: string;
  last_event_id: number;
  /** How long the pool lasts at the account in use's current pace, while it is being used. */
  forecast: Forecast | null;
  /** Why warm-ups stopped until the user starts them again. */
  warm_ups_blocked: string | null;
  /** Why warm-ups don't run now (stopped, or usage checks off or stopped). */
  warm_ups_paused: string | null;
}

export interface EventRow {
  id: number;
  ts: number;
  kind: string;
  account_from: number | null;
  account_to: number | null;
  reason: string | null;
  detail: Record<string, unknown> | null;
}

export interface Check {
  name: string;
  status: "ok" | "warn" | "fail";
  detail: string;
}

export interface AppInfo {
  version: string;
  claude_version: string | null;
  tested_versions: string[];
  profile_dir: string;
  data_dir: string;
}

export interface FoundProfile {
  dir: string;
  name: string;
  email: string | null;
  account_uuid: string | null;
  subscription_type: string | null;
  signed_in: boolean;
  in_pool_as: string | null;
}

export type LoginStage = "starting" | "browser" | "notice" | "importing" | "done" | "failed" | "cancelled";

export interface LoginProgress {
  id: string;
  stage: LoginStage;
  url: string | null;
  message: string | null;
  account: Account | null;
  activated: boolean;
}

export type SwapOutcome =
  | { outcome: "swapped"; from: number | null; to: number }
  | { outcome: "skipped"; why: string }
  | { outcome: "pool_exhausted" };

export const api = {
  snapshot: () => invoke<Snapshot>("snapshot"),
  /** Samples since `sinceMs`, after each account's last sample before it. */
  series: (sinceMs: number) => invoke<Sample[]>("series", { sinceMs }),
  costs: (sinceMs: number) => invoke<HourlyCost[]>("costs", { sinceMs }),
  projectUsage: (sinceMs: number) => invoke<ProjectUsage>("project_usage", { sinceMs }),
  swaps: (sinceMs: number) => invoke<EventRow[]>("swaps", { sinceMs }),
  events: (limit: number) => invoke<EventRow[]>("events", { limit }),
  usageHistory: (id: number) => invoke<AccountHistory>("usage_history", { id }),
  swapNow: (to: number | null) => invoke<SwapOutcome>("swap_now", { to }),
  checkUsage: (id: number) => invoke<CheckOutcome>("check_usage", { id }),
  setPaused: (id: number, paused: boolean) => invoke<void>("set_paused", { id, paused }),
  removeAccount: (id: number) => invoke<void>("remove_account", { id }),
  renameAccount: (id: number, label: string) => invoke<void>("rename_account", { id, label }),
  setOrder: (ids: number[]) => invoke<void>("set_order", { ids }),
  setWeeklyLimit: (id: number, value: WeeklyLimitSetting) => invoke<void>("set_weekly_limit", { id, value }),
  setWeeklyCap: (id: number, cap: number | null) => invoke<void>("set_weekly_cap", { id, cap }),
  setUseExpiring: (id: number, on: boolean) => invoke<void>("set_use_expiring", { id, on }),
  setKeepRunning: (id: number, on: boolean) => invoke<void>("set_keep_running", { id, on }),
  /** `until` is "YYYY-MM-DD" (the end of that day) or "YYYY-MM-DD HH:MM", in local time. */
  addHeldResets: (id: number, kind: ResetKind, until: string, count: number) => invoke<void>("add_held_resets", { id, kind, until, count }),
  /** Forget the one of `kind` that expires first (any kind if null), after it was used. */
  useHeldReset: (id: number, kind: ResetKind | null) => invoke<void>("use_held_reset", { id, kind }),
  clearHeldResets: (id: number) => invoke<void>("clear_held_resets", { id }),
  /** Use the account before every other until `until` (as `addHeldResets` takes it); null turns that off. */
  setBurnFirst: (id: number, until: string | null) => invoke<void>("set_burn_first", { id, until }),
  doctor: () => invoke<Check[]>("doctor"),
  setSetting: (key: string, value: string | null) => invoke<void>("set_setting", { key, value }),
  appInfo: () => invoke<AppInfo>("app_info"),
  autostartEnabled: () => invoke<boolean>("autostart_enabled"),
  setAutostart: (enabled: boolean) => invoke<void>("set_autostart", { enabled }),
  /** Open a running sign-in's page again. */
  openLoginPage: (id: string) => invoke<void>("open_login_page", { id }),
  startLogin: (email: string | null, label: string | null, relogin: number | null, expectEmail: string | null = null) =>
    invoke<string>("start_login", { email, label, relogin, expectEmail }),
  otherProfiles: () => invoke<FoundProfile[]>("other_profiles"),
  submitLoginCode: (id: string, code: string) => invoke<void>("submit_login_code", { id, code }),
  cancelLogin: (id: string) => invoke<void>("cancel_login", { id }),
};

export const onStoreChanged = (fn: () => void): Promise<UnlistenFn> => listen("store-changed", () => fn());
export const onLoginProgress = (fn: (p: LoginProgress) => void): Promise<UnlistenFn> =>
  listen<LoginProgress>("login-progress", (e) => fn(e.payload));
