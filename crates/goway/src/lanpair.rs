//! `goway circle pair-host` / `pair-join`: admit a machine over the local network.
//!
//! The admin listens briefly on a TCP port and announces it by UDP broadcast (an untrusted hint,
//! see `docs/threat-model-discovery.md`) and prints its address; the new machine connects.
//! The admin's screen shows an eight-digit one-time code that the person on the new
//! machine types (see `goway_circle::lan`, a `CPace` exchange). Only when the codes match and the
//! admin has approved the card does the admin admit it and send the welcome.
//! The listener is single use, expires, and rate limits. Addresses learned here become unsigned
//! resolve hints: the pinned host key is still verified before any hint is trusted.

use std::io::BufReader;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use goway_circle::{
    ANNOUNCE_INTERVAL, Announcement, Card, Findings, Found, LanError, ListenGuard, Offer, Refusal,
    new_code, normalize_code, run_guest, run_host,
};
use goway_journal::LAN_PORT;

use crate::circle::{self, JoinOut};
use crate::cli::{
    CircleAdmitArgs, CircleAnnounceArgs, CircleCardArgs, CircleDiscoverArgs, CirclePairHostArgs,
    CirclePairJoinArgs,
};
use crate::error::{Error, Result};
use crate::paths::Paths;
use crate::render::{self, Renderer};
use crate::state::State;

/// How long a connected peer may stall before it has proved the code (a silent peer must not hold the listener).
const PRE_PROOF_IO_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one session may stall once the peer proved the code (people are comparing codes).
const SESSION_IO_TIMEOUT: Duration = Duration::from_secs(180);
/// How long the new machine waits to connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the idle listener checks its guard.
const POLL: Duration = Duration::from_millis(100);
/// How long `pair-join` without an address listens for an announcement.
const DISCOVER_WINDOW: Duration = Duration::from_secs(4);

/// What a finished host session produced.
#[derive(Debug)]
pub struct PairedPeer {
    /// The card that was admitted.
    pub card: Card,
    /// Where the new machine connected from.
    pub address: IpAddr,
}

#[allow(clippy::needless_pass_by_value)] // used as a `map_err` callback, which hands the error over by value
fn lan_error(e: LanError) -> Error {
    Error::Usage(e.to_string())
}

/// Open the pairing listener on `bind:port`.
pub fn bind_listener(bind: &str, port: u16) -> Result<TcpListener> {
    let listener = TcpListener::bind((bind, port))
        .map_err(|e| Error::Usage(format!("cannot listen on {bind}:{port}: {e}")))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| Error::Usage(format!("cannot listen on {bind}:{port}: {e}")))?;
    Ok(listener)
}

fn timed(stream: &TcpStream, limit: Duration) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(limit))?;
    stream.set_write_timeout(Some(limit))
}

/// Serve the one pairing on `listener` for at most `ttl` seconds, authenticated by `code`;
/// `confirm` gets the card (whose holder already proved the code) and must return true only
/// after the admin's person approved it.
pub fn serve(
    paths: &Paths,
    renderer: Renderer,
    listener: &TcpListener,
    ttl: u64,
    code: &str,
    circle: Option<&str>,
    confirm: &mut dyn FnMut(&Card) -> bool,
) -> Result<PairedPeer> {
    let ident = circle::admin_ident(paths, renderer, circle)?;
    let started = Instant::now();
    let mut guard = ListenGuard::new(0, ttl);
    loop {
        let now = started.elapsed().as_secs();
        if guard.is_spent(now) {
            tracing::warn!("lan pairing: listener closed without a pairing");
            return Err(Error::Usage(
                "no machine paired before the listener closed; nothing was changed".into(),
            ));
        }
        let (stream, peer) = match listener.accept() {
            Ok(x) => x,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(POLL);
                continue;
            }
            Err(e) => return Err(Error::Usage(format!("accept failed: {e}"))),
        };
        if let Err(refusal) = guard.allow(now) {
            tracing::warn!(%peer, %refusal, "lan pairing: connection dropped");
            if matches!(refusal, Refusal::TooFast) {
                continue;
            }
            return Err(Error::Usage(format!("{refusal}; nothing was changed")));
        }
        renderer.note(format!("connection from {peer}"));
        match session(paths, renderer, stream, code, &ident, circle, confirm) {
            Ok(card) => {
                guard.consume();
                return Ok(PairedPeer {
                    card,
                    address: peer.ip(),
                });
            }
            Err(e) => {
                tracing::warn!(%peer, error = %e, "lan pairing: session failed");
                renderer.warn(format!("pairing with {peer} failed: {e}"));
                guard.strike();
            }
        }
    }
}

fn session(
    paths: &Paths,
    renderer: Renderer,
    stream: TcpStream,
    code: &str,
    ident: &str,
    circle: Option<&str>,
    confirm: &mut dyn FnMut(&Card) -> bool,
) -> std::result::Result<Card, LanError> {
    timed(&stream, PRE_PROOF_IO_TIMEOUT)?;
    let relax = stream.try_clone()?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    let out = run_host(
        &mut reader,
        &mut writer,
        code,
        &[ident.to_owned()],
        &mut |card| {
            // The guest proved the code: allow the admin's person time to compare and approve.
            if let Err(e) = timed(&relax, SESSION_IO_TIMEOUT) {
                tracing::warn!(error = %e, "lan pairing: could not extend the session timeout");
            }
            confirm(card)
        },
        &mut |card| {
            let args = CircleAdmitArgs {
                card: card.encode(),
                // The card arrived under the code-keyed confirmation tag, so the code vouches for its key.
                fingerprint: Some(circle::fingerprint_of(&card.key)),
                circle: circle.map(str::to_owned),
            };
            circle::admit(paths, renderer, &args)
                .map(|o| o.welcome)
                .map_err(|e| e.to_string())
        },
    )?;
    Ok(out.card)
}

/// Bind the pairing listener: the port asked for, else `preferred` (the one the firewall rules
/// open), else any free port. The flag says the preferred port was taken.
fn bind_pairing(bind: &str, port: Option<u16>, preferred: u16) -> Result<(TcpListener, bool)> {
    match port {
        Some(port) => Ok((bind_listener(bind, port)?, false)),
        None => match bind_listener(bind, preferred) {
            Ok(listener) => Ok((listener, false)),
            Err(e) => {
                tracing::warn!(error = %e, "preferred pairing port unavailable");
                Ok((bind_listener(bind, 0)?, true))
            }
        },
    }
}

/// The address an announcement is sent from: the one listened on when specific, else the
/// LAN address. `None` for loopback, where nothing may be announced.
fn announce_source(bind: &str, lan: Option<IpAddr>) -> Option<IpAddr> {
    let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    match bind.parse::<IpAddr>() {
        Ok(ip) if ip.is_loopback() => None,
        Ok(ip) if ip.is_unspecified() => Some(lan.unwrap_or(any)),
        // A broadcast is IPv4 only.
        Ok(ip) => ip.is_ipv4().then_some(ip),
        Err(_) => None,
    }
}

/// What `pair-host` announces and from where, or `None` when it must stay silent.
fn pairing_announcement(
    args: &CirclePairHostArgs,
    port: u16,
    lan: Option<IpAddr>,
) -> Option<(IpAddr, Announcement)> {
    if args.no_announce {
        return None;
    }
    let source = announce_source(&args.bind, lan)?;
    let announcement = Announcement::new(Offer::Pair, port, args.announce_name.clone())?;
    Some((source, announcement))
}

/// A send-only socket for broadcasting from `source`.
fn broadcaster(source: IpAddr) -> std::io::Result<UdpSocket> {
    let socket = UdpSocket::bind((source, 0))?;
    socket.set_broadcast(true)?;
    Ok(socket)
}

/// Where announcements go: the local network only (limited broadcast is never routed).
fn broadcast_to() -> [SocketAddr; 1] {
    [SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), LAN_PORT)]
}

/// Listen for announcements on the discovery port.
fn hear(window: Duration) -> Result<Findings> {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, LAN_PORT))
        .and_then(|socket| goway_circle::listen(&socket, window))
        .map_err(|e| Error::Usage(format!("cannot listen on UDP port {LAN_PORT}: {e}")))
}

fn describe(found: &Found) -> String {
    let what = match found.kind {
        Offer::Pair => "pairing",
        Offer::Here => "here",
    };
    match &found.name {
        Some(name) => format!("{}  {what}  says it is `{name}`", found.address),
        None => format!("{}  {what}", found.address),
    }
}

/// The pairing address to dial from what was heard. A single announcer is used; with several (or
/// a cut-off list) `pick` must name one by index, and nothing is ever chosen for the person.
fn choose(
    findings: &Findings,
    pick: impl FnOnce(&[&Found]) -> Option<usize>,
) -> Result<SocketAddr> {
    let pairing: Vec<&Found> = findings
        .found
        .iter()
        .filter(|f| f.kind == Offer::Pair)
        .collect();
    match pairing.as_slice() {
        [] => Err(Error::Usage(format!(
            "no pairing was announced on this network; check `goway circle pair-host` is running \
             and its firewall allows UDP and TCP port {LAN_PORT} (`goway circle firewall`), or \
             give its address: `goway circle pair-join ADDRESS:PORT`"
        ))),
        [only] if !findings.truncated => Ok(only.address),
        several => pick(several)
            .and_then(|i| several.get(i))
            .map(|f| f.address)
            .ok_or_else(|| {
                let list: Vec<String> = several.iter().map(|f| describe(f)).collect();
                Error::Usage(format!(
                    "several machines announce a pairing; give the right one as \
                     `goway circle pair-join ADDRESS:PORT`:\n  {}",
                    list.join("\n  ")
                ))
            }),
    }
}

/// Ask which of the announced pairings to use.
fn ask_which(renderer: Renderer, found: &[&Found]) -> Option<usize> {
    renderer
        .warn("more than one machine announces a pairing; check the address on the admin's screen");
    for (i, f) in found.iter().enumerate() {
        renderer.line(format!("  {}) {}", i + 1, describe(f)));
    }
    let line = render::ask("which one? (number): ")?;
    line.trim().parse::<usize>().ok()?.checked_sub(1)
}

/// `goway circle announce`.
pub fn announce_cli(renderer: Renderer, args: &CircleAnnounceArgs) -> Result<()> {
    let source = detect_lan_ip(probe_lan_ip).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let announcement = Announcement::new(Offer::Here, 0, args.name.clone())
        .ok_or_else(|| Error::Usage("that name cannot be announced".into()))?;
    let socket = broadcaster(source)
        .map_err(|e| Error::Usage(format!("cannot broadcast from {source}: {e}")))?;
    renderer.headline(format!(
        "announcing for {} s; press Ctrl-C to stop",
        args.seconds
    ));
    goway_circle::announce(
        &socket,
        &broadcast_to(),
        &announcement,
        ANNOUNCE_INTERVAL,
        Duration::from_secs(args.seconds),
        &AtomicBool::new(false),
    );
    Ok(())
}

/// `goway circle discover`.
pub fn discover_cli(renderer: Renderer, args: &CircleDiscoverArgs) -> Result<()> {
    let findings = hear(Duration::from_secs(args.wait))?;
    if findings.found.is_empty() {
        renderer.warn("no goway machine announced itself on this network");
        return Ok(());
    }
    for f in &findings.found {
        renderer.line(describe(f));
    }
    if findings.truncated {
        renderer.warn("more machines announced than are listed");
    }
    renderer.note("anyone on the network can announce anything; pairing still needs the code");
    Ok(())
}

/// Connect to `address`, pair using the `code` shown on the admin machine, and join the circle.
pub fn pair_join(
    paths: &Paths,
    renderer: Renderer,
    args: &CirclePairJoinArgs,
    address: &str,
    code: &str,
) -> Result<(JoinOut, SocketAddr)> {
    let card = circle::make_card(
        paths,
        renderer,
        &CircleCardArgs {
            role: args.role.clone(),
            name: args.name.clone(),
            host_fp: args.host_fp.clone(),
            qr: false,
        },
    )?;
    let addr = address
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .ok_or_else(|| Error::Usage(format!("`{address}` is not an address:port")))?;
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| Error::Usage(format!("cannot reach {addr}: {e}")))?;
    timed(&stream, SESSION_IO_TIMEOUT).map_err(|e| Error::Usage(e.to_string()))?;
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|e| Error::Usage(e.to_string()))?,
    );
    let mut writer = stream;
    let (welcome, idents) =
        run_guest(&mut reader, &mut writer, code, &card.card).map_err(lan_error)?;
    // The code-keyed exchange authenticated `idents`; they must be admins of the circle the welcome founds.
    let out = circle::join_welcome(paths, renderer, &welcome, &|admin_fps| {
        if idents.iter().all(|i| admin_fps.contains(i)) {
            Ok(())
        } else {
            tracing::warn!("lan pairing: presented admin is not in the welcome");
            Err(Error::Usage(
                "the admin that paired with this machine is not an admin of that circle; nothing was stored"
                    .into(),
            ))
        }
    })?;
    Ok((out, addr))
}

/// Ask the admin's person to approve admitting `card`; false when they decline or cannot answer.
fn approve(renderer: Renderer, card: &Card) -> bool {
    renderer.line(format!("  `{}` asks for {}", card.name, card.roles));
    if let Some(line) = render::ask("admit this machine? [y/N]: ") {
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    } else {
        renderer.warn("cannot ask here; run this in a terminal");
        false
    }
}

/// Ask the new machine's person for the code shown on the admin machine.
fn ask_code(renderer: Renderer) -> Option<String> {
    renderer.next("type the one-time code shown on the admin machine");
    let line = render::ask("pairing code: ")?;
    let code = normalize_code(&line);
    if code.is_none() {
        renderer.warn("the code is eight digits");
    }
    code
}

/// The `host:port` the new machine should dial, when it is known without guessing.
fn advertised(args: &CirclePairHostArgs, port: u16) -> Option<String> {
    let host = match &args.advertise {
        Some(host) => host.clone(),
        None => match args.bind.parse::<IpAddr>() {
            Ok(ip) if !ip.is_unspecified() => ip.to_string(),
            _ => return None,
        },
    };
    Some(join_host_port(&host, port))
}

/// Ask the OS which local address routes outward (UDP connect sends no packets).
fn probe_lan_ip() -> std::io::Result<IpAddr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0")?;
    sock.connect("192.0.2.1:9")?;
    Ok(sock.local_addr()?.ip())
}

/// Detect the LAN address through `probe`, rejecting loopback and unspecified results.
fn detect_lan_ip(probe: impl FnOnce() -> std::io::Result<IpAddr>) -> Option<IpAddr> {
    match probe() {
        Ok(ip) if !ip.is_loopback() && !ip.is_unspecified() => {
            tracing::info!(%ip, "detected LAN address");
            Some(ip)
        }
        Ok(ip) => {
            tracing::warn!(%ip, "ignoring unusable detected address");
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, "LAN address detection failed");
            None
        }
    }
}

/// This machine's address on the local network, when one can be told apart.
pub(crate) fn lan_ip() -> Option<IpAddr> {
    detect_lan_ip(probe_lan_ip)
}

/// Format `host` and `port` as a dialable `host:port`, bracketing bare IPv6.
fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Render `text` as an ASCII QR code ('#' dark, ' ' light) with a quiet zone.
pub fn qr_ascii(text: &str) -> Result<String> {
    let code = qrcode::QrCode::new(text.as_bytes())
        .map_err(|e| Error::Usage(format!("cannot make a QR code: {e}")))?;
    tracing::debug!(width = code.width(), "QR code rendered");
    Ok(code
        .render::<char>()
        .dark_color('#')
        .light_color(' ')
        .module_dimensions(2, 1)
        .build())
}

/// Print `text` as a QR code, one renderer line per row so the rows stay aligned.
pub fn print_qr(renderer: Renderer, text: &str) -> Result<()> {
    for row in qr_rows(text)? {
        renderer.line(row);
    }
    Ok(())
}

/// The rows `print_qr` emits for `text`: the ASCII QR code split into lines.
fn qr_rows(text: &str) -> Result<Vec<String>> {
    Ok(qr_ascii(text)?.lines().map(str::to_owned).collect())
}

/// `goway circle pair-host`.
pub fn pair_host_cli(paths: &Paths, renderer: Renderer, args: &CirclePairHostArgs) -> Result<()> {
    let (listener, fell_back) = bind_pairing(&args.bind, args.port, LAN_PORT)?;
    if fell_back {
        renderer.warn(format!(
            "port {LAN_PORT} is taken; using another one, which the goway firewall rules do not open"
        ));
    }
    let local = listener
        .local_addr()
        .map_err(|e| Error::Usage(e.to_string()))?;
    renderer.headline(format!("waiting {} min for a new machine", args.wait));
    let lan = lan_ip();
    let addr = advertised(args, local.port()).or_else(|| {
        if args.qr {
            lan.map(|ip| join_host_port(&ip.to_string(), local.port()))
        } else {
            None
        }
    });
    match addr {
        Some(addr) => {
            renderer.next(format!(
                "on the new machine run `goway circle pair-join {addr}`"
            ));
            if args.qr {
                print_qr(renderer, &addr)?;
            }
        }
        None if args.qr => {
            return Err(Error::Usage(
                "--qr could not detect the LAN address; pass --advertise ADDRESS".to_owned(),
            ));
        }
        None => renderer.next(format!(
            "on the new machine run `goway circle pair-join <this machine's LAN address>:{}`",
            local.port()
        )),
    }
    let code = new_code().map_err(lan_error)?;
    renderer.headline(format!("one-time pairing code: {code}"));
    let ttl = args.wait * 60;
    let announcement = pairing_announcement(args, local.port(), lan).and_then(|(source, a)| {
        match broadcaster(source) {
            Ok(socket) => Some((socket, a)),
            Err(e) => {
                renderer.warn(format!("not announcing on the network: {e}"));
                None
            }
        }
    });
    if announcement.is_some() {
        renderer
            .note("announcing on this network: `goway circle pair-join` alone finds this machine");
    }
    let stop = AtomicBool::new(false);
    let peer = std::thread::scope(|scope| {
        if let Some((socket, a)) = &announcement {
            let stop = &stop;
            scope.spawn(move || {
                goway_circle::announce(
                    socket,
                    &broadcast_to(),
                    a,
                    ANNOUNCE_INTERVAL,
                    Duration::from_secs(ttl),
                    stop,
                )
            });
        }
        let peer = serve(
            paths,
            renderer,
            &listener,
            ttl,
            &code,
            args.circle.as_deref(),
            &mut |card| approve(renderer, card),
        );
        stop.store(true, Ordering::Relaxed);
        peer
    })?;
    renderer.ok(format!("admitted `{}`", peer.card.name));
    remember_hint(paths, &peer.card.name, peer.address);
    Ok(())
}

/// `goway circle pair-join`.
pub fn pair_join_cli(paths: &Paths, renderer: Renderer, args: &CirclePairJoinArgs) -> Result<()> {
    let address = if let Some(address) = &args.address {
        address.clone()
    } else {
        renderer.note("looking for a pairing on this network");
        let findings = hear(DISCOVER_WINDOW)?;
        let found = choose(&findings, |list| ask_which(renderer, list))?;
        renderer.note(format!("found a pairing at {found}"));
        found.to_string()
    };
    let code = ask_code(renderer).ok_or_else(|| {
        Error::Usage("no valid pairing code was entered; nothing was changed".into())
    })?;
    let (out, addr) = pair_join(paths, renderer, args, &address, &code)?;
    renderer.ok(format!(
        "joined circle {} ({} members)",
        out.id, out.members
    ));
    if let Some(peer) = &args.peer {
        remember_hint(paths, peer, addr.ip());
    }
    Ok(())
}

/// Record `address` as an unsigned resolve hint for `name`; a failure only loses the hint.
fn remember_hint(paths: &Paths, name: &str, address: IpAddr) {
    let file = paths.state_file();
    let saved = State::load(&file).and_then(|mut s| {
        s.add_hint(name, &address.to_string());
        s.save(&file)
    });
    if let Err(e) = saved {
        tracing::warn!(error = %e, "could not save the peer address hint");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{CircleInitArgs, CircleSelect};
    use crate::render::ColorWhen;
    use std::path::Path;

    #[test]
    fn qr_ascii_is_ascii_square_with_quiet_zone() {
        let qr = qr_ascii("192.168.1.20:41234").unwrap();
        assert!(qr.is_ascii());
        assert!(qr.contains('#'));
        let rows: Vec<&str> = qr.lines().collect();
        assert!(rows.len() >= 21);
        assert!(rows[0].trim().is_empty());
    }

    #[test]
    fn print_qr_rows_are_aligned_ascii_and_print_succeeds() {
        let text = "192.168.1.20:41234";
        let rows = qr_rows(text).unwrap();
        assert!(rows.len() >= 21);
        assert!(rows.iter().all(|r| r.is_ascii()));
        let width = rows[0].len();
        assert!(rows.iter().all(|r| r.len() == width));
        assert!(rows.iter().any(|r| r.contains('#')));
        assert!(print_qr(Renderer::new(ColorWhen::Never), text).is_ok());
    }

    #[test]
    fn print_qr_rejects_text_too_long_for_a_qr_code() {
        let err = print_qr(Renderer::new(ColorWhen::Never), &"x".repeat(5000)).unwrap_err();
        assert!(matches!(err, Error::Usage(_)));
    }

    #[test]
    fn qr_ascii_encodes_a_full_card_length_text() {
        assert!(qr_ascii(&"gwc1.".repeat(40)).is_ok());
    }

    // frob:tests crates/goway/src/lanpair.rs::detect_lan_ip
    #[test]
    fn detect_lan_ip_accepts_lan_and_rejects_loopback_or_failure() {
        let lan: IpAddr = "192.168.1.7".parse().unwrap();
        assert_eq!(detect_lan_ip(|| Ok(lan)), Some(lan));
        assert_eq!(detect_lan_ip(|| Ok("127.0.0.1".parse().unwrap())), None);
        assert_eq!(detect_lan_ip(|| Ok("0.0.0.0".parse().unwrap())), None);
        let err = std::io::Error::other("no route");
        assert_eq!(detect_lan_ip(|| Err(err)), None);
        assert_eq!(join_host_port(&lan.to_string(), 5), "192.168.1.7:5");
    }

    #[test]
    fn advertised_prefers_flag_then_specific_bind() {
        let mk = |bind: &str, adv: Option<&str>| CirclePairHostArgs {
            port: Some(0),
            no_announce: false,
            announce_name: None,
            bind: bind.to_owned(),
            wait: 5,
            circle: None,
            advertise: adv.map(str::to_owned),
            qr: true,
        };
        assert_eq!(advertised(&mk("0.0.0.0", None), 9), None);
        assert_eq!(
            advertised(&mk("192.168.1.2", None), 9).as_deref(),
            Some("192.168.1.2:9")
        );
        assert_eq!(
            advertised(&mk("0.0.0.0", Some("10.0.0.5")), 9).as_deref(),
            Some("10.0.0.5:9")
        );
        assert_eq!(
            advertised(&mk("0.0.0.0", Some("fe80::1")), 9).as_deref(),
            Some("[fe80::1]:9")
        );
    }

    fn paths(dir: &Path) -> Paths {
        Paths {
            config_dir: dir.join("config"),
            state_dir: dir.join("state"),
            runtime_dir: None,
        }
    }

    fn quiet() -> Renderer {
        Renderer::new(ColorWhen::Never)
    }

    fn join_args(addr: SocketAddr) -> CirclePairJoinArgs {
        CirclePairJoinArgs {
            address: Some(addr.to_string()),
            role: "helper".into(),
            name: Some("newbox".into()),
            host_fp: Some("SHA256:abc".into()),
            peer: None,
        }
    }

    fn members(p: &Paths) -> Option<usize> {
        circle::list_rows(p, quiet(), &CircleSelect { circle: None })
            .ok()
            .map(|r| r.len())
    }

    /// An admin machine with a circle, a fresh joiner, and a loopback listener.
    struct Rig {
        _tmp: tempfile::TempDir,
        admin: Paths,
        joiner: Paths,
        listener: TcpListener,
    }

    fn rig() -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let admin = paths(&tmp.path().join("a"));
        let joiner = paths(&tmp.path().join("b"));
        circle::init(
            &admin,
            quiet(),
            &CircleInitArgs {
                name: "home".into(),
                machine: Some("lap".into()),
                passphrase: false,
            },
        )
        .unwrap();
        Rig {
            _tmp: tmp,
            admin,
            joiner,
            listener: bind_listener("127.0.0.1", 0).unwrap(),
        }
    }

    /// Run host and guest at once; the host approves per `host_says`, the guest types `guest_code`.
    fn pair(
        rig: &Rig,
        host_says: bool,
        guest_code: &str,
    ) -> (Result<PairedPeer>, Result<(JoinOut, SocketAddr)>) {
        let addr = rig.listener.local_addr().unwrap();
        std::thread::scope(|sc| {
            let host = sc.spawn(|| {
                serve(
                    &rig.admin,
                    quiet(),
                    &rig.listener,
                    2,
                    "1234 5678",
                    None,
                    &mut |_| host_says,
                )
            });
            let guest = sc.spawn(|| {
                pair_join(
                    &rig.joiner,
                    quiet(),
                    &join_args(addr),
                    &addr.to_string(),
                    guest_code,
                )
            });
            (host.join().unwrap(), guest.join().unwrap())
        })
    }

    // frob:tests crates/goway/src/lanpair.rs::pair_join
    // frob:tests crates/goway/src/lanpair.rs::serve
    #[test]
    fn the_right_code_and_an_approving_admin_admit_the_machine_over_loopback() {
        let rig = rig();
        let before = members(&rig.admin).unwrap();
        let (host, guest) = pair(&rig, true, "1234 5678");
        let peer = host.unwrap();
        assert_eq!(peer.card.name, "newbox");
        assert!(peer.address.is_loopback());
        let (out, _) = guest.unwrap();
        assert_eq!(out.members, 3);
        assert_eq!(members(&rig.admin), Some(before + 1));
        assert!(members(&rig.joiner).is_some());
    }

    // frob:tests crates/goway/src/lanpair.rs::pair_join
    #[test]
    fn a_wrong_code_changes_nothing_anywhere() {
        let rig = rig();
        let before = members(&rig.admin);
        let (host, guest) = pair(&rig, true, "1234 5679");
        assert!(guest.is_err());
        assert!(
            host.is_err(),
            "the host session fails and the listener times out or strikes"
        );
        assert_eq!(members(&rig.admin), before);
        assert_eq!(members(&rig.joiner), None);
    }

    // frob:tests crates/goway/src/lanpair.rs::serve
    #[test]
    fn an_admin_who_does_not_approve_changes_nothing_anywhere() {
        let rig = rig();
        let before = members(&rig.admin);
        let (host, guest) = pair(&rig, false, "1234 5678");
        assert!(guest.is_err());
        assert!(host.is_err());
        assert_eq!(members(&rig.admin), before);
        assert_eq!(members(&rig.joiner), None);
    }

    // frob:tests crates/goway/src/lanpair.rs::serve
    #[test]
    fn an_expired_listener_admits_nobody() {
        let rig = rig();
        let before = members(&rig.admin);
        let r = serve(
            &rig.admin,
            quiet(),
            &rig.listener,
            0,
            "1234 5678",
            None,
            &mut |_| true,
        );
        assert!(r.is_err());
        assert_eq!(members(&rig.admin), before);
    }

    // frob:tests crates/goway/src/lanpair.rs::serve
    #[test]
    fn a_machine_that_is_not_an_admin_cannot_host() {
        let rig = rig();
        let r = serve(
            &rig.joiner,
            quiet(),
            &rig.listener,
            5,
            "1234 5678",
            None,
            &mut |_| true,
        );
        assert!(r.is_err());
    }

    fn heard(ports: &[u16]) -> Findings {
        let mut findings = Findings::default();
        for port in ports {
            let a = Announcement::new(Offer::Pair, *port, None).unwrap();
            findings.record("127.0.0.1".parse().unwrap(), &a.encode());
        }
        findings
    }

    // frob:tests crates/goway/src/lanpair.rs::choose
    #[test]
    fn several_announcers_are_never_picked_silently() {
        assert_eq!(choose(&heard(&[5]), |_| None).unwrap().port(), 5);
        let two = heard(&[5, 6]);
        let text = choose(&two, |_| None).unwrap_err().to_string();
        assert!(
            text.contains("127.0.0.1:5") && text.contains("127.0.0.1:6"),
            "{text}"
        );
        assert_eq!(choose(&two, |_| Some(1)).unwrap().port(), 6);
        assert!(choose(&two, |_| Some(2)).is_err());
        let mut cut_off = heard(&[5]);
        cut_off.truncated = true;
        assert!(
            choose(&cut_off, |_| None).is_err(),
            "a cut-off list is not trusted"
        );
        assert!(choose(&heard(&[]), |_| Some(0)).is_err());
    }

    // frob:tests crates/goway/src/lanpair.rs::choose
    #[test]
    fn a_rogue_announcer_without_the_code_gets_nothing() {
        let rig = rig();
        let port = rig.listener.local_addr().unwrap().port();
        let addr = choose(&heard(&[port]), |_| None).unwrap();
        // The listener behind the announcement does not know the code the person reads.
        let (host, guest) = std::thread::scope(|sc| {
            let host = sc.spawn(|| {
                serve(
                    &rig.admin,
                    quiet(),
                    &rig.listener,
                    2,
                    "0000 0000",
                    None,
                    &mut |_| true,
                )
            });
            let guest = sc.spawn(|| {
                pair_join(
                    &rig.joiner,
                    quiet(),
                    &join_args(addr),
                    &addr.to_string(),
                    "1234 5678",
                )
            });
            (host.join().unwrap(), guest.join().unwrap())
        });
        assert!(host.is_err() && guest.is_err());
        assert_eq!(members(&rig.joiner), None);
    }

    // frob:tests crates/goway/src/lanpair.rs::pairing_announcement
    // frob:tests crates/goway/src/lanpair.rs::announce_source
    #[test]
    fn a_loopback_or_opted_out_host_does_not_announce() {
        let lan: IpAddr = "192.168.1.7".parse().unwrap();
        let mut args = CirclePairHostArgs {
            port: None,
            no_announce: false,
            announce_name: None,
            bind: "0.0.0.0".into(),
            wait: 5,
            circle: None,
            advertise: None,
            qr: false,
        };
        let (source, a) = pairing_announcement(&args, 9, Some(lan)).unwrap();
        assert_eq!((source, a.port, a.name), (lan, 9, None));
        for silent in ["127.0.0.1", "::1", "fe80::1", "not-an-address"] {
            args.bind = silent.into();
            assert!(
                pairing_announcement(&args, 9, Some(lan)).is_none(),
                "{silent}"
            );
        }
        args.bind = "10.0.0.3".into();
        assert_eq!(
            pairing_announcement(&args, 9, Some(lan)).unwrap().0,
            "10.0.0.3".parse::<IpAddr>().unwrap(),
            "only from the network listened on"
        );
        args.no_announce = true;
        assert!(pairing_announcement(&args, 9, Some(lan)).is_none());
    }

    // frob:tests crates/goway/src/lanpair.rs::bind_pairing
    #[test]
    fn a_taken_pairing_port_falls_back_to_a_free_one() {
        let taken = bind_listener("127.0.0.1", 0).unwrap();
        let port = taken.local_addr().unwrap().port();
        let (other, fell_back) = bind_pairing("127.0.0.1", None, port).unwrap();
        assert!(fell_back);
        assert_ne!(other.local_addr().unwrap().port(), port);
        assert!(bind_pairing("127.0.0.1", Some(port), port).is_err());
    }

    // frob:tests crates/goway/src/lanpair.rs::remember_hint
    #[test]
    fn a_paired_address_is_remembered_as_a_hint() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        remember_hint(&p, "newbox", "192.0.2.9".parse().unwrap());
        assert_eq!(
            State::load(&p.state_file()).unwrap().hints("newbox"),
            ["192.0.2.9"]
        );
    }
}
