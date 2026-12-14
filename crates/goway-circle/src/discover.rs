//! LAN discovery: a one-way UDP broadcast that says "a pairing is open here".
//!
//! The announcer only sends; it never reads a packet, so it can neither be attacked through its
//! parser nor be used to amplify traffic. The listener only receives, for a bounded time, and
//! keeps a bounded list. Everything learned here is an untrusted hint: the pairing code, the
//! person's approval and the pinned keys decide what happens next. See
//! `docs/threat-model-discovery.md`.

use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// How often an announcer sends.
pub const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(1);
/// The longest an announcer runs, whatever the caller asks.
pub const MAX_ANNOUNCE: Duration = Duration::from_secs(3600);
/// Largest packet the listener reads; anything longer is dropped.
pub const MAX_PACKET: usize = 256;
/// Most distinct machines the listener keeps.
pub const MAX_FOUND: usize = 16;
/// Longest announced name.
pub const MAX_NAME: usize = 32;
/// Protocol version carried in every packet.
const VERSION: u8 = 1;
/// How long one receive or sleep may last, so deadlines and stop requests are honored.
const TICK: Duration = Duration::from_millis(50);

/// What an announcement offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Offer {
    /// A pairing listener is open on the announced TCP port.
    Pair,
    /// A goway machine saying it is here; nothing to connect to.
    Here,
}

/// The content of one packet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Announcement {
    /// Protocol marker and version.
    goway: u8,
    /// What is offered.
    #[serde(rename = "k")]
    pub kind: Offer,
    /// The pairing TCP port (0 for [`Offer::Here`]).
    #[serde(rename = "p")]
    pub port: u16,
    /// A name, only when the person asked for one to be sent.
    #[serde(rename = "n", default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Whether `name` may be announced or shown: short, and nothing a terminal would interpret.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl Announcement {
    /// An announcement, or `None` when the name is not [`valid_name`] or a pairing has no port.
    pub fn new(kind: Offer, port: u16, name: Option<String>) -> Option<Self> {
        let a = Self {
            goway: VERSION,
            kind,
            port,
            name,
        };
        a.is_sane().then_some(a)
    }

    fn is_sane(&self) -> bool {
        self.goway == VERSION
            && (self.kind == Offer::Here || self.port != 0)
            && self.name.as_deref().is_none_or(valid_name)
    }

    /// The bytes sent on the wire.
    ///
    /// # Panics
    /// Never in practice: every field is a string, a number or an enum without data.
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a plain struct always serializes")
    }

    /// Parse a packet; `None` for anything that is not exactly a well-formed announcement.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_PACKET {
            return None;
        }
        serde_json::from_slice::<Self>(bytes)
            .ok()
            .filter(Self::is_sane)
    }
}

/// Whether a packet from `ip` can be from the local network.
pub fn is_local_source(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local() || v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// One machine heard announcing; every field is an untrusted hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The packet's source address with the announced port.
    pub address: SocketAddr,
    /// What it offers.
    pub kind: Offer,
    /// The name it sent, if any.
    pub name: Option<String>,
}

/// What a listening window heard.
#[derive(Debug, Clone, Default)]
pub struct Findings {
    /// Distinct machines, in the order first heard.
    pub found: Vec<Found>,
    /// More machines were heard than [`MAX_FOUND`]; the list cannot be trusted to be complete.
    pub truncated: bool,
}

impl Findings {
    /// Take one received packet into account.
    pub fn record(&mut self, from: IpAddr, bytes: &[u8]) {
        if !is_local_source(from) {
            debug!(%from, "discovery packet from outside the local network ignored");
            return;
        }
        let Some(a) = Announcement::decode(bytes) else {
            debug!(%from, "malformed discovery packet ignored");
            return;
        };
        let address = SocketAddr::new(from, a.port);
        if self
            .found
            .iter()
            .any(|f| f.address == address && f.kind == a.kind)
        {
            return;
        }
        if self.found.len() >= MAX_FOUND {
            if !self.truncated {
                warn!(
                    limit = MAX_FOUND,
                    "too many announcers; the list is cut off"
                );
            }
            self.truncated = true;
            return;
        }
        info!(%address, kind = ?a.kind, "heard a goway announcement");
        self.found.push(Found {
            address,
            kind: a.kind,
            name: a.name,
        });
    }
}

/// Listen on `socket` for `window`, however much arrives, and report what was heard.
pub fn listen(socket: &UdpSocket, window: Duration) -> std::io::Result<Findings> {
    socket.set_read_timeout(Some(TICK))?;
    let deadline = Instant::now() + window;
    let mut findings = Findings::default();
    // One byte more than the limit, so an oversized packet is seen as such.
    let mut buf = [0u8; MAX_PACKET + 1];
    while Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((n, from)) => findings.record(from.ip(), &buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            // Windows reports an oversized datagram as an error; drop it and carry on.
            Err(e) => {
                debug!(error = %e, "discovery receive failed");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
    Ok(findings)
}

/// Send `announcement` to `destinations` every `interval` until `stop` is set or `max`
/// (capped at [`MAX_ANNOUNCE`]) passes. Never reads from `socket`. Returns the rounds sent.
pub fn announce(
    socket: &UdpSocket,
    destinations: &[SocketAddr],
    announcement: &Announcement,
    interval: Duration,
    max: Duration,
    stop: &AtomicBool,
) -> u64 {
    let bytes = announcement.encode();
    let deadline = Instant::now() + max.min(MAX_ANNOUNCE);
    let mut rounds = 0;
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        if Instant::now() >= next {
            for to in destinations {
                if let Err(e) = socket.send_to(&bytes, to) {
                    debug!(%to, error = %e, "could not send the announcement");
                }
            }
            rounds += 1;
            next = Instant::now() + interval;
        }
        std::thread::sleep(TICK.min(interval));
    }
    info!(rounds, "stopped announcing");
    rounds
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn udp() -> (UdpSocket, SocketAddr) {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        let a = s.local_addr().unwrap();
        (s, a)
    }

    fn lan(n: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, n))
    }

    fn pair(port: u16) -> Announcement {
        Announcement::new(Offer::Pair, port, None).unwrap()
    }

    // frob:tests crates/goway-circle/src/discover.rs::Announcement
    #[test]
    fn a_pairing_announcement_carries_the_minimum() {
        let text = String::from_utf8(pair(47811).encode()).unwrap();
        assert_eq!(text, r#"{"goway":1,"k":"pair","p":47811}"#);
        let named = Announcement::new(Offer::Here, 0, Some("orion".into())).unwrap();
        assert_eq!(Announcement::decode(&named.encode()), Some(named));
    }

    // frob:tests crates/goway-circle/src/discover.rs::is_local_source
    #[test]
    fn only_local_source_addresses_are_accepted() {
        let mut f = Findings::default();
        for ip in [
            "8.8.8.8",
            "203.0.113.9",
            "2001:db8::1",
            "0.0.0.0",
            "255.255.255.255",
        ] {
            f.record(ip.parse().unwrap(), &pair(1).encode());
        }
        assert!(f.found.is_empty());
        for ip in [
            "10.0.0.2",
            "172.16.4.4",
            "192.168.1.9",
            "169.254.3.3",
            "fe80::1",
            "fd00::2",
        ] {
            assert!(is_local_source(ip.parse().unwrap()), "{ip}");
        }
    }

    // frob:tests crates/goway-circle/src/discover.rs::Findings
    #[test]
    fn malformed_and_hostile_packets_are_ignored() {
        let mut f = Findings::default();
        let oversized = format!(
            r#"{{"goway":1,"k":"pair","p":5}}{}"#,
            " ".repeat(MAX_PACKET)
        );
        let long = format!(r#"{{"goway":1,"k":"pair","p":5,"n":"{}"}}"#, "a".repeat(33));
        for bad in [
            "",
            "junk",
            r#"{"goway":2,"k":"pair","p":5}"#,
            r#"{"goway":1,"k":"pair","p":0}"#,
            r#"{"goway":1,"k":"run","p":5}"#,
            r#"{"goway":1,"k":"pair","p":70000}"#,
            r#"{"goway":1,"k":"pair","p":5,"key":"x"}"#,
            "{\"goway\":1,\"k\":\"pair\",\"p\":5,\"n\":\"\\u001b[2J\"}",
            r#"{"goway":1,"k":"pair","p":5,"n":"a b"}"#,
            oversized.as_str(),
            long.as_str(),
        ] {
            f.record(lan(2), bad.as_bytes());
        }
        assert!(f.found.is_empty(), "{:?}", f.found);
    }

    // frob:tests crates/goway-circle/src/discover.rs::Findings
    #[test]
    fn a_flood_is_bounded_and_marked_truncated() {
        let mut f = Findings::default();
        for _ in 0..3 {
            f.record(lan(1), &pair(5).encode());
        }
        assert_eq!(f.found.len(), 1);
        assert!(!f.truncated);
        for port in 1..=1000 {
            f.record(lan(2), &pair(port).encode());
        }
        assert_eq!(f.found.len(), MAX_FOUND);
        assert!(f.truncated);
    }

    // frob:tests crates/goway-circle/src/discover.rs::listen
    #[test]
    fn listening_ends_under_constant_traffic() {
        let (rx, to) = udp();
        let (tx, _) = udp();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let _ = tx.send_to(&pair(9).encode(), to);
                    let _ = tx.send_to(&[b'x'; 600], to);
                }
            });
            let started = Instant::now();
            let found = listen(&rx, Duration::from_millis(300)).unwrap();
            stop.store(true, Ordering::Relaxed);
            assert!(started.elapsed() < Duration::from_secs(5));
            assert_eq!(found.found.len(), 1);
        });
    }

    // frob:tests crates/goway-circle/src/discover.rs::announce
    #[test]
    fn the_announcer_sends_a_bounded_number_and_never_replies() {
        let (rx, to) = udp();
        let (tx, from) = udp();
        let (probe, _) = udp();
        probe.send_to(&pair(1).encode(), from).unwrap();
        let rounds = announce(
            &tx,
            &[to],
            &pair(7),
            Duration::from_millis(100),
            Duration::from_millis(350),
            &AtomicBool::new(false),
        );
        assert!((1..=5).contains(&rounds), "{rounds}");
        let found = listen(&rx, Duration::from_millis(100)).unwrap();
        assert_eq!(found.found[0].address.port(), 7);
        probe
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        assert!(probe.recv_from(&mut [0u8; 64]).is_err(), "nothing answers");
    }

    // frob:tests crates/goway-circle/src/discover.rs::announce
    #[test]
    fn announcing_stops_when_told() {
        let (_rx, to) = udp();
        let (tx, _) = udp();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                announce(
                    &tx,
                    &[to],
                    &pair(7),
                    Duration::from_millis(20),
                    Duration::from_secs(600),
                    &stop,
                )
            });
            std::thread::sleep(Duration::from_millis(60));
            stop.store(true, Ordering::Relaxed);
            let started = Instant::now();
            h.join().unwrap();
            assert!(started.elapsed() < Duration::from_secs(5));
        });
    }
}
