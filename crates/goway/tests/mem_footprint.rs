//! Memory peaks: each helper records the most memory a repository's job
//! used, reports it in its probe, and explains a job the kernel's OOM killer
//! killed.
#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const MEBI: u64 = 1 << 20;

fn mempeak_files(root: &Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(root.join("mempeaks"))
        .map(|d| d.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default()
}

fn recorded(root: &Path) -> Option<u64> {
    let f = mempeak_files(root).into_iter().next()?;
    std::fs::read_to_string(f)
        .ok()?
        .lines()
        .filter_map(|l| l.trim().parse::<u64>().ok())
        .max()
}

/// A `dmesg` that prints `text`.
fn fake_dmesg(w: &common::World, text: &str) {
    let path = w.bin.join("dmesg");
    std::fs::write(&path, format!("#!/bin/sh\necho '{text}'\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn probe(w: &common::World) -> String {
    let home = w.root.join("probe-home");
    std::fs::create_dir_all(&home).unwrap();
    let out = std::process::Command::new("bash")
        .args([goway::remote::SCRIPT_SH_PATH, "probe"])
        .arg(&w.remote)
        .env("HOME", &home)
        .env(
            "PATH",
            format!(
                "{}:{}",
                w.bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

// frob:ticket 01M43CWNW1JNQZMCJBQ2NH4FTC
// frob:tests crates/goway/src/footprint.rs::parse_mem_peaks
#[test]
fn a_run_records_its_peak_memory_and_the_probe_reports_it() {
    let w = common::world();
    // A shell variable of 40 MB, held long enough for the sampler to see it.
    let out = w.run(&[
        "run",
        "--",
        "sh",
        "-c",
        "x=$(head -c 40000000 /dev/zero | tr '\\0' a); sleep 2; echo ${#x}",
    ]);
    assert!(out.status.success(), "{out:?}");
    common::wait_for("the memory record", || recorded(&w.remote).is_some());
    let peak = recorded(&w.remote).unwrap();
    assert!(peak >= 30 * MEBI, "peak {peak}");
    let text = probe(&w);
    assert!(text.contains("mempeak."), "{text}");
}

// frob:ticket 01M43CWNW1JNQZMCJBQ2NH4FTC
// frob:tests crates/goway/src/footprint.rs::mem_short_text
#[test]
fn a_job_the_oom_killer_killed_is_explained_in_plain_words() {
    let w = common::world();
    fake_dmesg(&w, "Out of memory: Killed process 4242 (rustc)");
    let out = w.run(&["run", "--", "sh", "-c", "sleep 1; kill -KILL $$"]);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(137), "{err}");
    assert!(err.contains("this host ran out of memory"), "{err}");
    assert!(err.contains("--needs mem>="), "{err}");
    assert!(err.contains("CARGO_BUILD_JOBS"), "{err}");
    assert!(err.contains("goway-setup tune"), "{err}");
    // The killed run's peak is on record, with room for what it never got to use.
    assert!(recorded(&w.remote).is_some());

    // The same exit without the kernel's word for it is just the job's own.
    let w2 = common::world();
    fake_dmesg(&w2, "usb 1-1: new device");
    let out = w2.run(&["run", "--", "sh", "-c", "sleep 1; kill -KILL $$"]);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!err.contains("ran out of memory"), "{err}");
}

// frob:ticket 01M4A8H1DWYN24DXSPMK60F05J
// frob:tests crates/goway/src/pool.rs::ranked_for
#[test]
#[cfg(target_os = "linux")]
fn a_killed_rustdoc_or_linker_that_leaves_cargo_exiting_101_still_raises_the_estimate() {
    let w = common::world();
    let vmstat = w.root.join("vmstat");
    std::fs::write(&vmstat, "nr_free_pages 1\noom_kill 3\n").unwrap();
    // A cargo alias whose rustdoc was killed by the OOM killer: cargo exits 101, dmesg says
    // nothing, but the host's kill count rose while the run was going.
    let body = format!(
        "sleep 1; printf 'oom_kill 4\\n' > '{}'; exit 101",
        vmstat.display()
    );
    let out = w
        .goway(&["run", "--", "sh", "-c", &body])
        .env("GOWAY_VMSTAT", &vmstat)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(101), "{err}");
    assert!(err.contains("this host ran out of memory"), "{err}");
    // At least the host's whole memory is on record, so no run of this repository fits here.
    let (total, _) = meminfo();
    assert!(
        recorded(&w.remote).is_some_and(|p| p >= total),
        "{:?}",
        recorded(&w.remote)
    );

    // A failed run while the count stands still is the job's own failure.
    let w2 = common::world();
    let vm2 = w2.root.join("vmstat");
    std::fs::write(&vm2, "oom_kill 3\n").unwrap();
    let out = w2
        .goway(&["run", "--", "sh", "-c", "sleep 1; exit 101"])
        .env("GOWAY_VMSTAT", &vm2)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!err.contains("ran out of memory"), "{err}");
}

// frob:ticket 01M43CWNW1JNQZMCJBQ2NH4FTC
// frob:tests crates/goway/src/footprint.rs::parse_mem_peaks
#[test]
fn a_job_in_its_own_scope_gets_its_command_line_untouched() {
    let w = common::world();
    // systemd-run expands `$$` to `$` in the arguments it is given; the fake does the same.
    let fake = w.bin.join("systemd-run");
    std::fs::write(
        &fake,
        "#!/bin/bash\nwhile [ \"${1#--}\" != \"$1\" ]; do shift; done\nargs=()\nfor a in \"$@\"; do args+=(\"${a//\\$\\$/\\$}\"); done\nexec \"${args[@]}\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = w.run(&["run", "--", "sh", "-c", "kill -TERM $$"]);
    assert_eq!(out.status.code(), Some(143), "{out:?}");
    let out = w.run(&["run", "--", "sh", "-c", "echo pid=$$ pct=%h"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("pct=%h") && !text.contains("pid=$"), "{text}");
}

// frob:ticket 01M43Z0NPW4WH9YNZGXAW0DHW0
// frob:tests crates/goway/src/footprint.rs::parse_mem_peaks
#[test]
fn an_inflated_peak_ages_out_after_a_few_runs_and_gc_forgets_it() {
    let w = common::world();
    // The inflated peak is above the helper's memory, so a run that honours it fails at once
    // (`gc --repo` or `--ignore-footprint` clears the way); aging happens through the latter.
    let cmd = [
        "run",
        "--ignore-footprint",
        "--",
        "sh",
        "-c",
        "x=$(head -c 20000000 /dev/zero | tr '\\0' a); sleep 2; echo ${#x}",
    ];
    assert!(w.run(&cmd).status.success());
    common::wait_for("the memory record", || recorded(&w.remote).is_some());
    let file = mempeak_files(&w.remote).remove(0);
    let name = file.file_name().unwrap().to_string_lossy().into_owned();
    // One run on record was wildly inflated (say an OOM-killed run's quarter more).
    let small = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, format!("99999999999\n{small}")).unwrap();
    assert!(probe(&w).contains("mempeak.") && probe(&w).contains("=99999999999"));
    // Each new run pushes it toward the oldest end of the five kept.
    for _ in 0..4 {
        assert!(w.run(&cmd).status.success());
    }
    common::wait_for("the inflated run to age out", || {
        recorded(&w.remote).is_some_and(|p| p < 99_999_999_999)
    });
    let lines = std::fs::read_to_string(&file).unwrap().lines().count();
    assert!(lines <= 5, "{lines} runs kept");
    // gc --repo forgets the record outright.
    let out = w.run(&["gc", "--repo", &name]);
    assert!(out.status.success(), "{out:?}");
    assert!(!file.exists(), "gc --repo forgets the peak");
}

/// `(MemTotal, MemAvailable)` of this machine (the fake helper) in bytes.
fn meminfo() -> (u64, u64) {
    if cfg!(target_os = "macos") {
        return meminfo_mac();
    }
    let text = std::fs::read_to_string("/proc/meminfo").unwrap();
    let kb = |key: &str| {
        text.lines()
            .find_map(|l| {
                l.strip_prefix(key)?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .unwrap()
            * 1024
    };
    (kb("MemTotal:"), kb("MemAvailable:"))
}

/// The same figures on a Mac, read the way `remote.sh::mem_darwin` reads them.
fn meminfo_mac() -> (u64, u64) {
    let out = |cmd: &str, args: &[&str]| {
        let o = std::process::Command::new(cmd)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(o.stdout).unwrap()
    };
    let sysctl = |key: &str| {
        out("/usr/sbin/sysctl", &["-n", key])
            .trim()
            .parse::<u64>()
            .unwrap()
    };
    let stat = out("/usr/bin/vm_stat", &[]);
    let pages: u64 = ["Pages free:", "Pages inactive:", "Pages speculative:"]
        .iter()
        .filter_map(|key| {
            let l = stat.lines().find_map(|l| l.strip_prefix(key))?;
            l.trim().trim_end_matches('.').parse::<u64>().ok()
        })
        .sum();
    (sysctl("hw.memsize"), pages * sysctl("hw.pagesize"))
}

/// A fake `cargo` that says which job counts it was given, then holds some memory for a moment.
fn fake_cargo(w: &common::World) {
    let path = w.bin.join("cargo");
    std::fs::write(
        &path,
        "#!/bin/sh\necho \"jobs=${CARGO_BUILD_JOBS:-unset} threads=${NEXTEST_TEST_THREADS:-unset}\"\nx=$(head -c 30000000 /dev/zero | tr '\\0' a); sleep 2; echo ${#x} >/dev/null\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Record `peak` as the memory peak of `cargo build` in this world's repository on the helper
/// (peaks are kept per repository and command).
fn seed_peak(w: &common::World, peak: u64) {
    let id = goway::repo::Repo::discover(&w.repo).unwrap().id;
    let words: Vec<String> = ["cargo", "build"].map(str::to_owned).to_vec();
    let key = goway::fit::mem_key(&id, goway::fit::command_slug(&words).as_deref());
    std::fs::create_dir_all(w.remote.join("mempeaks")).unwrap();
    std::fs::write(w.remote.join("mempeaks").join(key), format!("{peak}\n")).unwrap();
}

fn cores() -> u64 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as u64)
}

// frob:ticket 01M47SYH8F5YD6P5G2741CG5RF
// frob:tests crates/goway/src/fit.rs::plan
// frob:tests crates/goway/src/fit.rs::local_env
#[test]
fn a_cargo_run_that_would_not_fit_is_lowered_and_told_so_and_its_level_is_recorded() {
    if cores() < 4 {
        return;
    }
    let w = common::world();
    fake_cargo(&w);
    let (_, avail) = meminfo();
    // 30% more than is free at full parallelism: only fewer jobs fit.
    seed_peak(&w, avail * 13 / 10);
    let out = w.run(&["run", "--", "cargo", "build"]);
    let (stdout, err) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    assert!(out.status.success(), "{err}");
    let n: u64 = stdout
        .split_whitespace()
        .find_map(|w| w.strip_prefix("jobs=")?.parse().ok())
        .unwrap_or_else(|| panic!("no job count in {stdout}"));
    assert!(
        (1..cores()).contains(&n),
        "lowered from {} to {n}: {stdout}",
        cores()
    );
    assert!(stdout.contains(&format!("threads={n}")), "{stdout}");
    assert!(err.contains(&format!("CARGO_BUILD_JOBS={n}")), "{err}");
    // The run's peak is on record under the level it ran at.
    common::wait_for("the level record", || {
        w.remote.join("mempeaks").read_dir().unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(&format!(".j{n}"))
        })
    });
    assert!(
        probe(&w).contains(&format!(".{n}=")),
        "mempeakj is reported"
    );
}

// frob:ticket 01M48BQFCPGPRH99HZYJ9K1RQQ
// frob:tests crates/goway/src/fit.rs::plan
// frob:tests crates/goway/src/fit.rs::note
#[test]
fn a_cargo_run_with_no_record_starts_lowered_and_says_why_until_a_record_exists() {
    if cores() < 4 {
        return;
    }
    let w = common::world();
    fake_cargo(&w);
    let (_, avail) = meminfo();
    // What the cold-start guess asks for at full parallelism, margins included (generously).
    let wants = (goway::fit::COLD_FIXED + goway::fit::COLD_PER_JOB * cores()) * 13 / 10;
    let out = w.run(&["run", "--", "cargo", "build"]);
    let (stdout, err) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    assert!(out.status.success(), "{err}");
    if wants > avail {
        // A host too small for the guess at full parallelism: lowered, and it says why.
        let n: u64 = stdout
            .split_whitespace()
            .find_map(|w| w.strip_prefix("jobs=")?.parse().ok())
            .unwrap_or_else(|| panic!("no job count in {stdout}"));
        assert!((1..cores()).contains(&n), "{n} of {}: {stdout}", cores());
        assert!(err.contains("no memory record"), "{err}");
    }
    // Once a peak is on record, the recorded estimate replaces the guess.
    seed_peak(&w, 1 << 20);
    let out = w.run(&["run", "--", "cargo", "build"]);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{err}");
    assert!(!err.contains("no memory record"), "{err}");
}

// frob:ticket 01M47SYH8F5YD6P5G2741CG5RF
// frob:tests crates/goway/src/fit.rs::Mode.for_run
#[test]
fn an_explicit_job_count_is_never_overridden() {
    if cores() < 4 {
        return;
    }
    let w = common::world();
    fake_cargo(&w);
    let (_, avail) = meminfo();
    seed_peak(&w, avail * 13 / 10);
    let out = w.run(&["run", "--env", "CARGO_BUILD_JOBS=1", "--", "cargo", "build"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{out:?}");
    assert!(stdout.contains("jobs=1 "), "{stdout}");
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("running with"),
        "nothing was lowered"
    );
    // `-j` on the command line leaves the variables alone entirely.
    let out = w.run(&["run", "--", "cargo", "build", "-j", "2"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("jobs=unset threads=unset"), "{stdout}");
}

// frob:ticket 01M47SYH8F5YD6P5G2741CG5RF
// frob:tests crates/goway/src/fit.rs::assess
#[test]
#[cfg(target_os = "linux")]
fn a_run_is_refused_only_when_even_one_job_cannot_fit() {
    let w = common::world();
    fake_cargo(&w);
    let (total, _) = meminfo();
    seed_peak(&w, total * 20);
    let out = w.run(&["run", "--", "cargo", "build"]);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(125), "{err}");
    assert!(err.contains("of memory in total"), "{err}");
}

// frob:ticket 01M47SYH8F5YD6P5G2741CG5RF
// frob:tests crates/goway/src/pool.rs::hold_back_reserved
#[test]
fn the_probe_reports_what_running_jobs_have_reserved_and_not_yet_used() {
    let w = common::world();
    let run = w.remote.join("work").join("r1");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(run.join("memres"), "5000000000").unwrap();
    std::fs::write(run.join("memnow"), "1000000000").unwrap();
    // A run holds its lock while it runs.
    let mut holder = std::process::Command::new("flock")
        .args(["-x"])
        .arg(run.join("lock"))
        .args(["sleep", "30"])
        .spawn()
        .unwrap();
    common::wait_for("the lock", || probe(&w).contains("mem_reserved=4000000000"));
    // A run that ended reserves nothing.
    holder.kill().unwrap();
    holder.wait().unwrap();
    common::wait_for("the lock to go", || probe(&w).contains("mem_reserved=0"));
}

// frob:ticket 01M44TCANTN1ZSR2RGN8RVD8CV
// frob:tests crates/goway/src/footprint.rs::parse_repo_jobs
#[test]
fn the_probe_reports_running_jobs_per_repository() {
    let w = common::world();
    let mut holders = Vec::new();
    for (run, repo) in [
        ("a1", Some("alpha")),
        ("a2", Some("alpha")),
        ("b1", Some("beta")),
        ("u1", None),
    ] {
        let dir = w.remote.join("work").join(run);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(repo) = repo {
            std::fs::write(dir.join("repo"), repo).unwrap();
        }
        holders.push(
            std::process::Command::new("flock")
                .args(["-x"])
                .arg(dir.join("lock"))
                .args(["sleep", "30"])
                .spawn()
                .unwrap(),
        );
    }
    common::wait_for("the per-repository counts", || {
        let p = probe(&w);
        p.contains("jobs=4\n")
            && p.contains("jobs.alpha=2\n")
            && p.contains("jobs.beta=1\n")
            && p.contains("jobs.-=1\n")
    });
    for mut h in holders {
        h.kill().unwrap();
        h.wait().unwrap();
    }
}
