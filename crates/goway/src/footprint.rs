//! What a repository needs on a helper's disk, and whether a helper has room.
//!
//! Each helper records the peak footprint of every repository it has built
//! (slot tree plus target and build dirs, measured with `du` after a run)
//! and reports them in its probe as `footprint.<repo id>=BYTES`. Before a
//! run is placed, a helper whose free space plus what the disk budget could
//! evict is below the footprint plus a margin is held back like one short
//! of memory: the queue waits for it instead of the build filling the disk
//! (mold's "Disk full?", a bus error in clang). The margin constants are
//! sent to the helper in the `room:` word so both sides agree.

use std::collections::BTreeMap;

use crate::pool::Probe;
use crate::status::human_bytes;

/// How long a helper's recorded disk or memory peak counts (`PEAK_DAYS` in `remote.sh`): a
/// record not renewed for this long is ignored, so one old peak cannot hold a repository back
/// for ever (a held-back host never runs it, so nothing else would replace the figure).
pub const PEAK_DAYS: u32 = 14;

/// The smallest margin kept free on top of a footprint (1 GiB).
pub const MIN_MARGIN: u64 = 1 << 30;

/// The margin as a percentage of the footprint, when larger than [`MIN_MARGIN`].
pub const MARGIN_PERCENT: u64 = 10;

/// The prefix of a footprint line in the probe's output.
pub const KEY_PREFIX: &str = "footprint.";

/// The margin kept on top of a footprint of `footprint` bytes.
pub fn margin(footprint: u64) -> u64 {
    MIN_MARGIN.max(footprint.saturating_mul(MARGIN_PERCENT) / 100)
}

/// The space a run of a repository with `footprint` bytes needs: footprint plus margin.
pub fn required(footprint: u64) -> u64 {
    footprint.saturating_add(margin(footprint))
}

/// The option word that gives a helper the margin rule (`room:MIN:PERCENT`).
pub fn room_word() -> String {
    format!("room:{MIN_MARGIN}:{MARGIN_PERCENT}")
}

/// The footprints in a probe's `key=value` lines, by repository id.
pub fn parse(kv: &BTreeMap<&str, &str>) -> BTreeMap<String, u64> {
    parse_prefixed(kv, KEY_PREFIX)
}

/// The `PREFIX<repo id>=BYTES` lines of a probe, by well-formed repository id.
fn parse_prefixed(kv: &BTreeMap<&str, &str>, prefix: &str) -> BTreeMap<String, u64> {
    kv.iter()
        .filter_map(|(k, v)| {
            let id = k.strip_prefix(prefix)?;
            let ok = !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
            ok.then(|| Some((id.to_owned(), v.parse().ok()?)))?
        })
        .collect()
}

/// The prefix of a memory peak line in the probe's output.
pub const MEM_KEY_PREFIX: &str = "mempeak.";

/// The smallest memory margin kept on top of a peak (256 MiB).
pub const MEM_MIN_MARGIN: u64 = 256 << 20;

/// The memory a run of a repository whose job tree peaked at `peak` bytes needs:
/// the peak plus the larger of [`MEM_MIN_MARGIN`] and a tenth of it.
pub fn mem_required(peak: u64) -> u64 {
    peak.saturating_add(MEM_MIN_MARGIN.max(peak / 10))
}

/// The memory peaks in a probe's `key=value` lines, by repository id.
pub fn parse_mem_peaks(kv: &BTreeMap<&str, &str>) -> BTreeMap<String, u64> {
    parse_prefixed(kv, MEM_KEY_PREFIX)
}

/// The prefix of a per-parallelism-level memory peak line (`mempeakj.<repo id>.<jobs>=BYTES`).
pub const MEM_LEVEL_PREFIX: &str = "mempeakj.";

/// The memory peaks per parallelism level in a probe's `key=value` lines, by repository id
/// then job count (zero job counts and malformed ids are dropped).
pub fn parse_mem_levels(kv: &BTreeMap<&str, &str>) -> BTreeMap<String, BTreeMap<u32, u64>> {
    let mut out: BTreeMap<String, BTreeMap<u32, u64>> = BTreeMap::new();
    for (key, peak) in parse_prefixed(kv, MEM_LEVEL_PREFIX) {
        let Some((id, jobs)) = key.rsplit_once('.') else {
            continue;
        };
        let Some(jobs) = jobs.parse::<u32>().ok().filter(|j| *j > 0) else {
            continue;
        };
        out.entry(id.to_owned()).or_default().insert(jobs, peak);
    }
    out
}

/// The prefix of a per-repository running-jobs line (`jobs.<repo id>=N`).
pub const JOBS_KEY_PREFIX: &str = "jobs.";

/// The pseudo repository id for running jobs whose repository is not known (an older helper,
/// a Windows one, or a claim that named none): every repository is held behind them.
pub const UNATTRIBUTED: &str = "-";

/// The running jobs per repository id in a probe's `key=value` lines. `total` is the probe's
/// overall count: when it is above zero and no line attributes it, the jobs are unattributed.
pub fn parse_repo_jobs(kv: &BTreeMap<&str, &str>, total: u32) -> BTreeMap<String, u32> {
    let mut out: BTreeMap<String, u32> = parse_prefixed(kv, JOBS_KEY_PREFIX)
        .into_iter()
        .filter_map(|(id, n)| Some((id, u32::try_from(n).ok()?)))
        .filter(|(_, n)| *n > 0)
        .collect();
    if total > 0 && out.is_empty() {
        out.insert(UNATTRIBUTED.to_owned(), total);
    }
    out
}

/// The goway jobs on `probe`'s host that a run keyed `key` (a repository id, or
/// `<repo id>_<command>`) must wait behind when it has no memory record: those of its own
/// repository, plus every job whose repository is not known.
pub fn jobs_ahead(probe: &Probe, key: &str) -> u32 {
    let attributed: u32 = probe.repo_jobs.values().sum();
    let mut ahead = probe.jobs.saturating_sub(attributed);
    for (id, &n) in &probe.repo_jobs {
        let own = key == id
            || key
                .strip_prefix(id.as_str())
                .is_some_and(|r| r.starts_with('_'));
        if own || id == UNATTRIBUTED {
            ahead += n;
        }
    }
    ahead
}

/// How a helper's memory stands against one repository's peak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemRoom {
    /// No peak is known, or the helper did not report its memory: nothing to judge.
    Unknown,
    /// Available memory covers the peak and margin.
    Fits,
    /// The helper's total memory is below the peak and margin: it can never run this.
    TooSmall {
        /// The helper's total memory.
        total: u64,
        /// The recorded peak itself.
        peak: u64,
        /// Peak plus margin.
        need: u64,
    },
    /// No peak is on record on any host and goway jobs of the same repository (or of unknown
    /// repository) already run here: the run waits to be measured alone, so a host with no
    /// records is not flooded. Other repositories' runs do not hold it back.
    Unmeasured {
        /// Goway jobs running (or claimed) on the helper.
        jobs: u32,
    },
    /// Too little is available, but no goway job runs here, so waiting frees nothing: the run
    /// goes alone, with a warning.
    Alone {
        /// Bytes available now.
        avail: u64,
        /// Peak plus margin.
        need: u64,
    },
    /// Enough in total, but too little is available now while goway jobs run: wait.
    Short {
        /// Bytes available now.
        avail: u64,
        /// Peak plus margin.
        need: u64,
    },
}

/// Fill each probe's missing memory peaks with the largest one any probe reports, so a fresh
/// or restarted helper is judged by what other helpers measured, not admitted blind.
pub fn share_mem_peaks<'a>(probes: impl IntoIterator<Item = &'a mut Probe>) {
    let mut probes: Vec<&mut Probe> = probes.into_iter().collect();
    let mut largest: BTreeMap<String, u64> = BTreeMap::new();
    for p in &probes {
        for (id, &peak) in &p.mem_peaks {
            let slot = largest.entry(id.clone()).or_insert(peak);
            *slot = (*slot).max(peak);
        }
    }
    // The same for per-level peaks: a host with no levels of its own is judged by what others measured.
    let mut levels: BTreeMap<String, BTreeMap<u32, u64>> = BTreeMap::new();
    for p in &probes {
        for (id, by_level) in &p.mem_levels {
            for (&jobs, &peak) in by_level {
                let slot = levels
                    .entry(id.clone())
                    .or_default()
                    .entry(jobs)
                    .or_insert(peak);
                *slot = (*slot).max(peak);
            }
        }
    }
    for p in &mut probes {
        for (id, by_level) in &levels {
            // A host that measured the repository itself is fitted from its own levels alone: a
            // heavier command's levels from another host (a whole ci alias against a test run)
            // would otherwise force their fixed part onto it. Only a host with none borrows.
            if p.mem_levels.get(id).is_some_and(|own| !own.is_empty()) {
                continue;
            }
            p.mem_levels.insert(id.clone(), by_level.clone());
        }
    }
    for p in &mut probes {
        for (id, &peak) in &largest {
            if !p.mem_peaks.contains_key(id) {
                tracing::debug!(repo = id, peak, host = %p.hostname, "memory peak estimated from another host");
                p.mem_peaks.insert(id.clone(), peak);
            }
        }
    }
}

/// Judge `probe` for repository `repo_id`: total memory, then available memory, against
/// the repository's recorded peak plus margin (see [`MemRoom`] for the rules when none is
/// recorded and when the helper is idle).
pub fn assess_mem(probe: &Probe, repo_id: &str) -> MemRoom {
    let Some(&peak) = probe.mem_peaks.get(repo_id) else {
        // Only this repository's own runs (and jobs of unknown repository) hold it back.
        let ahead = jobs_ahead(probe, repo_id);
        tracing::debug!(
            repo = repo_id,
            ahead,
            running = probe.jobs,
            "no memory peak on record"
        );
        return if ahead > 0 {
            MemRoom::Unmeasured { jobs: ahead }
        } else {
            MemRoom::Unknown
        };
    };
    judge_mem(probe, peak)
}

/// The largest memory peak recorded for repository `repo_id` under any command (its bare id
/// or `<id>_<command>`), for a run whose command is not known (a queued claim).
pub fn repo_peak(probe: &Probe, repo_id: &str) -> Option<u64> {
    let prefix = format!("{repo_id}_");
    probe
        .mem_peaks
        .iter()
        .filter(|(id, _)| id.as_str() == repo_id || id.starts_with(&prefix))
        .map(|(_, &peak)| peak)
        .max()
}

/// Judge `probe`'s total and available memory against a run expected to peak at `peak` bytes.
pub fn judge_mem(probe: &Probe, peak: u64) -> MemRoom {
    let need = mem_required(peak);
    if probe.facts.mem_total.is_some_and(|total| total < need) {
        return MemRoom::TooSmall {
            total: probe.facts.mem_total.unwrap_or(0),
            peak,
            need,
        };
    }
    match probe.facts.mem_avail {
        Some(avail) if avail < need && probe.jobs == 0 => MemRoom::Alone { avail, need },
        Some(avail) if avail < need => MemRoom::Short { avail, need },
        Some(_) => MemRoom::Fits,
        None => MemRoom::Unknown,
    }
}

/// One phrase saying why a helper lacks memory for the repository (queue wait lines).
pub fn mem_short_text(room: MemRoom) -> Option<String> {
    match room {
        MemRoom::TooSmall { total, peak, need } => Some(format!(
            "{} of memory in total, this repository's recorded peak is {} ({} with margin; the largest of its recent runs of the last {PEAK_DAYS} days, on this or another helper)",
            human_bytes(total),
            human_bytes(peak),
            human_bytes(need)
        )),
        MemRoom::Short { avail, need } => Some(format!(
            "{} of memory free, this repository needs about {} (its recorded peak of the last {PEAK_DAYS} days plus margin)",
            human_bytes(avail),
            human_bytes(need)
        )),
        MemRoom::Unmeasured { jobs } => Some(format!(
            "{jobs} goway jobs of this repository already run here and no host has a memory peak on record for it, so it waits to be measured alone"
        )),
        MemRoom::Unknown | MemRoom::Fits | MemRoom::Alone { .. } => None,
    }
}

/// The warning for a run that goes alone on an idle helper whose free memory is below the peak.
pub fn mem_alone_text(avail: u64, need: u64) -> String {
    format!(
        "{} of memory free on an idle helper, this repository needs about {}; running alone there instead of waiting for memory that will not free",
        human_bytes(avail),
        human_bytes(need)
    )
}

/// The Windows drive under a WSL helper: inside WSL `df` shows the virtual disk, so the drive
/// that holds it is read through its drvfs mount and reported next to the ext4 figure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinDrive {
    /// The drive letter (`C`).
    pub letter: String,
    /// The drive was assumed to be the system drive: no `ext4.vhdx` was found on any drive.
    pub assumed: bool,
    /// Bytes free on the drive.
    pub free: u64,
    /// Bytes the drive holds in total.
    pub size: u64,
    /// Bytes the drive must keep free (0: no reserve).
    pub reserve: u64,
    /// Bytes free inside WSL (the ext4 figure), when reported.
    pub ext4_free: Option<u64>,
}

/// The Windows drive facts (`win_*` lines) of a probe; `None` off WSL or when unreadable.
pub fn parse_win(kv: &BTreeMap<&str, &str>) -> Option<WinDrive> {
    let num = |k: &str| kv.get(k).and_then(|v| v.parse::<u64>().ok());
    let letter = kv
        .get("win_drive")
        .filter(|l| l.len() == 1 && l.bytes().all(|b| b.is_ascii_alphabetic()))?;
    Some(WinDrive {
        letter: (*letter).to_owned(),
        assumed: kv.get("win_source") == Some(&"assumed"),
        free: num("win_free")?,
        size: num("win_size")?,
        reserve: num("win_reserve").unwrap_or(0),
        ext4_free: num("disk_free_fs"),
    })
}

/// The automatic reserve on a Windows drive of `size` bytes: the larger of 15 GiB and 5%.
pub fn auto_reserve(size: u64) -> u64 {
    WIN_RESERVE_FLOOR.max(size / 20)
}

/// The smallest automatic reserve on a Windows drive (15 GiB).
pub const WIN_RESERVE_FLOOR: u64 = 15 << 30;

/// How a helper's disk stands against one repository's footprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Room {
    /// No footprint is known, or the helper did not report its disk: nothing to judge.
    Unknown,
    /// Free space (plus evictable space) covers the footprint and margin.
    Fits,
    /// It does not.
    Short {
        /// Bytes free now.
        free: u64,
        /// Bytes goway holds there that the disk budget could evict.
        evictable: u64,
        /// Footprint plus margin and drive reserve.
        need: u64,
        /// The recorded footprint itself.
        footprint: u64,
        /// The free space a WSL helper's Windows drive must keep (0 elsewhere).
        reserve: u64,
    },
}

/// Judge `probe` for repository `repo_id`: free space plus goway's own data (all evictable
/// when nothing runs; the run evicts first) against the footprint plus margin.
pub fn assess(probe: &Probe, repo_id: &str) -> Room {
    let Some(&fp) = probe.footprints.get(repo_id) else {
        return Room::Unknown;
    };
    let Some(free) = probe.disk_free else {
        return Room::Unknown;
    };
    let evictable = probe.disk_used.unwrap_or(0);
    // On WSL the drive's reserve is kept on top of what the run needs.
    let reserve = probe.win.as_ref().map_or(0, |w| w.reserve);
    let need = required(fp).saturating_add(reserve);
    if free.saturating_add(evictable) >= need {
        Room::Fits
    } else {
        Room::Short {
            free,
            evictable,
            need,
            footprint: fp,
            reserve,
        }
    }
}

/// One phrase saying why a helper lacks room and where the figure comes from (for the queue's
/// wait lines and notes); empty for a helper that does not lack it.
pub fn short_text(room: Room) -> String {
    let Room::Short {
        free,
        evictable,
        need,
        footprint,
        reserve,
    } = room
    else {
        return String::new();
    };
    let drive = if reserve > 0 {
        format!(
            ", plus {} kept free on its Windows drive",
            human_bytes(reserve)
        )
    } else {
        String::new()
    };
    format!(
        "{} free ({} of it evictable), this repository needs about {} ({} is the most it used on this host in the last {PEAK_DAYS} days, plus {} margin{drive})",
        human_bytes(free),
        human_bytes(evictable),
        human_bytes(need),
        human_bytes(footprint),
        human_bytes(margin(footprint)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn the_margin_is_a_gibibyte_or_a_tenth() {
        assert_eq!(margin(2 * GIB), GIB);
        assert_eq!(margin(50 * GIB), 5 * GIB);
        assert_eq!(required(20 * GIB), 22 * GIB);
        assert_eq!(room_word(), format!("room:{GIB}:10"));
    }

    // frob:tests crates/goway/src/footprint.rs::parse
    #[test]
    fn only_well_formed_footprint_lines_are_read() {
        let kv: BTreeMap<&str, &str> = [
            ("footprint.abc-1", "42"),
            ("footprint.", "1"),
            ("footprint.a/b", "1"),
            ("footprint.bad", "x"),
            ("cores", "4"),
        ]
        .into();
        let got = parse(&kv);
        assert_eq!(got.len(), 1);
        assert_eq!(got["abc-1"], 42);
    }

    // frob:ticket 01M9P1VJ5S11G1DS8JQG5FX3YM
    // frob:tests crates/goway/src/footprint.rs::short_text
    #[test]
    fn a_disk_shortage_says_where_its_figure_comes_from_and_the_helper_agrees_on_the_age() {
        let text = short_text(Room::Short {
            free: GIB,
            evictable: 0,
            need: 37 * GIB,
            footprint: 20 * GIB,
            reserve: 15 * GIB,
        });
        assert!(
            text.contains("needs about 37.0 GiB (20.0 GiB is the most it used"),
            "{text}"
        );
        assert!(
            text.contains("in the last 14 days, plus 2.0 GiB margin"),
            "{text}"
        );
        assert!(
            text.contains("15.0 GiB kept free on its Windows drive"),
            "{text}"
        );
        let script = include_str!("remote.sh");
        assert!(script.contains(&format!("\nPEAK_DAYS={PEAK_DAYS}\n")));
    }

    // frob:ticket 01M44WPJWSD12YH6MEZKZE0GWF
    // frob:tests crates/goway/src/footprint.rs::parse_win
    // frob:tests crates/goway/src/footprint.rs::auto_reserve
    #[test]
    fn the_windows_drive_facts_are_parsed_and_the_automatic_reserve_is_15_gib_or_5_percent() {
        let kv: BTreeMap<&str, &str> = [
            ("win_drive", "D"),
            ("win_source", "assumed"),
            ("win_free", "100"),
            ("win_size", "1000"),
            ("win_reserve", "50"),
            ("disk_free_fs", "700"),
        ]
        .into();
        let w = parse_win(&kv).unwrap();
        assert_eq!(
            (w.letter.as_str(), w.assumed, w.free, w.size),
            ("D", true, 100, 1000)
        );
        assert_eq!((w.reserve, w.ext4_free), (50, Some(700)));
        assert!(
            parse_win(&BTreeMap::new()).is_none(),
            "off WSL there is none"
        );
        let bad: BTreeMap<&str, &str> =
            [("win_drive", "CD"), ("win_free", "1"), ("win_size", "2")].into();
        assert!(parse_win(&bad).is_none());
        assert_eq!(auto_reserve(100 * GIB), 15 * GIB);
        assert_eq!(auto_reserve(1000 * GIB), 50 * GIB);
    }

    // frob:ticket 01M44WPJWSD12YH6MEZKZE0GWF
    // frob:tests crates/goway/src/footprint.rs::assess
    #[test]
    fn a_wsl_helper_must_fit_the_run_on_top_of_the_drives_reserve() {
        let text = |extra: &str| {
            format!(
                "arch=x86_64\nhostname=h\ncores=4\nload1=0\nload5=0\nload15=0\njobs=0\nfootprint.r=10737418240\ndisk_free=21474836480\n{extra}"
            )
        };
        let plain = crate::pool::parse_probe(&text("")).unwrap();
        assert_eq!(
            assess(&plain, "r"),
            Room::Fits,
            "20 GiB free holds 10 GiB plus margin"
        );
        let drive = crate::pool::parse_probe(&text(
            "win_drive=C\nwin_free=21474836480\nwin_size=107374182400\nwin_reserve=16106127360\n",
        ))
        .unwrap();
        assert!(
            matches!(assess(&drive, "r"), Room::Short { .. }),
            "the reserve is kept on top"
        );
    }

    // frob:ticket 01M43CWNW1JNQZMCJBQ2NH4FTC
    // frob:tests crates/goway/src/footprint.rs::assess_mem
    #[test]
    fn memory_is_judged_by_total_first_then_by_what_is_available() {
        let mut p = crate::pool::parse_probe(
            "arch=x86_64\nhostname=h\ncores=4\nload1=0\nload5=0\nload15=0\njobs=0\nmempeak.r=3221225472\n",
        )
        .unwrap();
        assert_eq!(p.mem_peaks["r"], 3 * GIB);
        p.facts.mem_total = Some(3 * GIB);
        p.facts.mem_avail = Some(3 * GIB);
        assert!(matches!(assess_mem(&p, "r"), MemRoom::TooSmall { .. }));
        p.facts.mem_total = Some(16 * GIB);
        assert!(
            matches!(assess_mem(&p, "r"), MemRoom::Alone { .. }),
            "idle: goes alone"
        );
        p.jobs = 1;
        assert!(matches!(assess_mem(&p, "r"), MemRoom::Short { .. }));
        p.facts.mem_avail = Some(8 * GIB);
        assert_eq!(assess_mem(&p, "r"), MemRoom::Fits);
        assert_eq!(assess_mem(&p, "other"), MemRoom::Unmeasured { jobs: 1 });
        p.jobs = 0;
        assert_eq!(assess_mem(&p, "other"), MemRoom::Unknown);
        assert_eq!(mem_required(GIB), GIB + 256 * (1 << 20));
        assert_eq!(mem_required(20 * GIB), 22 * GIB);
    }

    // frob:ticket 01M44Q40P0JX72QMP799SKK7DR
    // frob:tests crates/goway/src/footprint.rs::share_mem_peaks
    #[test]
    fn missing_peaks_are_borrowed_from_other_hosts_and_unmeasured_repositories_wait_when_busy() {
        let text = |jobs: u32, peak: &str| {
            format!(
                "arch=x86_64\nhostname=h\ncores=4\nload1=0\nload5=0\nload15=0\njobs={jobs}\n{peak}"
            )
        };
        let mut low = crate::pool::parse_probe(&text(0, "mempeak.r=1073741824\n")).unwrap();
        let mut high = crate::pool::parse_probe(&text(0, "mempeak.r=3221225472\n")).unwrap();
        let mut busy = crate::pool::parse_probe(&text(2, "")).unwrap();
        assert_eq!(assess_mem(&busy, "r"), MemRoom::Unmeasured { jobs: 2 });
        share_mem_peaks([&mut low, &mut high, &mut busy]);
        assert_eq!(low.mem_peaks["r"], 1 << 30, "a recorded peak is kept");
        assert_eq!(busy.mem_peaks["r"], 3 * GIB, "the largest is borrowed");
        let idle = crate::pool::parse_probe(&text(0, "")).unwrap();
        assert_eq!(
            assess_mem(&idle, "r"),
            MemRoom::Unknown,
            "an idle host measures it"
        );
        // Idle with too little free memory: alone; busy: wait.
        let mut tight = high.clone();
        tight.facts.mem_total = Some(16 * GIB);
        tight.facts.mem_avail = Some(GIB);
        assert!(matches!(assess_mem(&tight, "r"), MemRoom::Alone { .. }));
        tight.jobs = 1;
        assert!(matches!(assess_mem(&tight, "r"), MemRoom::Short { .. }));
    }

    // frob:ticket 01M44TCANTN1ZSR2RGN8RVD8CV
    // frob:tests crates/goway/src/footprint.rs::jobs_ahead
    // frob:tests crates/goway/src/footprint.rs::assess_mem
    // frob:tests crates/goway/src/footprint.rs::parse_repo_jobs
    #[test]
    fn a_repository_with_no_peak_is_held_only_behind_its_own_runs() {
        let head = "arch=x86_64\nhostname=h\ncores=4\nload1=0\nload5=0\nload15=0\n";
        let other = crate::pool::parse_probe(&format!("{head}jobs=2\njobs.big=2\n")).unwrap();
        assert_eq!(other.repo_jobs["big"], 2);
        assert_eq!(
            assess_mem(&other, "small_cargo-test"),
            MemRoom::Unknown,
            "another repository's runs hold nobody"
        );
        assert_eq!(
            assess_mem(&other, "big_cargo-build"),
            MemRoom::Unmeasured { jobs: 2 },
            "its own runs do, whatever the command"
        );
        let mixed =
            crate::pool::parse_probe(&format!("{head}jobs=3\njobs.big=1\njobs.small=1\n")).unwrap();
        assert_eq!(
            jobs_ahead(&mixed, "small"),
            2,
            "a job of unknown repository holds everyone"
        );
        let old = crate::pool::parse_probe(&format!("{head}jobs=2\n")).unwrap();
        assert_eq!(
            jobs_ahead(&old, "small"),
            2,
            "no attribution holds everyone"
        );
        let idle = crate::pool::parse_probe(&format!("{head}jobs=0\n")).unwrap();
        assert!(idle.repo_jobs.is_empty());
        assert_eq!(jobs_ahead(&idle, "small"), 0);
    }

    // frob:ticket 01M4GMWH31KWNZ5VHK9D4HTVG7
    // frob:tests crates/goway/src/footprint.rs::share_mem_peaks
    #[test]
    fn a_host_with_levels_of_its_own_is_not_given_other_hosts_levels() {
        let text = "arch=x86_64\nhostname=h\ncores=4\nload1=0\nload5=0\nload15=0\njobs=0\n";
        let mut big =
            crate::pool::parse_probe(&format!("{text}mempeakj.r.1=7516192768\n")).unwrap();
        let mut small =
            crate::pool::parse_probe(&format!("{text}mempeakj.r.4=2147483648\n")).unwrap();
        let mut fresh = crate::pool::parse_probe(text).unwrap();
        share_mem_peaks([&mut big, &mut small, &mut fresh]);
        assert_eq!(
            small.mem_levels["r"].keys().copied().collect::<Vec<_>>(),
            [4],
            "the small host keeps only what it measured"
        );
        assert_eq!(big.mem_levels["r"].len(), 1);
        assert_eq!(
            fresh.mem_levels["r"].keys().copied().collect::<Vec<_>>(),
            [1, 4],
            "a host with none borrows every level"
        );
    }
}
