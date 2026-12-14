# Threat model: LAN discovery

Discovery lets `goway circle pair-join` find a machine running `pair-host` without anyone typing
an address. It is a convenience only. It authenticates nothing and grants nothing: the eight-digit
code (CPace), the approval by the person at the admin machine and the pinned keys are unchanged.

## Design

- One direction. The admin machine (`pair-host`, or an explicit `goway circle announce`) sends a
  UDP broadcast once a second to port 47811. It never reads a discovery packet and never replies to
  one.
- The other side (`pair-join` with no address, or `goway circle discover`) listens on UDP port
  47811 for a few seconds, then stops. It sends nothing.
- A packet is one small JSON object: a protocol marker and version, what is being announced
  (`pair` or `here`), a TCP port and, only when the person asked for it, a name. The address is the
  packet's source address. No key, fingerprint, circle id, user name or version of goway is sent.

## Assets

The circle (who may run commands on whom), the pairing code, and the machines' availability.

## Attackers

Anyone who can send or receive packets on the same network: a guest on a home network, another
user of an office or public network, a compromised device.

## Threats and mitigations

Each mitigation names the test that enforces it (in `crates/goway-circle/src/discover.rs` unless
another file is given).

| # | Threat | Mitigation | Test |
|---|--------|------------|------|
| 1 | Spoofed or rogue announcer makes a new machine connect to the attacker | The connection still has to pass CPace with the code shown on the real admin screen; the attacker gets one online guess in 10^8 per connection, and nothing is stored on failure | `a_rogue_announcer_without_the_code_gets_nothing` (`crates/goway/src/lanpair.rs`) |
| 2 | Several announcers, one of them rogue | No machine is picked silently: with more than one the person chooses, and without a terminal the command stops and lists them | `several_announcers_are_never_picked_silently` (`crates/goway/src/lanpair.rs`) |
| 3 | A packet points the listener at a machine outside the local network | Only private, link-local and loopback source addresses are accepted | `only_local_source_addresses_are_accepted` |
| 4 | Amplification or reflection with a forged source address | The announcer never answers anything; it sends at a fixed rate for a bounded time | `the_announcer_sends_a_bounded_number_and_never_replies` |
| 5 | Flood of announcements (memory, or burying the real machine) | Oversized packets are dropped, duplicates are merged, at most 16 distinct machines are kept, and a full list is reported and never auto-picked; listening ends at a fixed deadline however busy the port is | `a_flood_is_bounded_and_marked_truncated`, `listening_ends_under_constant_traffic` |
| 6 | Hostile packet content (parser abuse, terminal escape codes) | Strict JSON with no unknown fields; names are limited to 32 characters of letters, digits, `.`, `_` and `-` | `malformed_and_hostile_packets_are_ignored` |
| 7 | Announcements disclose information | Marker, version, kind and port only; a name is sent only with `--announce-name` | `a_pairing_announcement_carries_the_minimum` |
| 8 | A listener or announcer left running | Announcing stops when `pair-host` returns or the `announce` time is up (at most one hour); listening lasts seconds; no service or scheduled task does either | `announcing_stops_when_told` |
| 9 | Announcing on a network where nobody should know | `pair-host --no-announce` sends nothing; a loopback `--bind` never announces | `a_loopback_or_opted_out_host_does_not_announce` (`crates/goway/src/lanpair.rs`) |

## What is off by default

Outside `pair-host`, `pair-join`, `announce` and `discover` nothing is sent and nothing listens.
No firewall port is opened by installing: the rules exist only after `goway-setup install --host
--lan-pairing` (Windows) or `goway circle firewall --apply` (Linux, macOS).
The Windows rules (Private profile, local subnet) and the Linux rules (one network) limit who
can reach the ports. The macOS rule does not: it allows the goway program from any source, so
there only the checks above apply.

## Residual risks, accepted

- An attacker on the network can stop discovery (flooding, or filling the list) and can stop a
  pairing by using up the listener's attempts. The answer is to type the address, or to pair on a
  network you trust, or with the card and welcome strings.
- Announcing tells the local network that a goway pairing is open. That also tells an attacker
  where to try codes; the listener's strike limit and expiry bound the attempts.
- A machine that relays the whole exchange between the two real machines sees the card and the
  welcome (signed public data, not secrets) and cannot change them. This is true with or without
  discovery.
- Limited broadcast does not cross routers, and on a machine with several interfaces it may leave
  through only one.
