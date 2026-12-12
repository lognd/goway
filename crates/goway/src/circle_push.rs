//! `goway circle revoke --now`: tell every reachable helper to refresh its `cert-authority`
//! lines so a revoked key stops working before its certificate expires, and remember when each
//! helper last answered (shown as "last seen" in `goway circle list`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use goway_circle::{Role, State};

use crate::error::{Error, Result};
use crate::paths::Paths;

/// Stdout line prefix with which `goway circle access` reports its lead certificate expiry.
pub const EXPIRY_MARK: &str = "goway-cert-expiry";

/// The expiry reported in a helper's stdout `text` (the last well-formed marker line wins).
pub fn parse_reported_expiry(text: &str) -> Option<u64> {
    text.lines()
        .filter_map(|l| l.strip_prefix(EXPIRY_MARK)?.trim().parse().ok())
        .next_back()
}

/// Say why a failed ssh push failed: names a changed host key or a refused login, else the raw stderr.
pub fn classify_push_error(stderr: &str) -> String {
    let text = stderr.trim();
    if text.contains("Host key verification failed")
        || text.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
    {
        format!("host key mismatch: {text}")
    } else if text.contains("Permission denied") {
        format!("authentication refused: {text}")
    } else {
        text.to_owned()
    }
}

/// The `ops` argument of `goway circle sync` that means "read the roster from stdin".
pub const STDIN_MARK: &str = "-";

/// The roster this machine offers a helper: its operations, merged on the helper before it refreshes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterOffer {
    /// Short id of the circle.
    pub circle: String,
    /// The `ops.jsonl` text, url-safe base64 without padding (shell-safe).
    pub ops_b64: String,
}

impl RosterOffer {
    /// Encode the operations file `ops_text` of circle `circle`.
    pub fn new(circle: &str, ops_text: &str) -> Self {
        Self {
            circle: circle.to_owned(),
            ops_b64: URL_SAFE_NO_PAD.encode(ops_text.as_bytes()),
        }
    }

    /// The command a helper runs: adopt the roster read from stdin, then refresh its access lines.
    pub fn remote_command(&self) -> String {
        format!(
            "goway circle sync --circle {c} {m} && goway circle access --circle {c}",
            c = self.circle,
            m = STDIN_MARK
        )
    }
}

/// Reaches one helper, hands it the roster and makes it refresh its access lines.
pub trait Pusher {
    /// Update `host`; the answer carries the expiry its lead certificate reported (if any), the error says why it failed.
    fn push(&self, host: &str, offer: &RosterOffer) -> std::result::Result<Option<u64>, String>;
}

/// Who answered and who did not.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PushReport {
    /// Helpers that refreshed.
    pub reached: Vec<String>,
    /// Certificate expiries (unix seconds) the reached helpers reported, by helper name.
    pub expiries: Vec<(String, u64)>,
    /// Helpers that stay exposed until they hear, with the reason.
    pub unreachable: Vec<(String, String)>,
}

/// Names of the helpers in `state` other than `me`, in roster order.
pub fn helper_names(state: &State, me: Option<&str>) -> Vec<String> {
    state
        .members
        .iter()
        .filter(|(key, m)| Some(key.as_str()) != me && m.roles.contains(&Role::Helper))
        .map(|(_, m)| m.name.clone())
        .collect()
}

/// Push to every host in `hosts`, collecting who answered.
pub fn push_all(hosts: &[String], offer: &RosterOffer, pusher: &dyn Pusher) -> PushReport {
    let mut report = PushReport::default();
    for host in hosts {
        match pusher.push(host, offer) {
            Ok(expiry) => {
                tracing::info!(host = %host, cert_expiry = ?expiry, "helper refreshed its access lines");
                report.reached.push(host.clone());
                if let Some(t) = expiry {
                    report.expiries.push((host.clone(), t));
                }
            }
            Err(why) => {
                tracing::warn!(host = %host, reason = %why, "helper not reached");
                report.unreachable.push((host.clone(), why));
            }
        }
    }
    report
}

/// The production [`Pusher`]: finds the helper like any pool host and sends the roster and runs `goway circle access` there.
pub struct SshPusher {
    /// Local paths (config and state).
    pub paths: Paths,
}

impl Pusher for SshPusher {
    fn push(&self, host: &str, offer: &RosterOffer) -> std::result::Result<Option<u64>, String> {
        let remote = crate::remote::bash_line(&offer.remote_command());
        let config =
            crate::config::Config::load(&self.paths.config_file()).map_err(|e| e.to_string())?;
        let host = config.host(host).map_err(|e| e.to_string())?;
        let settings = crate::ssh::Settings::from_paths(&self.paths);
        let mut state =
            crate::state::State::load(&self.paths.state_file()).map_err(|e| e.to_string())?;
        let prober = crate::resolve::SshProber {
            settings: settings.clone(),
        };
        let found = crate::resolve::resolve_call(
            &config,
            host,
            &mut state,
            &crate::resolve::SystemLookup,
            &prober,
            crate::ssh::KeyPolicy::Strict,
            &crate::remote::Call::new("ping", &[] as &[&str]),
        )
        .map_err(|e| e.to_string())?;
        use crate::spawn::CommandExt as _;
        use std::io::Write as _;
        use std::process::Stdio;
        let mut cmd = crate::ssh::command(
            &found.target,
            &settings,
            crate::ssh::KeyPolicy::Strict,
            &remote,
        );
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn_locked().map_err(|e| e.to_string())?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(offer.ops_b64.as_bytes())
                .map_err(|e| format!("could not send the roster: {e}"))?;
        }
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(parse_reported_expiry(&String::from_utf8_lossy(&out.stdout)))
        } else {
            Err(classify_push_error(&String::from_utf8_lossy(&out.stderr)))
        }
    }
}

/// Where last-seen times of circle `id` are kept.
fn seen_path(paths: &Paths, id: &str) -> PathBuf {
    paths.state_dir.join(format!("circle-seen-{id}.txt"))
}

/// Last-seen unix times by member name (empty when none were recorded).
pub fn last_seen(paths: &Paths, id: &str) -> BTreeMap<String, u64> {
    read_pairs(&seen_path(paths, id))
}

/// Record that `names` answered at unix time `now`.
pub fn record_seen(paths: &Paths, id: &str, names: &[String], now: u64) -> Result<()> {
    let mut seen = last_seen(paths, id);
    for n in names {
        seen.insert(n.clone(), now);
    }
    write_pairs(&paths.state_dir, &seen_path(paths, id), &seen)?;
    tracing::debug!(circle = id, count = names.len(), "recorded last seen");
    Ok(())
}

/// "5m ago", "3h ago", "2d ago" for a unix time `then` seen at `now`; "never" when unknown.
pub fn ago(then: Option<u64>, now: u64) -> String {
    let Some(then) = then else {
        return "never".to_owned();
    };
    let d = now.saturating_sub(then);
    match d {
        0..=59 => "just now".to_owned(),
        60..=3599 => format!("{}m ago", d / 60),
        3600..=86399 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86400),
    }
}

/// Where issued certificate expiries of circle `id` are kept.
fn expiry_path(paths: &Paths, id: &str) -> PathBuf {
    paths.state_dir.join(format!("circle-expiry-{id}.txt"))
}

/// Certificate expiry (unix seconds) this machine issued, by member name (empty when none).
pub fn issued_expiry(paths: &Paths, id: &str) -> BTreeMap<String, u64> {
    read_pairs(&expiry_path(paths, id))
}

/// Remember that the certificate issued to `name` is valid until unix time `valid_before`.
pub fn record_expiry(paths: &Paths, id: &str, name: &str, valid_before: u64) -> Result<()> {
    let mut all = issued_expiry(paths, id);
    all.insert(name.to_owned(), valid_before);
    write_pairs(&paths.state_dir, &expiry_path(paths, id), &all)?;
    tracing::debug!(
        circle = id,
        member = name,
        valid_before,
        "recorded issued cert expiry"
    );
    Ok(())
}

/// Where certificate expiries members reported (not issued here) of circle `id` are kept.
fn reported_path(paths: &Paths, id: &str) -> PathBuf {
    paths.state_dir.join(format!("circle-reported-{id}.txt"))
}

/// Certificate expiry (unix seconds) members reported to this machine, by member name.
pub fn reported_expiry(paths: &Paths, id: &str) -> BTreeMap<String, u64> {
    read_pairs(&reported_path(paths, id))
}

/// Remember the certificate expiries `found` (member, unix seconds) that helpers reported.
pub fn record_reported(paths: &Paths, id: &str, found: &[(String, u64)]) -> Result<()> {
    if found.is_empty() {
        return Ok(());
    }
    let mut all = reported_expiry(paths, id);
    all.extend(found.iter().cloned());
    write_pairs(&paths.state_dir, &reported_path(paths, id), &all)?;
    tracing::debug!(
        circle = id,
        count = found.len(),
        "recorded reported cert expiry"
    );
    Ok(())
}

/// Parse `"<unix> <name>"` lines (empty when the file is missing).
fn read_pairs(file: &std::path::Path) -> BTreeMap<String, u64> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (t, name) = l.split_once(' ')?;
            Some((name.to_owned(), t.parse().ok()?))
        })
        .collect()
}

/// Write `"<unix> <name>"` lines for `pairs` to `file`, creating `dir` first.
fn write_pairs(
    dir: &std::path::Path,
    file: &std::path::Path,
    pairs: &BTreeMap<String, u64>,
) -> Result<()> {
    let mut text = String::new();
    for (n, t) in pairs {
        let _ = writeln!(text, "{t} {n}");
    }
    std::fs::create_dir_all(dir).map_err(|e| Error::io("create", dir, e))?;
    std::fs::write(file, text).map_err(|e| Error::io("write", file, e))
}
