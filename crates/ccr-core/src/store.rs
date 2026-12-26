//! The SQLite store: accounts, encrypted logins, usage samples, events, settings.
//!
//! Many short-lived processes (a statusline tick per session after every reply and every 30
//! seconds) open the store concurrently, so it runs in WAL mode with a busy timeout, and every
//! multi-row change goes through an IMMEDIATE transaction.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::secret::{self, Key};
use crate::{credfile, time};

/// 1: initial schema, logins sealed with Windows DPAPI.
/// 2: logins sealed with the platform-independent format in `secret`.
/// 3: usage windows as rows (`sample_windows`), the account order (`position`, formerly
///    `priority`) and the per-account weekly limit override.
/// 4: the per-account weekly cap (`weekly_cap`).
/// 5: whether an account's weekly budget is used before it resets (`use_expiring`).
/// 6: sessions stopped at a usage limit (`waiting_sessions`).
/// 7: what each account's use would cost at API prices (`session_costs`, `account_costs`) and
///    its extra usage (`extra_usage`).
/// 8: whether cc-rotate keeps an account's 5-hour window running (`keep_running`).
/// 9: each session's Claude Code processes (`session_processes`), and the usage each last
///    reported and since when (`session_readings`).
/// 10: each recorded window's usage as of its reading (`sample_windows.high`).
/// 11: how long each session's process had run at its last total (`session_costs.ran_ms`).
/// 12: the same API-price cost filed under the folder Claude Code was launched in
/// (`projects`, `project_costs`, `project_sessions`).
/// 13: an index for each account's readings of itself (`samples_own`).
/// 14: the limit resets each account holds (`held_resets`), and until when the user wants an
///     account used first (`burn_first_until`).
const SCHEMA_VERSION: i64 = 14;

const SCHEMA_V1: &str = r#"
CREATE TABLE accounts (
    id                INTEGER PRIMARY KEY,
    label             TEXT NOT NULL UNIQUE,
    email             TEXT,
    account_uuid      TEXT UNIQUE,
    org_uuid          TEXT,
    org_name          TEXT,
    subscription_type TEXT,
    rate_limit_tier   TEXT,
    profile_account   TEXT,
    state             TEXT NOT NULL CHECK (state IN ('active', 'parked', 'needs_login', 'paused')),
    priority          INTEGER NOT NULL DEFAULT 0,
    added_at          INTEGER NOT NULL,
    last_login_at     INTEGER
);
CREATE UNIQUE INDEX accounts_one_active ON accounts (state) WHERE state = 'active';

CREATE TABLE credentials (
    account_id         INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
    oauth_blob         BLOB NOT NULL,
    refresh_fp         TEXT NOT NULL,
    expires_at         INTEGER,
    refresh_expires_at INTEGER,
    updated_at         INTEGER NOT NULL,
    source             TEXT NOT NULL
);

CREATE TABLE samples (
    id             INTEGER PRIMARY KEY,
    ts             INTEGER NOT NULL,
    account_id     INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    profile        TEXT NOT NULL,
    session_id     TEXT,
    five_pct       REAL,
    five_resets_at INTEGER,
    week_pct       REAL,
    week_resets_at INTEGER
);
CREATE INDEX samples_account_ts ON samples (account_id, ts);
CREATE INDEX samples_ts ON samples (ts);

CREATE TABLE events (
    id           INTEGER PRIMARY KEY,
    ts           INTEGER NOT NULL,
    kind         TEXT NOT NULL,
    account_from INTEGER,
    account_to   INTEGER,
    reason       TEXT,
    detail       TEXT
);
CREATE INDEX events_ts ON events (ts);
CREATE INDEX events_kind_ts ON events (kind, ts);

CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
"#;

/// Schema 3. Samples used to hold exactly two windows in fixed columns; now every window a data
/// source reports is a row in `sample_windows`, so a new limit system needs no schema change.
/// The two fixed columns become `five_hour` and `seven_day` rows. `priority` keeps its values
/// as the account order (`position`, lower is used first).
const SCHEMA_V3: &str = r#"
ALTER TABLE accounts RENAME COLUMN priority TO position;
ALTER TABLE accounts ADD COLUMN weekly_limit TEXT NOT NULL DEFAULT 'auto'
    CHECK (weekly_limit IN ('auto', 'yes', 'no'));

DROP INDEX samples_account_ts;
DROP INDEX samples_ts;
ALTER TABLE samples RENAME TO samples_v2;
CREATE TABLE samples (
    id         INTEGER PRIMARY KEY,
    ts         INTEGER NOT NULL,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    profile    TEXT NOT NULL,
    session_id TEXT,
    model      TEXT
);
CREATE INDEX samples_account_ts ON samples (account_id, ts);
CREATE INDEX samples_ts ON samples (ts);
CREATE TABLE sample_windows (
    sample_id  INTEGER NOT NULL REFERENCES samples (id) ON DELETE CASCADE,
    account_id INTEGER NOT NULL,
    name       TEXT NOT NULL,
    pct        REAL NOT NULL,
    resets_at  INTEGER,
    PRIMARY KEY (sample_id, name)
) WITHOUT ROWID;
CREATE INDEX sample_windows_account ON sample_windows (account_id, name, resets_at);

INSERT INTO samples (id, ts, account_id, profile, session_id)
    SELECT id, ts, account_id, profile, session_id FROM samples_v2;
INSERT INTO sample_windows (sample_id, account_id, name, pct, resets_at)
    SELECT id, account_id, 'five_hour', five_pct, five_resets_at FROM samples_v2
    WHERE five_pct IS NOT NULL;
INSERT INTO sample_windows (sample_id, account_id, name, pct, resets_at)
    SELECT id, account_id, 'seven_day', week_pct, week_resets_at FROM samples_v2
    WHERE week_pct IS NOT NULL;
DROP TABLE samples_v2;
"#;

/// Schema 4: rotation stops using an account once its weekly usage reaches `weekly_cap`, when
/// that is below `swap_threshold_7d`; NULL uses the setting.
const SCHEMA_V4: &str = r#"
ALTER TABLE accounts ADD COLUMN weekly_cap REAL
    CHECK (weekly_cap IS NULL OR (weekly_cap >= 1 AND weekly_cap <= 100));
"#;

/// Schema 5: whether the account moves ahead when its weekly budget would reset unused
/// (`budget::expiring`); on unless the user turned it off for the account.
const SCHEMA_V5: &str = r#"
ALTER TABLE accounts ADD COLUMN use_expiring INTEGER NOT NULL DEFAULT 1
    CHECK (use_expiring IN (0, 1));
"#;

/// Schema 6: one row per session whose turn stopped at a usage limit, kept while the
/// `StopFailure` hook waits to wake it and until it is seen working again (`waiting`).
const SCHEMA_V6: &str = r#"
CREATE TABLE waiting_sessions (
    session_id       TEXT PRIMARY KEY,
    since_ms         INTEGER NOT NULL,
    account_id       INTEGER REFERENCES accounts (id) ON DELETE SET NULL,
    hook_pid         INTEGER,
    hook_started     TEXT,
    state            TEXT NOT NULL
        CHECK (state IN ('waiting', 'woken', 'resumed', 'stuck', 'ended')),
    woken_at         INTEGER,
    woken_account_id INTEGER REFERENCES accounts (id) ON DELETE SET NULL,
    woken_accounts   TEXT NOT NULL DEFAULT '[]',
    updated_at       INTEGER NOT NULL
);
"#;

/// Schema 7. `session_costs` holds the last `cost.total_cost_usd` from the status line of each
/// session's Claude Code process, so only what it adds is counted; `account_costs` sums that per account and hour (epoch
/// hours); `extra_usage` is each account's latest extra-usage state from a usage report.
const SCHEMA_V7: &str = r#"
CREATE TABLE session_costs (
    session_id TEXT NOT NULL,
    process    TEXT NOT NULL,
    total_usd  REAL NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (session_id, process)
) WITHOUT ROWID;
CREATE TABLE account_costs (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    hour       INTEGER NOT NULL,
    usd        REAL NOT NULL,
    PRIMARY KEY (account_id, hour)
) WITHOUT ROWID;
CREATE TABLE extra_usage (
    account_id      INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
    enabled         INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    monthly_limit   INTEGER,
    used            INTEGER,
    utilization     REAL,
    currency        TEXT,
    disabled_reason TEXT,
    read_at         INTEGER NOT NULL
);
"#;

/// Schema 8: whether cc-rotate starts the account's next 5-hour window with a small request as
/// soon as one ends while it is not in use (`usage_check::warm_up`); off unless the user turns
/// it on for the account.
const SCHEMA_V8: &str = r#"
ALTER TABLE accounts ADD COLUMN keep_running INTEGER NOT NULL DEFAULT 0
    CHECK (keep_running IN (0, 1));
"#;

/// Schema 9: the Claude Code processes of each session, told apart by when each started
/// (`session_process`); the usage windows each session's Claude Code process last reported on
/// the status line (`windows`, JSON), since when it has reported them unchanged (`since_ms`), and when it
/// last reported (`seen_ms`). A session repeats its last numbers until it gets a response, so
/// numbers unchanged since before a swap are the account it used before (`note_session_reading`).
const SCHEMA_V9: &str = r#"
CREATE TABLE session_processes (
    session_id TEXT NOT NULL,
    key        TEXT NOT NULL,
    started_ms INTEGER NOT NULL,
    seen_ms    INTEGER NOT NULL,
    PRIMARY KEY (session_id, key)
) WITHOUT ROWID;
CREATE TABLE session_readings (
    session_id TEXT NOT NULL,
    process    TEXT NOT NULL,
    windows    TEXT NOT NULL,
    since_ms   INTEGER NOT NULL,
    seen_ms    INTEGER NOT NULL,
    PRIMARY KEY (session_id, process)
) WITHOUT ROWID;
"#;

/// Schema 10: each reading's window keeps the window's usage as of that reading
/// (`Store::current_usage`), worked out when it is recorded so that reading it back is one row.
const SCHEMA_V10: &str = r#"
ALTER TABLE sample_windows ADD COLUMN high REAL;
"#;

const SCHEMA_V11: &str = r#"
ALTER TABLE session_costs ADD COLUMN ran_ms INTEGER;
"#;

/// Schema 12. The increase `note_session_cost` counts for an account and hour is also counted
/// for the folder Claude Code was launched in (`project_costs`). `projects` keeps the path's
/// last spelling. `project_sessions` is which sessions reported that folder, so a row can say
/// how many. Dollars with no folder stay on `account_costs` only.
/// `IF NOT EXISTS` keeps an upgrade test that rewinds `user_version` on a store this build
/// already created from running the new statements again.
const SCHEMA_V12: &str = r#"
CREATE TABLE IF NOT EXISTS projects (
    key     TEXT PRIMARY KEY,
    path    TEXT NOT NULL,
    seen_ms INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS project_costs (
    project_key TEXT NOT NULL,
    account_id  INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    hour        INTEGER NOT NULL,
    usd         REAL NOT NULL,
    PRIMARY KEY (project_key, account_id, hour)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS project_sessions (
    session_id  TEXT NOT NULL,
    project_key TEXT NOT NULL,
    seen_ms     INTEGER NOT NULL,
    PRIMARY KEY (session_id, project_key)
) WITHOUT ROWID;
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    Active,
    Parked,
    NeedsLogin,
    Paused,
}

impl AccountState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Parked => "parked",
            Self::NeedsLogin => "needs_login",
            Self::Paused => "paused",
        }
    }
}

impl FromStr for AccountState {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "active" => Self::Active,
            "parked" => Self::Parked,
            "needs_login" => Self::NeedsLogin,
            "paused" => Self::Paused,
            other => bail!("unknown account state {other:?}"),
        })
    }
}

/// Whether an account has a weekly limit on all models: detected from its usage (`auto`), or
/// set by the user when detection does not know yet or gets it wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WeeklyLimitSetting {
    Auto,
    Yes,
    No,
}

impl WeeklyLimitSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Yes => "yes",
            Self::No => "no",
        }
    }
}

impl FromStr for WeeklyLimitSetting {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "auto" | "detect" => Self::Auto,
            "yes" | "has" | "true" | "on" => Self::Yes,
            "no" | "none" | "false" | "off" => Self::No,
            other => bail!("expected auto, yes or no, not {other:?}"),
        })
    }
}

/// What a limit reset refills when it is used (Claude Code's `/limit-reset`). Using one
/// refills the limit at once and leaves the reset times as they were, so a weekly refill lasts
/// only until the account's next weekly reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetKind {
    /// Every limit.
    Full,
    /// The weekly limit on all models.
    Weekly,
    /// The Fable weekly limit.
    Fable,
    /// The 5-hour limit.
    FiveHour,
}

impl ResetKind {
    pub const ALL: [ResetKind; 4] = [Self::Full, Self::Weekly, Self::Fable, Self::FiveHour];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Weekly => "weekly",
            Self::Fable => "fable",
            Self::FiveHour => "five_hour",
        }
    }

    /// The name Claude Code gives it ("a full reset", "a 5-hour reset").
    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Weekly => "weekly",
            Self::Fable => "Fable",
            Self::FiveHour => "5-hour",
        }
    }

    /// Whether using it refills the weekly limit on all models.
    pub fn refills_weekly(self) -> bool {
        matches!(self, Self::Full | Self::Weekly)
    }
}

impl FromStr for ResetKind {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "full" => Self::Full,
            "weekly" | "week" => Self::Weekly,
            "fable" => Self::Fable,
            "five_hour" | "5-hour" | "5h" | "5hour" => Self::FiveHour,
            other => bail!("expected full, weekly, fable or 5-hour, not {other:?}"),
        })
    }
}

/// One limit reset an account holds (schema 14).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HeldReset {
    pub id: i64,
    pub account_id: i64,
    pub kind: ResetKind,
    /// The last moment it can be used (epoch seconds).
    pub valid_until: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Account {
    pub id: i64,
    pub label: String,
    pub email: Option<String>,
    pub account_uuid: Option<String>,
    pub org_uuid: Option<String>,
    pub org_name: Option<String>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub state: AccountState,
    /// Place in the user's order: lower is used first. Ties are possible in stores upgraded
    /// from the old `priority`; reordering numbers every account from 1.
    pub position: i64,
    pub weekly_limit: WeeklyLimitSetting,
    /// Rotation stops using the account once its weekly usage reaches this (percent), when it
    /// is below `swap_threshold_7d`: the rest is kept for the user's own use.
    pub weekly_cap: Option<f64>,
    /// The account moves ahead when its weekly budget would reset unused (`budget::expiring`),
    /// unless the user turned that off for it.
    pub use_expiring: bool,
    /// cc-rotate starts the account's next 5-hour window with a small request as soon as one
    /// ends while it is not in use (`usage_check::warm_up`), because the user turned that on.
    pub keep_running: bool,
    /// Until when (epoch seconds) the user wants the account used before every other
    /// (`scheduler::Candidate::burn_first`).
    pub burn_first_until: Option<i64>,
    pub added_at: i64,
    pub last_login_at: Option<i64>,
}

const ACCOUNT_COLS: &str = "id, label, email, account_uuid, org_uuid, org_name, subscription_type, \
    rate_limit_tier, state, position, added_at, last_login_at, weekly_limit, weekly_cap, use_expiring, \
    keep_running, burn_first_until";

fn parse_col<T: FromStr<Err = anyhow::Error>>(row: &Row, i: usize) -> rusqlite::Result<T> {
    let text: String = row.get(i)?;
    text.parse().map_err(|e: anyhow::Error| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, e.into())
    })
}

fn account_from_row(row: &Row) -> rusqlite::Result<Account> {
    Ok(Account {
        id: row.get(0)?,
        label: row.get(1)?,
        email: row.get(2)?,
        account_uuid: row.get(3)?,
        org_uuid: row.get(4)?,
        org_name: row.get(5)?,
        subscription_type: row.get(6)?,
        rate_limit_tier: row.get(7)?,
        state: parse_col(row, 8)?,
        position: row.get(9)?,
        added_at: row.get(10)?,
        last_login_at: row.get(11)?,
        weekly_limit: parse_col(row, 12)?,
        weekly_cap: row.get(13)?,
        use_expiring: row.get(14)?,
        keep_running: row.get(15)?,
        burn_first_until: row.get(16)?,
    })
}

/// Fields for creating or refreshing an account's identity.
#[derive(Debug, Clone, Default)]
pub struct AccountIdentity {
    pub email: Option<String>,
    pub account_uuid: Option<String>,
    pub org_uuid: Option<String>,
    pub org_name: Option<String>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub profile_account: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct StoredCredential {
    pub oauth: Value,
    pub refresh_fp: String,
    pub expires_at: Option<i64>,
    pub refresh_expires_at: Option<i64>,
    pub updated_at: i64,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct CredentialMeta {
    pub refresh_fp: String,
    pub expires_at: Option<i64>,
    pub refresh_expires_at: Option<i64>,
    pub updated_at: i64,
}

/// One reading of an account's usage: every window the data source reported at that moment.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Sample {
    pub ts: i64,
    pub account_id: i64,
    pub profile: String,
    pub session_id: Option<String>,
    /// The model the session that sent this reading was using, when it said.
    pub model: Option<String>,
    pub windows: Vec<SampleWindow>,
}

/// One usage window in a sample, named as Claude Code names it (`five_hour`, `seven_day`, ...).
/// `scheduler::classify` says what kind of limit a name is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SampleWindow {
    pub name: String,
    pub pct: f64,
    /// Epoch seconds.
    pub resets_at: Option<i64>,
}

impl Sample {
    pub fn window(&self, name: &str) -> Option<&SampleWindow> {
        self.windows.iter().find(|w| w.name == name)
    }

    /// A reading of the account itself, not of a session's status line: a usage check, or another
    /// profile's `/usage` (section 9.1). Such a reading has no session and does not come from the
    /// rotation profile.
    pub fn reads_account(&self) -> bool {
        self.session_id.is_none() && self.profile != ROTATION_PROFILE
    }

    /// Same windows and reset times, and percentages within half a point.
    fn same_reading(&self, other: &Sample) -> bool {
        same_windows(&self.windows, &other.windows)
    }
}

/// Two readings with the same windows and reset times, and percentages within half a point.
pub fn same_windows(a: &[SampleWindow], b: &[SampleWindow]) -> bool {
    a.len() == b.len()
        && a.iter().all(|w| {
            b.iter().any(|o| {
                o.name == w.name && o.resets_at == w.resets_at && (o.pct - w.pct).abs() < 0.5
            })
        })
}

/// A window's usage after a reading of it (`Store::current_usage`): the reading itself when it is
/// a reading of the account itself (`Sample::reads_account`), which settles what came before it,
/// else the higher of the reading and the usage before it.
fn next_high(before: Option<f64>, pct: f64, settles: bool) -> f64 {
    match before {
        Some(before) if !settles => before.max(pct),
        _ => pct,
    }
}

/// What an account's use in one hour would have cost at API prices (`account_costs`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HourlyCost {
    pub account_id: i64,
    /// When the hour starts (epoch ms, a whole epoch hour).
    pub ts: i64,
    pub usd: f64,
}

/// What one account's use in one hour would have cost, filed under the folder Claude Code was
/// launched in (`project_costs`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectSpend {
    pub path: String,
    pub account_id: i64,
    /// When the hour starts (epoch ms, a whole epoch hour).
    pub ts: i64,
    pub usd: f64,
}

/// A session that reported a launch folder at `seen_ms` (`project_sessions`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectTouch {
    pub path: String,
    pub seen_ms: i64,
}

/// The identity of a launch folder and the spelling last shown for it.
///
/// The key compares equal for a trailing separator, and on Windows for letter case. A path that
/// exists is canonicalized (`dunce`), so a `\\?\` prefix does not split a row. A drive root keeps
/// its slash.
pub(crate) fn project_identity(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    let canon = dunce::canonicalize(path).unwrap_or_else(|_| dunce::simplified(path).to_path_buf());
    let text = canon.to_string_lossy();
    let display = strip_trailing_sep(&text);
    if display.is_empty() {
        return None;
    }
    let display = display.to_string();
    let key = if cfg!(windows) {
        display.to_lowercase()
    } else {
        display.clone()
    };
    Some((key, display))
}

/// Record `session_id` under `path` and, when `added` is above zero, the same dollars
/// `account_costs` just took. A path that is blank after trimming is skipped.
fn write_project(
    conn: &Connection,
    session_id: &str,
    path: &str,
    account_id: i64,
    added: f64,
    now_ms: i64,
) -> Result<()> {
    let Some((key, display)) = project_identity(path) else {
        return Ok(());
    };
    conn.execute(
        "INSERT INTO projects (key, path, seen_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT (key) DO UPDATE SET path = excluded.path, seen_ms = excluded.seen_ms
         WHERE excluded.seen_ms >= projects.seen_ms",
        params![key, display, now_ms],
    )?;
    conn.execute(
        "INSERT INTO project_sessions (session_id, project_key, seen_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT (session_id, project_key) DO UPDATE SET seen_ms = excluded.seen_ms
         WHERE excluded.seen_ms >= project_sessions.seen_ms",
        params![session_id, key, now_ms],
    )?;
    if added > 0.0 && added.is_finite() {
        conn.execute(
            "INSERT INTO project_costs (project_key, account_id, hour, usd) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (project_key, account_id, hour) DO UPDATE SET usd = usd + excluded.usd",
            params![key, account_id, now_ms.div_euclid(3_600_000), added],
        )?;
    }
    Ok(())
}

/// Drop a trailing separator, but keep a root (`/` or `C:\`).
fn strip_trailing_sep(path: &str) -> &str {
    let bytes = path.as_bytes();
    if bytes.len() <= 1 {
        return path;
    }
    if cfg!(windows)
        && bytes.len() == 3
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return path;
    }
    path.trim_end_matches(['\\', '/'])
}

/// The highest reading recorded for one usage window (one reset time) of an account.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowPeak {
    /// Epoch seconds.
    pub resets_at: i64,
    pub peak_pct: f64,
    /// Readings that reported this window.
    pub samples: usize,
    /// Epoch ms.
    pub first_sample_at: i64,
    /// Epoch ms.
    pub last_sample_at: i64,
}

const SAMPLE_COLS: &str = "id, ts, account_id, profile, session_id, model";

/// Schema 13. An index of the readings of an account itself (`Sample::reads_account`, the
/// condition `OWN_READING`): `Store::current_usage` finds an account's latest one on every
/// status line run, which would otherwise walk back over every status line reading since.
const SCHEMA_V13: &str = r#"
CREATE INDEX IF NOT EXISTS samples_own ON samples (account_id, ts, id)
    WHERE session_id IS NULL AND profile <> 'rotate';
"#;

/// Schema 14. Claude Code can refill an account's limits early with a limit reset
/// (`/limit-reset`) that the account holds until a date; `held_resets` has one row per reset
/// the user recorded (`ResetKind`), and the planner counts them as budget
/// (`budget::expiring`). `burn_first_until` (epoch seconds) puts the account ahead of every
/// other until then (`scheduler::Candidate::burn_first`); `migrate` adds that column only when it
/// is missing, as the upgrade tests rerun migrations on stores this build created.
const SCHEMA_V14: &str = r#"
CREATE TABLE IF NOT EXISTS held_resets (
    id          INTEGER PRIMARY KEY,
    account_id  INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    kind        TEXT NOT NULL CHECK (kind IN ('full', 'weekly', 'fable', 'five_hour')),
    valid_until INTEGER NOT NULL,
    added_at    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS held_resets_account ON held_resets (account_id, valid_until);
"#;

/// A reading of an account itself (`Sample::reads_account`), in SQL. Written as in the
/// `samples_own` index (`SCHEMA_V13`), `ROTATION_PROFILE` included, so that a query with it
/// can use the index.
const OWN_READING: &str = "session_id IS NULL AND profile <> 'rotate'";

/// The query for an account's (`?1`) latest sample taken at or before `?2`; with `own`, the
/// latest that is a reading of the account itself. That one names its index: without
/// statistics SQLite takes `samples_account_ts` and walks back over the status line readings.
fn latest_sample_sql(own: bool) -> String {
    let (index, own) = if own {
        ("INDEXED BY samples_own", format!("AND {OWN_READING}"))
    } else {
        ("", String::new())
    };
    format!(
        "SELECT {SAMPLE_COLS} FROM samples {index} WHERE account_id = ?1 AND ts <= ?2 {own}
         ORDER BY ts DESC, id DESC LIMIT 1"
    )
}

/// The `profile` of readings from the rotation profile's status line.
pub const ROTATION_PROFILE: &str = "rotate";

/// How far before an account's latest reading `Store::current_usage` looks for windows it lacks.
/// Open sessions repeat their numbers at least every 30 s (the status line's `refreshInterval`).
pub const RECENT_WINDOW_MS: i64 = 10 * 60_000;

/// The latest reading of the account itself (`Sample::reads_account`) of one window, in the
/// order readings are taken in (by time, then as recorded): `?1` the account, `?2` the window's
/// name, `?3` its reset time, within `?4` seconds, `?5` the latest time, `?6`
/// `ROTATION_PROFILE`.
const SETTLED_CTE: &str = "settled AS (
    SELECT s.ts, s.id FROM sample_windows w JOIN samples s ON s.id = w.sample_id
    WHERE w.account_id = ?1 AND w.name = ?2 AND w.resets_at BETWEEN ?3 - ?4 AND ?3 + ?4
      AND s.ts <= ?5 AND s.session_id IS NULL AND s.profile <> ?6
    ORDER BY s.ts DESC, s.id DESC LIMIT 1)";

fn sample_from_row(row: &Row) -> rusqlite::Result<(i64, Sample)> {
    Ok((
        row.get(0)?,
        Sample {
            ts: row.get(1)?,
            account_id: row.get(2)?,
            profile: row.get(3)?,
            session_id: row.get(4)?,
            model: row.get(5)?,
            windows: Vec::new(),
        },
    ))
}

/// An account's extra usage (overage) for the billing period, as a usage report gives it.
/// Amounts are in minor units of `currency` (cents for USD).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtraUsage {
    /// False while extra usage cannot cover requests: turned off, or its limit reached.
    pub enabled: bool,
    pub monthly_limit: Option<i64>,
    pub used: Option<i64>,
    /// Percent of the monthly limit used.
    pub utilization: Option<f64>,
    pub currency: Option<String>,
    pub disabled_reason: Option<String>,
}

/// Where a session stopped at a usage limit stands (`waiting`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingState {
    /// Its `StopFailure` hook waits for an account with room to wake it.
    Waiting,
    /// The hook woke it on `woken_account_id`; not seen working since.
    Woken,
    /// Its status line reported the account it was woken on.
    Resumed,
    /// Woken, but not seen working since (`waiting::STUCK_AFTER_MS`); the user was told.
    Stuck,
    /// The hook stopped without waking it: it gave up, was replaced, or its process is gone.
    Ended,
}

impl WaitingState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Woken => "woken",
            Self::Resumed => "resumed",
            Self::Stuck => "stuck",
            Self::Ended => "ended",
        }
    }
}

impl FromStr for WaitingState {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "waiting" => Self::Waiting,
            "woken" => Self::Woken,
            "resumed" => Self::Resumed,
            "stuck" => Self::Stuck,
            "ended" => Self::Ended,
            other => bail!("unknown waiting state {other:?}"),
        })
    }
}

/// A session whose turn stopped at a usage limit (`waiting_sessions`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WaitingSession {
    pub session_id: String,
    /// When the turn stopped (epoch ms). A later stop of the same session replaces the row,
    /// and the hook that recorded the earlier one gives up.
    pub since_ms: i64,
    /// The account in the profile when it stopped.
    pub account_id: Option<i64>,
    /// The hook process waiting to wake it, with its start time (`process::start_time`), so a
    /// reused process id does not count as the hook.
    pub hook_pid: Option<u32>,
    pub hook_started: Option<String>,
    pub state: WaitingState,
    /// The last time the session was woken, and on which account.
    pub woken_at: Option<i64>,
    pub woken_account_id: Option<i64>,
    /// Every account the session was woken on since it first stopped. Kept across a new stop
    /// within `WAKE_MEMORY_MS` of the last wake, unless the session was seen working since, so
    /// a session that keeps stopping is never woken twice on one account, even while readings
    /// wrongly show room on several.
    pub woken_accounts: Vec<i64>,
    pub updated_at: i64,
}

/// A new stop of a session woken this recently, and not seen working since, remembers the
/// accounts it was woken on.
pub const WAKE_MEMORY_MS: i64 = 30 * 60_000;

/// Waiting-session rows are dropped this long after their last change.
const WAITING_RETENTION_MS: i64 = 7 * 86_400_000;

/// How much later and how much earlier than the earliest reckoning of when a Claude Code process
/// started another can be and still be the same process (`Store::session_process`). A
/// reckoning is the start plus however long the status line took to start, which a busy machine
/// can stretch to several seconds: never earlier than the start, and the earliest one is the
/// nearest to it. The first one may be the slow one, so later ones can be earlier by as much; a
/// resumed process restores the run time it had, so it never reckons earlier than the one it
/// was resumed from.
const PROCESS_START_LATER_MS: i64 = 20_000;
/// The start of a `session_costs` process key Claude Code named (`CLAUDE_PID`, F25), as
/// `statusline::process_key` makes it.
pub const NAMED_PROCESS_PREFIX: &str = "pid:";
/// How far (ms) a status line run's reckoning of when its process started may come after the
/// last one's, when it reports less run time, and still be a run that read the numbers before
/// that one did and finished after it: a status line can start tens of seconds late (F25).
const LATE_RUN_MS: i64 = 120_000;
/// A session whose process has run less than this (ms) started then, unless it was resumed or
/// forked, which restores the run time it had (`Store::note_session_cost`).
const NEW_SESSION_MS: i64 = 60_000;
const PROCESS_START_EARLIER_MS: i64 = 20_000;
/// How often an unchanged session row has its `seen_ms` refreshed, which only keeps it from
/// being pruned and tells a session that reports from one that does not (`untracked`): so most
/// ticks only read.
pub(crate) const SESSION_SEEN_REFRESH_MS: i64 = 10 * 60_000;

const WAITING_COLS: &str = "session_id, since_ms, account_id, hook_pid, hook_started, state, \
    woken_at, woken_account_id, woken_accounts, updated_at";

fn waiting_from_row(row: &Row) -> rusqlite::Result<WaitingSession> {
    Ok(WaitingSession {
        session_id: row.get(0)?,
        since_ms: row.get(1)?,
        account_id: row.get(2)?,
        hook_pid: row.get(3)?,
        hook_started: row.get(4)?,
        state: parse_col(row, 5)?,
        woken_at: row.get(6)?,
        woken_account_id: row.get(7)?,
        woken_accounts: serde_json::from_str(&row.get::<_, String>(8)?).unwrap_or_default(),
        updated_at: row.get(9)?,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: i64,
    pub ts: i64,
    pub kind: String,
    pub account_from: Option<i64>,
    pub account_to: Option<i64>,
    pub reason: Option<String>,
    pub detail: Option<Value>,
}

/// Event kinds written to the `events` table.
pub mod kind {
    pub const SWAP: &str = "swap";
    pub const SWAP_SKIPPED: &str = "swap_skipped";
    pub const LOGIN: &str = "login";
    pub const SYNC: &str = "sync";
    pub const DEAD_LOGIN: &str = "dead_login";
    pub const POOL_EXHAUSTED: &str = "pool_exhausted";
    pub const FOREIGN_LOGIN: &str = "foreign_login";
    pub const ADOPTED_LOGIN: &str = "adopted_login";
    pub const STATE: &str = "state";
    pub const ERROR: &str = "error";
    /// A session stopped at a usage limit (`waiting`), was woken on another account
    /// (`woken`), or was seen working again (`resumed`); `detail.session` names it.
    pub const SESSION: &str = "session";
    /// A session cc-rotate woke did not continue (`waiting::scan`).
    pub const SESSION_STUCK: &str = "session_stuck";
    /// An account's sign-in ends soon (`health::scan`); `detail.expires_at` says when.
    pub const LOGIN_EXPIRING: &str = "login_expiring";
    /// The rotation profile's sessions run a Claude Code version not seen before;
    /// `detail` has `version`, `previous` and `tested`.
    pub const CLAUDE_VERSION: &str = "claude_version";
    /// Every account is at a limit and the one in use runs on paid extra usage
    /// (`extra_usage::scan`); `detail` has its spend so far.
    pub const PAID_USAGE: &str = "paid_usage";
    /// A warm-up started an account's 5-hour window (`usage_check::warm_up`);
    /// `detail.cost_usd` is what Claude Code reported it cost at API prices.
    pub const WARM_UP: &str = "warm_up";
}

/// Typed view of the `settings` table with defaults applied.
#[derive(Debug, Clone, Serialize)]
pub struct Settings {
    /// Applies to 5-hour (session) windows.
    pub swap_threshold_5h: f64,
    /// Applies to every weekly window, on all models or on one.
    pub swap_threshold_7d: f64,
    pub swap_cooldown_s: i64,
    /// Rank accounts without a weekly limit before the ones with one.
    pub prefer_no_weekly_limit: bool,
    pub lock_timeout_ms: u64,
    pub sample_retention_days: i64,
    pub statusline_downstream: Option<String>,
    pub profile_dir: Option<String>,
    pub claude_path: Option<String>,
    /// Read the usage of accounts that are not in use with Claude Code's own `/usage`.
    pub usage_checks: bool,
    /// Background checks read an account at most this often.
    pub usage_check_interval_s: i64,
    /// A swap first checks the account it picked when its latest reading is older than this.
    pub usage_check_max_age_s: i64,
    /// Move an account with a weekly limit ahead while its weekly budget would otherwise reset
    /// unused (`budget`).
    pub use_expiring_weekly: bool,
    /// Warn this many days before an account's sign-in ends; 0 turns the warning off.
    pub login_warning_days: i64,
    /// Go by the user's order alone (`scheduler::Policy::strict_order`).
    pub strict_order: bool,
    /// When every account is at a limit and the one in use has extra usage on, move to one
    /// without, so sessions wait for a reset instead of paying (`extra_usage`).
    pub avoid_extra_usage: bool,
}

pub const SETTING_KEYS: &[&str] = &[
    "swap_threshold_5h",
    "swap_threshold_7d",
    "swap_cooldown_s",
    "prefer_no_weekly_limit",
    "lock_timeout_ms",
    "sample_retention_days",
    "statusline_downstream",
    "profile_dir",
    "claude_path",
    "usage_checks",
    "usage_check_interval_s",
    "usage_check_max_age_s",
    "use_expiring_weekly",
    "login_warning_days",
    "strict_order",
    "avoid_extra_usage",
];

pub struct Store {
    conn: Connection,
    /// `<data dir>/master.key`; `None` for in-memory stores, whose key is never written.
    key_path: Option<PathBuf>,
    /// Loaded on first use, so ticks that never touch a login never read the key file.
    key: OnceCell<Key>,
}

/// `path` with `suffix` added to its file name (`store.db-wal`).
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

impl Store {
    /// Open (or create) the store. Its encryption key is `master.key` next to it.
    pub fn open(path: &Path) -> Result<Store> {
        let dir = path
            .parent()
            .context("the store path has no parent directory")?;
        secret::create_private_dir(dir)?;
        secret::restrict_to_owner(dir, 0o700);
        let conn =
            Connection::open(path).with_context(|| format!("opening store {}", path.display()))?;
        // SQLite creates the database and its journal files with the default mode.
        for file in [
            path.to_path_buf(),
            with_suffix(path, "-wal"),
            with_suffix(path, "-shm"),
        ] {
            secret::restrict_to_owner(&file, 0o600);
        }
        Self::init(conn, Some(secret::key_path(dir)), OnceCell::new())
    }

    /// Open an existing store without changing it: read only, never migrated, and refused when
    /// its schema is not this build's. For tools that only read the real store, such as
    /// `examples/e2e_stage.rs`, so running one never upgrades the store under the installed
    /// cc-rotate.
    pub fn open_read_only(path: &Path) -> Result<Store> {
        let dir = path
            .parent()
            .context("the store path has no parent directory")?;
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening store {} read-only", path.display()))?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version != SCHEMA_VERSION {
            bail!(
                "{} is at schema {version} and this build uses schema {SCHEMA_VERSION}. Use a build that matches the installed cc-rotate.",
                path.display()
            );
        }
        Ok(Store {
            conn,
            key_path: Some(secret::key_path(dir)),
            key: OnceCell::new(),
        })
    }

    /// One setting of the store at `path`, whatever its schema, without changing anything. For
    /// the desktop launcher, which must find the profile even before an upgraded cc-rotate has
    /// migrated the store (spec section 24.1).
    pub fn read_setting_any_schema(path: &Path, key: &str) -> Result<Option<String>> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening store {} read-only", path.display()))?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        Ok(conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// A copy of the store at `source`, made at `copy` (a consistent snapshot read through a
    /// read-only connection), then opened and brought up to this build's schema, with the key
    /// next to `source`. For tools that read an installed cc-rotate's store whatever its schema,
    /// such as `examples/e2e_stage.rs`: the store at `source` is never migrated or written
    /// (SQLite may create its `-wal` and `-shm` files). The copy holds the sealed logins, so
    /// delete it after use. A store newer than this build is refused.
    pub fn open_copy(source: &Path, copy: &Path) -> Result<Store> {
        let dir = source
            .parent()
            .context("the store path has no parent directory")?;
        let key_path = secret::key_path(dir);
        if !key_path.exists() {
            bail!("{} has no key file next to it", source.display());
        }
        if copy.exists() {
            bail!("{} exists already", copy.display());
        }
        let conn = Connection::open_with_flags(
            source,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening store {} read-only", source.display()))?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            bail!(
                "{} is at schema {version}, newer than this build's {SCHEMA_VERSION}",
                source.display()
            );
        }
        conn.execute("VACUUM INTO ?1", [copy.to_string_lossy().as_ref()])?;
        drop(conn);
        let conn =
            Connection::open(copy).with_context(|| format!("opening store {}", copy.display()))?;
        Self::init(conn, Some(key_path), OnceCell::new())
    }

    pub fn open_in_memory() -> Result<Store> {
        Self::init(
            Connection::open_in_memory()?,
            None,
            OnceCell::from(Key::ephemeral()?),
        )
    }

    fn init(conn: Connection, key_path: Option<PathBuf>, key: OnceCell<Key>) -> Result<Store> {
        conn.busy_timeout(Duration::from_millis(5000))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let store = Store {
            conn,
            key_path,
            key,
        };
        store.migrate()?;
        Ok(store)
    }

    /// Where the encryption key lives (`None` for an in-memory store).
    pub fn key_path(&self) -> Option<&Path> {
        self.key_path.as_deref()
    }

    /// The encryption key, read from `master.key` or created there on first use.
    pub fn key(&self) -> Result<&Key> {
        if let Some(key) = self.key.get() {
            return Ok(key);
        }
        let path = self
            .key_path
            .as_deref()
            .context("this store has no key file")?;
        let key = match secret::read_key(path)? {
            Some(key) => key,
            // A new key cannot open what an earlier one sealed. Say so, instead of creating
            // one that leaves every stored login unreadable without an explanation.
            None if self.has_sealed_credentials()? => bail!(
                "{} is missing, so saved logins can't be decrypted. Restore the file, or remove the accounts and sign in to them again.",
                path.display()
            ),
            None => secret::load_or_create_key(path)?,
        };
        Ok(self.key.get_or_init(|| key))
    }

    fn has_sealed_credentials(&self) -> Result<bool> {
        Ok(self
            .credential_blobs()?
            .iter()
            .any(|(_, blob)| secret::is_sealed(blob)))
    }

    fn credential_blobs(&self) -> Result<Vec<(i64, Vec<u8>)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT account_id, oauth_blob FROM credentials")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn migrate(&self) -> Result<()> {
        let version: i64 = self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version >= SCHEMA_VERSION {
            return Ok(());
        }
        self.immediate(|s| {
            // Re-check under the write lock: another process may have migrated meanwhile.
            let version: i64 = s
                .conn
                .pragma_query_value(None, "user_version", |r| r.get(0))?;
            if version < 1 {
                s.conn.execute_batch(SCHEMA_V1)?;
                s.conn.pragma_update(None, "user_version", 1)?;
            }
            if version < 2 {
                s.convert_legacy_credentials()?;
                s.conn.pragma_update(None, "user_version", 2)?;
            }
            if version < 3 {
                s.conn.execute_batch(SCHEMA_V3)?;
                s.conn.pragma_update(None, "user_version", 3)?;
            }
            if version < 4 {
                s.conn.execute_batch(SCHEMA_V4)?;
                s.conn.pragma_update(None, "user_version", 4)?;
            }
            if version < 5 {
                s.conn.execute_batch(SCHEMA_V5)?;
                s.conn.pragma_update(None, "user_version", 5)?;
            }
            if version < 6 {
                s.conn.execute_batch(SCHEMA_V6)?;
                s.conn.pragma_update(None, "user_version", 6)?;
            }
            if version < 7 {
                s.conn.execute_batch(SCHEMA_V7)?;
                s.conn.pragma_update(None, "user_version", 7)?;
            }
            if version < 8 {
                s.conn.execute_batch(SCHEMA_V8)?;
                s.conn.pragma_update(None, "user_version", 8)?;
            }
            if version < 9 {
                s.conn.execute_batch(SCHEMA_V9)?;
                s.conn.pragma_update(None, "user_version", 9)?;
            }
            if version < 10 {
                s.conn.execute_batch(SCHEMA_V10)?;
                s.backfill_highs()?;
                s.conn.pragma_update(None, "user_version", 10)?;
            }
            if version < 11 {
                s.conn.execute_batch(SCHEMA_V11)?;
                s.conn.pragma_update(None, "user_version", 11)?;
            }
            if version < 12 {
                s.conn.execute_batch(SCHEMA_V12)?;
                s.conn.pragma_update(None, "user_version", 12)?;
            }
            if version < 13 {
                s.conn.execute_batch(SCHEMA_V13)?;
                s.conn.pragma_update(None, "user_version", 13)?;
            }
            if version < 14 {
                s.conn.execute_batch(SCHEMA_V14)?;
                let has_column: bool = s.conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM pragma_table_info('accounts')
                                    WHERE name = 'burn_first_until')",
                    [],
                    |r| r.get(0),
                )?;
                if !has_column {
                    s.conn.execute_batch(
                        "ALTER TABLE accounts ADD COLUMN burn_first_until INTEGER;",
                    )?;
                }
                s.conn.pragma_update(None, "user_version", 14)?;
            }
            Ok(())
        })
    }

    /// Schema 10: every recorded window's `high`, replayed in the order the readings were
    /// recorded, as `record_sample` works it out.
    fn backfill_highs(&self) -> Result<()> {
        let mut stmt = self.conn.prepare(
            "SELECT w.sample_id, s.account_id, w.name, w.pct, w.resets_at,
                    s.session_id IS NULL AND s.profile <> ?1
             FROM sample_windows w JOIN samples s ON s.id = w.sample_id
             ORDER BY w.sample_id, w.name",
        )?;
        type Row = (i64, i64, String, f64, Option<i64>, bool);
        let rows: Vec<Row> = stmt
            .query_map([ROTATION_PROFILE], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        // Per account and window name: each reset time recorded, with its latest row and that
        // row's usage, matched as `window_usage_before` does.
        type Latest = std::collections::HashMap<i64, (i64, f64)>;
        let mut seen: std::collections::HashMap<(i64, String), Latest> =
            std::collections::HashMap::new();
        let mut update = self
            .conn
            .prepare("UPDATE sample_windows SET high = ?3 WHERE sample_id = ?1 AND name = ?2")?;
        for (id, account_id, name, pct, resets_at, settles) in rows {
            let high = match resets_at {
                None => pct,
                Some(r) => {
                    let resets = seen.entry((account_id, name.clone())).or_default();
                    let before = resets
                        .iter()
                        .filter(|(k, _)| crate::swap::same_reset(**k, r))
                        .max_by_key(|(_, (row, _))| *row)
                        .map(|(_, (_, high))| *high);
                    let high = next_high(before, pct, settles);
                    resets.insert(r, (id, high));
                    high
                }
            };
            update.execute(params![id, name, high])?;
        }
        Ok(())
    }

    /// Schema 2: re-seal every login an older cc-rotate stored with Windows DPAPI, in the same
    /// transaction as the version bump. A login that cannot be converted is left as it is and
    /// logged; reading it later says that the account needs a new sign-in.
    fn convert_legacy_credentials(&self) -> Result<()> {
        for (account_id, blob) in self.credential_blobs()? {
            if secret::is_sealed(&blob) {
                continue;
            }
            match legacy_unseal(&blob) {
                Ok(plain) => {
                    let sealed = self
                        .key()?
                        .seal(&plain, &secret::credential_aad(account_id))?;
                    self.conn.execute(
                        "UPDATE credentials SET oauth_blob = ?2 WHERE account_id = ?1",
                        params![account_id, sealed],
                    )?;
                }
                Err(e) => {
                    self.log_event(
                        kind::ERROR,
                        Some(account_id),
                        None,
                        Some("store_upgrade"),
                        Some(serde_json::json!({
                            "message": format!("Couldn't upgrade this account's saved login ({e:#}). Sign in to it again."),
                        })),
                    )?;
                }
            }
        }
        #[cfg(windows)]
        if let Some(dir) = self.key_path.as_deref().and_then(Path::parent) {
            let legacy = crate::swap::legacy_backups(&dir.join("backups"));
            if !legacy.is_empty() {
                crate::swap::convert_legacy_backups(&legacy, self.key()?);
            }
        }
        Ok(())
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Run `f` inside `BEGIN IMMEDIATE`, committing on success and rolling back on error.
    pub fn immediate<T>(&self, f: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match f(self) {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Changes whenever another connection commits; cheap to poll.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .pragma_query_value(None, "data_version", |r| r.get(0))?)
    }

    // ---- settings and meta -------------------------------------------------------------

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_setting(&self, key: &str, value: Option<&str>) -> Result<()> {
        if !SETTING_KEYS.contains(&key) {
            bail!(
                "unknown setting {key:?}; known settings: {}",
                SETTING_KEYS.join(", ")
            );
        }
        if key == "usage_checks" {
            // Turning checks on (or off) again is how the user lifts a stop (usage_check).
            self.delete_meta(crate::usage_check::META_BLOCKED)?;
        }
        match value {
            Some(v) => {
                let normalized = validate_setting(key, v)?;
                let v = normalized.as_deref().unwrap_or(v);
                self.conn.execute(
                    "INSERT INTO settings (key, value) VALUES (?1, ?2)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    params![key, v],
                )?;
            }
            None => {
                self.conn
                    .execute("DELETE FROM settings WHERE key = ?1", [key])?;
            }
        }
        Ok(())
    }

    pub fn settings(&self) -> Result<Settings> {
        let get = |k: &str| self.setting(k);
        let num = |k: &str, d: f64| -> Result<f64> {
            Ok(get(k)?.and_then(|v| v.parse().ok()).unwrap_or(d))
        };
        let int = |k: &str, d: i64| -> Result<i64> {
            Ok(get(k)?.and_then(|v| v.parse().ok()).unwrap_or(d))
        };
        let text = |k: &str| -> Result<Option<String>> { Ok(get(k)?.filter(|v| !v.is_empty())) };
        Ok(Settings {
            swap_threshold_5h: num("swap_threshold_5h", 98.0)?,
            // 100 is the nominal weekly cap Claude Code shows. It keeps serving past that
            // while `anthropic-ratelimit-unified-grace-7d-utilization` is above zero, so the
            // displayed 100 is not the refusal. A 5-hour window stays at 98: one turn can
            // spend the last of it, and its grace buffer is only a wrap-up.
            swap_threshold_7d: num("swap_threshold_7d", 100.0)?,
            // Clamped as written (`validate_setting`): an older version stored anything.
            swap_cooldown_s: int("swap_cooldown_s", 120)?.clamp(0, DAY_S),
            prefer_no_weekly_limit: get("prefer_no_weekly_limit")?
                .and_then(|v| parse_bool(&v))
                .unwrap_or(true),
            lock_timeout_ms: int("lock_timeout_ms", 30_000)?.clamp(0, 10 * 60_000) as u64,
            sample_retention_days: int("sample_retention_days", 90)?.clamp(0, 3650),
            statusline_downstream: text("statusline_downstream")?,
            profile_dir: text("profile_dir")?,
            claude_path: text("claude_path")?,
            usage_checks: get("usage_checks")?
                .and_then(|v| parse_bool(&v))
                .unwrap_or(true),
            usage_check_interval_s: int("usage_check_interval_s", 3600)?
                .clamp(MIN_CHECK_INTERVAL_S, 7 * DAY_S),
            usage_check_max_age_s: int("usage_check_max_age_s", 900)?.clamp(0, 7 * DAY_S),
            use_expiring_weekly: get("use_expiring_weekly")?
                .and_then(|v| parse_bool(&v))
                .unwrap_or(true),
            login_warning_days: int("login_warning_days", 5)?.clamp(0, 30),
            strict_order: get("strict_order")?
                .and_then(|v| parse_bool(&v))
                .unwrap_or(false),
            avoid_extra_usage: get("avoid_extra_usage")?
                .and_then(|v| parse_bool(&v))
                .unwrap_or(false),
        })
    }

    /// The models named by the samples taken in the `span_ms` up to the latest sample that names
    /// one, the most recently seen first. Empty when no sample names a model.
    pub fn recent_models(&self, span_ms: i64) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT model FROM samples
             WHERE model IS NOT NULL
               AND ts >= (SELECT ts FROM samples WHERE model IS NOT NULL
                          ORDER BY ts DESC LIMIT 1) - ?1
             GROUP BY model ORDER BY MAX(ts) DESC",
        )?;
        let rows = stmt.query_map([span_ms], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn meta_i64(&self, key: &str) -> Result<Option<i64>> {
        Ok(self.meta(key)?.and_then(|v| v.parse().ok()))
    }

    pub fn delete_meta(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM meta WHERE key = ?1", [key])?;
        Ok(())
    }

    pub fn set_meta(&self, key: &str, value: impl ToString) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value.to_string()],
        )?;
        Ok(())
    }

    // ---- accounts ----------------------------------------------------------------------

    pub fn accounts(&self) -> Result<Vec<Account>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ACCOUNT_COLS} FROM accounts ORDER BY position, label COLLATE NOCASE, id"
        ))?;
        let rows = stmt.query_map([], account_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn account(&self, id: i64) -> Result<Option<Account>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE id = ?1"),
                [id],
                account_from_row,
            )
            .optional()?)
    }

    pub fn account_by_label(&self, label: &str) -> Result<Option<Account>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE label = ?1 COLLATE NOCASE"),
                [label],
                account_from_row,
            )
            .optional()?)
    }

    pub fn account_by_uuid(&self, uuid: &str) -> Result<Option<Account>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE account_uuid = ?1"),
                [uuid],
                account_from_row,
            )
            .optional()?)
    }

    pub fn account_by_email(&self, email: &str) -> Result<Option<Account>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE email = ?1 COLLATE NOCASE"),
                [email],
                account_from_row,
            )
            .optional()?)
    }

    /// Resolve a user-supplied reference: a label, an email, or a numeric id.
    pub fn find_account(&self, reference: &str) -> Result<Account> {
        if let Some(a) = self.account_by_label(reference)? {
            return Ok(a);
        }
        if let Some(a) = self.account_by_email(reference)? {
            return Ok(a);
        }
        if let Ok(id) = reference.parse::<i64>()
            && let Some(a) = self.account(id)?
        {
            return Ok(a);
        }
        Err(anyhow!("no account matches {reference:?}"))
    }

    pub fn active_account(&self) -> Result<Option<Account>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE state = 'active'"),
                [],
                account_from_row,
            )
            .optional()?)
    }

    pub fn insert_account(
        &self,
        label: &str,
        ident: &AccountIdentity,
        state: AccountState,
    ) -> Result<i64> {
        let now = time::now_ms();
        // A new account goes to the end of the order.
        self.conn.execute(
            "INSERT INTO accounts (label, email, account_uuid, org_uuid, org_name, subscription_type,
                                   rate_limit_tier, profile_account, state, added_at, last_login_at,
                                   position)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10,
                     (SELECT COALESCE(MAX(position), 0) + 1 FROM accounts))",
            params![
                label,
                ident.email,
                ident.account_uuid,
                ident.org_uuid,
                ident.org_name,
                ident.subscription_type,
                ident.rate_limit_tier,
                ident.profile_account.as_ref().map(Value::to_string),
                state.as_str(),
                now,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Refresh identity fields after a login; `None` fields keep their stored value.
    pub fn update_identity(&self, id: i64, ident: &AccountIdentity) -> Result<()> {
        self.conn.execute(
            "UPDATE accounts SET
                email             = COALESCE(?2, email),
                account_uuid      = COALESCE(?3, account_uuid),
                org_uuid          = COALESCE(?4, org_uuid),
                org_name          = COALESCE(?5, org_name),
                subscription_type = COALESCE(?6, subscription_type),
                rate_limit_tier   = COALESCE(?7, rate_limit_tier),
                profile_account   = COALESCE(?8, profile_account),
                last_login_at     = ?9
             WHERE id = ?1",
            params![
                id,
                ident.email,
                ident.account_uuid,
                ident.org_uuid,
                ident.org_name,
                ident.subscription_type,
                ident.rate_limit_tier,
                ident.profile_account.as_ref().map(Value::to_string),
                time::now_ms(),
            ],
        )?;
        Ok(())
    }

    pub fn profile_account_json(&self, id: i64) -> Result<Option<Value>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT profile_account FROM accounts WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub fn set_state(&self, id: i64, state: AccountState) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE accounts SET state = ?2 WHERE id = ?1",
            params![id, state.as_str()],
        )?;
        if n == 0 {
            bail!("account {id} does not exist");
        }
        Ok(())
    }

    /// Put `ids` first, in that order, and every other account after them in its current
    /// order; then number the whole order from 1.
    pub fn set_order(&self, ids: &[i64]) -> Result<()> {
        let current: Vec<i64> = self.accounts()?.iter().map(|a| a.id).collect();
        if let Some(id) = ids.iter().find(|id| !current.contains(id)) {
            bail!("account {id} does not exist");
        }
        let mut order: Vec<i64> = Vec::with_capacity(current.len());
        for id in ids.iter().chain(&current) {
            if !order.contains(id) {
                order.push(*id);
            }
        }
        self.write_order(&order)
    }

    /// Move one account to place `to` in the order (1 is used first), shifting the others.
    pub fn move_account(&self, id: i64, to: usize) -> Result<()> {
        let mut order: Vec<i64> = self.accounts()?.iter().map(|a| a.id).collect();
        let from = order
            .iter()
            .position(|&x| x == id)
            .ok_or_else(|| anyhow!("account {id} does not exist"))?;
        order.remove(from);
        order.insert(to.saturating_sub(1).min(order.len()), id);
        self.write_order(&order)
    }

    fn write_order(&self, order: &[i64]) -> Result<()> {
        self.conn.execute_batch("SAVEPOINT write_order")?;
        let written = order.iter().enumerate().try_for_each(|(i, id)| {
            self.conn
                .execute(
                    "UPDATE accounts SET position = ?2 WHERE id = ?1",
                    params![id, i as i64 + 1],
                )
                .map(drop)
                .map_err(anyhow::Error::from)
        });
        finish_savepoint(&self.conn, "write_order", written)
    }

    pub fn set_weekly_limit(&self, id: i64, setting: WeeklyLimitSetting) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE accounts SET weekly_limit = ?2 WHERE id = ?1",
            params![id, setting.as_str()],
        )?;
        if n == 0 {
            bail!("account {id} does not exist");
        }
        Ok(())
    }

    /// Set or clear (`None`) the account's weekly cap, in percent from 1 to 100.
    pub fn set_weekly_cap(&self, id: i64, cap: Option<f64>) -> Result<()> {
        if let Some(c) = cap
            && !(1.0..=100.0).contains(&c)
        {
            bail!("Use a number from 1 to 100.");
        }
        let n = self.conn.execute(
            "UPDATE accounts SET weekly_cap = ?2 WHERE id = ?1",
            params![id, cap],
        )?;
        if n == 0 {
            bail!("account {id} does not exist");
        }
        Ok(())
    }

    /// Whether cc-rotate keeps the account's 5-hour window running. Turning it on for any
    /// account lets warm-ups run again after they were stopped (`usage_check::META_WARM_BLOCKED`).
    pub fn set_keep_running(&self, id: i64, on: bool) -> Result<()> {
        self.immediate(|s| {
            let n = s.conn.execute(
                "UPDATE accounts SET keep_running = ?2 WHERE id = ?1",
                params![id, on],
            )?;
            if n == 0 {
                bail!("account {id} does not exist");
            }
            if on {
                s.delete_meta(crate::usage_check::META_WARM_BLOCKED)?;
            }
            Ok(())
        })
    }

    /// Whether the account moves ahead when its weekly budget would reset unused.
    pub fn set_use_expiring(&self, id: i64, on: bool) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE accounts SET use_expiring = ?2 WHERE id = ?1",
            params![id, on],
        )?;
        if n == 0 {
            bail!("account {id} does not exist");
        }
        Ok(())
    }

    /// Until when (epoch seconds) the account is used before every other; `None` turns that
    /// off. A time already past turns it off too.
    pub fn set_burn_first_until(&self, id: i64, until: Option<i64>) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE accounts SET burn_first_until = ?2 WHERE id = ?1",
            params![id, until],
        )?;
        if n == 0 {
            bail!("account {id} does not exist");
        }
        Ok(())
    }

    /// Record `count` limit resets of `kind` that the account holds until `valid_until`
    /// (epoch seconds).
    pub fn add_held_resets(
        &self,
        account_id: i64,
        kind: ResetKind,
        valid_until: i64,
        count: usize,
    ) -> Result<()> {
        if count == 0 {
            bail!("Give a count of 1 or more.");
        }
        self.immediate(|s| {
            if s.account(account_id)?.is_none() {
                bail!("account {account_id} does not exist");
            }
            let now = time::now_ms();
            for _ in 0..count {
                s.conn.execute(
                    "INSERT INTO held_resets (account_id, kind, valid_until, added_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![account_id, kind.as_str(), valid_until, now],
                )?;
            }
            Ok(())
        })
    }

    /// The limit resets each account holds that can still be used at `now_s`, the soonest to
    /// expire first. Expired ones are left in place: reading never writes.
    pub fn held_resets(&self, now_s: i64) -> Result<Vec<HeldReset>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, account_id, kind, valid_until FROM held_resets
             WHERE valid_until > ?1 ORDER BY valid_until, id",
        )?;
        let rows = stmt.query_map([now_s], |r| {
            Ok(HeldReset {
                id: r.get(0)?,
                account_id: r.get(1)?,
                kind: parse_col(r, 2)?,
                valid_until: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Forget one limit reset of the account's, of `kind` if given: the one that expires first,
    /// since that is the one Claude Code uses (`/limit-reset`). Expired ones go too. Returns
    /// the one forgotten, if the account held one.
    pub fn remove_held_reset(
        &self,
        account_id: i64,
        kind: Option<ResetKind>,
        now_s: i64,
    ) -> Result<Option<HeldReset>> {
        self.immediate(|s| {
            s.conn
                .execute("DELETE FROM held_resets WHERE valid_until <= ?1", [now_s])?;
            let held = s
                .held_resets(now_s)?
                .into_iter()
                .find(|r| r.account_id == account_id && kind.is_none_or(|k| r.kind == k));
            if let Some(r) = &held {
                s.conn
                    .execute("DELETE FROM held_resets WHERE id = ?1", [r.id])?;
            }
            Ok(held)
        })
    }

    /// Forget every limit reset the account holds. Returns how many there were.
    pub fn clear_held_resets(&self, account_id: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM held_resets WHERE account_id = ?1",
            [account_id],
        )?)
    }

    pub fn rename_account(&self, id: i64, label: &str) -> Result<()> {
        validate_label(label)?;
        self.immediate(|s| {
            // Lookups use COLLATE NOCASE, so labels differing only in case would shadow each other.
            if s.account_by_label(label)?.is_some_and(|a| a.id != id) {
                bail!("Another account is already named {label}.");
            }
            let n = s.conn.execute(
                "UPDATE accounts SET label = ?2 WHERE id = ?1",
                params![id, label],
            )?;
            if n == 0 {
                bail!("account {id} does not exist");
            }
            Ok(())
        })
    }

    pub fn remove_account(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM accounts WHERE id = ?1", [id])?;
        Ok(())
    }

    /// A label derived from `base` that no account uses yet.
    pub fn unique_label(&self, base: &str) -> Result<String> {
        let base = sanitize_label(base);
        if self.account_by_label(&base)?.is_none() {
            return Ok(base);
        }
        for n in 2.. {
            let candidate = format!("{base}-{n}");
            if self.account_by_label(&candidate)?.is_none() {
                return Ok(candidate);
            }
        }
        unreachable!()
    }

    // ---- credentials -------------------------------------------------------------------

    pub fn save_credential(&self, account_id: i64, oauth: &Value, source: &str) -> Result<()> {
        let fp = credfile::oauth_fingerprint(oauth)
            .ok_or_else(|| anyhow!("refusing to store a login without a refresh token"))?;
        let sealed = self.key()?.seal(
            serde_json::to_vec(oauth)?.as_slice(),
            &secret::credential_aad(account_id),
        )?;
        let expires = oauth.get("expiresAt").and_then(Value::as_i64);
        let refresh_expires = oauth.get("refreshTokenExpiresAt").and_then(Value::as_i64);
        self.conn.execute(
            "INSERT INTO credentials (account_id, oauth_blob, refresh_fp, expires_at, refresh_expires_at, updated_at, source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (account_id) DO UPDATE SET
                oauth_blob = excluded.oauth_blob, refresh_fp = excluded.refresh_fp,
                expires_at = excluded.expires_at, refresh_expires_at = excluded.refresh_expires_at,
                updated_at = excluded.updated_at, source = excluded.source",
            params![account_id, sealed, fp, expires, refresh_expires, time::now_ms(), source],
        )?;
        // A login names the account's plan, and every renewal repeats it, so storing a login is
        // also what keeps the plan shown for the account current.
        let text = |k: &str| {
            oauth
                .get(k)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        };
        self.conn.execute(
            "UPDATE accounts SET
                subscription_type = COALESCE(?2, subscription_type),
                rate_limit_tier   = COALESCE(?3, rate_limit_tier)
             WHERE id = ?1",
            params![account_id, text("subscriptionType"), text("rateLimitTier")],
        )?;
        Ok(())
    }

    pub fn credential(&self, account_id: i64) -> Result<Option<StoredCredential>> {
        let row = self
            .conn
            .query_row(
                "SELECT oauth_blob, refresh_fp, expires_at, refresh_expires_at, updated_at, source
                 FROM credentials WHERE account_id = ?1",
                [account_id],
                |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((blob, refresh_fp, expires_at, refresh_expires_at, updated_at, source)) = row
        else {
            return Ok(None);
        };
        if !secret::is_sealed(&blob) {
            bail!(
                "The saved login for account {account_id} is from an older cc-rotate and couldn't be upgraded. Sign in to it again."
            );
        }
        let plain = self
            .key()?
            .open(&blob, &secret::credential_aad(account_id))
            .with_context(|| format!("decrypting the saved login for account {account_id}"))?;
        Ok(Some(StoredCredential {
            oauth: serde_json::from_slice(&plain)?,
            refresh_fp,
            expires_at,
            refresh_expires_at,
            updated_at,
            source,
        }))
    }

    /// Fingerprint and expiry metadata without decrypting.
    pub fn credential_meta(&self, account_id: i64) -> Result<Option<CredentialMeta>> {
        Ok(self
            .conn
            .query_row(
                "SELECT refresh_fp, expires_at, refresh_expires_at, updated_at FROM credentials WHERE account_id = ?1",
                [account_id],
                |r| {
                    Ok(CredentialMeta {
                        refresh_fp: r.get(0)?,
                        expires_at: r.get(1)?,
                        refresh_expires_at: r.get(2)?,
                        updated_at: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    // ---- samples -----------------------------------------------------------------------

    /// Insert a sample unless it repeats the account's last one within a minute. A reading of
    /// the account itself (`Sample::reads_account`) is always inserted, since it settles the
    /// readings before it (`current_usage`).
    /// Returns whether a row was written.
    pub fn record_sample(&self, s: &Sample) -> Result<bool> {
        if !s.reads_account()
            && let Some(last) = self.last_sample(s.account_id)?
            && s.ts - last.ts < 60_000
            && last.same_reading(s)
        {
            return Ok(false);
        }
        self.conn.execute_batch("SAVEPOINT record_sample")?;
        let written = (|| -> Result<()> {
            self.conn.execute(
                "INSERT INTO samples (ts, account_id, profile, session_id, model)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![s.ts, s.account_id, s.profile, s.session_id, s.model],
            )?;
            let id = self.conn.last_insert_rowid();
            for w in &s.windows {
                let high = match w.resets_at {
                    Some(r) => next_high(
                        self.window_usage_before(s.account_id, &w.name, r)?,
                        w.pct,
                        s.reads_account(),
                    ),
                    None => w.pct,
                };
                self.conn.execute(
                    "INSERT OR REPLACE INTO sample_windows
                         (sample_id, account_id, name, pct, resets_at, high)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![id, s.account_id, w.name, w.pct, w.resets_at, high],
                )?;
            }
            Ok(())
        })();
        finish_savepoint(&self.conn, "record_sample", written)?;
        Ok(true)
    }

    pub fn last_sample(&self, account_id: i64) -> Result<Option<Sample>> {
        self.last_sample_until(account_id, i64::MAX)
    }

    /// The account's latest sample taken at or before `until_ms`.
    pub fn last_sample_until(&self, account_id: i64, until_ms: i64) -> Result<Option<Sample>> {
        self.sample_until(account_id, until_ms, false, false)
    }

    /// The latest reading of the account itself (`Sample::reads_account`): a usage check, or
    /// another profile's `/usage`. Each window at its usage as of that reading.
    pub fn own_reading(&self, account_id: i64) -> Result<Option<Sample>> {
        self.own_reading_until(account_id, i64::MAX)
    }

    /// The latest reading of the account itself taken at or before `until_ms`.
    pub fn own_reading_until(&self, account_id: i64, until_ms: i64) -> Result<Option<Sample>> {
        self.sample_until(account_id, until_ms, true, true)
    }

    /// The account's latest sample taken at or before `until_ms`, with each window's `high` for
    /// its percentage when `usage`. With `own`, the latest that is a reading of the account
    /// itself (`Sample::reads_account`).
    fn sample_until(
        &self,
        account_id: i64,
        until_ms: i64,
        usage: bool,
        own: bool,
    ) -> Result<Option<Sample>> {
        let row = self
            .conn
            .prepare_cached(&latest_sample_sql(own))?
            .query_row([account_id, until_ms], sample_from_row)
            .optional()?;
        let Some((id, mut sample)) = row else {
            return Ok(None);
        };
        let pct = if usage { "COALESCE(high, pct)" } else { "pct" };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT name, {pct}, resets_at FROM sample_windows WHERE sample_id = ?1 ORDER BY name"
        ))?;
        sample.windows = stmt
            .query_map([id], window_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some(sample))
    }

    /// The account's usage now (section 7.1): its latest reading, each window at the highest
    /// percentage read of it (the same name, reset times within a minute) since the latest
    /// reading of the account itself (`Sample::reads_account`) that has it, that one included,
    /// in the order readings were recorded. Usage within a window only grows, but each session
    /// repeats the numbers of its own last response for as long as it idles (F24), so with
    /// several sessions the latest reading is often an older one; a reading of the account itself
    /// settles what came before it. Worked out as each reading is recorded (`high`).
    ///
    /// A window the latest reading lacks is added when a reading in the `RECENT_WINDOW_MS` before
    /// it, and not before the latest reading of the account itself, has one whose reset is still
    /// ahead: a session idle since before a window reset shows none of the window that started
    /// since.
    ///
    /// A window limited to one model family (the Fable week) that the latest reading lacks is
    /// added from the latest reading of the account itself, however old: the status line reports
    /// the limits on all models only (F13), so those stand as that reading left them, a reset
    /// time that has passed too, until the account's next own reading says which it has.
    pub fn current_usage(&self, account_id: i64) -> Result<Option<Sample>> {
        self.current_usage_until(account_id, i64::MAX)
    }

    /// The account's usage as of `until_ms` (`current_usage`), from readings taken at or before it.
    pub fn current_usage_until(&self, account_id: i64, until_ms: i64) -> Result<Option<Sample>> {
        let Some(mut sample) = self.sample_until(account_id, until_ms, true, false)? else {
            return Ok(None);
        };
        // Not from before a reading of the account itself, which says which windows it has
        // (carrying the ones it cannot express, `profile_usage::with_carried`).
        let mut recent = self.conn.prepare_cached(
            "WITH settled AS (
                 SELECT ts, id FROM samples
                 WHERE account_id = ?1 AND ts BETWEEN ?2 AND ?3
                   AND session_id IS NULL AND profile <> ?5
                 ORDER BY ts DESC, id DESC LIMIT 1)
             SELECT w.name, COALESCE(w.high, w.pct), w.resets_at
             FROM samples s JOIN sample_windows w ON w.sample_id = s.id
             WHERE s.account_id = ?1 AND s.ts BETWEEN ?2 AND ?3 AND w.resets_at > ?4
               AND (NOT EXISTS (SELECT 1 FROM settled)
                    OR (s.ts, s.id) >= (SELECT ts, id FROM settled))
             ORDER BY s.ts DESC, s.id DESC",
        )?;
        let recent = recent
            .query_map(
                params![
                    account_id,
                    sample.ts - RECENT_WINDOW_MS,
                    sample.ts,
                    sample.ts / 1000,
                    ROTATION_PROFILE
                ],
                window_from_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // Newest first: each window as its latest reading has it.
        for w in recent {
            if sample.window(&w.name).is_none() {
                sample.windows.push(w);
            }
        }
        // The windows on one model family, which only a reading of the account itself has.
        if !sample.reads_account()
            && let Some(own) = self.sample_until(account_id, sample.ts, true, true)?
        {
            for w in own.windows {
                if crate::scheduler::classify(&w.name).model.is_some()
                    && sample.window(&w.name).is_none()
                {
                    sample.windows.push(w);
                }
            }
        }
        sample.windows.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Some(sample))
    }

    /// One of the account's windows' usage as of its latest recorded reading (`high`), among its
    /// reset times within `SAME_RESET_S` of `resets_at`. Few reset times fall that close, and each
    /// takes two index seeks.
    fn window_usage_before(
        &self,
        account_id: i64,
        name: &str,
        resets_at: i64,
    ) -> Result<Option<f64>> {
        let mut next = self.conn.prepare_cached(
            "SELECT MIN(resets_at) FROM sample_windows
             WHERE account_id = ?1 AND name = ?2 AND resets_at > ?3 AND resets_at <= ?4",
        )?;
        let mut latest = self.conn.prepare_cached(
            "SELECT sample_id, COALESCE(high, pct) FROM sample_windows
             WHERE account_id = ?1 AND name = ?2 AND resets_at = ?3
             ORDER BY sample_id DESC LIMIT 1",
        )?;
        let last = resets_at + crate::swap::SAME_RESET_S;
        let mut after = resets_at - crate::swap::SAME_RESET_S - 1;
        let mut best: Option<(i64, f64)> = None;
        while let Some(at) = next.query_row(params![account_id, name, after, last], |r| {
            r.get::<_, Option<i64>>(0)
        })? {
            let (id, high): (i64, f64) = latest.query_row(params![account_id, name, at], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
            if best.is_none_or(|(b, _)| id > b) {
                best = Some((id, high));
            }
            after = at;
        }
        Ok(best.map(|(_, high)| high))
    }

    /// The highest reading of one of the account's windows (the same name, reset times within a
    /// minute) that `current_usage` counts, from readings other than the rotation profile's
    /// status line only (a usage check, another profile's `/usage` or status line): readings of
    /// the account wherever they come from, so never another account's numbers (section 8).
    /// It reads every such reading since the latest reading of the account itself, so it is for
    /// a swap, not for every tick.
    pub fn own_high(&self, account_id: i64, name: &str, resets_at: i64) -> Result<Option<f64>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "WITH {SETTLED_CTE}
             SELECT MAX(w.pct) FROM sample_windows w JOIN samples s ON s.id = w.sample_id
             WHERE w.account_id = ?1 AND w.name = ?2 AND w.resets_at BETWEEN ?3 - ?4 AND ?3 + ?4
               AND s.ts <= ?5 AND s.profile <> ?6
               AND (NOT EXISTS (SELECT 1 FROM settled)
                    OR (s.ts, s.id) >= (SELECT ts, id FROM settled))"
        ))?;
        Ok(stmt.query_row(
            params![
                account_id,
                name,
                resets_at,
                crate::swap::SAME_RESET_S,
                i64::MAX,
                ROTATION_PROFILE
            ],
            |r| r.get(0),
        )?)
    }

    pub fn samples_since(&self, since_ms: i64) -> Result<Vec<Sample>> {
        self.samples_matching(None, since_ms, i64::MAX, false)
    }

    /// Every account's readings taken at or after `since_ms`, oldest first, each window at the
    /// window's usage as of that reading (`current_usage`, without windows added from other
    /// readings).
    pub fn usage_since(&self, since_ms: i64) -> Result<Vec<Sample>> {
        self.samples_matching(None, since_ms, i64::MAX, true)
    }

    /// One account's samples taken at or after `since_ms`, oldest first.
    pub fn account_samples_since(&self, account_id: i64, since_ms: i64) -> Result<Vec<Sample>> {
        self.samples_matching(Some(account_id), since_ms, i64::MAX, false)
    }

    /// One account's samples taken from `from_ms` up to `to_ms`, both included, oldest first.
    pub fn account_samples_between(
        &self,
        account_id: i64,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<Sample>> {
        self.samples_matching(Some(account_id), from_ms, to_ms, false)
    }

    fn samples_matching(
        &self,
        account_id: Option<i64>,
        since_ms: i64,
        until_ms: i64,
        usage: bool,
    ) -> Result<Vec<Sample>> {
        // Named only when given, so that one account's readings come from `samples_account_ts`.
        let account = |column: &str| match account_id {
            Some(_) => format!("{column} = ?2"),
            None => "?2 IS NULL".to_string(),
        };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {SAMPLE_COLS} FROM samples
             WHERE ts >= ?1 AND ts <= ?3 AND {} ORDER BY ts, id",
            account("account_id")
        ))?;
        let mut samples: Vec<(i64, Sample)> = stmt
            .query_map(params![since_ms, account_id, until_ms], sample_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        let index: std::collections::HashMap<i64, usize> = samples
            .iter()
            .enumerate()
            .map(|(i, (id, _))| (*id, i))
            .collect();
        let pct = if usage {
            "COALESCE(w.high, w.pct)"
        } else {
            "w.pct"
        };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT w.sample_id, w.name, {pct}, w.resets_at FROM sample_windows w
             JOIN samples s ON s.id = w.sample_id
             WHERE s.ts >= ?1 AND s.ts <= ?3 AND {}
             ORDER BY w.name",
            account("s.account_id")
        ))?;
        let rows = stmt.query_map(params![since_ms, account_id, until_ms], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                SampleWindow {
                    name: r.get(1)?,
                    pct: r.get(2)?,
                    resets_at: r.get(3)?,
                },
            ))
        })?;
        for row in rows {
            let (id, window) = row?;
            if let Some(&i) = index.get(&id) {
                samples[i].1.windows.push(window);
            }
        }
        Ok(samples.into_iter().map(|(_, s)| s).collect())
    }

    /// Every window name recorded for an account within the retention period.
    pub fn window_names(&self, account_id: i64) -> Result<Vec<String>> {
        // One index seek per name: DISTINCT walks every row the account has, and this runs on
        // every status line tick.
        let mut next = self.conn.prepare_cached(
            "SELECT MIN(name) FROM sample_windows WHERE account_id = ?1 AND name > ?2",
        )?;
        let mut names: Vec<String> = Vec::new();
        while let Some(name) = next.query_row(
            params![account_id, names.last().map_or("", String::as_str)],
            |r| r.get::<_, Option<String>>(0),
        )? {
            names.push(name);
        }
        Ok(names)
    }

    /// The distinct reset times recorded for one of an account's windows that are at or after
    /// `since_s`, in ascending order.
    pub fn window_resets_since(
        &self,
        account_id: i64,
        name: &str,
        since_s: i64,
    ) -> Result<Vec<i64>> {
        // One index seek per reset time, as in `window_names`.
        let mut next = self.conn.prepare_cached(
            "SELECT MIN(resets_at) FROM sample_windows
             WHERE account_id = ?1 AND name = ?2 AND resets_at >= ?3",
        )?;
        let mut resets: Vec<i64> = Vec::new();
        let mut from = since_s;
        while let Some(at) = next.query_row(params![account_id, name, from], |r| {
            r.get::<_, Option<i64>>(0)
        })? {
            resets.push(at);
            from = at + 1;
        }
        Ok(resets)
    }

    /// The highest reading of each of an account's windows named `name` whose reset time is in
    /// `resets_from_s..=resets_to_s`, from samples taken at or after `since_ms`: one row per
    /// distinct reset time, in ascending order. Read-only.
    pub fn window_peaks(
        &self,
        account_id: i64,
        name: &str,
        resets_from_s: i64,
        resets_to_s: i64,
        since_ms: i64,
    ) -> Result<Vec<WindowPeak>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT w.resets_at, MAX(w.pct), COUNT(*), MIN(s.ts), MAX(s.ts)
             FROM sample_windows w JOIN samples s ON s.id = w.sample_id
             WHERE w.account_id = ?1 AND w.name = ?2 AND w.resets_at BETWEEN ?3 AND ?4
               AND s.ts >= ?5
             GROUP BY w.resets_at ORDER BY w.resets_at",
        )?;
        let rows = stmt.query_map(
            params![account_id, name, resets_from_s, resets_to_s, since_ms],
            |r| {
                Ok(WindowPeak {
                    resets_at: r.get(0)?,
                    peak_pct: r.get(1)?,
                    samples: r.get::<_, i64>(2)? as usize,
                    first_sample_at: r.get(3)?,
                    last_sample_at: r.get(4)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many readings of an account were taken in `from_ms..to_ms`. Read-only.
    pub fn sample_count(&self, account_id: i64, from_ms: i64, to_ms: i64) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM samples WHERE account_id = ?1 AND ts >= ?2 AND ts < ?3",
            params![account_id, from_ms, to_ms],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// Drop samples and events older than the retention window, at most once an hour.
    pub fn prune(&self, now_ms: i64) -> Result<()> {
        let last = self.meta_i64("last_prune_at")?.unwrap_or(0);
        if now_ms - last < 3_600_000 {
            return Ok(());
        }
        let days = self.settings()?.sample_retention_days.max(1);
        let cutoff = now_ms - days * 86_400_000;
        self.conn
            .execute("DELETE FROM samples WHERE ts < ?1", [cutoff])?;
        self.conn
            .execute("DELETE FROM events WHERE ts < ?1", [cutoff])?;
        self.conn.execute(
            "DELETE FROM waiting_sessions WHERE updated_at < ?1",
            [now_ms - WAITING_RETENTION_MS],
        )?;
        self.conn
            .execute("DELETE FROM session_costs WHERE updated_at < ?1", [cutoff])?;
        self.conn
            .execute("DELETE FROM session_readings WHERE seen_ms < ?1", [cutoff])?;
        self.conn
            .execute("DELETE FROM session_processes WHERE seen_ms < ?1", [cutoff])?;
        let hour_cutoff = cutoff.div_euclid(3_600_000);
        self.conn
            .execute("DELETE FROM account_costs WHERE hour < ?1", [hour_cutoff])?;
        self.conn
            .execute("DELETE FROM project_costs WHERE hour < ?1", [hour_cutoff])?;
        self.conn
            .execute("DELETE FROM project_sessions WHERE seen_ms < ?1", [cutoff])?;
        self.conn.execute(
            "DELETE FROM projects WHERE key NOT IN (SELECT project_key FROM project_costs)
                 AND key NOT IN (SELECT project_key FROM project_sessions)",
            [],
        )?;
        self.set_meta("last_prune_at", now_ms)
    }

    // ---- what each session reports ------------------------------------------------------------

    /// The key of the session's Claude Code process that started at about `started_ms` (from its
    /// status line: the time less how long the process has run), for `note_session_reading` and
    /// `note_session_cost`. Every tick of one process reckons its start plus however long the
    /// status line took to start, so the earliest reckoning is the nearest. A known process
    /// whose earliest reckoning is at most `PROCESS_START_LATER_MS` before this one or
    /// `PROCESS_START_EARLIER_MS` after it is that one (the nearest, if several), and an earlier
    /// reckoning becomes its earliest; anything else is a new process, keyed by its first
    /// reckoning for good.
    pub fn session_process(
        &self,
        session_id: &str,
        started_ms: i64,
        now_ms: i64,
    ) -> Result<String> {
        let find = |s: &Store| -> Result<Option<(String, i64, i64)>> {
            Ok(s.conn
                .query_row(
                    "SELECT key, started_ms, seen_ms FROM session_processes
                     WHERE session_id = ?1 AND started_ms BETWEEN ?2 - ?3 AND ?2 + ?4
                     ORDER BY abs(started_ms - ?2) LIMIT 1",
                    params![
                        session_id,
                        started_ms,
                        PROCESS_START_LATER_MS,
                        PROCESS_START_EARLIER_MS
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?)
        };
        if let Some((key, earliest, seen)) = find(self)?
            && earliest <= started_ms
            && now_ms - seen < SESSION_SEEN_REFRESH_MS
        {
            return Ok(key);
        }
        self.immediate(|s| match find(s)? {
            Some((key, earliest, _)) => {
                s.conn.execute(
                    "UPDATE session_processes SET started_ms = ?3, seen_ms = ?4
                     WHERE session_id = ?1 AND key = ?2",
                    params![session_id, key, earliest.min(started_ms), now_ms],
                )?;
                Ok(key)
            }
            None => {
                let key = started_ms.to_string();
                // A key is a first reckoning, so one already taken is the same process.
                s.conn.execute(
                    "INSERT INTO session_processes (session_id, key, started_ms, seen_ms)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (session_id, key) DO UPDATE SET
                        started_ms = min(started_ms, excluded.started_ms),
                        seen_ms = excluded.seen_ms",
                    params![session_id, key, started_ms, now_ms],
                )?;
                Ok(key)
            }
        })
    }

    /// Record the usage windows a session's Claude Code `process` reported on the status line,
    /// and return since when it has reported them unchanged (epoch ms).
    ///
    /// The numbers come from the process's own record of its last API responses, so they change
    /// only with a response (any response, a refusal at a usage limit too) and otherwise repeat,
    /// however long the session idles. A window also drops out once its reset time passes, so a
    /// reading whose every window is one the last reading had, exactly, is unchanged. Anything
    /// else (a new window, other numbers, a first reading) starts at `now_ms`.
    pub fn note_session_reading(
        &self,
        session_id: &str,
        process: &str,
        windows: &[SampleWindow],
        now_ms: i64,
    ) -> Result<i64> {
        let text = serde_json::to_string(windows)?;
        let last = |s: &Store| -> Result<Option<(String, i64, i64)>> {
            Ok(s.conn
                .query_row(
                    "SELECT windows, since_ms, seen_ms FROM session_readings
                     WHERE session_id = ?1 AND process = ?2",
                    params![session_id, process],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?)
        };
        // The same numbers again, recently: nothing to write.
        if let Some((last_text, since, seen)) = last(self)?
            && last_text == text
            && now_ms - seen < SESSION_SEEN_REFRESH_MS
        {
            return Ok(since);
        }
        self.immediate(|s| {
            let unchanged_since = last(s)?.and_then(|(last_text, since, _)| {
                let last: Vec<SampleWindow> = serde_json::from_str(&last_text).ok()?;
                let unchanged = !windows.is_empty() && windows.iter().all(|w| last.contains(w));
                unchanged.then_some(since)
            });
            let since = unchanged_since.unwrap_or(now_ms);
            s.conn.execute(
                "INSERT INTO session_readings (session_id, process, windows, since_ms, seen_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (session_id, process) DO UPDATE SET
                    windows = excluded.windows, since_ms = excluded.since_ms,
                    seen_ms = excluded.seen_ms",
                params![session_id, process, text, since, now_ms],
            )?;
            Ok(since)
        })
    }

    /// Whether the session's status line reported usage at or after `since_ms`.
    pub fn session_reported_since(&self, session_id: &str, since_ms: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM session_readings WHERE session_id = ?1 AND seen_ms >= ?2)",
            params![session_id, since_ms],
            |r| r.get(0),
        )?)
    }

    // ---- what use would cost at API prices ---------------------------------------------------

    /// A session's `cost.total_cost_usd` from the status line of its Claude Code `process`
    /// (`statusline::process_key`; two processes can run one session, resumed twice, each
    /// restoring the same total). What it added since that process's last total counts for
    /// `account_id`, in the hour of `now_ms`; returns that. `ran_ms` is how long the process has
    /// run (`cost.total_duration_ms`), when the status line says.
    ///
    /// `note_session_cost_for_project` files that same increase under `project`, the folder
    /// Claude Code was launched in. A tick that adds nothing still records the session there.
    #[allow(clippy::too_many_arguments)]
    pub fn note_session_cost_for_project(
        &self,
        session_id: &str,
        process: &str,
        total_usd: f64,
        ran_ms: Option<i64>,
        account_id: i64,
        now_ms: i64,
        project: &str,
    ) -> Result<f64> {
        self.record_session_cost(
            session_id,
            process,
            total_usd,
            ran_ms,
            account_id,
            now_ms,
            Some(project),
        )
    }

    /// A session's cost when the status line named no launch folder. The counting rules below are
    /// the same ones `note_session_cost_for_project` uses.
    ///
    /// A process's first total counts whole only when it is a new session's (it ran under a
    /// minute) that was never seen before; otherwise it carries what the session spent before (a
    /// resumed or forked one, given the total and run time it had, or one running before cc-rotate
    /// counted), and counts only what it adds to what the session's other processes reported, as
    /// below. A total below the last one (a `/login` resets it) is only where counting goes on
    /// from.
    ///
    /// What the session's other processes reported up to this total was counted then: a
    /// process's first total counts from the highest of theirs not above it (a resumed process
    /// counts what it adds), and a process told only by when it started
    /// (`Store::session_process`) also counts each later tick from the highest they reported
    /// since its own last, since its ticks may have been taken for two processes'. A process
    /// Claude Code names (`pid:` keys, `statusline::process_key`) is exactly one, so only what
    /// keys of the other kind reported counts against it (a build that keyed it by when it
    /// started ran in between).
    ///
    /// A tick that reports less run time than its process's last, from about the same start
    /// (`now - ran_ms`, within `LATE_RUN_MS`), was read before that one and finished after it
    /// (two status line runs at once), and changes nothing. `/login` also restarts the run time,
    /// from its own moment, so the next tick is taken for a drop to the new total.
    pub fn note_session_cost(
        &self,
        session_id: &str,
        process: &str,
        total_usd: f64,
        ran_ms: Option<i64>,
        account_id: i64,
        now_ms: i64,
    ) -> Result<f64> {
        self.record_session_cost(
            session_id, process, total_usd, ran_ms, account_id, now_ms, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_session_cost(
        &self,
        session_id: &str,
        process: &str,
        total_usd: f64,
        ran_ms: Option<i64>,
        account_id: i64,
        now_ms: i64,
        project: Option<&str>,
    ) -> Result<f64> {
        if !total_usd.is_finite() || total_usd < 0.0 {
            return Ok(0.0);
        }
        let named = process.starts_with(NAMED_PROCESS_PREFIX);
        let new_session = ran_ms.is_some_and(|r| (0..NEW_SESSION_MS).contains(&r));
        self.immediate(|s| {
            let last: Option<(f64, i64, Option<i64>)> = s
                .conn
                .query_row(
                    "SELECT total_usd, updated_at, ran_ms FROM session_costs
                     WHERE session_id = ?1 AND process = ?2",
                    params![session_id, process],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if let (Some((_, last_at, Some(last_ran))), Some(ran)) = (last, ran_ms)
                && ran < last_ran
                && (now_ms - ran) - (last_at - last_ran) < LATE_RUN_MS
            {
                return Ok(0.0);
            }
            let seen: bool = s.conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM session_costs WHERE session_id = ?1)",
                [session_id],
                |r| r.get(0),
            )?;
            // The highest total another process of the session reported (since this one's last),
            // that is not above this total; for a named process's later ticks, only from keys
            // that are not named.
            let others: Option<f64> = s.conn.query_row(
                "SELECT max(total_usd) FROM session_costs
                 WHERE session_id = ?1 AND process <> ?2 AND total_usd <= ?3 AND updated_at >= ?4
                   AND (?5 = 0 OR substr(process, 1, length(?6)) <> ?6)",
                params![
                    session_id,
                    process,
                    total_usd,
                    last.map_or(i64::MIN, |(_, at, _)| at),
                    named && last.is_some(),
                    NAMED_PROCESS_PREFIX
                ],
                |r| r.get(0),
            )?;
            let added = match (last, others) {
                (Some((last, _, _)), _) if total_usd < last => 0.0,
                (Some((last, _, _)), others) => total_usd - others.map_or(last, |o| o.max(last)),
                (None, Some(others)) => total_usd - others,
                (None, None) if new_session && !seen => total_usd,
                (None, None) => 0.0,
            };
            s.conn.execute(
                "INSERT INTO session_costs (session_id, process, total_usd, updated_at, ran_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (session_id, process) DO UPDATE SET
                    total_usd = excluded.total_usd, updated_at = excluded.updated_at,
                    ran_ms = excluded.ran_ms",
                params![session_id, process, total_usd, now_ms, ran_ms],
            )?;
            if added > 0.0 {
                s.conn.execute(
                    "INSERT INTO account_costs (account_id, hour, usd) VALUES (?1, ?2, ?3)
                     ON CONFLICT (account_id, hour) DO UPDATE SET usd = usd + excluded.usd",
                    params![account_id, now_ms.div_euclid(3_600_000), added],
                )?;
            }
            if let Some(path) = project {
                write_project(&s.conn, session_id, path, account_id, added, now_ms)?;
            }
            Ok(added)
        })
    }

    /// What each launch folder's use would have cost at API prices, hour by hour, from the hour
    /// holding `since_ms` on: by path, then hour, then account. Hours with nothing counted are
    /// left out.
    pub fn project_spend_since(&self, since_ms: i64) -> Result<Vec<ProjectSpend>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT p.path, c.account_id, c.hour, c.usd
             FROM project_costs c JOIN projects p ON p.key = c.project_key
             WHERE c.hour >= ?1
             ORDER BY p.path, c.hour, c.account_id",
        )?;
        let rows = stmt.query_map([since_ms.div_euclid(3_600_000)], |r| {
            Ok(ProjectSpend {
                path: r.get(0)?,
                account_id: r.get(1)?,
                ts: r.get::<_, i64>(2)? * 3_600_000,
                usd: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Sessions that reported a launch folder at or after `since_ms`, oldest first.
    pub fn project_touches_since(&self, since_ms: i64) -> Result<Vec<ProjectTouch>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT p.path, s.seen_ms
             FROM project_sessions s JOIN projects p ON p.key = s.project_key
             WHERE s.seen_ms >= ?1
             ORDER BY s.seen_ms, p.path",
        )?;
        let rows = stmt.query_map([since_ms], |r| {
            Ok(ProjectTouch {
                path: r.get(0)?,
                seen_ms: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What an account's use from `from_s` to `to_s` (epoch seconds, by whole hours) would have
    /// cost at API prices, or `None` when nothing was counted then.
    pub fn account_cost_between(
        &self,
        account_id: i64,
        from_s: i64,
        to_s: i64,
    ) -> Result<Option<f64>> {
        Ok(self.conn.query_row(
            "SELECT SUM(usd) FROM account_costs WHERE account_id = ?1 AND hour >= ?2 AND hour < ?3",
            params![account_id, from_s.div_euclid(3600), to_s.div_euclid(3600)],
            |r| r.get(0),
        )?)
    }

    /// What each account's use would have cost at API prices, hour by hour, from the hour
    /// holding `since_ms` on: oldest first, then by account. Hours with nothing counted are left
    /// out.
    pub fn hourly_costs_since(&self, since_ms: i64) -> Result<Vec<HourlyCost>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT account_id, hour, usd FROM account_costs WHERE hour >= ?1
             ORDER BY hour, account_id",
        )?;
        let rows = stmt.query_map([since_ms.div_euclid(3_600_000)], |r| {
            Ok(HourlyCost {
                account_id: r.get(0)?,
                ts: r.get::<_, i64>(1)? * 3_600_000,
                usd: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- extra usage ---------------------------------------------------------------------------

    /// Record an account's extra usage as a report read at `read_at` (epoch ms) gave it, unless a
    /// newer one is already recorded.
    pub fn set_extra_usage(&self, account_id: i64, extra: &ExtraUsage, read_at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO extra_usage (account_id, enabled, monthly_limit, used, utilization,
                                      currency, disabled_reason, read_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (account_id) DO UPDATE SET
                enabled = excluded.enabled, monthly_limit = excluded.monthly_limit,
                used = excluded.used, utilization = excluded.utilization,
                currency = excluded.currency, disabled_reason = excluded.disabled_reason,
                read_at = excluded.read_at
             WHERE excluded.read_at >= extra_usage.read_at",
            params![
                account_id,
                extra.enabled,
                extra.monthly_limit,
                extra.used,
                extra.utilization,
                extra.currency,
                extra.disabled_reason,
                read_at
            ],
        )?;
        Ok(())
    }

    /// An account's latest extra usage, with when it was read (epoch ms).
    pub fn extra_usage(&self, account_id: i64) -> Result<Option<(ExtraUsage, i64)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT enabled, monthly_limit, used, utilization, currency, disabled_reason, read_at
                 FROM extra_usage WHERE account_id = ?1",
                [account_id],
                |r| {
                    Ok((
                        ExtraUsage {
                            enabled: r.get(0)?,
                            monthly_limit: r.get(1)?,
                            used: r.get(2)?,
                            utilization: r.get(3)?,
                            currency: r.get(4)?,
                            disabled_reason: r.get(5)?,
                        },
                        r.get(6)?,
                    ))
                },
            )
            .optional()?)
    }

    // ---- sessions stopped at a usage limit ------------------------------------------------

    /// Record that `session_id` stopped at a usage limit at `since_ms`, replacing an earlier
    /// stop of the same session. Its wakes are kept when the last was recent (`WAKE_MEMORY_MS`)
    /// and the session was not seen working since. The expressions read the row as it was.
    pub fn start_waiting(
        &self,
        session_id: &str,
        since_ms: i64,
        account_id: Option<i64>,
        hook: Option<(u32, Option<String>)>,
    ) -> Result<WaitingSession> {
        let (pid, started) = hook.unzip();
        self.conn.execute(
            "INSERT INTO waiting_sessions (session_id, since_ms, account_id, hook_pid, hook_started,
                                           state, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'waiting', ?2)
             ON CONFLICT (session_id) DO UPDATE SET
                since_ms = excluded.since_ms,
                account_id = excluded.account_id,
                hook_pid = excluded.hook_pid,
                hook_started = excluded.hook_started,
                state = 'waiting',
                woken_at = CASE WHEN woken_at >= ?6 AND state <> 'resumed' THEN woken_at END,
                woken_account_id = CASE WHEN woken_at >= ?6 AND state <> 'resumed'
                                        THEN woken_account_id END,
                woken_accounts = CASE WHEN woken_at >= ?6 AND state <> 'resumed'
                                      THEN woken_accounts ELSE '[]' END,
                updated_at = excluded.updated_at",
            params![
                session_id,
                since_ms,
                account_id,
                pid,
                started.flatten(),
                since_ms - WAKE_MEMORY_MS
            ],
        )?;
        self.waiting_session(session_id)?
            .context("the waiting session was not recorded")
    }

    pub fn waiting_session(&self, session_id: &str) -> Result<Option<WaitingSession>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {WAITING_COLS} FROM waiting_sessions WHERE session_id = ?1"),
                [session_id],
                waiting_from_row,
            )
            .optional()?)
    }

    /// Sessions still waiting to be woken, or woken and not seen working since, oldest first.
    pub fn open_waiting_sessions(&self) -> Result<Vec<WaitingSession>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {WAITING_COLS} FROM waiting_sessions
             WHERE state IN ('waiting', 'woken') ORDER BY since_ms"
        ))?;
        let rows = stmt.query_map([], waiting_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Move the stop recorded at `since_ms` from one of the `from` states to `state` (and record
    /// a wake), unless a later stop replaced it or another process moved it first. Returns
    /// whether it did.
    pub fn set_waiting_state(
        &self,
        session_id: &str,
        since_ms: i64,
        from: &[WaitingState],
        state: WaitingState,
        woken: Option<(i64, i64)>,
        now_ms: i64,
    ) -> Result<bool> {
        let (woken_at, woken_account) = woken.unzip();
        let from: Vec<String> = from.iter().map(|s| format!("'{}'", s.as_str())).collect();
        let n = self.conn.execute(
            &format!(
                "UPDATE waiting_sessions SET state = ?3,
                woken_at = COALESCE(?4, woken_at),
                woken_account_id = COALESCE(?5, woken_account_id),
                woken_accounts = CASE WHEN ?5 IS NULL THEN woken_accounts
                                      ELSE json_insert(woken_accounts, '$[#]', ?5) END,
                updated_at = ?6
             WHERE session_id = ?1 AND since_ms = ?2 AND state IN ({})",
                from.join(", ")
            ),
            params![
                session_id,
                since_ms,
                state.as_str(),
                woken_at,
                woken_account,
                now_ms
            ],
        )?;
        Ok(n > 0)
    }

    // ---- events ------------------------------------------------------------------------

    pub fn log_event(
        &self,
        kind: &str,
        from: Option<i64>,
        to: Option<i64>,
        reason: Option<&str>,
        detail: Option<Value>,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO events (ts, kind, account_from, account_to, reason, detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                time::now_ms(),
                kind,
                from,
                to,
                reason,
                detail.map(|d| d.to_string())
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn events(&self, limit: usize) -> Result<Vec<Event>> {
        self.events_query(
            "SELECT id, ts, kind, account_from, account_to, reason, detail FROM events
                           ORDER BY id DESC LIMIT ?1",
            params![limit as i64],
        )
    }

    pub fn events_after(&self, after_id: i64) -> Result<Vec<Event>> {
        self.events_query(
            "SELECT id, ts, kind, account_from, account_to, reason, detail FROM events
                           WHERE id > ?1 ORDER BY id",
            params![after_id],
        )
    }

    /// Events of one kind at or after `since_ms`, oldest first.
    pub fn events_of_kind_since(&self, kind: &str, since_ms: i64) -> Result<Vec<Event>> {
        self.events_query(
            "SELECT id, ts, kind, account_from, account_to, reason, detail FROM events
                           WHERE kind = ?1 AND ts >= ?2 ORDER BY ts, id",
            params![kind, since_ms],
        )
    }

    pub fn last_event_of(&self, kind: &str) -> Result<Option<Event>> {
        Ok(self
            .events_query(
                "SELECT id, ts, kind, account_from, account_to, reason, detail FROM events
                           WHERE kind = ?1 ORDER BY id DESC LIMIT 1",
                params![kind],
            )?
            .pop())
    }

    fn events_query(&self, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Event>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(p, |r| {
            let detail: Option<String> = r.get(6)?;
            Ok(Event {
                id: r.get(0)?,
                ts: r.get(1)?,
                kind: r.get(2)?,
                account_from: r.get(3)?,
                account_to: r.get(4)?,
                reason: r.get(5)?,
                detail: detail.and_then(|d| serde_json::from_str(&d).ok()),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// Open a login sealed by cc-rotate before schema 2.
#[cfg(windows)]
fn legacy_unseal(blob: &[u8]) -> Result<Vec<u8>> {
    secret::dpapi::unprotect(blob)
}

#[cfg(not(windows))]
fn legacy_unseal(_blob: &[u8]) -> Result<Vec<u8>> {
    bail!("it was sealed with Windows DPAPI, which only Windows can open")
}

fn window_from_row(r: &Row) -> rusqlite::Result<SampleWindow> {
    Ok(SampleWindow {
        name: r.get(0)?,
        pct: r.get(1)?,
        resets_at: r.get(2)?,
    })
}

/// Release a savepoint after `result`, first rolling its changes back if it failed.
fn finish_savepoint(conn: &Connection, name: &str, result: Result<()>) -> Result<()> {
    match result {
        Ok(()) => {
            conn.execute_batch(&format!("RELEASE {name}"))?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch(&format!("ROLLBACK TO {name}; RELEASE {name}"));
            Err(e)
        }
    }
}

pub fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// The shortest `usage_check_interval_s`.
pub const MIN_CHECK_INTERVAL_S: i64 = 300;

/// Check a setting's value. Returns the value to store instead, when it is spelled differently.
fn validate_setting(key: &str, value: &str) -> Result<Option<String>> {
    match key {
        "swap_threshold_5h" | "swap_threshold_7d" => {
            let v: f64 = value
                .parse()
                .map_err(|_| anyhow!("Use a number from 1 to 100."))?;
            if !(1.0..=100.0).contains(&v) {
                bail!("Use a number from 1 to 100.");
            }
        }
        // Bounded above too, so time arithmetic on them cannot overflow.
        "swap_cooldown_s" => whole_in(value, 0, DAY_S)?,
        "lock_timeout_ms" => whole_in(value, 0, 10 * 60_000)?,
        "sample_retention_days" => whole_in(value, 0, 3650)?,
        "usage_check_interval_s" => {
            let v: i64 = value.parse().map_err(|_| anyhow!("Use a whole number."))?;
            if v < MIN_CHECK_INTERVAL_S {
                bail!(
                    "Use {MIN_CHECK_INTERVAL_S} or more. Anthropic refuses more frequent usage checks."
                );
            }
            whole_in(value, MIN_CHECK_INTERVAL_S, 7 * DAY_S)?;
        }
        "usage_check_max_age_s" => whole_in(value, 0, 7 * DAY_S)?,
        // A relative path would be looked up from wherever cc-rotate runs, such as a project.
        "claude_path" | "profile_dir" => {
            if !std::path::Path::new(value).is_absolute() {
                bail!("Use a full path, starting from the root of the drive.");
            }
        }
        "login_warning_days" => {
            let v: i64 = value
                .parse()
                .map_err(|_| anyhow!("Use a whole number of days from 0 to 30."))?;
            if !(0..=30).contains(&v) {
                bail!("Use a whole number of days from 0 to 30.");
            }
        }
        "prefer_no_weekly_limit"
        | "usage_checks"
        | "use_expiring_weekly"
        | "strict_order"
        | "avoid_extra_usage" => {
            let v = parse_bool(value).context("expected true or false")?;
            return Ok(Some(v.to_string()));
        }
        _ => {}
    }
    Ok(None)
}

const DAY_S: i64 = 86_400;

/// A whole number from `min` to `max`.
fn whole_in(value: &str, min: i64, max: i64) -> Result<()> {
    let v: i64 = value
        .parse()
        .map_err(|_| anyhow!("Use a whole number from {min} to {max}."))?;
    if !(min..=max).contains(&v) {
        bail!("Use a whole number from {min} to {max}.");
    }
    Ok(())
}

pub fn validate_label(label: &str) -> Result<()> {
    if label.is_empty() || label.len() > 40 {
        bail!("Labels can be 1 to 40 characters.");
    }
    if !label
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("Labels can only use letters, digits, - _ and .");
    }
    if label.parse::<i64>().is_ok() {
        bail!("A label can't be just a number.");
    }
    Ok(())
}

pub fn sanitize_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    let mut label: String = trimmed.chars().take(40).collect();
    if label.is_empty() || label.parse::<i64>().is_ok() {
        label = format!("account-{label}").trim_end_matches('-').to_string();
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_bounded_and_paths_are_full() {
        let store = Store::open_in_memory().unwrap();
        for (key, value) in [
            ("lock_timeout_ms", "9999999999"),
            ("swap_cooldown_s", "-1"),
            ("swap_cooldown_s", "100000000"),
            ("usage_check_interval_s", "100000000"),
            ("claude_path", "claude"),
            ("claude_path", "node_modules/.bin/claude"),
            ("profile_dir", "rotate"),
        ] {
            assert!(
                store.set_setting(key, Some(value)).is_err(),
                "{key} = {value}"
            );
        }
        let full = if cfg!(windows) {
            r"C:\Tools\claude.exe"
        } else {
            "/usr/local/bin/claude"
        };
        store.set_setting("claude_path", Some(full)).unwrap();
        store.set_setting("lock_timeout_ms", Some("60000")).unwrap();
    }

    #[test]
    fn a_session_process_is_told_by_when_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        let first = store.session_process("s", 10_000, 20_000).unwrap();
        assert_eq!(first, "10000");
        // Later ticks of the same process reckon its start later, by however long their status
        // line took to start; an earlier reckoning becomes the one later ones are held to.
        assert_eq!(store.session_process("s", 10_400, 50_000).unwrap(), first);
        assert_eq!(store.session_process("s", 26_000, 60_000).unwrap(), first);
        assert_eq!(store.session_process("s", 9_100, 80_000).unwrap(), first);
        assert_eq!(store.session_process("s", 28_000, 90_000).unwrap(), first);
        // Started 30 s later: another process (resumed, restoring the run time it had).
        assert_eq!(store.session_process("s", 40_000, 95_000).unwrap(), "40000");
        // A first reckoning that came late, then the true one: the same process.
        let slow = store.session_process("u", 106_000, 110_000).unwrap();
        assert_eq!(store.session_process("u", 100_000, 140_000).unwrap(), slow);
        // Another process of the session, resumed later, and another session.
        assert_eq!(
            store.session_process("s", 400_000, 410_000).unwrap(),
            "400000"
        );
        assert_eq!(store.session_process("s", 10_100, 420_000).unwrap(), first);
        assert_eq!(
            store.session_process("t", 10_000, 430_000).unwrap(),
            "10000"
        );
    }

    #[test]
    fn a_session_reading_is_unchanged_until_its_numbers_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        let w = |name: &str, pct: f64, resets_at: i64| SampleWindow {
            name: name.into(),
            pct,
            resets_at: Some(resets_at),
        };
        let both = [w("five_hour", 40.0, 1000), w("seven_day", 10.0, 9000)];
        let note = |windows: &[SampleWindow], at: i64| {
            store.note_session_reading("s", "p", windows, at).unwrap()
        };
        assert_eq!(note(&both, 100), 100, "a first reading");
        assert_eq!(note(&both, 200), 100, "the same numbers again");
        assert_eq!(
            note(&both[1..], 300),
            100,
            "a window whose reset passed dropped out"
        );
        // Another process of the session keeps its own.
        assert_eq!(
            store.note_session_reading("s", "q", &both, 350).unwrap(),
            350
        );
        assert_eq!(note(&[w("seven_day", 11.0, 9000)], 400), 400, "a response");
        assert_eq!(
            note(
                &[w("seven_day", 11.0, 9000), w("five_hour", 1.0, 2000)],
                500
            ),
            500
        );
        assert_eq!(note(&[], 600), 600, "nothing to compare");
    }

    #[test]
    fn a_copy_is_migrated_and_the_store_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = Store::open(&path).unwrap();
        let id = store
            .insert_account("a", &ident("ua"), AccountState::Active)
            .unwrap();
        store
            .save_credential(
                id,
                &json!({"refreshToken": "r", "accessToken": "t"}),
                "login",
            )
            .unwrap();
        drop(store);
        // As the store an older build left (schema 8).
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP TABLE session_readings; DROP TABLE session_processes;
             ALTER TABLE sample_windows DROP COLUMN high;
             ALTER TABLE session_costs DROP COLUMN ran_ms;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 8).unwrap();
        drop(conn);

        let copy_dir = tempfile::tempdir().unwrap();
        let copy = copy_dir.path().join("copy.db");
        let copied = Store::open_copy(&path, &copy).unwrap();
        assert_eq!(copied.accounts().unwrap().len(), 1);
        assert_eq!(
            copied.credential(id).unwrap().unwrap().oauth["accessToken"],
            "t",
            "opened with the original's key"
        );
        let version = |p: &Path| -> i64 {
            Connection::open(p)
                .unwrap()
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap()
        };
        assert_eq!(version(&copy), SCHEMA_VERSION);
        assert_eq!(version(&path), 8, "the original is not migrated");
        drop(copied);
        assert!(
            Store::open_copy(&path, &copy).is_err(),
            "never overwrites a file"
        );
    }

    /// Schema 10 works out the usage of every window recorded before it as recording does.
    #[test]
    fn upgrading_works_out_each_recorded_windows_usage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = Store::open(&path).unwrap();
        let a = store
            .insert_account("a", &ident("ua"), AccountState::Active)
            .unwrap();
        let b = store
            .insert_account("b", &ident("ub"), AccountState::Parked)
            .unwrap();
        let mk = |account_id, ts, profile: &str, session: Option<&str>, pct, resets_at| Sample {
            ts,
            account_id,
            profile: profile.into(),
            session_id: session.map(Into::into),
            model: None,
            windows: vec![SampleWindow {
                name: "five_hour".into(),
                pct,
                resets_at,
            }],
        };
        for r in [
            mk(a, 1_000, ROTATION_PROFILE, Some("s1"), 60.0, Some(50_000)),
            mk(a, 2_000, ROTATION_PROFILE, Some("s2"), 20.0, Some(50_030)),
            mk(b, 2_500, ROTATION_PROFILE, Some("s3"), 90.0, Some(50_000)),
            mk(
                a,
                3_000,
                crate::usage_check::SOURCE,
                None,
                40.0,
                Some(50_000),
            ),
            mk(a, 4_000, ROTATION_PROFILE, Some("s2"), 30.0, Some(50_000)),
            mk(a, 5_000, ROTATION_PROFILE, Some("s1"), 70.0, None),
            mk(a, 6_000, ROTATION_PROFILE, Some("s1"), 5.0, Some(70_000)),
            // Reset times drifting further than a minute in all.
            mk(a, 7_000, ROTATION_PROFILE, Some("s1"), 8.0, Some(70_050)),
            mk(a, 8_000, ROTATION_PROFILE, Some("s1"), 12.0, Some(70_100)),
            mk(a, 9_000, ROTATION_PROFILE, Some("s2"), 6.0, Some(70_000)),
        ] {
            store.record_sample(&r).unwrap();
        }
        let highs = |conn: &Connection| -> Vec<(i64, f64)> {
            conn.prepare("SELECT sample_id, high FROM sample_windows ORDER BY sample_id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let recorded = highs(&store.conn);
        let pcts: Vec<f64> = recorded.iter().map(|(_, h)| *h).collect();
        assert_eq!(
            pcts,
            vec![60.0, 60.0, 90.0, 40.0, 40.0, 70.0, 5.0, 8.0, 12.0, 8.0]
        );
        drop(store);
        // As the store schema 9 left.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "ALTER TABLE sample_windows DROP COLUMN high;
             ALTER TABLE session_costs DROP COLUMN ran_ms;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 9).unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();
        assert_eq!(highs(&store.conn), recorded);
    }

    /// Schema 11 keeps the costs counted before it; a process's run time is known from its next
    /// tick on.
    #[test]
    fn upgrading_keeps_each_sessions_last_total() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = Store::open(&path).unwrap();
        let a = store
            .insert_account("a", &AccountIdentity::default(), AccountState::Active)
            .unwrap();
        store
            .note_session_cost("s1", "100", 3.0, None, a, 1_000)
            .unwrap();
        drop(store);
        // As the store schema 10 left.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("ALTER TABLE session_costs DROP COLUMN ran_ms;")
            .unwrap();
        conn.pragma_update(None, "user_version", 10).unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();
        // The same process, now named: it counts from the total it last reported.
        let added = store
            .note_session_cost("s1", "pid:7", 3.5, Some(900_000), a, 2_000)
            .unwrap();
        assert!((added - 0.5).abs() < 1e-9, "{added}");
        let added = store
            .note_session_cost("s1", "pid:7", 3.75, Some(930_000), a, 3_000)
            .unwrap();
        assert!((added - 0.25).abs() < 1e-9, "{added}");
    }

    /// The desktop launcher reads where the profile is from a store of any schema: after an
    /// upgrade, nothing may have migrated it yet (spec section 24.1).
    #[test]
    fn a_setting_is_read_from_a_store_of_another_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        // `profile_dir` must be absolute on this platform, so not `/somewhere` on Windows.
        let profile = dir.path().join("profile").display().to_string();
        let store = Store::open(&path).unwrap();
        store.set_setting("profile_dir", Some(&profile)).unwrap();
        drop(store);
        for version in [SCHEMA_VERSION - 1, SCHEMA_VERSION + 1] {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
            drop(conn);
            assert_eq!(
                Store::read_setting_any_schema(&path, "profile_dir")
                    .unwrap()
                    .as_deref(),
                Some(profile.as_str())
            );
            assert_eq!(
                Store::read_setting_any_schema(&path, "claude_path").unwrap(),
                None
            );
        }
        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION + 1, "never migrated");
    }

    #[test]
    fn upgrading_adds_the_index_of_own_readings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = Store::open(&path).unwrap();
        let a = store
            .insert_account("a", &AccountIdentity::default(), AccountState::Active)
            .unwrap();
        let window = |name: &str| SampleWindow {
            name: name.into(),
            pct: 70.0,
            resets_at: Some(1_000_000),
        };
        let reading = |ts, profile: &str, session: Option<&str>, windows| Sample {
            ts,
            account_id: a,
            profile: profile.into(),
            session_id: session.map(str::to_string),
            model: None,
            windows,
        };
        store
            .record_sample(&reading(
                1_000,
                "check",
                None,
                vec![window("seven_day"), window("seven_day_fable")],
            ))
            .unwrap();
        store
            .record_sample(&reading(
                900_000,
                "rotate",
                Some("s"),
                vec![window("seven_day")],
            ))
            .unwrap();
        drop(store);
        // As the store schema 12 left.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP INDEX samples_own; DROP TABLE held_resets;
             ALTER TABLE accounts DROP COLUMN burn_first_until;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 12).unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();
        assert_eq!(store.own_reading(a).unwrap().unwrap().ts, 1_000);
        let usage = store.current_usage(a).unwrap().unwrap();
        assert!(usage.window("seven_day_fable").is_some(), "{usage:?}");
    }

    #[test]
    fn a_read_only_open_never_changes_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        Store::open(&path).unwrap();

        let store = Store::open_read_only(&path).unwrap();
        assert!(store.accounts().unwrap().is_empty());
        assert!(store.set_setting("usage_checks", Some("false")).is_err());
        drop(store);

        // An older store is refused, not migrated.
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION - 1)
            .unwrap();
        drop(conn);
        let err = Store::open_read_only(&path).err().unwrap().to_string();
        assert!(err.contains("this build uses schema"), "{err}");
        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION - 1);
    }
    use serde_json::json;

    fn ident(uuid: &str) -> AccountIdentity {
        AccountIdentity {
            account_uuid: Some(uuid.into()),
            email: Some(format!("{uuid}@example.com")),
            ..Default::default()
        }
    }

    #[test]
    fn held_resets_are_recorded_used_soonest_first_and_expire() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("main", &ident("u1"), AccountState::Active)
            .unwrap();
        let b = s
            .insert_account("alt", &ident("u2"), AccountState::Parked)
            .unwrap();
        assert!(s.add_held_resets(a, ResetKind::Full, 2_000, 0).is_err());
        assert!(s.add_held_resets(99, ResetKind::Full, 2_000, 1).is_err());
        s.add_held_resets(a, ResetKind::Full, 3_000, 2).unwrap();
        s.add_held_resets(a, ResetKind::Fable, 2_000, 1).unwrap();
        s.add_held_resets(b, ResetKind::Weekly, 1_500, 1).unwrap();
        let kinds = |now| {
            s.held_resets(now)
                .unwrap()
                .iter()
                .map(|r| (r.account_id, r.kind, r.valid_until))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            kinds(1_000),
            vec![
                (b, ResetKind::Weekly, 1_500),
                (a, ResetKind::Fable, 2_000),
                (a, ResetKind::Full, 3_000),
                (a, ResetKind::Full, 3_000),
            ]
        );
        // Expired ones are no longer listed.
        assert_eq!(kinds(1_500).len(), 3);

        // Using one forgets the one that expires first, of the kind given.
        let used = s
            .remove_held_reset(a, Some(ResetKind::Full), 1_000)
            .unwrap();
        assert_eq!(used.map(|r| r.kind), Some(ResetKind::Full));
        let used = s.remove_held_reset(a, None, 1_000).unwrap().unwrap();
        assert_eq!(used.kind, ResetKind::Fable);
        assert_eq!(
            s.remove_held_reset(a, Some(ResetKind::FiveHour), 1_000)
                .unwrap(),
            None
        );
        assert_eq!(kinds(1_000).len(), 2);
        assert_eq!(s.clear_held_resets(a).unwrap(), 1);
        // Removing deleted b's expired one too.
        assert_eq!(s.remove_held_reset(b, None, 1_600).unwrap(), None);
        assert!(kinds(0).is_empty());

        // An account's resets go with it.
        s.add_held_resets(b, ResetKind::Full, 3_000, 1).unwrap();
        s.set_burn_first_until(b, Some(5_000)).unwrap();
        assert_eq!(s.account(b).unwrap().unwrap().burn_first_until, Some(5_000));
        s.set_burn_first_until(b, None).unwrap();
        assert_eq!(s.account(b).unwrap().unwrap().burn_first_until, None);
        assert!(s.set_burn_first_until(99, None).is_err());
        s.remove_account(b).unwrap();
        assert!(kinds(0).is_empty());
        assert_eq!("5-hour".parse::<ResetKind>().unwrap(), ResetKind::FiveHour);
        assert!("monthly".parse::<ResetKind>().is_err());
    }

    #[test]
    fn only_one_active() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Active)
            .unwrap();
        let b = s
            .insert_account("b", &ident("ub"), AccountState::Parked)
            .unwrap();
        assert!(s.set_state(b, AccountState::Active).is_err());
        s.immediate(|s| {
            s.set_state(a, AccountState::Parked)?;
            s.set_state(b, AccountState::Active)
        })
        .unwrap();
        assert_eq!(s.active_account().unwrap().unwrap().id, b);
    }

    #[test]
    fn failed_transaction_rolls_back() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Active)
            .unwrap();
        let result: Result<()> = s.immediate(|s| {
            s.set_state(a, AccountState::Parked)?;
            bail!("boom")
        });
        assert!(result.is_err());
        assert_eq!(s.account(a).unwrap().unwrap().state, AccountState::Active);
    }

    #[test]
    fn credential_round_trip_is_encrypted() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Parked)
            .unwrap();
        let oauth = json!({"accessToken": "acc-123", "refreshToken": "ref-456", "expiresAt": 10});
        s.save_credential(a, &oauth, "login").unwrap();
        let blob: Vec<u8> = s
            .conn()
            .query_row(
                "SELECT oauth_blob FROM credentials WHERE account_id = ?1",
                [a],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!String::from_utf8_lossy(&blob).contains("ref-456"));
        let back = s.credential(a).unwrap().unwrap();
        assert_eq!(back.oauth, oauth);
        assert_eq!(back.refresh_fp, credfile::fingerprint("ref-456"));
        assert_eq!(back.expires_at, Some(10));
        assert!(blob.starts_with(secret::MAGIC));
    }

    fn blob_of(s: &Store, account_id: i64) -> Vec<u8> {
        s.conn()
            .query_row(
                "SELECT oauth_blob FROM credentials WHERE account_id = ?1",
                [account_id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn a_login_moved_to_another_account_does_not_open() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Parked)
            .unwrap();
        let b = s
            .insert_account("b", &ident("ub"), AccountState::Parked)
            .unwrap();
        s.save_credential(a, &json!({"refreshToken": "ref-a"}), "login")
            .unwrap();
        s.save_credential(b, &json!({"refreshToken": "ref-b"}), "login")
            .unwrap();
        s.conn()
            .execute(
                "UPDATE credentials SET oauth_blob = ?2 WHERE account_id = ?1",
                params![b, blob_of(&s, a)],
            )
            .unwrap();
        assert!(s.credential(b).is_err());
        assert_eq!(
            s.credential(a).unwrap().unwrap().oauth["refreshToken"],
            "ref-a"
        );
    }

    #[test]
    fn key_file_is_shared_by_every_connection() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data").join("store.db");
        let first = Store::open(&db).unwrap();
        let a = first
            .insert_account("a", &ident("ua"), AccountState::Parked)
            .unwrap();
        assert!(
            !dir.path().join("data").join(secret::KEY_FILE).exists(),
            "the key is only created when a login is stored"
        );
        first
            .save_credential(a, &json!({"refreshToken": "ref-a"}), "login")
            .unwrap();
        let second = Store::open(&db).unwrap();
        assert_eq!(
            second.credential(a).unwrap().unwrap().oauth["refreshToken"],
            "ref-a"
        );
    }

    #[test]
    fn missing_key_file_is_reported_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        let s = Store::open(&db).unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Parked)
            .unwrap();
        s.save_credential(a, &json!({"refreshToken": "ref-a"}), "login")
            .unwrap();
        drop(s);
        let key = dir.path().join(secret::KEY_FILE);
        std::fs::remove_file(&key).unwrap();

        let s = Store::open(&db).unwrap();
        let err = s.credential(a).unwrap_err();
        assert!(format!("{err:#}").contains("is missing"), "{err:#}");
        assert!(
            !key.exists(),
            "no new key that could never open the old logins"
        );
    }

    /// A store written by cc-rotate before schema 2, with logins sealed by Windows DPAPI.
    #[cfg(windows)]
    #[test]
    fn dpapi_store_is_converted_on_first_open() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        let oauth = json!({"accessToken": "acc-1", "refreshToken": "ref-1", "expiresAt": 10});
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            conn.execute(
                "INSERT INTO accounts (id, label, account_uuid, state, added_at) VALUES (1, 'a', 'ua', 'active', 0), (2, 'b', 'ub', 'parked', 0)",
                [],
            )
            .unwrap();
            let insert = |id: i64, blob: Vec<u8>| {
                conn.execute(
                    "INSERT INTO credentials (account_id, oauth_blob, refresh_fp, updated_at, source) VALUES (?1, ?2, 'fp', 0, 'login')",
                    params![id, blob],
                )
                .unwrap();
            };
            insert(
                1,
                secret::dpapi::protect(&serde_json::to_vec(&oauth).unwrap()).unwrap(),
            );
            // Unreadable: sealed by some other user or machine.
            insert(2, b"not a dpapi blob".to_vec());
        }
        let backups = dir.path().join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        std::fs::write(
            backups.join("credentials-20000.dpapi"),
            secret::dpapi::protect(b"{\"claudeAiOauth\":{}}").unwrap(),
        )
        .unwrap();

        let s = Store::open(&db).unwrap();
        let version: i64 = s
            .conn()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(blob_of(&s, 1).starts_with(secret::MAGIC));
        assert_eq!(s.credential(1).unwrap().unwrap().oauth, oauth);
        let err = s.credential(2).unwrap_err();
        assert!(
            format!("{err:#}").contains("Sign in to it again"),
            "{err:#}"
        );
        let logged = s.last_event_of(kind::ERROR).unwrap().unwrap();
        assert_eq!(logged.account_from, Some(2));

        assert!(!backups.join("credentials-20000.dpapi").exists());
        let converted = backups.join("credentials-20000.ccr");
        let plain = s
            .key()
            .unwrap()
            .open(&std::fs::read(converted).unwrap(), secret::BACKUP_AAD)
            .unwrap();
        assert_eq!(plain, b"{\"claudeAiOauth\":{}}");

        // Opening again changes nothing.
        let before = blob_of(&s, 1);
        drop(s);
        let s = Store::open(&db).unwrap();
        assert_eq!(blob_of(&s, 1), before);
    }

    #[test]
    fn refuses_dead_login() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Parked)
            .unwrap();
        assert!(
            s.save_credential(a, &json!({"refreshToken": ""}), "login")
                .is_err()
        );
    }

    /// A window on one model family comes from readings of the account itself only, so it stands
    /// as the latest of those left it, however many status line readings follow, and goes when
    /// one of those has none.
    #[test]
    fn a_window_on_one_model_family_stands_until_the_next_own_reading() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Active)
            .unwrap();
        let w = |name: &str, pct: f64, resets_at: i64| SampleWindow {
            name: name.into(),
            pct,
            resets_at: Some(resets_at),
        };
        let day = 86_400_000;
        let week = 5 * 86_400;
        let reading = |ts, profile: &str, session: Option<&str>, windows| Sample {
            ts,
            account_id: a,
            profile: profile.into(),
            session_id: session.map(str::to_string),
            model: None,
            windows,
        };
        let names = |until: i64| -> Vec<(String, f64)> {
            s.current_usage_until(a, until)
                .unwrap()
                .unwrap()
                .windows
                .into_iter()
                .map(|w| (w.name, w.pct))
                .collect()
        };
        let all = |week_pct: f64, fable: f64| {
            vec![
                ("seven_day".to_string(), week_pct),
                ("seven_day_fable".to_string(), fable),
            ]
        };
        s.record_sample(&reading(
            1_000,
            "rotate",
            Some("s"),
            vec![w("seven_day", 10.0, week)],
        ))
        .unwrap();
        s.record_sample(&reading(
            2_000,
            "check",
            None,
            vec![w("seven_day", 11.0, week), w("seven_day_fable", 70.0, week)],
        ))
        .unwrap();
        // Days of status line readings later, past the window's reset too.
        for (i, ts) in [3_000, day, 6 * day].into_iter().enumerate() {
            let pct = 12.0 + i as f64;
            s.record_sample(&reading(
                ts,
                "rotate",
                Some("s"),
                vec![w("seven_day", pct, week)],
            ))
            .unwrap();
        }
        assert_eq!(names(1_000), [("seven_day".to_string(), 10.0)]);
        assert_eq!(names(2_000), all(11.0, 70.0));
        assert_eq!(names(day), all(13.0, 70.0));
        assert_eq!(names(6 * day), all(14.0, 70.0));
        assert_eq!(s.last_sample(a).unwrap().unwrap().windows.len(), 1);
        assert_eq!(s.own_reading(a).unwrap().unwrap().ts, 2_000);

        // The next reading of the account itself has no such window.
        s.record_sample(&reading(
            7 * day,
            "other-profile",
            None,
            vec![w("seven_day", 1.0, 2 * week)],
        ))
        .unwrap();
        s.record_sample(&reading(
            7 * day + 1,
            "rotate",
            Some("s"),
            vec![w("seven_day", 2.0, 2 * week)],
        ))
        .unwrap();
        assert_eq!(names(i64::MAX), [("seven_day".to_string(), 2.0)]);
        assert_eq!(names(6 * day), all(14.0, 70.0), "as of before it");
    }

    /// The latest reading of an account itself is found through its index, not by walking back
    /// over the status line readings since.
    #[test]
    fn the_latest_own_reading_is_found_by_index() {
        let s = Store::open_in_memory().unwrap();
        assert!(OWN_READING.contains(&format!("profile <> '{ROTATION_PROFILE}'")));
        let plan: Vec<String> = s
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", latest_sample_sql(true)))
            .unwrap()
            .query_map([1, 2], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|step| step.contains("samples_own")),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    }

    /// Each session repeats its own last numbers, so readings of one window go up and down: the
    /// account's usage is the highest of them since the latest usage check of that window, and
    /// `usage_since` agrees with `current_usage_until` at every reading.
    #[test]
    fn usage_is_the_highest_reading_since_the_latest_check() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Active)
            .unwrap();
        let b = s
            .insert_account("b", &ident("ub"), AccountState::Parked)
            .unwrap();
        let w = |name: &str, pct: f64, resets_at: Option<i64>| SampleWindow {
            name: name.into(),
            pct,
            resets_at,
        };
        let reading = |account_id, ts, profile: &str, windows| Sample {
            ts,
            account_id,
            profile: profile.into(),
            session_id: None,
            model: None,
            windows,
        };
        let (five, week) = (10_000, 90_000);
        for r in [
            reading(
                a,
                1_000,
                "rotate",
                vec![
                    w("five_hour", 40.0, Some(five)),
                    w("seven_day", 10.0, Some(week)),
                ],
            ),
            reading(
                a,
                2_000,
                "rotate",
                vec![
                    w("five_hour", 60.0, Some(five)),
                    w("seven_day", 12.0, Some(week)),
                ],
            ),
            // An idle session.
            reading(
                a,
                3_000,
                "rotate",
                vec![
                    w("five_hour", 25.0, Some(five)),
                    w("seven_day", 11.0, Some(week)),
                ],
            ),
            // Another account at the same reset time.
            reading(b, 3_500, "rotate", vec![w("five_hour", 90.0, Some(five))]),
            // Rounded to another second.
            reading(
                a,
                4_000,
                "rotate",
                vec![
                    w("five_hour", 30.0, Some(five + 30)),
                    w("seven_day", 11.0, Some(week)),
                ],
            ),
            // A check reads only the 5-hour window.
            reading(a, 5_000, "check", vec![w("five_hour", 50.0, Some(five))]),
            reading(
                a,
                6_000,
                "rotate",
                vec![
                    w("five_hour", 45.0, Some(five)),
                    w("seven_day", 11.0, Some(week)),
                ],
            ),
            reading(
                a,
                7_000,
                "rotate",
                vec![
                    w("five_hour", 55.0, Some(five)),
                    w("seven_day", 11.0, Some(week)),
                ],
            ),
            // Over 10 minutes later, a new window, and one without a reset time.
            reading(
                a,
                668_000,
                "rotate",
                vec![
                    w("five_hour", 5.0, Some(five + 18_000)),
                    w("other", 3.0, None),
                ],
            ),
            reading(
                a,
                669_000,
                "rotate",
                vec![
                    w("five_hour", 4.0, Some(five + 18_000)),
                    w("other", 2.0, None),
                ],
            ),
        ] {
            assert!(s.record_sample(&r).unwrap());
        }
        let pcts = |until: i64| -> Vec<(String, f64)> {
            s.current_usage_until(a, until)
                .unwrap()
                .unwrap()
                .windows
                .into_iter()
                .map(|w| (w.name, w.pct))
                .collect()
        };
        let pairs = |v: &[(&str, f64)]| -> Vec<(String, f64)> {
            v.iter().map(|(n, p)| (n.to_string(), *p)).collect()
        };
        assert_eq!(
            pcts(3_000),
            pairs(&[("five_hour", 60.0), ("seven_day", 12.0)])
        );
        assert_eq!(
            pcts(4_000),
            pairs(&[("five_hour", 60.0), ("seven_day", 12.0)])
        );
        assert_eq!(
            pcts(5_000),
            pairs(&[("five_hour", 50.0)]),
            "a check settles what came before it, and the windows it has"
        );
        assert_eq!(
            pcts(6_000),
            pairs(&[("five_hour", 50.0), ("seven_day", 12.0)])
        );
        assert_eq!(
            pcts(7_000),
            pairs(&[("five_hour", 55.0), ("seven_day", 12.0)])
        );
        assert_eq!(
            pcts(669_000),
            pairs(&[("five_hour", 5.0), ("other", 2.0)]),
            "no weekly window in the 10 minutes before"
        );
        assert_eq!(s.current_usage(a).unwrap().unwrap().ts, 669_000);
        assert_eq!(s.last_sample(a).unwrap().unwrap().windows[0].pct, 4.0);
        assert_eq!(s.current_usage(b).unwrap().unwrap().windows[0].pct, 90.0);

        for r in s.usage_since(0).unwrap() {
            let usage = s.current_usage_until(r.account_id, r.ts).unwrap().unwrap();
            for w in &r.windows {
                assert_eq!(usage.window(&w.name), Some(w), "at {}", r.ts);
            }
        }
    }

    /// A session idle since before its 5-hour window reset shows only the weekly window (F24),
    /// while a busy one shows the window that started since: it still counts.
    #[test]
    fn a_window_an_idle_session_no_longer_shows_still_counts() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Active)
            .unwrap();
        let now = 1_800_000_000_000;
        let w = |name: &str, pct: f64, resets_at: i64| SampleWindow {
            name: name.into(),
            pct,
            resets_at: Some(resets_at),
        };
        let reading = |ts: i64, session: &str, windows| Sample {
            ts,
            account_id: a,
            profile: ROTATION_PROFILE.into(),
            session_id: Some(session.into()),
            model: None,
            windows,
        };
        let week = now / 1000 + 86_400;
        for r in [
            // The 5-hour window the idle session saw, reset since.
            reading(
                now - 7_200_000,
                "idle",
                vec![
                    w("five_hour", 70.0, now / 1000 - 3_600),
                    w("seven_day", 30.0, week),
                ],
            ),
            reading(
                now - 60_000,
                "busy",
                vec![
                    w("five_hour", 98.0, now / 1000 + 3_600),
                    w("seven_day", 40.0, week),
                ],
            ),
            reading(now, "idle", vec![w("seven_day", 30.0, week)]),
        ] {
            assert!(s.record_sample(&r).unwrap());
        }
        let usage = s.current_usage(a).unwrap().unwrap();
        assert_eq!(
            usage.windows,
            vec![
                w("five_hour", 98.0, now / 1000 + 3_600),
                w("seven_day", 40.0, week)
            ]
        );
    }

    /// A reading of the account itself is recorded even when it repeats the latest one, since it
    /// settles the readings before it.
    #[test]
    fn a_reading_of_the_account_itself_is_never_dropped_as_a_repeat() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Active)
            .unwrap();
        let mk = |ts, profile: &str, session: Option<&str>, pct| Sample {
            ts,
            account_id: a,
            profile: profile.into(),
            session_id: session.map(Into::into),
            model: None,
            windows: vec![SampleWindow {
                name: "five_hour".into(),
                pct,
                resets_at: Some(100_000),
            }],
        };
        assert!(
            s.record_sample(&mk(1_000, ROTATION_PROFILE, Some("s1"), 90.0))
                .unwrap()
        );
        assert!(
            s.record_sample(&mk(2_000, ROTATION_PROFILE, Some("s2"), 30.0))
                .unwrap()
        );
        assert!(
            !s.record_sample(&mk(3_000, ROTATION_PROFILE, Some("s2"), 30.0))
                .unwrap()
        );
        assert_eq!(s.current_usage(a).unwrap().unwrap().windows[0].pct, 90.0);
        assert!(
            s.record_sample(&mk(4_000, crate::usage_check::SOURCE, None, 30.0))
                .unwrap()
        );
        assert_eq!(s.current_usage(a).unwrap().unwrap().windows[0].pct, 30.0);
        // Another profile's `/usage`, recorded under its folder's name.
        assert!(
            s.record_sample(&mk(5_000, ".claude-work", None, 30.0))
                .unwrap()
        );
    }

    #[test]
    fn samples_dedupe_within_a_minute() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Active)
            .unwrap();
        let mk = |ts, pct| Sample {
            ts,
            account_id: a,
            profile: "rotate".into(),
            session_id: None,
            model: Some("claude-opus-4-1".into()),
            windows: vec![
                SampleWindow {
                    name: "five_hour".into(),
                    pct,
                    resets_at: Some(100),
                },
                SampleWindow {
                    name: "seven_day".into(),
                    pct: 10.0,
                    resets_at: Some(200),
                },
            ],
        };
        assert!(s.record_sample(&mk(1_000, 20.0)).unwrap());
        assert!(!s.record_sample(&mk(6_000, 20.2)).unwrap());
        assert!(s.record_sample(&mk(7_000, 21.0)).unwrap());
        assert!(s.record_sample(&mk(70_000, 21.0)).unwrap());
        let mut fewer = mk(71_000, 21.0);
        fewer.windows.pop();
        assert!(
            s.record_sample(&fewer).unwrap(),
            "a window that stopped being reported is a new reading"
        );
        let all = s.samples_since(0).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0], mk(1_000, 20.0), "windows round-trip");
        assert_eq!(s.last_sample(a).unwrap().unwrap(), fewer);
        assert_eq!(
            s.window_names(a).unwrap(),
            vec!["five_hour".to_string(), "seven_day".to_string()]
        );
        assert_eq!(s.window_resets_since(a, "five_hour", 0).unwrap(), vec![100]);
        assert!(
            s.window_resets_since(a, "five_hour", 101)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn order_and_weekly_limit_setting() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Active)
            .unwrap();
        let b = s
            .insert_account("b", &ident("ub"), AccountState::Parked)
            .unwrap();
        let c = s
            .insert_account("c", &ident("uc"), AccountState::Parked)
            .unwrap();
        let order = |s: &Store| {
            s.accounts()
                .unwrap()
                .iter()
                .map(|x| x.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&s), vec![a, b, c], "new accounts go to the end");

        s.set_order(&[c]).unwrap();
        assert_eq!(order(&s), vec![c, a, b]);
        let positions: Vec<i64> = s.accounts().unwrap().iter().map(|x| x.position).collect();
        assert_eq!(positions, vec![1, 2, 3]);
        s.move_account(c, 3).unwrap();
        assert_eq!(order(&s), vec![a, b, c]);
        s.move_account(b, 1).unwrap();
        assert_eq!(order(&s), vec![b, a, c]);
        s.move_account(a, 99).unwrap();
        assert_eq!(order(&s), vec![b, c, a], "past the end means last");
        assert!(s.set_order(&[42]).is_err());

        assert_eq!(
            s.account(a).unwrap().unwrap().weekly_limit,
            WeeklyLimitSetting::Auto
        );
        s.set_weekly_limit(a, "none".parse().unwrap()).unwrap();
        assert_eq!(
            s.account(a).unwrap().unwrap().weekly_limit,
            WeeklyLimitSetting::No
        );
        assert!("maybe".parse::<WeeklyLimitSetting>().is_err());
    }

    #[test]
    fn a_stored_login_refreshes_the_plan() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("ua"), AccountState::Parked)
            .unwrap();
        s.save_credential(
            a,
            &json!({"refreshToken": "r1", "subscriptionType": "max", "rateLimitTier": "default_claude_max_5x"}),
            "login",
        )
        .unwrap();
        let acct = s.account(a).unwrap().unwrap();
        assert_eq!(acct.subscription_type.as_deref(), Some("max"));
        s.save_credential(
            a,
            &json!({"refreshToken": "r2", "rateLimitTier": "default_claude_max_20x"}),
            "sync",
        )
        .unwrap();
        let acct = s.account(a).unwrap().unwrap();
        assert_eq!(
            acct.subscription_type.as_deref(),
            Some("max"),
            "kept when absent"
        );
        assert_eq!(
            acct.rate_limit_tier.as_deref(),
            Some("default_claude_max_20x")
        );
    }

    /// A store written by cc-rotate at schema 2: two fixed usage columns and `priority`.
    #[test]
    fn schema_2_store_is_upgraded_keeping_samples_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.pragma_update(None, "user_version", 2).unwrap();
            conn.execute_batch(
                "INSERT INTO accounts (id, label, account_uuid, state, priority, added_at) VALUES
                    (1, 'max', 'u1', 'active', 5, 0),
                    (2, 'team', 'u2', 'parked', -1, 0),
                    (3, 'tie', 'u3', 'parked', 5, 0);
                 INSERT INTO samples (id, ts, account_id, profile, session_id, five_pct, five_resets_at, week_pct, week_resets_at) VALUES
                    (10, 1000, 1, 'rotate', 's', 40.0, 5000, 70.0, 90000),
                    (11, 2000, 2, 'rotate', NULL, 12.5, 6000, NULL, NULL),
                    (12, 3000, 2, 'work', NULL, NULL, NULL, NULL, NULL);
                 INSERT INTO settings (key, value) VALUES ('swap_threshold_5h', '90');",
            )
            .unwrap();
        }

        let s = Store::open(&db).unwrap();
        let version: i64 = s
            .conn()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let accounts = s.accounts().unwrap();
        let labels: Vec<_> = accounts.iter().map(|a| a.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["team", "max", "tie"],
            "priorities kept as the order"
        );
        assert_eq!(accounts[1].position, 5);
        assert!(
            accounts
                .iter()
                .all(|a| a.weekly_limit == WeeklyLimitSetting::Auto)
        );

        let samples = s.samples_since(0).unwrap();
        assert_eq!(
            samples.len(),
            3,
            "every sample kept, even one without windows"
        );
        assert_eq!(
            samples[0].windows,
            vec![
                SampleWindow {
                    name: "five_hour".into(),
                    pct: 40.0,
                    resets_at: Some(5000)
                },
                SampleWindow {
                    name: "seven_day".into(),
                    pct: 70.0,
                    resets_at: Some(90000)
                },
            ]
        );
        assert_eq!(samples[0].session_id.as_deref(), Some("s"));
        assert_eq!(
            samples[1].windows,
            vec![SampleWindow {
                name: "five_hour".into(),
                pct: 12.5,
                resets_at: Some(6000)
            }],
            "a missing weekly column is no window, not a 0% one"
        );
        assert!(samples[2].windows.is_empty());
        assert_eq!(s.settings().unwrap().swap_threshold_5h, 90.0);

        // New samples, accounts and removals work on the upgraded schema.
        let id = s
            .insert_account("new", &ident("u4"), AccountState::Parked)
            .unwrap();
        assert_eq!(s.account(id).unwrap().unwrap().position, 6);
        s.remove_account(2).unwrap();
        let left: i64 = s
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sample_windows WHERE account_id = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "windows go with their samples");

        drop(s);
        let s = Store::open(&db).unwrap();
        assert_eq!(
            s.samples_since(0).unwrap().len(),
            1,
            "opening again changes nothing"
        );
    }

    #[test]
    fn settings_defaults_and_validation() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.settings().unwrap().swap_threshold_5h, 98.0);
        assert_eq!(s.settings().unwrap().swap_threshold_7d, 100.0);
        s.set_setting("swap_threshold_5h", Some("90")).unwrap();
        assert_eq!(s.settings().unwrap().swap_threshold_5h, 90.0);
        assert!(s.set_setting("swap_threshold_5h", Some("150")).is_err());
        assert!(s.set_setting("nope", Some("1")).is_err());

        let d = s.settings().unwrap();
        assert!(d.usage_checks);
        assert_eq!(
            (d.usage_check_interval_s, d.usage_check_max_age_s),
            (3600, 900)
        );
        s.set_setting("usage_checks", Some("off")).unwrap();
        assert_eq!(s.setting("usage_checks").unwrap().as_deref(), Some("false"));
        assert!(!s.settings().unwrap().usage_checks);
        assert!(s.set_setting("usage_check_interval_s", Some("60")).is_err());
        s.set_setting("usage_check_interval_s", Some("1800"))
            .unwrap();
        assert_eq!(s.settings().unwrap().usage_check_interval_s, 1800);
    }

    #[test]
    fn labels() {
        assert_eq!(sanitize_label("Jane.Doe+work"), "jane.doe-work");
        assert_eq!(sanitize_label("123"), "account-123");
        assert!(validate_label("team-1").is_ok());
        assert!(validate_label("bad label").is_err());
        let s = Store::open_in_memory().unwrap();
        s.insert_account("jane", &ident("u1"), AccountState::Parked)
            .unwrap();
        assert_eq!(s.unique_label("jane").unwrap(), "jane-2");
    }

    #[test]
    fn find_by_label_email_or_id() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("work", &ident("u1"), AccountState::Parked)
            .unwrap();
        assert_eq!(s.find_account("WORK").unwrap().id, a);
        assert_eq!(s.find_account("u1@example.com").unwrap().id, a);
        assert_eq!(s.find_account(&a.to_string()).unwrap().id, a);
        assert!(s.find_account("missing").is_err());
    }

    #[test]
    fn hourly_costs_per_account_and_hour() {
        let s = Store::open_in_memory().unwrap();
        assert!(
            s.hourly_costs_since(0).unwrap().is_empty(),
            "nothing counted yet"
        );
        let a = s
            .insert_account("a", &ident("u1"), AccountState::Active)
            .unwrap();
        let b = s
            .insert_account("b", &ident("u2"), AccountState::Parked)
            .unwrap();
        let hour = 3_600_000;
        let h0 = 490_000 * hour;
        // Two ticks in one hour add up; the next hour has its own bucket.
        s.note_session_cost("s1", "p", 1.25, Some(1_000), a, h0 + 60_000)
            .unwrap();
        s.note_session_cost("s1", "p", 2.0, None, a, h0 + hour - 1)
            .unwrap();
        s.note_session_cost("s1", "p", 2.5, None, a, h0 + hour)
            .unwrap();
        s.note_session_cost("s2", "p", 4.0, Some(1_000), b, h0 + 30 * 60_000)
            .unwrap();
        s.note_session_cost("s3", "p", 1.0, Some(1_000), a, h0 - 1)
            .unwrap();
        let cost = |account_id, ts, usd| HourlyCost {
            account_id,
            ts,
            usd,
        };
        assert_eq!(
            s.hourly_costs_since(h0 - hour).unwrap(),
            vec![
                cost(a, h0 - hour, 1.0),
                cost(a, h0, 2.0),
                cost(b, h0, 4.0),
                cost(a, h0 + hour, 0.5),
            ],
            "oldest first, then by account"
        );
        // The hour holding `since_ms` is in, whole; the one before it is not.
        for since in [h0, h0 + 1, h0 + hour - 1] {
            assert_eq!(
                s.hourly_costs_since(since).unwrap(),
                vec![cost(a, h0, 2.0), cost(b, h0, 4.0), cost(a, h0 + hour, 0.5)],
                "since {since}"
            );
        }
        assert_eq!(
            s.hourly_costs_since(h0 + hour).unwrap(),
            vec![cost(a, h0 + hour, 0.5)]
        );
        assert!(s.hourly_costs_since(h0 + 2 * hour).unwrap().is_empty());

        // An account's costs go with it.
        s.remove_account(b).unwrap();
        assert_eq!(
            s.hourly_costs_since(h0).unwrap(),
            vec![cost(a, h0, 2.0), cost(a, h0 + hour, 0.5)]
        );
    }

    #[test]
    fn project_cost_matches_the_account_and_a_missing_folder_does_not() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("u1"), AccountState::Active)
            .unwrap();
        let hour = 3_600_000;
        let h0 = 500_000 * hour;
        let path = if cfg!(windows) {
            r"C:\work\cc-rotate"
        } else {
            "/work/cc-rotate"
        };
        // A resumed session's first total is not counted. The folder is still remembered.
        s.note_session_cost_for_project("old", "p", 9.0, Some(5_000_000), a, h0, path)
            .unwrap();
        assert!(s.project_spend_since(0).unwrap().is_empty());
        assert_eq!(s.project_touches_since(0).unwrap().len(), 1);
        assert!(s.hourly_costs_since(0).unwrap().is_empty());

        s.note_session_cost_for_project("old", "p", 9.25, Some(5_100_000), a, h0 + 1_000, path)
            .unwrap();
        // No folder: the account still counts, and the project table does not.
        s.note_session_cost("bare", "p", 1.0, Some(1_000), a, h0 + 2_000)
            .unwrap();
        let spend = s.project_spend_since(0).unwrap();
        assert_eq!(spend.len(), 1);
        assert_eq!(spend[0].path, path);
        assert!((spend[0].usd - 0.25).abs() < 1e-9, "{}", spend[0].usd);
        assert!(
            (s.hourly_costs_since(0)
                .unwrap()
                .iter()
                .map(|c| c.usd)
                .sum::<f64>()
                - 1.25)
                .abs()
                < 1e-9
        );

        let again = if cfg!(windows) {
            r"c:\work\cc-rotate\"
        } else {
            "/work/cc-rotate/"
        };
        s.note_session_cost_for_project("old", "p", 9.5, Some(5_200_000), a, h0 + 3_000, again)
            .unwrap();
        let spend = s.project_spend_since(0).unwrap();
        assert_eq!(spend.len(), 1, "a trailing separator is the same folder");
        assert!((spend[0].usd - 0.5).abs() < 1e-9, "{}", spend[0].usd);
        assert_eq!(s.project_touches_since(0).unwrap().len(), 1);

        s.note_session_cost_for_project("other", "p", 0.4, Some(1_000), a, h0 + hour, path)
            .unwrap();
        assert_eq!(s.project_touches_since(0).unwrap().len(), 2);
        assert_eq!(s.project_spend_since(h0 + hour).unwrap().len(), 1);
    }

    #[test]
    fn old_project_costs_are_pruned_with_the_samples() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("a", &ident("u1"), AccountState::Active)
            .unwrap();
        let day = 86_400_000;
        let now = 2_000 * day;
        let path = if cfg!(windows) {
            r"C:\work\old"
        } else {
            "/work/old"
        };
        s.note_session_cost_for_project("s", "p", 1.0, Some(1_000), a, now - 200 * day, path)
            .unwrap();
        s.note_session_cost_for_project("t", "p", 2.0, Some(1_000), a, now - day, "/work/new")
            .unwrap();
        s.prune(now).unwrap();
        let spend = s.project_spend_since(0).unwrap();
        assert_eq!(spend.len(), 1);
        assert_eq!(spend[0].path, "/work/new");
        assert!(
            s.project_touches_since(0)
                .unwrap()
                .iter()
                .all(|t| t.path == "/work/new")
        );
    }

    #[test]
    fn rename_rejects_case_insensitive_duplicates_and_allows_recasing_self() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .insert_account("work", &ident("u1"), AccountState::Active)
            .unwrap();
        let b = s
            .insert_account("home", &ident("u2"), AccountState::Parked)
            .unwrap();

        assert!(s.rename_account(b, "work").is_err());
        let err = s.rename_account(b, "WORK").unwrap_err().to_string();
        assert!(
            err.contains("Another account is already named WORK"),
            "{err}"
        );
        assert_eq!(s.account(b).unwrap().unwrap().label, "home");

        s.rename_account(a, "Work").unwrap();
        assert_eq!(s.account(a).unwrap().unwrap().label, "Work");
        s.rename_account(b, "personal").unwrap();
        assert_eq!(s.account(b).unwrap().unwrap().label, "personal");
        assert!(s.rename_account(999_999, "ghost").is_err());
    }
}
