//! Finding a host without a static IP.
//!
//! A host is a name plus a pinned ssh key; its address is whatever answers
//! with that key right now. Candidates are tried in stages, cheapest first,
//! and each stage is computed only when the previous ones failed (the
//! Windows interop lookup takes seconds):
//!
//! 1. the cached last good address,
//! 1b. unsigned peer address hints (learned from other circle members),
//! 2. the configured `address`,
//! 3. the name through the system resolver,
//! 4. `<name>.local` through the system resolver (mDNS where supported),
//! 5. `<name>.local` through Windows, when running under WSL in NAT mode.
//!
//! ssh's own strict host key check rejects every address that is not the
//! pinned host, so a stale or wrong candidate costs one failed probe.

use std::collections::BTreeSet;
use std::net::{IpAddr, ToSocketAddrs};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::config::{Config, HostConfig};
use crate::error::{Error, Result};
use crate::remote::{self, Call};
use crate::spawn::CommandExt as _;
use crate::ssh::{self, Failure, KeyPolicy, Target, attempts};
use crate::state::State;
use crate::transport::{self, Kind};

/// Where a candidate address came from (shown in logs and errors).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    /// The last address that worked.
    Cached,
    /// An unsigned last-seen address learned from a circle peer.
    Hint,
    /// A circle roster helper: the roster supplies the name, resolved through the system resolver.
    Roster,
    /// The `address` field of the host config.
    Configured,
    /// The host name through the system resolver.
    Name,
    /// `<name>.local` through the system resolver.
    Mdns,
    /// `<name>.local` through Windows (WSL interop).
    WindowsMdns,
    /// The Windows side of this machine through WSL interop (no address).
    Interop,
    /// This machine, chosen with `--host local` or by the `[local]` pool.
    Local,
    /// This machine, because no helper was reachable and `[local] fallback` is set.
    Fallback,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cached => "cached",
            Self::Hint => "peer hint",
            Self::Roster => "circle roster",
            Self::Configured => "configured",
            Self::Name => "dns",
            Self::Mdns => "mdns",
            Self::WindowsMdns => "windows-mdns",
            Self::Interop => "this machine's Windows side",
            Self::Local => "this machine",
            Self::Fallback => "this machine (fallback)",
        })
    }
}

/// Name lookups, injectable so resolution is testable without a network.
pub trait Lookup {
    /// Addresses of `name` through the system resolver.
    fn system(&self, name: &str) -> Vec<IpAddr>;
    /// Addresses of `name` through Windows; empty when not under WSL.
    fn windows(&self, name: &str) -> Vec<IpAddr>;
}

/// The result of one probe of a candidate.
pub type ProbeResult = std::result::Result<String, (Failure, String)>;

/// Runs a remote command against a candidate target, injectable for tests.
pub trait Prober {
    /// Run `remote` on `target` under `policy`; stdout on success, the
    /// classified failure and stderr otherwise.
    fn probe(&self, target: &Target, policy: KeyPolicy, remote: &str) -> ProbeResult;

    /// Install the remote script on the host at `target`
    /// (a probe found it missing or modified).
    fn install(&self, _kind: Kind, _target: &Target) -> std::result::Result<(), String> {
        Ok(())
    }
}

/// A host found at a working address, with the probe's stdout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// How the host is reached and what it speaks.
    pub kind: Kind,
    /// The working target.
    pub target: Target,
    /// Which stage found it.
    pub source: Source,
    /// stdout of the probe command.
    pub output: String,
}

impl Found {
    /// Whether this is this machine rather than a remote host.
    pub fn is_local(&self) -> bool {
        matches!(self.source, Source::Local | Source::Fallback)
    }
}

/// Find `host` (by address for ssh hosts, on this machine for interop) and
/// run `call` there in the host's own language. A Windows host that does not
/// have this version of the remote script yet gets it installed first, so
/// the caller always sees the verb's own output.
///
/// # Errors
///
/// [`Error::HostNotFound`] when no address answers, [`Error::Ssh`] when the
/// call or the script installation fails.
pub fn resolve_call(
    config: &Config,
    host: &HostConfig,
    state: &mut State,
    lookup: &dyn Lookup,
    prober: &dyn Prober,
    policy: KeyPolicy,
    call: &Call,
) -> Result<Found> {
    let kind = Kind::of(host);
    if kind == Kind::WindowsInterop {
        return resolve_interop(host, call);
    }
    let line = transport::probe_line(kind, call);
    let mut found = resolve(config, host, state, lookup, prober, policy, &line)?;
    if found.output.trim() == remote::PROBE_NEEDS_INSTALL {
        tracing::info!(host = %host.name, "installing the remote script");
        let fail = |message: String| Error::Ssh {
            host: host.name.clone(),
            message,
        };
        let mut line = line;
        match prober.install(kind, &found.target) {
            Ok(()) => {}
            // A Unix helper that cannot keep a copy gets the whole script
            // with each call instead (Windows has no such form).
            Err(e) if kind == Kind::Unix => {
                tracing::warn!(host = %host.name, error = %e, "cannot install the remote script");
                remote::mark_inline_only(&host.name);
                line = call.bash();
            }
            Err(e) => return Err(fail(e)),
        }
        found.output = prober
            .probe(&found.target, policy, &line)
            .map_err(|(_, e)| fail(e))?;
    }
    Ok(found)
}

/// [`resolve`] for the Windows side of this machine: no address, no ssh.
fn resolve_interop(host: &HostConfig, call: &Call) -> Result<Found> {
    let output = crate::interop::call_probe(&host.name, call)?;
    tracing::info!(host = %host.name, "interop host answered");
    Ok(Found {
        kind: Kind::WindowsInterop,
        target: Target {
            name: host.name.clone(),
            address: "this machine (Windows)".to_owned(),
            port: 0,
            user: None,
            identity: None,
        },
        source: Source::Interop,
        output,
    })
}

/// One failed candidate, for the final error message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Miss {
    /// The address tried.
    pub address: String,
    /// The ssh port tried at that address.
    pub port: u16,
    /// Which stage produced it.
    pub source: Source,
    /// Why it failed.
    pub failure: Failure,
    /// The first line of ssh's or the check's explanation, if any.
    pub detail: String,
}

impl std::fmt::Display for Miss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let why = match self.failure {
            Failure::HostKeyMismatch => "a different machine (host key mismatch)",
            Failure::HostKeyUnknown => "host key not pinned",
            Failure::AuthRefused => "key authentication refused",
            Failure::Unreachable => "unreachable",
            Failure::Throttled => "not tried (failed-login limit)",
            Failure::ProbableBan => "connection refused after failed logins (probably banned)",
            Failure::Other => "ssh failed",
        };
        if self.failure == Failure::Unreachable {
            write!(
                f,
                "{} ({}): {why} on port {}",
                self.address, self.source, self.port
            )
        } else if self.detail.is_empty()
            || !matches!(self.failure, Failure::Other | Failure::Throttled)
        {
            write!(
                f,
                "{} ({}): {why} (port {})",
                self.address, self.source, self.port
            )
        } else {
            write!(f, "{} ({}): {}", self.address, self.source, self.detail)
        }
    }
}

fn addresses(ips: Vec<IpAddr>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    // IPv4 first: these LANs route IPv4, and ssh tries what it is given.
    let (v4, v6): (Vec<_>, Vec<_>) = ips.into_iter().partition(IpAddr::is_ipv4);
    for ip in v4.into_iter().chain(v6) {
        if ip.is_loopback() || ip.is_unspecified() || is_link_local(ip) {
            continue;
        }
        if seen.insert(ip) {
            out.push(ip.to_string());
        }
    }
    out
}

fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.segments()[0] & 0xffc0 == 0xfe80,
    }
}

/// The addresses of one stage, computed on demand.
fn stage(source: Source, host: &HostConfig, state: &State, lookup: &dyn Lookup) -> Vec<String> {
    let local = format!("{}.local", host.name);
    match source {
        Source::Cached => state
            .get(&host.name)
            .map(|s| vec![s.address.clone()])
            .unwrap_or_default(),
        Source::Hint => state.hints(&host.name).to_vec(),
        Source::Roster if is_roster_host(host) => {
            let mut out = addresses(lookup.system(&host.name));
            if out.is_empty() {
                out = addresses(lookup.windows(&host.name));
            }
            out
        }
        Source::Roster => Vec::new(),
        Source::Configured => match &host.address {
            Some(a) if a.parse::<IpAddr>().is_ok() => vec![a.clone()],
            Some(a) => {
                let mut out = addresses(lookup.system(a));
                if out.is_empty() {
                    out = addresses(lookup.windows(a));
                }
                if out.is_empty() {
                    // Let ssh try the name itself (it may know it via ssh config).
                    out.push(a.clone());
                }
                out
            }
            None => Vec::new(),
        },
        Source::Name => addresses(lookup.system(&host.name)),
        Source::Mdns => addresses(lookup.system(&local)),
        Source::WindowsMdns => addresses(lookup.windows(&local)),
        Source::Local | Source::Fallback | Source::Interop => Vec::new(),
    }
}

/// Whether `host` came from the circle roster (labelled `circle`, no address of its own).
fn is_roster_host(host: &HostConfig) -> bool {
    host.address.is_none() && host.labels.iter().any(|l| l == "circle")
}

const STAGES: [Source; 7] = [
    Source::Cached,
    Source::Hint,
    Source::Roster,
    Source::Configured,
    Source::Name,
    Source::Mdns,
    Source::WindowsMdns,
];

/// Find where `host` answers with its pinned key, run the raw command line
/// `remote` there, and cache the working address in `state` (the caller
/// saves it). Callers that run a verb want [`resolve_call`], which speaks the host's language.
pub fn resolve(
    config: &Config,
    host: &HostConfig,
    state: &mut State,
    lookup: &dyn Lookup,
    prober: &dyn Prober,
    policy: KeyPolicy,
    remote: &str,
) -> Result<Found> {
    let port = config.port_of(host);
    let mut tried = BTreeSet::new();
    let mut misses = Vec::new();
    for source in STAGES {
        let candidates = stage(source, host, state, lookup);
        tracing::debug!(host = %host.name, %source, ?candidates, "resolution stage");
        for address in candidates {
            if !tried.insert(address.clone()) {
                continue;
            }
            // The cached stage remembers the port that worked; every other
            // stage starts at the configured port.
            let first = match source {
                Source::Cached => state.get(&host.name).map_or(port, |s| s.port),
                _ => port,
            };
            // A port the config pins (`port = N`, also what `goway host add`
            // sets while it scans) is the only one tried.
            let ports = if host.port.is_some() {
                vec![first]
            } else {
                ports_to_try(first)
            };
            for try_port in ports {
                let target = Target {
                    name: host.name.clone(),
                    address: address.clone(),
                    port: try_port,
                    user: host.user.clone(),
                    identity: host.identity.as_ref().map(std::path::PathBuf::from),
                };
                match prober.probe(&target, policy, remote) {
                    Ok(output) => {
                        if try_port != port {
                            tracing::warn!(host = %host.name, %address, recorded = port, found = try_port, "answered on a different ssh port than the configured one");
                        }
                        tracing::info!(host = %host.name, %address, port = try_port, %source, "host found");
                        state.remember(&host.name, &address, try_port, crate::state::now_secs());
                        return Ok(Found {
                            kind: Kind::of(host),
                            target,
                            source,
                            output,
                        });
                    }
                    Err((failure, stderr)) => {
                        tracing::info!(host = %host.name, %address, port = try_port, %source, ?failure, stderr = stderr.trim(), "candidate failed");
                        misses.push(Miss {
                            address: address.clone(),
                            port: try_port,
                            source,
                            failure,
                            detail: stderr
                                .lines()
                                .map(str::trim)
                                .find(|l| !l.is_empty())
                                .unwrap_or_default()
                                .to_owned(),
                        });
                        // Only a port nothing answers on is worth a second
                        // port: any other failure came from a live sshd, and
                        // an unpinned key or refused auth at one address says
                        // nothing about the next, so keep going.
                        if failure != Failure::Unreachable {
                            break;
                        }
                    }
                }
            }
        }
    }
    Err(Error::HostNotFound {
        name: host.name.clone(),
        misses,
    })
}

/// The ssh ports tried at one unpinned address, in order: `first`, then the usual
/// alternatives (Windows OpenSSH on 22, the WSL sshd on 2222), because a
/// recorded port goes stale when a helper moves between them.
pub fn ports_to_try(first: u16) -> Vec<u16> {
    let mut ports = vec![first];
    ports.extend(FALLBACK_PORTS.into_iter().filter(|p| *p != first));
    ports
}

/// The alternative ssh ports probed when the recorded one is closed.
const FALLBACK_PORTS: [u16; 2] = [22, 2222];

/// Real lookups: the OS resolver, plus Windows through WSL interop.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemLookup;

impl Lookup for SystemLookup {
    fn system(&self, name: &str) -> Vec<IpAddr> {
        let started = Instant::now();
        let ips = (name, 0)
            .to_socket_addrs()
            .map(|it| it.map(|a| a.ip()).collect())
            .unwrap_or_default();
        tracing::debug!(name, ?ips, elapsed = ?started.elapsed(), "system lookup");
        ips
    }

    fn windows(&self, name: &str) -> Vec<IpAddr> {
        // GOWAY_WINDOWS_LOOKUP=0 turns the interop lookup off (tests, or
        // WSL setups where powershell.exe is not wanted).
        if !under_wsl() || std::env::var_os("GOWAY_WINDOWS_LOOKUP").is_some_and(|v| v == "0") {
            return Vec::new();
        }
        windows_lookup(name)
    }
}

/// True when running inside WSL (where Windows interop may be available).
pub fn under_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some()
        || std::path::Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
}

/// Ask Windows to resolve `name` (mDNS, LLMNR, DNS), bounded by a timeout.
fn windows_lookup(name: &str) -> Vec<IpAddr> {
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
    {
        return Vec::new();
    }
    // No `-Type A`: Windows' mDNS client answers a typed A query for Windows
    // hosts but reports "DNS name does not exist" for Linux hosts advertised by
    // avahi, while the untyped query returns their addresses. IPv4 answers are
    // kept below (`windows_answer_ips`).
    let script = format!(
        "Resolve-DnsName -Name '{name}' -ErrorAction SilentlyContinue | \
         ForEach-Object {{ $_.IPAddress }}"
    );
    let started = Instant::now();
    let child = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn_locked();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            tracing::info!(error = %e, "windows interop unavailable");
            return Vec::new();
        }
    };
    let deadline = started + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                tracing::warn!(name, "windows lookup timed out");
                return Vec::new();
            }
        }
    }
    let mut text = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = std::io::Read::read_to_string(&mut out, &mut text);
    }
    let ips = windows_answer_ips(&text);
    tracing::debug!(name, ?ips, elapsed = ?started.elapsed(), "windows lookup");
    ips
}

/// The usable addresses in a Windows lookup's output: IPv4 only, because the
/// untyped query also returns IPv6 link-local addresses, which need a scope
/// id that ssh cannot get from a bare address.
pub fn windows_answer_ips(text: &str) -> Vec<IpAddr> {
    parse_ips(text)
        .into_iter()
        .filter(IpAddr::is_ipv4)
        .collect()
}

/// Parse one IP per line, ignoring anything else (CRLF tolerant).
pub fn parse_ips(text: &str) -> Vec<IpAddr> {
    text.lines().filter_map(|l| l.trim().parse().ok()).collect()
}

/// The most characters of startup-file noise kept in a [`noise_fact`].
const NOISE_SAMPLE: usize = 100;

/// A `startup_noise=...` fact line (with a leading newline) naming the first printed line of what
/// the helper's shell startup files wrote before goway's protocol, for `goway doctor`; `None`
/// when they wrote nothing visible. Control characters are dropped so the sample is safe to show.
pub fn noise_fact(noise: &[u8]) -> Option<String> {
    let first = String::from_utf8_lossy(noise)
        .lines()
        .map(|l| l.chars().filter(|c| !c.is_control()).collect::<String>())
        .map(|l| l.trim().to_owned())
        .find(|l| !l.is_empty())?;
    let sample: String = first.chars().take(NOISE_SAMPLE).collect();
    Some(format!("\nstartup_noise={sample}\n"))
}

/// Real probes through the system ssh.
#[derive(Debug, Clone)]
pub struct SshProber {
    /// Shared ssh settings.
    pub settings: ssh::Settings,
}

impl Prober for SshProber {
    fn probe(&self, target: &Target, policy: KeyPolicy, remote: &str) -> ProbeResult {
        let origin = attempts::current_origin();
        if let Err(blocked) = attempts::permit(&target.name, origin) {
            return Err((Failure::Throttled, blocked.to_string()));
        }
        let mut launch = ssh::launch(target, &self.settings, policy, remote, true);
        launch.command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let output = launch
            .spawn(ssh::Input::Null)
            .and_then(std::process::Child::wait_with_output);
        if let Ok(out) = &output
            && String::from_utf8_lossy(&out.stderr).contains(remote::POWERSHELL_MARK)
        {
            remote::mark_powershell(&target.name);
        }
        match output {
            Ok(out) if out.status.success() => {
                let (noise, payload) = remote::split_frame(out.stdout);
                let mut text = String::from_utf8_lossy(&payload).into_owned();
                if let Some(line) = noise_fact(&noise) {
                    text.push_str(&line);
                }
                Ok(text)
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                let failure = if out.status.code() == Some(255) {
                    ssh::classify_failure(&stderr)
                } else {
                    Failure::Other
                };
                if failure == Failure::AuthRefused {
                    attempts::record_failure(&target.name, origin);
                }
                let refused = stderr.to_ascii_lowercase().contains("connection refused");
                if failure == Failure::Unreachable
                    && refused
                    && attempts::recent_failures(&target.name) > 0
                {
                    tracing::warn!(host = %target.name, "connection refused right after failed logins: probable ban");
                    return Err((Failure::ProbableBan, stderr));
                }
                Err((failure, stderr))
            }
            Err(e) => Err((Failure::Other, format!("cannot run ssh: {e}"))),
        }
    }

    fn install(&self, kind: Kind, target: &Target) -> std::result::Result<(), String> {
        crate::sync::SshTransport {
            kind,
            target,
            settings: &self.settings,
        }
        .install_script()
        .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_answers_keep_ipv4_and_drop_ipv6_link_local() {
        // What Windows prints for a Linux host advertised by avahi (untyped query).
        let text = "fe80::b7be:b341:2796:db1e\r\n192.0.2.44\r\n";
        assert_eq!(
            windows_answer_ips(text),
            vec!["192.0.2.44".parse::<IpAddr>().unwrap()]
        );
        assert!(windows_answer_ips("").is_empty());
        assert!(windows_answer_ips("fe80::1\r\n").is_empty());
    }
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct FakeLookup {
        system: BTreeMap<String, Vec<IpAddr>>,
        windows: BTreeMap<String, Vec<IpAddr>>,
        windows_calls: RefCell<u32>,
    }

    impl Lookup for FakeLookup {
        fn system(&self, name: &str) -> Vec<IpAddr> {
            self.system.get(name).cloned().unwrap_or_default()
        }
        fn windows(&self, name: &str) -> Vec<IpAddr> {
            *self.windows_calls.borrow_mut() += 1;
            self.windows.get(name).cloned().unwrap_or_default()
        }
    }

    /// Answers only at `good` and records every address probed.
    struct FakeProber {
        good: String,
        wrong_machine: Vec<String>,
        probed: RefCell<Vec<String>>,
    }

    impl Prober for FakeProber {
        fn probe(&self, target: &Target, _: KeyPolicy, _: &str) -> ProbeResult {
            // One entry per address: the port fallback re-probes a closed one.
            if self.probed.borrow().last() != Some(&target.address) {
                self.probed.borrow_mut().push(target.address.clone());
            }
            if target.address == self.good {
                Ok("ok\n".to_owned())
            } else if self.wrong_machine.contains(&target.address) {
                Err((Failure::HostKeyMismatch, String::new()))
            } else {
                Err((Failure::Unreachable, String::new()))
            }
        }
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn host() -> HostConfig {
        HostConfig {
            name: "helios".to_owned(),
            ..HostConfig::default()
        }
    }

    #[test]
    fn a_peer_hint_is_tried_after_the_cache_and_is_still_probed_for_the_pinned_key() {
        let config = Config::default();
        let mut state = State::default();
        state.add_hint("helios", "192.0.2.77");
        state.add_hint("helios", "192.0.2.78");
        let prober = FakeProber {
            good: "192.0.2.77".to_owned(),
            wrong_machine: vec!["192.0.2.78".to_owned()],
            probed: RefCell::new(Vec::new()),
        };
        let found = resolve(
            &config,
            &host(),
            &mut state,
            &FakeLookup::default(),
            &prober,
            KeyPolicy::Strict,
            "true",
        )
        .unwrap();
        assert_eq!(found.source, Source::Hint);
        assert_eq!(
            *prober.probed.borrow(),
            ["192.0.2.78", "192.0.2.77"],
            "a wrong-key hint is rejected"
        );
        assert_eq!(state.get("helios").unwrap().address, "192.0.2.77");
    }

    #[test]
    fn a_roster_host_resolves_by_its_name_after_hints_and_is_still_key_checked() {
        let mut h = host();
        h.labels = vec!["circle".to_owned()];
        h.address = None;
        let mut lookup = FakeLookup::default();
        lookup
            .system
            .insert(h.name.clone(), vec![ip("10.0.0.8"), ip("10.0.0.9")]);
        let prober = FakeProber {
            good: "10.0.0.9".to_owned(),
            wrong_machine: vec!["10.0.0.8".to_owned()],
            probed: RefCell::new(Vec::new()),
        };
        let mut state = State::default();
        let found = resolve(
            &Config::default(),
            &h,
            &mut state,
            &lookup,
            &prober,
            KeyPolicy::Strict,
            "true",
        )
        .unwrap();
        assert_eq!(found.source, Source::Roster);
        assert_eq!(
            *prober.probed.borrow(),
            ["10.0.0.8", "10.0.0.9"],
            "a wrong-key address is rejected"
        );
    }

    #[test]
    fn a_manual_host_never_uses_the_roster_stage() {
        let h = host();
        assert!(!is_roster_host(&h));
        let mut labelled = host();
        labelled.labels = vec!["circle".to_owned()];
        labelled.address = Some("10.0.0.1".to_owned());
        assert!(!is_roster_host(&labelled));
    }

    #[test]
    fn stale_cache_falls_through_to_windows_mdns_and_is_recached() {
        let config = Config::default();
        let mut state = State::default();
        state.remember("helios", "192.0.2.1", 2222, 1);
        let mut lookup = FakeLookup::default();
        lookup.windows.insert(
            "helios.local".to_owned(),
            vec![ip("192.168.56.1"), ip("192.0.2.10"), ip("169.254.1.1")],
        );
        let prober = FakeProber {
            good: "192.0.2.10".to_owned(),
            wrong_machine: vec!["192.168.56.1".to_owned()],
            probed: RefCell::new(Vec::new()),
        };
        let found = resolve(
            &config,
            &host(),
            &mut state,
            &lookup,
            &prober,
            KeyPolicy::Strict,
            "true",
        )
        .unwrap();
        assert_eq!(found.target.address, "192.0.2.10");
        assert_eq!(found.source, Source::WindowsMdns);
        assert_eq!(
            *prober.probed.borrow(),
            ["192.0.2.1", "192.168.56.1", "192.0.2.10"],
            "link-local skipped, order kept"
        );
        assert_eq!(state.get("helios").unwrap().address, "192.0.2.10");
    }

    // frob:tests crates/goway/src/resolve.rs::resolve
    #[test]
    fn an_unpinned_key_or_refused_auth_does_not_stop_the_search() {
        struct Refusing(RefCell<Vec<String>>);
        impl Prober for Refusing {
            fn probe(&self, target: &Target, _: KeyPolicy, _: &str) -> ProbeResult {
                self.0.borrow_mut().push(target.address.clone());
                match target.address.as_str() {
                    "10.0.0.1" => Err((Failure::HostKeyUnknown, String::new())),
                    "10.0.0.2" => Err((Failure::AuthRefused, String::new())),
                    _ => Ok("ok\n".to_owned()),
                }
            }
        }
        let mut lookup = FakeLookup::default();
        lookup.system.insert(
            "helios".to_owned(),
            vec![ip("10.0.0.1"), ip("10.0.0.2"), ip("10.0.0.3")],
        );
        let prober = Refusing(RefCell::new(Vec::new()));
        let found = resolve(
            &Config::default(),
            &host(),
            &mut State::default(),
            &lookup,
            &prober,
            KeyPolicy::Strict,
            "true",
        )
        .unwrap();
        assert_eq!(found.target.address, "10.0.0.3");
        assert_eq!(*prober.0.borrow(), ["10.0.0.1", "10.0.0.2", "10.0.0.3"]);
    }

    #[test]
    fn working_cache_never_touches_slow_lookups() {
        let config = Config::default();
        let mut state = State::default();
        state.remember("helios", "192.0.2.10", 2222, 1);
        let lookup = FakeLookup::default();
        let prober = FakeProber {
            good: "192.0.2.10".to_owned(),
            wrong_machine: Vec::new(),
            probed: RefCell::new(Vec::new()),
        };
        let found = resolve(
            &config,
            &host(),
            &mut state,
            &lookup,
            &prober,
            KeyPolicy::Strict,
            "true",
        )
        .unwrap();
        assert_eq!(found.source, Source::Cached);
        assert_eq!(*lookup.windows_calls.borrow(), 0);
    }

    #[test]
    fn configured_then_dns_then_mdns_order_and_dedup() {
        let config = Config::default();
        let mut state = State::default();
        let mut h = host();
        h.address = Some("helios-box".to_owned());
        let mut lookup = FakeLookup::default();
        lookup
            .system
            .insert("helios-box".to_owned(), vec![ip("10.0.0.1")]);
        lookup
            .system
            .insert("helios".to_owned(), vec![ip("10.0.0.1"), ip("10.0.0.2")]);
        lookup
            .system
            .insert("helios.local".to_owned(), vec![ip("10.0.0.3")]);
        let prober = FakeProber {
            good: "10.0.0.3".to_owned(),
            wrong_machine: Vec::new(),
            probed: RefCell::new(Vec::new()),
        };
        let found = resolve(
            &config,
            &h,
            &mut state,
            &lookup,
            &prober,
            KeyPolicy::Strict,
            "true",
        )
        .unwrap();
        assert_eq!(found.source, Source::Mdns);
        assert_eq!(
            *prober.probed.borrow(),
            ["10.0.0.1", "10.0.0.2", "10.0.0.3"]
        );
    }

    // frob:ticket 01M42BHTGMABJE3ZAPBZQETW47
    // frob:tests crates/goway/src/resolve.rs::resolve
    #[test]
    fn two_machines_answering_for_one_name_never_pick_an_unconfirmed_key() {
        struct Twins;
        impl Prober for Twins {
            fn probe(&self, _: &Target, _: KeyPolicy, _: &str) -> ProbeResult {
                Err((Failure::HostKeyMismatch, String::new()))
            }
        }
        let mut lookup = FakeLookup::default();
        lookup
            .system
            .insert("helios".to_owned(), vec![ip("192.0.2.5"), ip("192.0.2.6")]);
        let mut state = State::default();
        let e = resolve(
            &Config::default(),
            &host(),
            &mut state,
            &lookup,
            &Twins,
            KeyPolicy::Strict,
            "true",
        )
        .unwrap_err();
        let text = e.to_string();
        assert!(text.contains("2 different machines"), "{text}");
        assert!(state.get("helios").is_none(), "nothing cached");
    }

    // frob:ticket 01M544DC66PA51J77JCCSMEP9M
    // frob:tests crates/goway/src/resolve.rs::resolve
    #[test]
    fn a_closed_recorded_port_falls_back_to_22_and_is_remembered() {
        /// Only port 22 answers.
        struct Port22;
        impl Prober for Port22 {
            fn probe(&self, target: &Target, _: KeyPolicy, _: &str) -> ProbeResult {
                if target.port == 22 {
                    Ok("ok\n".to_owned())
                } else {
                    Err((Failure::Unreachable, String::new()))
                }
            }
        }
        let mut state = State::default();
        state.remember("helios", "192.0.2.7", 2222, 1);
        let found = resolve(
            &Config::default(),
            &host(),
            &mut state,
            &FakeLookup::default(),
            &Port22,
            KeyPolicy::Strict,
            "true",
        )
        .unwrap();
        assert_eq!(found.target.port, 22);
        assert_eq!(state.get("helios").unwrap().port, 22);
    }

    // frob:ticket 01M544DC66PA51J77JCCSMEP9M
    // frob:tests crates/goway/src/resolve.rs::resolve
    #[test]
    fn nothing_answering_names_every_port_tried() {
        let mut state = State::default();
        state.remember("helios", "192.0.2.7", 2222, 1);
        let prober = FakeProber {
            good: "none".to_owned(),
            wrong_machine: Vec::new(),
            probed: RefCell::new(Vec::new()),
        };
        let text = resolve(
            &Config::default(),
            &host(),
            &mut state,
            &FakeLookup::default(),
            &prober,
            KeyPolicy::Strict,
            "true",
        )
        .unwrap_err()
        .to_string();
        assert!(
            text.contains("192.0.2.7 (cached): unreachable on port 2222"),
            "{text}"
        );
        assert!(text.contains("unreachable on port 22"), "{text}");
    }

    #[test]
    fn nothing_found_lists_every_miss() {
        let config = Config::default();
        let mut state = State::default();
        state.remember("helios", "10.9.9.9", 2222, 1);
        let lookup = FakeLookup::default();
        let prober = FakeProber {
            good: "none".to_owned(),
            wrong_machine: Vec::new(),
            probed: RefCell::new(Vec::new()),
        };
        let e = resolve(
            &config,
            &host(),
            &mut state,
            &lookup,
            &prober,
            KeyPolicy::Strict,
            "true",
        )
        .unwrap_err();
        let text = e.to_string();
        assert!(text.contains("10.9.9.9 (cached): unreachable"), "{text}");
    }

    #[test]
    fn parses_windows_output_with_crlf() {
        assert_eq!(
            parse_ips("192.0.2.10\r\n\r\nfe80::1\r\nnoise\r\n"),
            vec![ip("192.0.2.10"), ip("fe80::1")]
        );
    }

    // frob:tests crates/goway/src/resolve.rs::SystemLookup.system
    #[test]
    fn system_lookup_resolves_localhost() {
        assert!(
            SystemLookup
                .system("localhost")
                .iter()
                .any(IpAddr::is_loopback)
        );
        assert!(
            addresses(SystemLookup.system("localhost")).is_empty(),
            "loopback is never a host"
        );
    }

    // frob:tests crates/goway/src/resolve.rs::SystemLookup.windows
    // frob:tests crates/goway/src/resolve.rs::under_wsl
    #[test]
    fn windows_lookup_rejects_unsafe_names_and_is_empty_off_wsl() {
        assert!(windows_lookup("x'; rm -rf /").is_empty());
        if !under_wsl() {
            assert!(SystemLookup.windows("anything.local").is_empty());
        }
    }

    #[test]
    fn windows_interop_answers_under_wsl() {
        // WSL interop is absent in ssh sessions (and on goway hosts); only
        // check the answer where powershell.exe can actually run.
        let interop = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !under_wsl() || !interop {
            return;
        }
        let ips = windows_lookup("localhost");
        assert!(ips.iter().any(IpAddr::is_loopback), "{ips:?}");
    }

    /// A Windows host whose first probe finds no remote script.
    struct NeedsInstall {
        installed: RefCell<u32>,
        lines: RefCell<Vec<String>>,
    }

    impl Prober for NeedsInstall {
        fn probe(&self, _: &Target, _: KeyPolicy, remote: &str) -> ProbeResult {
            self.lines.borrow_mut().push(remote.to_owned());
            if *self.installed.borrow() == 0 {
                Ok(format!("{}\n", remote::PROBE_NEEDS_INSTALL))
            } else {
                Ok("arch=aarch64\n".to_owned())
            }
        }
        fn install(&self, kind: Kind, _: &Target) -> std::result::Result<(), String> {
            assert_eq!(kind, Kind::WindowsSsh);
            *self.installed.borrow_mut() += 1;
            Ok(())
        }
    }

    // frob:tests crates/goway/src/resolve.rs::resolve_call
    #[test]
    fn a_windows_host_is_probed_in_powershell_and_gets_the_script_installed_when_missing() {
        let config = Config::default();
        let mut state = State::default();
        let host = HostConfig {
            name: "winbox".to_owned(),
            os: crate::config::Os::Windows,
            address: Some("192.0.2.7".to_owned()),
            ..HostConfig::default()
        };
        let prober = NeedsInstall {
            installed: RefCell::new(0),
            lines: RefCell::new(Vec::new()),
        };
        let found = resolve_call(
            &config,
            &host,
            &mut state,
            &FakeLookup::default(),
            &prober,
            KeyPolicy::Strict,
            &Call::new("probe", &["root"]),
        )
        .unwrap();
        assert_eq!(found.kind, Kind::WindowsSsh);
        assert_eq!(found.output, "arch=aarch64\n");
        assert_eq!(*prober.installed.borrow(), 1);
        let lines = prober.lines.borrow();
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l.starts_with("powershell -NoProfile")));
    }
}
