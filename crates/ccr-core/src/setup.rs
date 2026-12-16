//! Creating the rotation profile from an existing Claude Code profile (spec section 4.3).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::credfile;
use crate::herdr;
use crate::paths;
use crate::store::Store;
use crate::waiting;

const COPIED_DIRS: &[&str] = &[
    "agents",
    "commands",
    "hooks",
    "skills",
    "output-styles",
    "plugins",
];
const COPIED_JSON_FILES: &[&str] = &["settings.local.json", "keybindings.json"];
const SEEDED_CONFIG_KEYS: &[&str] = &[
    "hasCompletedOnboarding",
    "lastOnboardingVersion",
    "installMethod",
    "autoUpdates",
    "autoUpdatesProtectedForNative",
    "theme",
];
/// Per-project settings carried over: trust flags and project-scoped MCP configuration.
const PROJECT_KEYS: &[&str] = &[
    "hasTrustDialogAccepted",
    "hasCompletedProjectOnboarding",
    "mcpServers",
    "enabledMcpjsonServers",
    "disabledMcpjsonServers",
    "disabledMcpServers",
];
const ALIAS_BEGIN: &str = "# >>> cc-rotate >>>";
const ALIAS_END: &str = "# <<< cc-rotate <<<";

#[derive(Debug, Clone)]
pub struct SetupOptions {
    pub template: PathBuf,
    pub profile: PathBuf,
    /// The `cc-rotate-ctl` executable the profile's statusline and hook should run.
    pub ctl_path: PathBuf,
    pub force: bool,
    /// Remove the PowerShell function older versions added (see `remove_powershell_alias`).
    pub remove_alias: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct SetupReport {
    pub profile: PathBuf,
    pub copied: Vec<String>,
    pub claude_md: Option<String>,
    pub statusline_downstream: Option<String>,
    /// PowerShell profiles the old `cc-rotate` function was removed from.
    pub alias_removed_from: Vec<PathBuf>,
    /// User-level MCP servers carried over from the template.
    pub mcp_servers: Vec<String>,
}

pub fn run(store: &Store, opts: &SetupOptions) -> Result<SetupReport> {
    let template = dunce::canonicalize(&opts.template)
        .with_context(|| format!("template profile {} not found", opts.template.display()))?;
    let profile = opts.profile.clone();
    if profile.join("settings.json").exists() && !opts.force {
        bail!(
            "{} already exists; pass --force to rebuild it (its login is kept)",
            profile.display()
        );
    }
    if same_dir(&template, &profile) {
        bail!("the template and the cc-rotate profile must be different directories");
    }
    // Its settings and copies can hold secrets (an `env` block, MCP server tokens).
    crate::secret::create_private_dir(&profile)?;
    crate::secret::restrict_to_owner(&profile, 0o700);
    let profile = dunce::canonicalize(&profile)?;
    let rewrite = PathRewriter::new(&template, &profile);
    let mut report = SetupReport {
        profile: profile.clone(),
        ..Default::default()
    };

    for dir in COPIED_DIRS {
        let src = template.join(dir);
        if src.is_dir() {
            copy_dir(&src, &profile.join(dir))?;
            report.copied.push(format!("{dir}/"));
        }
    }
    let plugins = profile.join("plugins");
    if plugins.is_dir() {
        for entry in std::fs::read_dir(&plugins)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "json") {
                rewrite_file(&path, &path, &rewrite)?;
            }
        }
    }
    for file in COPIED_JSON_FILES {
        let src = template.join(file);
        if src.is_file() {
            rewrite_file(&src, &profile.join(file), &rewrite)?;
            report.copied.push((*file).to_string());
        }
    }

    report.claude_md = link_claude_md(&template, &profile)?;

    let (settings, downstream) = build_settings(&template, &rewrite, &opts.ctl_path)?;
    crate::credfile::atomic_write(
        &profile.join("settings.json"),
        (serde_json::to_string_pretty(&settings)? + "\n").as_bytes(),
    )?;
    report.copied.push("settings.json".into());
    report.statusline_downstream = downstream.clone();

    report.mcp_servers = merge_config(&template, &profile)?;

    store.set_setting("profile_dir", Some(&profile.display().to_string()))?;
    store.set_setting("statusline_downstream", downstream.as_deref())?;

    if opts.remove_alias {
        report.alias_removed_from = remove_powershell_alias()?;
    }
    Ok(report)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (dunce::canonicalize(a), dunce::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Rewrites occurrences of the template's path to the new profile's path inside JSON text,
/// in both the JSON-escaped backslash form and the forward-slash form. A match only counts
/// when followed by a separator or a quote, so `.claude` never rewrites `.claude-alt`.
struct PathRewriter {
    rules: Vec<(regex::Regex, String)>,
}

impl PathRewriter {
    fn new(from: &Path, to: &Path) -> Self {
        let from_s = from.display().to_string();
        let to_s = to.display().to_string();
        let variants = [
            (from_s.replace('\\', "\\\\"), to_s.replace('\\', "\\\\")),
            (from_s.replace('\\', "/"), to_s.replace('\\', "/")),
        ];
        let rules = variants
            .into_iter()
            .map(|(f, t)| {
                let re = regex::Regex::new(&format!(r#"(?i){}(\\\\|/|"|'|$)"#, regex::escape(&f)))
                    .unwrap();
                (re, format!("{}$1", t.replace('$', "$$")))
            })
            .collect();
        Self { rules }
    }

    fn apply(&self, text: &str) -> String {
        self.rules.iter().fold(text.to_string(), |acc, (re, rep)| {
            re.replace_all(&acc, rep.as_str()).into_owned()
        })
    }
}

fn rewrite_file(src: &Path, dst: &Path, rewrite: &PathRewriter) -> Result<()> {
    let text =
        std::fs::read_to_string(src).with_context(|| format!("reading {}", src.display()))?;
    // Owner-only, like the settings it may be (the template's may hold secrets in `env`).
    crate::credfile::atomic_write(dst, rewrite.apply(&text).as_bytes())
        .with_context(|| format!("writing {}", dst.display()))
}

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if kind.is_file() {
            make_writable(&target);
            std::fs::copy(entry.path(), &target)
                .with_context(|| format!("copying {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// Git stores pack files read-only, so a rebuild must clear that before copying over them.
fn make_writable(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

fn link_claude_md(template: &Path, profile: &Path) -> Result<Option<String>> {
    let src = template.join("CLAUDE.md");
    let dst = profile.join("CLAUDE.md");
    if !src.is_file() {
        return Ok(None);
    }
    if dst.exists() {
        return Ok(Some("kept".into()));
    }
    if std::fs::hard_link(&src, &dst).is_ok() {
        return Ok(Some("hard link".into()));
    }
    std::fs::copy(&src, &dst)?;
    Ok(Some("copy".into()))
}

fn build_settings(
    template: &Path,
    rewrite: &PathRewriter,
    ctl: &Path,
) -> Result<(Value, Option<String>)> {
    let src = template.join("settings.json");
    let original: Value = if src.is_file() {
        serde_json::from_str(&std::fs::read_to_string(&src)?)
            .context("parsing the template settings.json")?
    } else {
        json!({})
    };
    let downstream = original
        .pointer("/statusLine/command")
        .and_then(Value::as_str)
        .filter(|c| !command_runs_ctl(c))
        .map(str::to_string);

    let mut settings: Value = serde_json::from_str(&rewrite.apply(&original.to_string()))?;
    let obj = settings
        .as_object_mut()
        .context("settings.json is not an object")?;
    let ctl = command_path(ctl);

    let mut status = obj
        .get("statusLine")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    status.insert("type".into(), json!("command"));
    status.insert("command".into(), json!(format!("{ctl} statusline")));
    // Seconds. Ticks also run after every message; this covers idle sessions.
    status.insert("refreshInterval".into(), json!(30));
    obj.insert("statusLine".into(), Value::Object(status));

    set_ctl_hooks(obj, &ctl)?;
    turn_off_account_dialog(obj)?;
    Ok((settings, downstream))
}

/// Turns off the dialog Claude Code (2.1.339 and later) shows when a session's login changes to
/// another account: "This session belongs to another account". After each swap it stops every
/// session until someone answers it. A value the user set already is kept, so `"0"` brings the
/// dialog back.
pub const ACCOUNT_DIALOG_OFF: &str = "CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG";

fn turn_off_account_dialog(settings: &mut Map<String, Value>) -> Result<()> {
    settings
        .entry("env")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("settings.env is not an object")?
        .entry(ACCOUNT_DIALOG_OFF)
        .or_insert_with(|| json!("1"));
    Ok(())
}

/// Whether the profile's settings say anything about Claude Code's account dialog.
pub fn account_dialog_set(settings: &Value) -> bool {
    settings
        .pointer("/env")
        .and_then(Value::as_object)
        .is_some_and(|env| env.contains_key(ACCOUNT_DIALOG_OFF))
}

/// cc-rotate's hooks in the profile's settings, replacing earlier versions of them and keeping
/// every other hook. `ctl` is the command as `command_path` writes it.
fn set_ctl_hooks(settings: &mut Map<String, Value>, ctl: &str) -> Result<()> {
    let hooks = settings.entry("hooks").or_insert_with(|| json!({}));
    let hooks = hooks
        .as_object_mut()
        .context("settings.hooks is not an object")?;
    // At a usage limit: ask for a swap, then wait in the background until the profile holds an
    // account with room and wake the session (exit code 2), whose next turn reads the new login
    // (spec section 21).
    set_ctl_hook(
        hooks,
        "StopFailure",
        json!({
            "matcher": "rate_limit",
            "hooks": [{
                "type": "command",
                "command": format!("{ctl} hook stop-failure"),
                "asyncRewake": true,
                "timeout": waiting::HOOK_TIMEOUT_S
            }]
        }),
    )?;
    // Marks a session stopped at a limit as working again when one of its turns ends normally:
    // desktop sessions run no status line to show it (spec section 24.3).
    set_ctl_hook(
        hooks,
        "Stop",
        json!({
            "hooks": [{
                "type": "command",
                "command": format!("{ctl} hook stop"),
                "timeout": 10
            }]
        }),
    )?;
    // Reports `cc-rotate --resume <id>` to herdr when the session runs in a herdr pane (spec
    // section 19); outside herdr it exits at once.
    set_ctl_hook(
        hooks,
        "SessionStart",
        json!({
            "matcher": herdr::SESSION_START_MATCHER,
            "hooks": [{
                "type": "command",
                "command": format!("{ctl} {}", herdr::SESSION_START_HOOK_ARGS),
                "timeout": 10
            }]
        }),
    )
}

/// Bring cc-rotate's hooks in an existing profile up to date (after an upgrade) and turn off
/// Claude Code's account dialog unless the user set it, leaving the rest of its settings as they
/// are. Returns whether anything changed.
pub fn update_hooks(profile: &Path, ctl: &Path) -> Result<bool> {
    let path = profile.join("settings.json");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut settings: Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let before = settings.clone();
    let obj = settings
        .as_object_mut()
        .context("settings.json is not an object")?;
    set_ctl_hooks(obj, &command_path(ctl))?;
    turn_off_account_dialog(obj)?;
    if settings == before {
        return Ok(false);
    }
    credfile::atomic_write(
        &path,
        (serde_json::to_string_pretty(&settings)?
            + "
")
        .as_bytes(),
    )?;
    Ok(true)
}

/// Whether the profile's `StopFailure` hook is this release's: it wakes a session stopped at a
/// usage limit once a swap lands (`asyncRewake`).
pub fn stop_failure_hook_current(settings: &Value) -> bool {
    settings
        .pointer("/hooks/StopFailure")
        .and_then(Value::as_array)
        .is_some_and(|groups| {
            groups.iter().any(|g| {
                g.get("hooks")
                    .and_then(Value::as_array)
                    .is_some_and(|hooks| {
                        hooks.iter().any(|h| {
                            h.get("command")
                                .and_then(Value::as_str)
                                .is_some_and(|c| command_runs_ctl(c) && c.contains("stop-failure"))
                                && h.get("asyncRewake").and_then(Value::as_bool) == Some(true)
                        })
                    })
            })
        })
}

/// Whether the profile's settings run `cc-rotate-ctl hook stop` (spec section 24.3).
pub fn stop_hook_present(settings: &Value) -> bool {
    settings
        .pointer("/hooks/Stop")
        .and_then(Value::as_array)
        .is_some_and(|groups| {
            groups.iter().any(|g| {
                g.get("hooks")
                    .and_then(Value::as_array)
                    .is_some_and(|hooks| {
                        hooks.iter().any(|h| {
                            h.get("command").and_then(Value::as_str).is_some_and(|c| {
                                c.contains("cc-rotate-ctl") && c.ends_with("hook stop")
                            })
                        })
                    })
            })
        })
}

/// Make `group` the only hook group for `event` that runs `cc-rotate-ctl`, keeping every other
/// group (the user's own hooks, herdr's) as it was.
fn set_ctl_hook(hooks: &mut Map<String, Value>, event: &str, group: Value) -> Result<()> {
    let list = hooks
        .entry(event)
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .with_context(|| format!("settings.hooks.{event} is not an array"))?;
    list.retain(|g| !hook_group_runs_ctl(g));
    list.push(group);
    Ok(())
}

/// Whether `program` names `cc-rotate-ctl` (including a Windows 8.3 short name such as
/// `CC-ROT~1.EXE`, which resolves once canonicalized).
pub(crate) fn is_ctl_program(program: &str) -> bool {
    let named = |path: &Path| {
        path.file_stem().is_some_and(|s| {
            let s = s.to_string_lossy();
            if cfg!(windows) {
                s.eq_ignore_ascii_case("cc-rotate-ctl")
            } else {
                s == "cc-rotate-ctl"
            }
        })
    };
    let path = Path::new(program);
    // A short name (`CC-ROT~1.EXE`) says what it is once resolved.
    named(path) || (cfg!(windows) && dunce::canonicalize(path).is_ok_and(|p| named(&p)))
}

/// The words of a simple command: separated by whitespace, with single quotes taken literally and
/// double quotes allowing `\"` and `\\`. `None` when it is more than one simple command (pipes,
/// `;`, `&&`, redirections, substitutions) or a quote is not closed.
pub(crate) fn shell_words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => words.extend(word.take()),
            '\'' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => w.push(c),
                    }
                }
            }
            '"' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            n @ ('"' | '\\') => w.push(n),
                            n => {
                                w.push('\\');
                                w.push(n);
                            }
                        },
                        '$' | '`' => return None,
                        c => w.push(c),
                    }
                }
            }
            '|' | '&' | ';' | '<' | '>' | '(' | ')' | '$' | '`' => return None,
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    Some(words)
}

/// Whether `command` runs `cc-rotate-ctl` (including when its path is in the Windows 8.3 short
/// form, such as `CC-ROT~1.EXE`).
pub(crate) fn command_runs_ctl(command: &str) -> bool {
    if let Some(words) = shell_words(command)
        && words.first().is_some_and(|w| is_ctl_program(w))
    {
        return true;
    }
    command.contains("cc-rotate-ctl")
}

/// Whether a hook group in `settings.json` has any hook command that runs `cc-rotate-ctl`.
pub(crate) fn hook_group_runs_ctl(group: &Value) -> bool {
    group
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| {
            hooks.iter().any(|h| {
                h.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(command_runs_ctl)
            })
        })
}

/// The executable as it should appear at the start of a statusline or hook command.
///
/// On Windows, Claude Code may run those commands through PowerShell
/// (`CLAUDE_CODE_USE_POWERSHELL_TOOL`), bash or cmd. A quoted path followed by arguments is a
/// parse error in PowerShell, so the path must be unquoted: as is when it has no spaces, else
/// its 8.3 short form. Quoting is the last resort, for volumes with short names disabled.
#[cfg(windows)]
pub fn command_path(exe: &Path) -> String {
    use crate::paths::forward_slashes;
    // Only characters no shell gives a meaning to: Git Bash, PowerShell and cmd treat `'`, `$`,
    // `&`, `(`, `;`, `%`, `^` and backticks specially, and a user folder can hold any of them.
    let bare = |p: &str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_alphanumeric() || "/._:~+-".contains(c))
    };
    let plain = forward_slashes(exe);
    if bare(&plain) {
        return plain;
    }
    if let Some(short) = short_path(exe).map(|p| forward_slashes(&p))
        && bare(&short)
    {
        return short;
    }
    format!("\"{plain}\"")
}

#[cfg(windows)]
pub(crate) fn short_path(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut buf = vec![0u16; 1024];
    // SAFETY: `wide` is NUL-terminated and `buf` is writable for its full length.
    let len =
        unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..len])))
}

/// On Unix, Claude Code runs statusline and hook commands through a POSIX shell, so a path
/// with spaces or other special characters is single-quoted.
#[cfg(unix)]
pub fn command_path(exe: &Path) -> String {
    sh_quote(&exe.display().to_string())
}

/// Quote `text` for a POSIX shell, leaving it bare when that is already safe.
pub fn sh_quote(text: &str) -> String {
    let safe = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@%,".contains(c));
    if safe {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// The `.claude.json` Claude Code uses for a profile. The default profile (`~/.claude`)
/// keeps it at `~/.claude.json`; explicit `CLAUDE_CONFIG_DIR` profiles keep it inside.
fn template_config(template: &Path) -> PathBuf {
    let is_default = paths::default_template_dir()
        .ok()
        .and_then(|d| dunce::canonicalize(d).ok())
        .is_some_and(|d| d == template);
    let home_config = paths::home_dir().map(|h| h.join(".claude.json")).ok();
    match home_config {
        Some(p) if is_default && p.is_file() => p,
        _ => template.join(".claude.json"),
    }
}

/// Merge what the rotation profile needs from the template's `.claude.json` into the profile's:
/// onboarding flags, user-level MCP servers, and per-project trust flags and MCP servers.
/// Existing values in the profile always win, so re-running setup never undoes a change made in
/// the rotation profile. Account data, history and caches are never copied.
/// Returns the names of the user-level MCP servers that were added.
fn merge_config(template: &Path, profile: &Path) -> Result<Vec<String>> {
    let dst = profile.join(".claude.json");
    let src = template_config(template);
    let original: Map<String, Value> = std::fs::read_to_string(&src)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let mut merged: Map<String, Value> = match credfile::read_document(&dst)? {
        Some(doc) => doc,
        None => Map::new(),
    };

    for key in SEEDED_CONFIG_KEYS {
        if let Some(v) = original.get(*key) {
            merged.entry(*key).or_insert_with(|| v.clone());
        }
    }
    merged
        .entry("hasCompletedOnboarding")
        .or_insert(json!(true));

    let mut added = Vec::new();
    if let Some(servers) = original.get("mcpServers").and_then(Value::as_object) {
        let target = merged.entry("mcpServers").or_insert_with(|| json!({}));
        if let Some(target) = target.as_object_mut() {
            for (name, server) in servers {
                if !target.contains_key(name) {
                    target.insert(name.clone(), server.clone());
                    added.push(name.clone());
                }
            }
        }
    }

    if let Some(projects) = original.get("projects").and_then(Value::as_object) {
        let target = merged.entry("projects").or_insert_with(|| json!({}));
        if let Some(target) = target.as_object_mut() {
            for (path, project) in projects {
                let mut carried = Map::new();
                for key in PROJECT_KEYS {
                    let Some(v) = project.get(*key) else { continue };
                    let worth_copying = match v {
                        Value::Bool(b) => *b,
                        Value::Object(o) => !o.is_empty(),
                        Value::Array(a) => !a.is_empty(),
                        _ => false,
                    };
                    if worth_copying {
                        carried.insert((*key).to_string(), v.clone());
                    }
                }
                if carried.is_empty() {
                    continue;
                }
                let entry = target.entry(path.clone()).or_insert_with(|| json!({}));
                if let Some(entry) = entry.as_object_mut() {
                    for (k, v) in carried {
                        entry.entry(k).or_insert(v);
                    }
                }
            }
        }
    }

    credfile::atomic_write(
        &dst,
        serde_json::to_string_pretty(&Value::Object(merged))?.as_bytes(),
    )?;
    Ok(added)
}

/// Remove the `cc-rotate` function that older versions added to the PowerShell profiles. A
/// PowerShell function hides an executable of the same name, so it would shadow the
/// `cc-rotate` launcher. Returns the profiles that changed.
pub fn remove_powershell_alias() -> Result<Vec<PathBuf>> {
    let mut changed = Vec::new();
    for path in powershell_profiles() {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(updated) = remove_block(&text) {
            std::fs::write(&path, updated)
                .with_context(|| format!("writing {}", path.display()))?;
            changed.push(path);
        }
    }
    Ok(changed)
}

/// PowerShell profiles that still define the old `cc-rotate` function.
pub fn legacy_alias_files() -> Vec<PathBuf> {
    powershell_profiles()
        .into_iter()
        .filter(|p| std::fs::read_to_string(p).is_ok_and(|t| t.contains(ALIAS_BEGIN)))
        .collect()
}

/// The PowerShell 7 and Windows PowerShell 5.1 profiles; older versions only wrote these, and
/// only on Windows.
fn powershell_profiles() -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let Some(docs) = dirs::document_dir() else {
        return Vec::new();
    };
    ["PowerShell", "WindowsPowerShell"]
        .iter()
        .map(|shell| docs.join(shell).join("Microsoft.PowerShell_profile.ps1"))
        .collect()
}

/// `existing` without the marked block and the blank line written before it, or `None` when
/// there is no block.
fn remove_block(existing: &str) -> Option<String> {
    let start = existing.find(ALIAS_BEGIN)?;
    let end = start + existing[start..].find(ALIAS_END)? + ALIAS_END.len();
    let after = &existing[end..];
    let after = after
        .strip_prefix("\r\n")
        .or_else(|| after.strip_prefix('\n'))
        .unwrap_or(after);
    let before = &existing[..start];
    let before = before
        .strip_suffix("\r\n\r\n")
        .map(|b| format!("{b}\r\n"))
        .or_else(|| before.strip_suffix("\n\n").map(|b| format!("{b}\n")))
        .unwrap_or_else(|| before.to_string());
    Some(format!("{before}{after}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewriter_respects_boundaries() {
        let r = PathRewriter::new(
            Path::new(r"C:\Users\x\.claude"),
            Path::new(r"C:\Users\x\.claude-rotate"),
        );
        let text = r#"{"a":"C:\\Users\\x\\.claude\\hooks\\h.ps1","b":"C:\\Users\\x\\.claude-alt\\x","c":"c:/users/x/.claude/plugins","d":"C:\\Users\\x\\.claude"}"#;
        let out = r.apply(text);
        assert!(out.contains(r#""a":"C:\\Users\\x\\.claude-rotate\\hooks\\h.ps1""#));
        assert!(out.contains(r#""b":"C:\\Users\\x\\.claude-alt\\x""#));
        assert!(out.contains(r#""c":"C:/Users/x/.claude-rotate/plugins""#));
        assert!(out.contains(r#""d":"C:\\Users\\x\\.claude-rotate""#));
    }

    /// Claude Code may run statusline and hook commands through any of these shells, so the
    /// generated command must start a program in every one of them, even from a path with spaces.
    #[cfg(windows)]
    #[test]
    fn command_path_runs_in_every_shell() {
        let dir = tempfile::tempdir().unwrap();
        let spaced = dir.path().join("Program Files Like").join("bin");
        std::fs::create_dir_all(&spaced).unwrap();
        let exe = spaced.join("probe tool.exe");
        std::fs::copy(r"C:\Windows\System32\where.exe", &exe).unwrap();

        // No `/flags`: Git Bash rewrites arguments that start with `/` into Windows paths.
        let command = format!("{} cmd", command_path(&exe));
        assert!(
            !command.starts_with('"'),
            "unquoted when 8.3 names exist: {command}"
        );

        let shells: [(&str, &[&str]); 4] = [
            ("pwsh", &["-NoProfile", "-Command"]),
            ("powershell", &["-NoProfile", "-Command"]),
            ("cmd", &["/D", "/C"]),
            ("bash", &["-c"]),
        ];
        let mut ran = 0;
        for (shell, args) in shells {
            let Ok(found) = which::which(shell) else {
                continue;
            };
            // System32\bash.exe is the WSL launcher, which runs Linux; Claude Code uses Git Bash.
            if shell == "bash" && found.to_string_lossy().to_lowercase().contains("system32") {
                continue;
            }
            let status = std::process::Command::new(found)
                .args(args)
                .arg(&command)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "{shell} could not run: {command}");
            ran += 1;
        }
        assert!(
            ran >= 2,
            "at least cmd and Windows PowerShell exist on Windows"
        );
    }

    /// On Unix, Claude Code runs the commands through a POSIX shell (and users run zsh or bash),
    /// so a path with spaces and quotes must still start the program in each of them.
    #[cfg(unix)]
    #[test]
    fn command_path_runs_in_every_shell() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let spaced = dir.path().join("Program Files Like").join("it's bin");
        std::fs::create_dir_all(&spaced).unwrap();
        let exe = spaced.join("probe tool");
        std::fs::write(&exe, "#!/bin/sh\n[ \"$1\" = cmd ] || exit 1\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let command = format!("{} cmd", command_path(&exe));
        let mut ran = 0;
        for shell in ["sh", "bash", "zsh", "dash"] {
            let Ok(found) = which::which(shell) else {
                continue;
            };
            let status = std::process::Command::new(found)
                .args(["-c", &command])
                .status()
                .unwrap();
            assert!(status.success(), "{shell} could not run: {command}");
            ran += 1;
        }
        assert!(ran >= 1, "sh exists on every Unix");
        assert_eq!(
            command_path(Path::new("/usr/local/bin/cc-rotate-ctl")),
            "/usr/local/bin/cc-rotate-ctl"
        );
    }

    #[test]
    fn sh_quote_only_when_needed() {
        assert_eq!(sh_quote("/home/x/.claude-rotate"), "/home/x/.claude-rotate");
        assert_eq!(sh_quote("/a b/c"), "'/a b/c'");
        assert_eq!(sh_quote("/it's"), r"'/it'\''s'");
        assert_eq!(sh_quote("~/x"), "'~/x'");
        assert_eq!(sh_quote(""), "''");
    }

    #[test]
    fn old_powershell_function_is_removed_cleanly() {
        let block = "# >>> cc-rotate >>>\n# Managed\nfunction cc-rotate { claude @args }\n# <<< cc-rotate <<<\n";
        assert_eq!(
            remove_block(&format!("Set-Alias x y\n\n{block}")).as_deref(),
            Some("Set-Alias x y\n")
        );
        assert_eq!(
            remove_block(&format!("a\r\n\r\n{}b\r\n", block.replace('\n', "\r\n"))).as_deref(),
            Some("a\r\nb\r\n")
        );
        assert_eq!(remove_block(block).as_deref(), Some(""));
        assert_eq!(remove_block("Set-Alias x y\n"), None);
    }

    /// The SessionStart hook joins herdr's (and the user's) hooks, and rebuilding from a template
    /// that already has cc-rotate's hooks (or an older version of them) leaves exactly one of each.
    #[test]
    fn session_start_hook_is_added_once_beside_herdr() {
        let root = tempfile::tempdir().unwrap();
        let template = root.path().join("tpl");
        let profile = root.path().join("rot");
        std::fs::create_dir_all(&template).unwrap();
        let herdr_group = json!({
            "matcher": "^(startup|resume|clear|compact|fork)$",
            "hooks": [{
                "type": "command",
                "command": "powershell -NoProfile -ExecutionPolicy Bypass -File \"C:\\x\\.claude\\hooks\\herdr-agent-state.ps1\" session",
                "timeout": 10
            }]
        });
        let user_group =
            json!({"matcher": "startup", "hooks": [{"type": "command", "command": "echo hi"}]});
        let stale_ctl = json!({"hooks": [{"type": "command", "command": "/old/cc-rotate-ctl hook session-start", "timeout": 5}]});
        std::fs::write(
            template.join("settings.json"),
            json!({"hooks": {"SessionStart": [herdr_group, user_group, stale_ctl]}}).to_string(),
        )
        .unwrap();
        let ctl = if cfg!(windows) {
            r"C:\bin\cc-rotate-ctl.exe"
        } else {
            "/opt/bin/cc-rotate-ctl"
        };
        let ctl_cmd = command_path(Path::new(ctl));
        let rewrite = PathRewriter::new(&template, &profile);

        let (first, _) = build_settings(&template, &rewrite, Path::new(ctl)).unwrap();
        let expected_ctl = json!({
            "matcher": herdr::SESSION_START_MATCHER,
            "hooks": [{"type": "command", "command": format!("{ctl_cmd} hook session-start"), "timeout": 10}]
        });
        assert_eq!(
            first["hooks"]["SessionStart"],
            json!([herdr_group, user_group, expected_ctl])
        );
        assert!(herdr::session_start_hook_installed(&first));
        assert_eq!(first["hooks"]["StopFailure"].as_array().unwrap().len(), 1);
        assert!(stop_failure_hook_current(&first));
        // The StopFailure hook as releases before section 21 wrote it.
        let old = json!({"hooks": {"StopFailure": [{"hooks": [
            {"type": "command", "command": format!("{ctl_cmd} hook stop-failure"), "timeout": 60}
        ]}]}});
        assert!(!stop_failure_hook_current(&old));

        // Rebuilding from settings that already carry cc-rotate's hooks changes nothing.
        std::fs::write(template.join("settings.json"), first.to_string()).unwrap();
        let (second, _) = build_settings(&template, &rewrite, Path::new(ctl)).unwrap();
        assert_eq!(second, first);
    }

    #[test]
    fn the_account_dialog_is_turned_off_unless_the_user_set_it() {
        let root = tempfile::tempdir().unwrap();
        let (template, profile) = (root.path().join("t"), root.path().join("p"));
        std::fs::create_dir_all(&template).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        let ctl = Path::new("/opt/bin/cc-rotate-ctl");
        std::fs::write(
            template.join("settings.json"),
            json!({"env": {"FOO": "bar"}}).to_string(),
        )
        .unwrap();
        let rewrite = PathRewriter::new(&template, &profile);
        let (built, _) = build_settings(&template, &rewrite, ctl).unwrap();
        assert_eq!(built["env"], json!({"FOO": "bar", ACCOUNT_DIALOG_OFF: "1"}));
        assert!(account_dialog_set(&built));

        // An upgrade adds it to a profile set up before, once.
        let read = || -> Value {
            serde_json::from_str(&std::fs::read_to_string(profile.join("settings.json")).unwrap())
                .unwrap()
        };
        let mut old = built.clone();
        old.as_object_mut().unwrap().remove("env");
        assert!(!account_dialog_set(&old));
        std::fs::write(profile.join("settings.json"), old.to_string()).unwrap();
        assert!(update_hooks(&profile, ctl).unwrap());
        assert_eq!(read()["env"], json!({ACCOUNT_DIALOG_OFF: "1"}));
        assert!(
            !update_hooks(&profile, ctl).unwrap(),
            "a second upgrade changes nothing"
        );

        // A value the user chose stays.
        old["env"] = json!({ACCOUNT_DIALOG_OFF: "0"});
        std::fs::write(profile.join("settings.json"), old.to_string()).unwrap();
        assert!(!update_hooks(&profile, ctl).unwrap());
        assert_eq!(read()["env"], json!({ACCOUNT_DIALOG_OFF: "0"}));
    }

    #[test]
    fn setup_builds_profile() {
        let root = tempfile::tempdir().unwrap();
        let template = root.path().join("tpl");
        std::fs::create_dir_all(template.join("hooks")).unwrap();
        std::fs::write(template.join("hooks").join("h.ps1"), "x").unwrap();
        std::fs::write(template.join("CLAUDE.md"), "rules").unwrap();
        std::fs::write(
            template.join(".credentials.json"),
            r#"{"claudeAiOauth":{"refreshToken":"secret"}}"#,
        )
        .unwrap();
        let tpl = dunce::canonicalize(&template).unwrap();
        let hook_path = tpl
            .join("hooks")
            .join("h.ps1")
            .display()
            .to_string()
            .replace('\\', "\\\\");
        std::fs::write(
            template.join("settings.json"),
            format!(
                r#"{{"model":"opus","statusLine":{{"type":"command","command":"node status.js"}},"hooks":{{"SessionStart":[{{"hooks":[{{"type":"command","command":"pwsh {hook_path}"}}]}}]}}}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            template.join(".claude.json"),
            r#"{"hasCompletedOnboarding":true,"oauthAccount":{"accountUuid":"u"},
                "mcpServers":{"docs":{"type":"http","url":"https://example.test/mcp"},"local":{"command":"node","args":["s.js"]}},
                "projects":{"C:/p":{"hasTrustDialogAccepted":true,"history":[1],"mcpServers":{"proj":{"command":"x"}},"enabledMcpjsonServers":[]}}}"#,
        )
        .unwrap();

        let store = Store::open_in_memory().unwrap();
        let profile = root.path().join("rot");
        let (ctl, ctl_cmd) = if cfg!(windows) {
            (r"C:\bin\cc-rotate-ctl.exe", "C:/bin/cc-rotate-ctl.exe")
        } else {
            ("/opt/bin/cc-rotate-ctl", "/opt/bin/cc-rotate-ctl")
        };
        let report = run(
            &store,
            &SetupOptions {
                template: template.clone(),
                profile: profile.clone(),
                ctl_path: PathBuf::from(ctl),
                force: false,
                remove_alias: false,
            },
        )
        .unwrap();

        assert_eq!(
            report.statusline_downstream.as_deref(),
            Some("node status.js")
        );
        assert!(!profile.join(".credentials.json").exists());
        assert!(profile.join("hooks").join("h.ps1").is_file());
        let settings: Value =
            serde_json::from_str(&std::fs::read_to_string(profile.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings["model"], "opus");
        assert_eq!(
            settings["statusLine"]["command"],
            format!("{ctl_cmd} statusline")
        );
        assert_eq!(settings["statusLine"]["refreshInterval"], 30);
        let hook = settings["hooks"]["SessionStart"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(hook.contains("rot"), "hook path rewritten: {hook}");
        assert_eq!(
            settings["hooks"]["StopFailure"][0]["hooks"][0]["command"],
            format!("{ctl_cmd} hook stop-failure")
        );
        assert_eq!(
            settings["hooks"]["SessionStart"][1]["hooks"][0]["command"],
            format!("{ctl_cmd} hook session-start")
        );
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(profile.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(config["hasCompletedOnboarding"], true);
        assert!(config.get("oauthAccount").is_none());
        assert_eq!(
            config["mcpServers"],
            json!({"docs":{"type":"http","url":"https://example.test/mcp"},"local":{"command":"node","args":["s.js"]}})
        );
        assert_eq!(report.mcp_servers, vec!["docs", "local"]);
        assert_eq!(
            config["projects"]["C:/p"],
            json!({"hasTrustDialogAccepted": true, "mcpServers": {"proj": {"command": "x"}}})
        );

        // Re-running with --force merges: values already in the profile win, new servers are added,
        // and keys Claude Code wrote meanwhile survive.
        let mut edited = config.clone();
        edited["mcpServers"]["docs"] = json!({"type":"http","url":"https://changed.test/mcp"});
        edited["numStartups"] = json!(4);
        std::fs::write(profile.join(".claude.json"), edited.to_string()).unwrap();
        let again = run(
            &store,
            &SetupOptions {
                template: template.clone(),
                profile: profile.clone(),
                ctl_path: PathBuf::from(ctl),
                force: true,
                remove_alias: false,
            },
        )
        .unwrap();
        assert!(again.mcp_servers.is_empty());
        let rebuilt: Value =
            serde_json::from_str(&std::fs::read_to_string(profile.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(rebuilt["hooks"], settings["hooks"], "--force is idempotent");
        let merged: Value =
            serde_json::from_str(&std::fs::read_to_string(profile.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(
            merged["mcpServers"]["docs"]["url"],
            "https://changed.test/mcp"
        );
        assert_eq!(merged["numStartups"], 4);
        assert_eq!(
            store.settings().unwrap().statusline_downstream.as_deref(),
            Some("node status.js")
        );

        assert!(
            run(
                &store,
                &SetupOptions {
                    template,
                    profile,
                    ctl_path: PathBuf::from("x"),
                    force: false,
                    remove_alias: false
                }
            )
            .is_err()
        );
    }

    /// The `Stop` hook marks woken desktop sessions resumed (spec section 24.3): added once,
    /// beside the user's own Stop hooks.
    #[test]
    fn setup_adds_the_stop_hook_once() {
        let root = tempfile::tempdir().unwrap();
        let user_stop = json!({"hooks": [{"type": "command", "command": "say done"}]});
        std::fs::write(
            root.path().join("settings.json"),
            json!({"hooks": {"Stop": [user_stop.clone()]}}).to_string(),
        )
        .unwrap();
        let ctl = root.path().join("cc-rotate-ctl");
        assert!(update_hooks(root.path(), &ctl).unwrap());
        assert!(!update_hooks(root.path(), &ctl).unwrap());
        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(root.path().join("settings.json")).unwrap(),
        )
        .unwrap();
        let stop = settings["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2, "{stop:#?}");
        assert_eq!(stop[0], user_stop);
        let command = stop[1]["hooks"][0]["command"].as_str().unwrap();
        assert!(command.ends_with("cc-rotate-ctl hook stop"), "{command}");
        assert!(stop_hook_present(&settings));
        assert!(!stop_hook_present(&json!({"hooks": {"Stop": [user_stop]}})));
    }

    #[test]
    fn recognizes_ctl_commands_and_hook_groups() {
        for ours in [
            "cc-rotate-ctl statusline",
            "/opt/bin/cc-rotate-ctl hook stop-failure",
            "'/Users/a b/cc-rotate-ctl' hook session-start",
            "\"C:/Users/a b/cc-rotate-ctl.exe\" statusline",
            "FOO=1 cc-rotate-ctl statusline",
        ] {
            assert!(command_runs_ctl(ours), "{ours}");
        }
        for other in [
            "node status.js",
            "echo hi",
            "powershell -File \"C:\\x\\herdr-agent-state.ps1\" session",
        ] {
            assert!(!command_runs_ctl(other), "{other}");
        }
        let ours = json!({"hooks": [{"type": "command", "command": "/bin/cc-rotate-ctl hook stop-failure"}]});
        let other = json!({"hooks": [{"type": "command", "command": "echo hi"}]});
        assert!(hook_group_runs_ctl(&ours));
        assert!(!hook_group_runs_ctl(&other));
    }

    /// Setup writes the 8.3 short form (`CC-ROT~1.EXE`) when the install folder has spaces:
    /// upgrades must replace those hooks rather than duplicating them, and a template's own
    /// status line must not become downstream.
    #[cfg(windows)]
    #[test]
    fn short_path_hooks_are_replaced_and_recognized() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("Matt Marcin").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ctl = bin.join("cc-rotate-ctl.exe");
        std::fs::write(&ctl, "").unwrap();
        let Some(short) = short_path(&ctl) else {
            // This volume keeps no short names.
            return;
        };
        let short_cmd = paths::forward_slashes(&short);
        assert!(
            !short_cmd.contains("cc-rotate-ctl"),
            "expected an 8.3 short name: {short_cmd}"
        );

        let template = root.path().join("tpl");
        let profile = root.path().join("rot");
        std::fs::create_dir_all(&template).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        let user_group =
            json!({"matcher": "startup", "hooks": [{"type": "command", "command": "echo hi"}]});
        let old_stop = json!({"matcher": "rate_limit", "hooks": [
            {"type": "command", "command": format!("{short_cmd} hook stop-failure"), "timeout": 60}
        ]});
        let old_start = json!({"matcher": herdr::SESSION_START_MATCHER, "hooks": [
            {"type": "command", "command": format!("{short_cmd} hook session-start"), "timeout": 5}
        ]});
        let existing = json!({
            "statusLine": {"type": "command", "command": format!("{short_cmd} statusline")},
            "hooks": {
                "StopFailure": [old_stop],
                "SessionStart": [user_group, old_start]
            }
        });
        std::fs::write(template.join("settings.json"), existing.to_string()).unwrap();

        let rewrite = PathRewriter::new(&template, &profile);
        let (built, downstream) = build_settings(&template, &rewrite, &ctl).unwrap();
        assert_eq!(
            downstream, None,
            "a short-path cc-rotate-ctl status line must not become downstream"
        );
        assert_eq!(built["hooks"]["StopFailure"].as_array().unwrap().len(), 1);
        assert_eq!(built["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
        assert!(stop_failure_hook_current(&built));
        assert!(herdr::session_start_hook_installed(&built));

        // Upgrading an existing profile replaces the old short-path hooks in place.
        std::fs::write(profile.join("settings.json"), existing.to_string()).unwrap();
        assert!(update_hooks(&profile, &ctl).unwrap());
        let updated: Value =
            serde_json::from_str(&std::fs::read_to_string(profile.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(updated["hooks"]["StopFailure"].as_array().unwrap().len(), 1);
        assert_eq!(
            updated["hooks"]["SessionStart"].as_array().unwrap().len(),
            2
        );
        assert!(stop_failure_hook_current(&updated));
        assert!(herdr::session_start_hook_installed(&updated));
        assert!(
            !update_hooks(&profile, &ctl).unwrap(),
            "a second upgrade changes nothing"
        );
    }
}
