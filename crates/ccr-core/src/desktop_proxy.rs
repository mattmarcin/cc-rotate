//! Desktop sessions on the pool through the local proxy, for a Claude desktop app that starts its
//! Code sessions without cc-rotate's launcher (spec finding F38).
//!
//! Such a session runs in the app's own profile with the app's login, and Claude Code takes no
//! address or login for it from settings. It does take a proxy and a certificate authority from
//! the profile's own `settings.json` (F39), so cc-rotate names its local proxy there, with a
//! certificate authority that can vouch for `api.anthropic.com` only. The local proxy answers
//! for that one host, puts the pool account's login on model requests, and passes everything
//! else on untouched (`ccr-relay`).
//!
//! The design is in `docs/specs/2026-10-24-cc-rotate.md`, section 24.7.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value};

use crate::relay::RelayConfig;

/// The one host the local proxy answers for itself.
pub const HOST: &str = "api.anthropic.com";

/// The variables in the app profile's `settings.json` that send a session through the proxy.
pub const ENV_PROXY: &str = "HTTPS_PROXY";
pub const ENV_CA: &str = "NODE_EXTRA_CA_CERTS";

/// The user name in the proxy's address; the password is the relay's secret.
pub const PROXY_USER: &str = "ccr";

/// How many years the proxy's certificate is good for.
const YEARS: i32 = 5;

/// The proxy's certificate files, all in cc-rotate's data folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    /// The certificate authority sessions trust: public, named in `settings.json`.
    pub ca: PathBuf,
    /// The certificate the proxy shows for `api.anthropic.com`.
    pub cert: PathBuf,
    /// That certificate's private key, readable by the owner alone.
    pub key: PathBuf,
}

pub fn files(data_dir: &Path) -> Files {
    Files {
        ca: data_dir.join("proxy-ca.pem"),
        cert: data_dir.join("proxy-cert.pem"),
        key: data_dir.join("proxy-key.pem"),
    }
}

/// A new certificate authority and the one certificate it signed, as PEM text.
pub struct Generated {
    pub ca_pem: String,
    pub cert_pem: String,
    pub key_pem: String,
}

/// Make a certificate authority limited to `api.anthropic.com` and a certificate for that host.
///
/// The authority's private key is dropped here and never written: once this returns, nothing can
/// sign another certificate that sessions would trust.
pub fn generate() -> Result<Generated> {
    use chrono::Datelike;
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
        GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose, NameConstraints,
    };
    let today = chrono::Utc::now().date_naive();
    let yesterday = today.pred_opt().unwrap_or(today);
    let from = rcgen::date_time_ymd(
        yesterday.year(),
        yesterday.month() as u8,
        yesterday.day() as u8,
    );
    // The 28th exists in every month.
    let until = rcgen::date_time_ymd(
        today.year() + YEARS,
        today.month() as u8,
        today.day().min(28) as u8,
    );

    let mut ca = CertificateParams::new(Vec::<String>::new())?;
    let mut name = DistinguishedName::new();
    name.push(
        DnType::CommonName,
        "cc-rotate local proxy (this computer only)",
    );
    ca.distinguished_name = name;
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    ca.name_constraints = Some(NameConstraints {
        permitted_subtrees: vec![GeneralSubtree::DnsName(HOST.to_string())],
        excluded_subtrees: Vec::new(),
    });
    ca.not_before = from;
    ca.not_after = until;
    let ca_key = KeyPair::generate()?;
    let ca_cert = ca.self_signed(&ca_key)?;
    let issuer = Issuer::new(ca, ca_key);

    let mut leaf = CertificateParams::new(vec![HOST.to_string()])?;
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, HOST);
    leaf.distinguished_name = name;
    leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf.not_before = from;
    leaf.not_after = until;
    let leaf_key = KeyPair::generate()?;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer)?;
    Ok(Generated {
        ca_pem: ca_cert.pem(),
        cert_pem: leaf_cert.pem(),
        key_pem: leaf_key.serialize_pem(),
    })
}

/// Write the three files, the key for the owner alone. The key goes first and the authority
/// last, so a session never trusts an authority whose certificate the proxy cannot show.
pub fn write_files(files: &Files, generated: &Generated) -> Result<()> {
    let dir = files.key.parent().context("the data folder has no path")?;
    crate::secret::create_private_dir(dir)?;
    let private = |path: &Path, text: &str| -> Result<()> {
        let tmp = dir.join(format!(".proxy.{}.tmp", uuid::Uuid::new_v4().simple()));
        crate::credfile::write_new_private(&tmp, text.as_bytes())
            .with_context(|| format!("creating {}", tmp.display()))?;
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("writing {}", path.display()));
        }
        Ok(())
    };
    private(&files.key, &generated.key_pem)?;
    private(&files.cert, &generated.cert_pem)?;
    crate::credfile::atomic_write(&files.ca, generated.ca_pem.as_bytes())
        .with_context(|| format!("writing {}", files.ca.display()))
}

/// Whether all three files are there.
pub fn files_present(files: &Files) -> bool {
    [&files.ca, &files.cert, &files.key]
        .iter()
        .all(|p| p.is_file())
}

/// The proxy's address as a session's `HTTPS_PROXY`: the relay's port, with its secret as the
/// password, which Claude Code sends when the proxy asks for it.
pub fn proxy_url(cfg: &RelayConfig) -> String {
    format!("http://{PROXY_USER}:{}@127.0.0.1:{}", cfg.secret, cfg.port)
}

/// Whether `value` is an address of a cc-rotate local proxy, whichever port and secret.
pub fn is_proxy_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix(&format!("http://{PROXY_USER}:")) else {
        return false;
    };
    let Some((secret, at)) = rest.split_once("@127.0.0.1:") else {
        return false;
    };
    let port = at.trim_end_matches('/');
    !secret.is_empty()
        && secret.bytes().all(|b| b.is_ascii_hexdigit())
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
}

/// What the app profile's `settings.json` says about the proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Neither variable is set.
    Off,
    /// Both name this cc-rotate's proxy and certificate authority.
    On,
    /// They name a cc-rotate proxy, but not the one `relay.json` and the data folder describe
    /// (another port or secret, or the authority's file elsewhere): turning it on again fixes it.
    Stale,
    /// `HTTPS_PROXY` or `NODE_EXTRA_CA_CERTS` is set to something that is not cc-rotate's.
    Foreign(String),
    /// The file is not a JSON object.
    Unreadable(String),
}

fn env_of(settings: &Value) -> Option<&Map<String, Value>> {
    settings.get("env").and_then(Value::as_object)
}

/// The value of `name` in an `env` object, whatever its letter case: Claude Code reads proxy
/// variables in either.
fn env_entry<'a>(env: &'a Map<String, Value>, name: &str) -> Option<(&'a String, &'a Value)> {
    env.iter().find(|(k, _)| k.eq_ignore_ascii_case(name))
}

fn same_file(a: &str, b: &Path) -> bool {
    let norm = |s: &str| s.replace('\\', "/").trim_end_matches('/').to_string();
    let (a, b) = (norm(a), norm(&b.to_string_lossy()));
    if cfg!(windows) {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

/// Read `settings.json`'s text (`None` when the file does not exist).
pub fn state(text: Option<&str>, cfg: Option<&RelayConfig>, files: &Files) -> State {
    let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
        return State::Off;
    };
    let settings: Value = match serde_json::from_str(text) {
        Ok(v @ Value::Object(_)) => v,
        Ok(_) => return State::Unreadable("it is not a JSON object".into()),
        Err(e) => return State::Unreadable(e.to_string()),
    };
    let Some(env) = env_of(&settings) else {
        return State::Off;
    };
    let proxy = env_entry(env, ENV_PROXY).map(|(_, v)| v);
    let ca = env_entry(env, ENV_CA).map(|(_, v)| v);
    let ours_proxy = proxy.and_then(Value::as_str).is_some_and(is_proxy_url);
    match (proxy, ca) {
        (None, None) => State::Off,
        (Some(_), _) if !ours_proxy => State::Foreign(ENV_PROXY.into()),
        (None, Some(_)) => State::Foreign(ENV_CA.into()),
        (Some(p), ca) => {
            let current = cfg.is_some_and(|c| p.as_str() == Some(proxy_url(c).as_str()))
                && ca
                    .and_then(Value::as_str)
                    .is_some_and(|c| same_file(c, &files.ca));
            if current { State::On } else { State::Stale }
        }
    }
}

/// `settings.json`'s text with both variables set, everything else as it was.
/// Refuses when either is set to something that is not cc-rotate's: the local proxy sends
/// requests straight to Anthropic, not through another proxy, and one file names one authority.
pub fn with_proxy(text: Option<&str>, cfg: &RelayConfig, files: &Files) -> Result<String> {
    let mut settings = parse(text)?;
    match state(text, Some(cfg), files) {
        State::Foreign(name) => bail!(
            "the settings already set {name} to something else; the local proxy cannot be added on top of it"
        ),
        State::Unreadable(why) => bail!("the settings cannot be read: {why}"),
        State::Off | State::On | State::Stale => {}
    }
    let env = settings
        .entry("env")
        .or_insert_with(|| Value::Object(Map::new()));
    let env = env
        .as_object_mut()
        .ok_or_else(|| anyhow!("the settings' \"env\" is not an object"))?;
    remove_ours(env);
    env.insert(ENV_PROXY.into(), Value::String(proxy_url(cfg)));
    env.insert(
        ENV_CA.into(),
        Value::String(crate::paths::forward_slashes(&files.ca)),
    );
    Ok(serde_json::to_string_pretty(&Value::Object(settings))? + "\n")
}

/// `settings.json`'s text without cc-rotate's two variables; `None` when there is nothing of
/// cc-rotate's to remove. A proxy or authority that is someone else's stays.
pub fn without_proxy(text: Option<&str>) -> Result<Option<String>> {
    let mut settings = parse(text)?;
    let Some(env) = settings.get_mut("env").and_then(Value::as_object_mut) else {
        return Ok(None);
    };
    if !remove_ours(env) {
        return Ok(None);
    }
    if env.is_empty() {
        settings.remove("env");
    }
    Ok(Some(
        serde_json::to_string_pretty(&Value::Object(settings))? + "\n",
    ))
}

fn parse(text: Option<&str>) -> Result<Map<String, Value>> {
    match text.filter(|t| !t.trim().is_empty()) {
        None => Ok(Map::new()),
        Some(text) => {
            match serde_json::from_str(text).context("the settings are not valid JSON")? {
                Value::Object(map) => Ok(map),
                _ => bail!("the settings are not a JSON object"),
            }
        }
    }
}

/// Remove a cc-rotate proxy address and, with it, the authority it came with.
fn remove_ours(env: &mut Map<String, Value>) -> bool {
    let ours: Vec<String> = env
        .iter()
        .filter(|(k, v)| k.eq_ignore_ascii_case(ENV_PROXY) && v.as_str().is_some_and(is_proxy_url))
        .map(|(k, _)| k.clone())
        .collect();
    if ours.is_empty() {
        return false;
    }
    for key in ours {
        env.shift_remove(&key);
    }
    let ca: Vec<String> = env
        .iter()
        .filter(|(k, v)| {
            k.eq_ignore_ascii_case(ENV_CA)
                && v.as_str()
                    .is_some_and(|p| p.replace('\\', "/").ends_with("/proxy-ca.pem"))
        })
        .map(|(k, _)| k.clone())
        .collect();
    for key in ca {
        env.shift_remove(&key);
    }
    true
}

/// The `settings.json` of the profile the desktop app starts its sessions in: `~/.claude`.
pub fn app_settings_file(home: &Path) -> PathBuf {
    home.join(".claude").join("settings.json")
}

/// `app_settings_file` for this user, or the `settings.json` in `CC_ROTATE_APP_PROFILE` when
/// that names another profile (tests use a scratch one).
pub fn default_app_settings_file() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("CC_ROTATE_APP_PROFILE").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir).join("settings.json"));
    }
    Ok(app_settings_file(&crate::paths::home_dir()?))
}

/// `turn_off`, but only when `settings` names the proxy of the cc-rotate whose data folder is
/// `data_dir`: another install's proxy (a test's, say) is not this one's to remove.
pub fn turn_off_if_ours(settings: &Path, data_dir: &Path) -> Result<bool> {
    match read_state(settings, data_dir) {
        State::On => turn_off(settings),
        _ => Ok(false),
    }
}

fn read_text(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// The proxy's state as the settings file at `settings` and the data folder describe it.
pub fn read_state(settings: &Path, data_dir: &Path) -> State {
    let cfg = RelayConfig::read(&data_dir.join("relay.json"))
        .ok()
        .flatten();
    match read_text(settings) {
        Ok(text) => state(text.as_deref(), cfg.as_ref(), &files(data_dir)),
        Err(e) => State::Unreadable(format!("{e:#}")),
    }
}

/// Turn the proxy on: make the certificate files unless they are there, then name the proxy and
/// its authority in `settings`. A copy of the settings as they were is kept beside the file.
pub fn turn_on(settings: &Path, data_dir: &Path, cfg: &RelayConfig) -> Result<()> {
    let files = files(data_dir);
    let text = read_text(settings)?;
    // Before anything is written: a refusal leaves no files behind.
    let new = with_proxy(text.as_deref(), cfg, &files)?;
    if !files_present(&files) {
        write_files(
            &files,
            &generate().context("making the proxy's certificate")?,
        )?;
    }
    if text.as_deref() == Some(new.as_str()) {
        return Ok(());
    }
    write_settings(settings, text.as_deref(), &new)
}

/// Turn the proxy off: take cc-rotate's two variables out of `settings`. The certificate files
/// stay, since a session started before still trusts the authority and may still use the proxy.
/// Says whether anything changed.
pub fn turn_off(settings: &Path) -> Result<bool> {
    let text = read_text(settings)?;
    let Some(new) = without_proxy(text.as_deref())? else {
        return Ok(false);
    };
    write_settings(settings, text.as_deref(), &new)?;
    Ok(true)
}

fn write_settings(settings: &Path, old: Option<&str>, new: &str) -> Result<()> {
    if let Some(dir) = settings.parent() {
        // The settings carry the proxy's secret: a folder made here is the owner's alone.
        crate::secret::create_private_dir(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    if let Some(old) = old {
        let mut backup = settings.as_os_str().to_owned();
        backup.push(".before-cc-rotate-proxy");
        let backup = PathBuf::from(backup);
        crate::credfile::atomic_write(&backup, old.as_bytes())
            .with_context(|| format!("writing {}", backup.display()))?;
    }
    crate::credfile::atomic_write(settings, new.as_bytes())
        .with_context(|| format!("writing {}", settings.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> RelayConfig {
        RelayConfig {
            port: 50123,
            secret: "ab".repeat(32),
        }
    }

    fn here() -> Files {
        files(Path::new("/data"))
    }

    #[test]
    fn proxy_url_is_recognized() {
        let url = proxy_url(&cfg());
        assert_eq!(
            url,
            format!("http://ccr:{}@127.0.0.1:50123", "ab".repeat(32))
        );
        assert!(is_proxy_url(&url));
        assert!(is_proxy_url(&format!("{url}/")));
        assert!(!is_proxy_url("http://127.0.0.1:50123"));
        assert!(!is_proxy_url("http://ccr:zz@127.0.0.1:50123"));
        assert!(!is_proxy_url("http://ccr:abcd@proxy.example.com:8080"));
        assert!(!is_proxy_url("http://ccr:abcd@127.0.0.1:"));
    }

    #[test]
    fn on_keeps_everything_else_and_off_restores_it() {
        let before = r#"{"model":"opus","env":{"FOO":"1"},"hooks":{}}"#;
        let on = with_proxy(Some(before), &cfg(), &here()).unwrap();
        let v: Value = serde_json::from_str(&on).unwrap();
        assert_eq!(v["model"], "opus");
        assert_eq!(v["env"]["FOO"], "1");
        assert_eq!(v["env"][ENV_PROXY], proxy_url(&cfg()));
        assert_eq!(v["env"][ENV_CA], "/data/proxy-ca.pem");
        assert_eq!(state(Some(&on), Some(&cfg()), &here()), State::On);

        let off = without_proxy(Some(&on)).unwrap().unwrap();
        let back: Value = serde_json::from_str(&off).unwrap();
        assert_eq!(back, serde_json::from_str::<Value>(before).unwrap());
        assert_eq!(state(Some(&off), Some(&cfg()), &here()), State::Off);
        assert_eq!(without_proxy(Some(&off)).unwrap(), None);
    }

    #[test]
    fn on_from_no_file_and_off_drops_the_empty_env() {
        let on = with_proxy(None, &cfg(), &here()).unwrap();
        assert_eq!(state(Some(&on), Some(&cfg()), &here()), State::On);
        let off = without_proxy(Some(&on)).unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&off).unwrap(),
            serde_json::json!({})
        );
    }

    #[test]
    fn on_again_replaces_an_older_proxy_address() {
        let old = RelayConfig {
            port: 50001,
            secret: "cd".repeat(32),
        };
        let on = with_proxy(None, &old, &here()).unwrap();
        assert_eq!(state(Some(&on), Some(&cfg()), &here()), State::Stale);
        let again = with_proxy(Some(&on), &cfg(), &here()).unwrap();
        assert_eq!(state(Some(&again), Some(&cfg()), &here()), State::On);
        assert_eq!(again.matches("127.0.0.1").count(), 1);
    }

    #[test]
    fn someone_elses_proxy_or_authority_is_left_alone() {
        for text in [
            r#"{"env":{"HTTPS_PROXY":"http://proxy.corp:8080"}}"#,
            r#"{"env":{"https_proxy":"http://proxy.corp:8080"}}"#,
            r#"{"env":{"NODE_EXTRA_CA_CERTS":"/etc/corp.pem"}}"#,
        ] {
            assert!(matches!(
                state(Some(text), Some(&cfg()), &here()),
                State::Foreign(_)
            ));
            assert!(with_proxy(Some(text), &cfg(), &here()).is_err());
            assert_eq!(without_proxy(Some(text)).unwrap(), None);
        }
    }

    #[test]
    fn settings_that_are_not_an_object_are_refused() {
        assert!(matches!(
            state(Some("[1]"), Some(&cfg()), &here()),
            State::Unreadable(_)
        ));
        assert!(with_proxy(Some("{nope"), &cfg(), &here()).is_err());
        assert!(without_proxy(Some("[1]")).is_err());
    }

    #[test]
    fn the_authority_can_vouch_for_one_host_only() {
        let g = generate().unwrap();
        assert!(g.ca_pem.contains("BEGIN CERTIFICATE"));
        assert!(g.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(g.key_pem.contains("PRIVATE KEY"));
        assert_ne!(g.ca_pem, g.cert_pem);
    }

    #[test]
    fn turn_on_and_off_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let settings = dir.path().join("profile").join("settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, r#"{"model":"opus"}"#).unwrap();

        turn_on(&settings, &data, &cfg()).unwrap();
        assert!(files_present(&files(&data)));
        let text = std::fs::read_to_string(&settings).unwrap();
        assert_eq!(state(Some(&text), Some(&cfg()), &files(&data)), State::On);
        let backup = dir
            .path()
            .join("profile")
            .join("settings.json.before-cc-rotate-proxy");
        assert_eq!(
            std::fs::read_to_string(backup).unwrap(),
            r#"{"model":"opus"}"#
        );

        // Again: the same certificate, the same settings.
        let key = std::fs::read(files(&data).key).unwrap();
        turn_on(&settings, &data, &cfg()).unwrap();
        assert_eq!(std::fs::read(files(&data).key).unwrap(), key);
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), text);

        // Only the install whose proxy it is takes it out.
        let other = dir.path().join("other-data");
        assert!(!turn_off_if_ours(&settings, &other).unwrap());
        assert!(!turn_off_if_ours(&settings, &data).unwrap());
        std::fs::write(data.join("relay.json"), serde_json::to_vec(&cfg()).unwrap()).unwrap();
        assert_eq!(read_state(&settings, &data), State::On);
        assert!(turn_off_if_ours(&settings, &data).unwrap());
        turn_on(&settings, &data, &cfg()).unwrap();

        assert!(turn_off(&settings).unwrap());
        assert!(!turn_off(&settings).unwrap());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(v, serde_json::json!({"model":"opus"}));
        assert!(files_present(&files(&data)));
    }
}
