//! `goway status`: every host's address, load, goway jobs and disk.

use crate::config::Config;
use crate::error::Result;
use crate::local;
use crate::paths::Paths;
use crate::pool::{self, Probed};
use crate::render::Renderer;
use crate::resolve::{Lookup, Prober};
use crate::state::State;

/// Human-readable bytes (binary units, one decimal).
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    #[allow(clippy::cast_precision_loss)] // display only
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The GPUs of a host, comma separated, or `none` (`-` when not yet probed).
fn gpu_summary(f: &crate::facts::Facts) -> String {
    match &f.hw {
        None => "-".to_owned(),
        Some(h) if h.gpus.is_empty() => "none".to_owned(),
        Some(h) => h
            .gpus
            .iter()
            .map(crate::facts::Gpu::summary)
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// goway's disk use against its budget: `1.2 GiB / 20.0 GiB`, `(over)` past it.
fn disk_cell(used: Option<u64>, max: Option<u64>) -> String {
    match (used, max) {
        (Some(u), Some(m)) if u > m => format!("{} / {} (over)", human_bytes(u), human_bytes(m)),
        (Some(u), Some(m)) => format!("{} / {}", human_bytes(u), human_bytes(m)),
        (Some(u), None) => human_bytes(u),
        _ => "-".to_owned(),
    }
}

/// The free-space cell: the figure goway schedules by, and on WSL both figures it is the smaller
/// of (`46.2 GiB (C: drive 46.2 GiB, inside WSL 722.5 GiB)`).
pub fn free_cell(probe: &crate::pool::Probe) -> String {
    let Some(free) = probe.disk_free else {
        return "-".to_owned();
    };
    match &probe.win {
        Some(w) => format!(
            "{} ({}: drive {}{}, inside WSL {}{})",
            human_bytes(free),
            w.letter,
            human_bytes(w.free),
            if w.assumed { ", assumed" } else { "" },
            w.ext4_free.map_or_else(|| "-".to_owned(), human_bytes),
            if w.reserve > 0 {
                format!("; reserve {}", human_bytes(w.reserve))
            } else {
                String::new()
            }
        ),
        None => human_bytes(free),
    }
}

/// Whether a plain `goway run` considers the host: `yes`, or `no (windows)` for another OS family.
fn pool_cell(facts: &crate::facts::Facts, pool_os: &str) -> String {
    match facts.os.as_deref() {
        Some(os) if !os.eq_ignore_ascii_case(pool_os) => format!("no ({os})"),
        _ => "yes".to_owned(),
    }
}

// frob:ticket 01M42RAM7D56M1KH49NTGZTRVF
/// One warning per reached host whose clock is over 2 s off, with the fix.
pub fn clock_warnings(probed: &[Probed<'_>]) -> Vec<String> {
    probed
        .iter()
        .filter_map(|p| {
            let (found, probe) = p.result.as_ref().ok()?;
            let windows = probe.facts.os.as_deref() == Some("windows")
                || found.kind != crate::transport::Kind::Unix;
            crate::facts::clock::warning(&p.host.name, probe.facts.clock_offset_ms?, windows)
        })
        .collect()
}

/// The status table rows (header first); pure so it can be tested.
pub fn rows(
    probed: &[Probed<'_>],
    local_in_pool: bool,
    pool_os: &str,
    owner_idle: std::time::Duration,
) -> Vec<Vec<String>> {
    let mut rows = vec![
        [
            "host",
            "address",
            "arch",
            "default pool",
            "cores",
            "ram avail/total",
            "gpu",
            "features",
            "load 1/5/15",
            "jobs",
            "owner",
            "goway disk",
            "free",
            "facts",
        ]
        .map(str::to_owned)
        .to_vec(),
    ];
    for p in probed {
        match &p.result {
            Ok((found, probe)) => rows.push(vec![
                p.host.name.clone(),
                if found.is_local() {
                    format!(
                        "{} ({})",
                        found.target.address,
                        if local_in_pool {
                            "in the pool"
                        } else {
                            "not in the pool"
                        }
                    )
                } else {
                    format!("{} ({})", found.target.address, found.source)
                },
                probe.arch.clone(),
                pool_cell(&probe.facts, pool_os),
                probe.cores.to_string(),
                crate::facts::ram_summary(&probe.facts),
                gpu_summary(&probe.facts),
                crate::facts::feature_summary(probe.facts.hw.as_ref()),
                format!(
                    "{:.2} {:.2} {:.2}",
                    probe.load[0], probe.load[1], probe.load[2]
                ),
                format!("{}/{}", probe.jobs, p.host.job_limit(probe.cores)),
                if found.is_local() {
                    "-".to_owned()
                } else {
                    crate::pool::owner_use(probe, owner_idle).summary()
                },
                disk_cell(probe.disk_used, probe.disk_max),
                free_cell(probe),
                crate::facts::age_summary(probe.facts.hw_age),
            ]),
            Err(_) => rows.push(vec![
                p.host.name.clone(),
                "unreachable".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
            ]),
        }
    }
    rows
}

/// One line per host that has recorded memory peaks: each repository id with its peak
/// (against the host's total memory), so a peak too big for the host is easy to spot.
pub fn peak_lines(probed: &[Probed<'_>]) -> Vec<String> {
    probed
        .iter()
        .filter_map(|p| {
            let (_, probe) = p.result.as_ref().ok()?;
            if probe.mem_peaks.is_empty() {
                return None;
            }
            let peaks: Vec<String> = probe
                .mem_peaks
                .iter()
                .map(|(id, peak)| format!("{id} {}", human_bytes(*peak)))
                .collect();
            let total = probe
                .facts
                .mem_total
                .map_or_else(String::new, |t| format!(" (host has {})", human_bytes(t)));
            Some(format!(
                "{}: recorded memory peaks{total}: {}",
                p.host.name,
                peaks.join(", ")
            ))
        })
        .collect()
}

/// `goway status`. Exits 0 even when hosts are unreachable (it reports).
pub fn status(
    paths: &Paths,
    renderer: Renderer,
    lookup: &(dyn Lookup + Sync),
    prober: &(dyn Prober + Sync),
    refresh: bool,
) -> Result<u8> {
    let config = Config::load(&paths.config_file())?;
    if config.hosts.is_empty() && config.local.is_none() {
        renderer.note(format_args!(
            "no hosts configured in {}; add one with `goway host add NAME`",
            paths.config_file().display()
        ));
        return Ok(0);
    }
    let mut state = State::load(&paths.state_file())?;
    state.refresh_facts = refresh;
    let local_host = local::host(&config);
    let mut results = pool::probe_all(&config, &mut state, lookup, prober, true);
    // `[local]` configured (and not shadowed by a host called local): a row for this machine.
    if config.local.is_some() && config.host(local::NAME).is_err() {
        let result = local::candidate(
            &config,
            &local::jobs_dir(paths),
            &mut state,
            true,
            crate::resolve::Source::Local,
        )
        .map(|(_, found, probe)| (found, probe));
        results.push(Probed {
            host: &local_host,
            result,
        });
    }
    if let Err(e) = state.save(&paths.state_file()) {
        tracing::warn!(error = %e, "cannot cache host addresses");
    }
    renderer.table(&rows(
        &results,
        config.local_in_pool(),
        crate::needs::laptop_os(),
        config.defaults.owner_idle,
    ));
    for line in clock_warnings(&results) {
        renderer.warn(line);
    }
    let peaks = peak_lines(&results);
    for line in &peaks {
        renderer.note(line);
    }
    if !peaks.is_empty() {
        renderer.note(
            "a peak not renewed for 14 days is ignored; a stale one can hold a repository back sooner: `goway gc --repo ID` forgets it (`goway gc --all` forgets every one), `goway run --ignore-footprint` skips the check for one run",
        );
    }
    for p in &results {
        match &p.result {
            Err(e) => renderer.warn(format_args!("{}: {e}", p.host.name)),
            Ok((_, probe)) => {
                if let Some(w) = probe
                    .facts
                    .hw
                    .as_ref()
                    .and_then(crate::facts::elevated_interop_warning)
                {
                    renderer.warn(format_args!("{}: SECURITY: {w}", p.host.name));
                }
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    // frob:tests crates/goway/src/status.rs::clock_warnings
    #[test]
    fn status_warns_only_for_clocks_over_two_seconds_off() {
        use crate::config::HostConfig;
        use crate::resolve::{Found, Source};
        use crate::ssh::Target;
        let host = |n: &str| HostConfig {
            name: n.to_owned(),
            ..HostConfig::default()
        };
        let (a, b, c) = (host("helios"), host("orion"), host("vega"));
        let ok = |h: &'static HostConfig, ms: Option<i64>| {
            let found = Found {
                kind: crate::transport::Kind::Unix,
                target: Target {
                    name: "h".to_owned(),
                    address: "192.0.2.1".to_owned(),
                    port: 22,
                    user: None,
                    identity: None,
                },
                source: Source::Cached,
                output: String::new(),
            };
            let mut probe = crate::pool::parse_probe(
                "arch=x86_64\nhostname=h\ncores=4\nload1=0\nload5=0\nload15=0\njobs=0\n",
            )
            .unwrap();
            probe.facts.clock_offset_ms = ms;
            Probed {
                host: h,
                result: Ok((found, probe)),
            }
        };
        let leak = |h: HostConfig| -> &'static HostConfig { Box::leak(Box::new(h)) };
        let probed = [
            ok(leak(a), Some(5_000)),
            ok(leak(b), Some(1_500)),
            ok(leak(c), None),
        ];
        let lines = clock_warnings(&probed);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("helios: clock is 5.0 s ahead"),
            "{lines:?}"
        );
        assert!(lines[0].contains("hwclock -s"));
    }

    // frob:tests crates/goway/src/status.rs::rows
    #[test]
    fn rows_show_gpu_ram_and_features_and_stay_aligned() {
        use crate::config::HostConfig;
        use crate::facts::{Facts, Gpu, StaticFacts};
        use crate::resolve::{Found, Source};
        use crate::ssh::Target;
        let host = HostConfig {
            name: "helios".to_owned(),
            ..HostConfig::default()
        };
        let found = Found {
            kind: crate::transport::Kind::Unix,
            target: Target {
                name: "helios".to_owned(),
                address: "192.0.2.1".to_owned(),
                port: 22,
                user: None,
                identity: None,
            },
            source: Source::Cached,
            output: String::new(),
        };
        let gib = 1024u64 * 1024 * 1024;
        let probe = crate::pool::Probe {
            arch: "x86_64".to_owned(),
            hostname: "h".to_owned(),
            cores: 8,
            load: [0.0; 3],
            jobs: 0,
            disk_used: None,
            disk_free: None,
            disk_max: None,
            win: None,
            footprints: std::collections::BTreeMap::new(),
            mem_peaks: std::collections::BTreeMap::new(),
            mem_levels: std::collections::BTreeMap::new(),
            mem_reserved: 0,
            repo_jobs: std::collections::BTreeMap::new(),
            facts: Facts {
                os: Some("linux".to_owned()),
                mem_total: Some(16 * gib),
                mem_avail: Some(8 * gib),
                hw: Some(StaticFacts {
                    gpus: vec![Gpu {
                        vendor: "nvidia".to_owned(),
                        name: "RTX 4090".to_owned(),
                        mem_mib: Some(24576),
                        driver: None,
                        cuda: Some("12.5".to_owned()),
                    }],
                    cpu_features: vec!["avx2".to_owned()],
                    kvm: true,
                    ..StaticFacts::default()
                }),
                hw_age: Some(7200),
                ..Facts::default()
            },
        };
        let probed = vec![
            Probed {
                host: &host,
                result: Ok((found, probe)),
            },
            Probed {
                host: &host,
                result: Err(crate::error::Error::Usage("x".to_owned())),
            },
        ];
        let rows = rows(&probed, false, "linux", std::time::Duration::from_secs(300));
        assert!(rows.iter().all(|r| r.len() == rows[0].len()));
        let line = rows[1].join(" | ");
        assert!(line.contains("8.0/16.0 GiB"), "{line}");
        assert!(line.contains("RTX 4090 24 GiB cuda 12.5"), "{line}");
        assert!(line.contains("avx2 kvm"), "{line}");
        assert!(line.contains("2h ago"), "{line}");
    }

    // frob:ticket 01M42EZ3TAWHTCJ4MWVYKNEA39
    // frob:tests crates/goway/src/status.rs::pool_cell
    #[test]
    fn status_marks_hosts_the_default_pool_uses() {
        let facts = |os: &str| crate::facts::Facts {
            os: Some(os.to_owned()),
            ..crate::facts::Facts::default()
        };
        assert_eq!(pool_cell(&facts("linux"), "linux"), "yes");
        assert_eq!(pool_cell(&facts("windows"), "linux"), "no (windows)");
        assert_eq!(pool_cell(&crate::facts::Facts::default(), "linux"), "yes");
    }

    #[test]
    fn disk_cell_shows_use_against_budget() {
        let gib = 1u64 << 30;
        assert_eq!(disk_cell(Some(gib), Some(20 * gib)), "1.0 GiB / 20.0 GiB");
        assert_eq!(
            disk_cell(Some(21 * gib), Some(20 * gib)),
            "21.0 GiB / 20.0 GiB (over)"
        );
        assert_eq!(disk_cell(Some(gib), None), "1.0 GiB");
        assert_eq!(disk_cell(None, None), "-");
    }

    #[test]
    fn bytes_are_human() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    // frob:ticket 01M43Z0NPW4WH9YNZGXAW0DHW0
    // frob:tests crates/goway/src/status.rs::peak_lines
    #[test]
    fn recorded_peaks_are_listed_per_host() {
        let mut p = crate::pool::parse_probe(
            "arch=x86_64\nhostname=h\ncores=4\nload1=0\nload5=0\nload15=0\njobs=0\nmempeak.abc=7838315315\n",
        )
        .unwrap();
        p.facts.mem_total = Some(8 << 30);
        let h = crate::config::HostConfig::default();
        let probed = vec![Probed {
            host: &h,
            result: Ok((
                crate::resolve::Found {
                    kind: crate::transport::Kind::Unix,
                    target: crate::ssh::Target {
                        name: "h".to_owned(),
                        address: "192.0.2.1".to_owned(),
                        port: 22,
                        user: None,
                        identity: None,
                    },
                    source: crate::resolve::Source::Cached,
                    output: String::new(),
                },
                p,
            )),
        }];
        let lines = peak_lines(&probed);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("abc 7.3 GiB") && lines[0].contains("host has 8.0 GiB"),
            "{}",
            lines[0]
        );
    }
}
