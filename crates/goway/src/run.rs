//! `goway run`: sync the work tree and run a command on a host, streaming
//! its output untouched and exiting with its exit code.
//!
//! Exit code contract: the command's own code; 128+N when it died of signal
//! N (also when the local ssh was interrupted); 125 when goway failed before
//! the command could run. A provenance line naming host, arch and address
//! goes to stderr, and `--report FILE` writes the same as JSON (for frob).

use std::path::Path;
use std::process::Stdio;
use std::time::Instant;

use base64::Engine as _;
use serde::Serialize;

use crate::cli::RunArgs;
use crate::config::{Config, HostConfig};
use crate::error::{Error, Result};
use crate::local;
use crate::lostlink;
use crate::needs::{self, Matched, Selection};
use crate::paths::Paths;
use crate::pool;
use crate::project::{self, Applied};
use crate::remote::Call;
use crate::render::Renderer;
use crate::repo::Repo;
use crate::resolve::{Found, Lookup, Prober};
use crate::spawn::CommandExt as _;
use crate::ssh;
use crate::state::State;
use crate::sync::{self, Label, SshTransport};
use crate::termfilter::{self, OutputMode};

/// Provenance of one run, written by `--report`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    /// goway host name.
    pub host: String,
    /// Address the run used.
    pub address: String,
    /// The host's operating system (`linux` or `windows`).
    pub os: String,
    /// Remote machine architecture (`uname -m`, or the Windows processor architecture).
    pub arch: String,
    /// Remote machine hostname (`uname -n`).
    pub hostname: String,
    /// The command as given.
    pub command: Vec<String>,
    /// The exit code goway exits with.
    pub exit_code: u8,
    /// Wall-clock seconds including sync.
    pub duration_secs: f64,
    /// Unique run id (remote work dir name).
    pub run_id: String,
    /// Repository name.
    pub repo: String,
    /// The host facts that met the run's `--needs` and `--prefers`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub matched: Vec<Matched>,
    /// The `goway.toml` rule that applied, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<Applied>,
}

/// The deepest goway-inside-goway nesting allowed; a goway that sees this
/// `GOWAY_DEPTH` refuses to run anything.
pub const MAX_DEPTH: u32 = 4;

/// What a goway process at the depth in `depth`/`chain`/`host` hands to the
/// commands it runs: `GOWAY_DEPTH` plus one and the chain extended by this
/// process's machine (`GOWAY_HOST`, or "origin" for the outermost goway).
///
/// # Errors
///
/// [`Error::TooDeep`] when `depth` has reached [`MAX_DEPTH`]. An unparsable
/// depth counts as the limit, so a mangled value cannot open the loop.
pub fn nested_env(
    depth: Option<&str>,
    chain: Option<&str>,
    host: Option<&str>,
) -> Result<Vec<String>> {
    let own = match depth.map(str::trim) {
        None | Some("") => 0,
        Some(d) => d.parse::<u32>().unwrap_or(MAX_DEPTH),
    };
    let here = host.filter(|h| !h.is_empty()).unwrap_or("origin");
    let chain = match chain.filter(|c| !c.is_empty()) {
        Some(c) => format!("{c} > {here}"),
        None => here.to_owned(),
    };
    if own >= MAX_DEPTH {
        tracing::warn!(own, %chain, "nesting limit reached");
        return Err(Error::TooDeep {
            depth: own,
            limit: MAX_DEPTH,
            chain,
        });
    }
    tracing::debug!(own, %chain, "nested goway depth");
    Ok(vec![
        format!("GOWAY_DEPTH={}", own + 1),
        format!("GOWAY_CHAIN={chain}"),
    ])
}

/// [`nested_env`] for this process's own environment.
///
/// # Errors
///
/// [`Error::TooDeep`] at the limit.
pub fn nested_env_here() -> Result<Vec<String>> {
    let get = |k| std::env::var(k).ok();
    nested_env(
        get("GOWAY_DEPTH").as_deref(),
        get("GOWAY_CHAIN").as_deref(),
        get("GOWAY_HOST").as_deref(),
    )
}

/// A new run id: time plus process id, unique per client.
pub fn new_run_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "{}-{:08x}-{}",
        now.as_secs(),
        now.subsec_nanos(),
        std::process::id()
    )
}

/// Validate `KEY=VALUE` pairs and encode them NUL-separated.
pub fn encode_env(pairs: &[String]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for pair in pairs {
        let valid = pair.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty()
                && !k.starts_with(|c: char| c.is_ascii_digit())
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        if !valid || pair.contains('\0') {
            return Err(Error::Usage(format!(
                "--env expects KEY=VALUE with a shell-safe KEY, got `{pair}`"
            )));
        }
        bytes.extend_from_slice(pair.as_bytes());
        bytes.push(0);
    }
    Ok(bytes)
}

/// Hand the run's `--env` values to its work dir over ssh's stdin, never
/// as a command-line argument other users on the host could read.
pub(crate) fn send_env(
    env: &Env<'_>,
    config: &Config,
    found: &Found,
    run_id: &str,
    bytes: &[u8],
) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let transport = SshTransport::of(found, env.settings);
    sync::Transport::exchange(
        &transport,
        &Call::new("envfile", &[&config.defaults.remote_root, run_id]),
        bytes,
    )
    .map(drop)
}

/// Map a local ssh exit status to goway's exit code.
pub fn exit_code_of(status: std::process::ExitStatus) -> u8 {
    if let Some(code) = status.code() {
        return u8::try_from(code).unwrap_or(crate::error::EXIT_GOWAY_FAILURE);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return u8::try_from(128 + signal).unwrap_or(crate::error::EXIT_GOWAY_FAILURE);
        }
    }
    crate::error::EXIT_GOWAY_FAILURE
}

/// Everything `run` needs from the environment, injectable for tests.
pub struct Env<'a> {
    /// Local paths.
    pub paths: &'a Paths,
    /// Name lookups.
    pub lookup: &'a (dyn Lookup + Sync),
    /// Host probing.
    pub prober: &'a (dyn Prober + Sync),
    /// ssh settings.
    pub settings: &'a ssh::Settings,
    /// Directory the run starts from.
    pub cwd: &'a Path,
}

/// `goway run`: one pick of a host, then (only when an unpinned run that may land on any OS
/// meets a host whose translation of the command is in doubt) a second pick among the hosts
/// of this machine's own OS, with one note, instead of stopping.
///
/// # Panics
///
/// Only if the copy-verification thread panics, which is a bug.
pub fn run(env: &Env<'_>, renderer: Renderer, args: &RunArgs) -> Result<u8> {
    let started = Instant::now();
    let mut host = None;
    let result = run_repicking(env, renderer, args, &mut host);
    if let (Err(e), Some(path)) = (&result, &args.report)
        && args.shard.is_none()
        && !args.each_os
    {
        // Every exit path leaves the report: a run that failed before or while
        // it ran still says what happened and where.
        let failure = FailureReport {
            host,
            command: args.command.clone(),
            exit_code: e.exit_code(),
            duration_secs: started.elapsed().as_secs_f64(),
            error: e.to_string(),
        };
        if let Err(w) = write_report(path, &failure) {
            tracing::warn!(error = %w, "cannot write the report of a failed run");
        }
    }
    result
}

/// `--report` of a run that ended in a goway error, before or without an outcome of the command.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FailureReport {
    /// The host chosen, when one was.
    pub host: Option<String>,
    /// The command as given.
    pub command: Vec<String>,
    /// The exit code goway exits with.
    pub exit_code: u8,
    /// Wall-clock seconds until the failure.
    pub duration_secs: f64,
    /// Why the run failed.
    pub error: String,
}

/// [`run`] without the failure report: one attempt, and the second pick after a doubt.
fn run_repicking(
    env: &Env<'_>,
    renderer: Renderer,
    args: &RunArgs,
    chosen: &mut Option<String>,
) -> Result<u8> {
    match run_picked(env, renderer, args, false, chosen) {
        Err(Error::TranslationDoubt {
            requested,
            os,
            why,
            repickable: true,
        }) => {
            tracing::info!(%requested, os, %why, "translation in doubt; re-picking among this machine's own OS");
            renderer.note(format_args!(
                "`{requested}` has no certain equivalent on the {os} host ({why}); \
                 running on a host of this machine's OS instead"
            ));
            run_picked(env, renderer, args, true, chosen)
        }
        other => other,
    }
}

/// Remove the synced work dir `run_id` on `found`, a run that will not start (best effort:
/// whatever stays is collected by gc).
fn discard_work(env: &Env<'_>, found: &Found, remote_root: &str, run_id: &str) {
    let transport = SshTransport::of(found, env.settings);
    match sync::Transport::output(&transport, &Call::new("discard", &[remote_root, run_id])) {
        Ok(_) => tracing::info!(run_id, "discarded the work dir of a run that did not start"),
        Err(e) => {
            tracing::warn!(run_id, error = %e, "cannot discard the work dir; gc will collect it");
        }
    }
}

/// The parallelism plan of a run on `probe`'s host, when the run is a cargo run (memory is
/// fitted only while the repository's footprint checks are on; the CPU share always).
pub(crate) fn fit_plan(selection: &Selection, probe: &pool::Probe) -> Option<crate::fit::Plan> {
    let id = selection
        .mem_id()
        .filter(|_| !selection.footprint_ignored())
        .unwrap_or_default();
    crate::fit::plan(selection.fit, probe, &id)
}

/// One attempt of `goway run`; `own_os_only` limits the pool to this machine's OS (the
/// second pick after a translation in doubt).
#[allow(clippy::too_many_lines)] // one sequence: choose, sync, run, report
fn run_picked(
    env: &Env<'_>,
    renderer: Renderer,
    args: &RunArgs,
    own_os_only: bool,
    chosen: &mut Option<String>,
) -> Result<u8> {
    if args.each_os {
        return crate::shard::run_each_os(env, renderer, args);
    }
    if let Some(count) = args.shard {
        return crate::shard::run_sharded(env, renderer, args, count);
    }
    let started = Instant::now();
    let env_bytes = encode_env(&args.env)?;
    let config = Config::load(&env.paths.config_file())?;
    let repo = Repo::discover(env.cwd)?;
    let (mut selection, rule) = project::selection_for(
        &repo.root,
        &args.command,
        &args.needs,
        &args.prefers,
        args.any_os,
    )?;
    if let Some(r) = &rule {
        renderer.note(r.describe());
    }
    selection.repo_id = Some(repo.id.clone());
    selection.ignore_footprint = args.ignore_footprint;
    selection.fit = crate::fit::Mode::for_run(&args.command, &args.env);
    selection.command_slug = crate::fit::command_slug(&args.command);
    selection.command_line = Some(ssh::shell_join(&args.command));
    if own_os_only {
        selection = selection.with_default_os(needs::laptop_os());
    }
    if args.host.is_none() && !own_os_only {
        project::warn_cross_os(
            renderer,
            &config,
            &args.command,
            &selection,
            project::cross_os_setting(&repo.root)?,
            &project::translate_overrides(&repo.root)?,
        );
    }
    let git_req = project::git_request(&repo.root, args.with_git, &args.with_refs)?;
    let mut state = State::load(&env.paths.state_file())?;
    let queue = crate::queue::Queue::new(env.paths);
    let wait = pool::Wait {
        queue: &queue,
        limit: args.wait,
        poll: pool::DEFAULT_POLL,
        note: &|line| renderer.note(line),
    };
    crate::drift::ask_where_stale(
        &mut state,
        &config
            .hosts
            .iter()
            .map(|h| h.name.clone())
            .collect::<Vec<_>>(),
        &repo.id,
        crate::state::now_secs(),
        || match crate::doctor::project_needs() {
            Ok(needs) => needs.probe_names(),
            Err(e) => {
                tracing::debug!(error = %e, "cannot read the project needs; no versions asked");
                Vec::new()
            }
        },
    );
    let (host, found, probe, claim) = pool::choose_queued(
        &config,
        &selection,
        &mut state,
        &local::jobs_dir(env.paths),
        env.lookup,
        env.prober,
        args.host.as_deref(),
        &wait,
    )?;
    *chosen = Some(host.name.clone());
    crate::drift::record_probed(
        &mut state,
        &host.name,
        crate::state::now_secs(),
        &probe.facts.tools,
    );
    if let Err(e) = state.save(&env.paths.state_file()) {
        tracing::warn!(error = %e, "cannot cache host address");
    }
    if found.is_local() {
        if let Some(c) = &claim {
            c.started();
        }
        return local::run_here(
            env,
            renderer,
            args,
            &config,
            &repo,
            &selection,
            rule,
            (host, found, probe),
            started,
        );
    }
    let arch = probe.arch.clone();
    let hostname = probe.hostname.clone();
    let matched = selection.assess(&host, &probe).matched;
    if args.host.is_none() && config.hosts.len() > 1 {
        renderer.note(format_args!(
            "picked {} (load {:.2} on {} cores, {} goway jobs)",
            host.name, probe.load[0], probe.cores, probe.jobs
        ));
    }

    let remote_root = config.defaults.remote_root.as_str();
    let now = crate::state::now_secs();
    // From the cache (goway doctor, or this run's own probe when it was stale); never probed separately.
    let versions = crate::drift::for_run(&state, &host.name, &repo.id, now);
    if let Some(note) = &versions.note {
        renderer.note(note);
    }
    let distrusted = !args.trust_copy && state.distrusted(&host.name, &repo.id, now);
    if distrusted {
        renderer.note(format_args!(
            "{} had a copy mismatch lately: verifying every file on a fresh slot copy",
            host.name
        ));
    }
    let mut verify = Verify::first(distrusted);
    let mut attempts: Vec<AttemptRecord> = Vec::new();
    let overrides = project::translate_overrides(&repo.root)?;
    let mut translation: Option<crate::translate::Translation> = None;
    let (run_id, code, interrupted) = loop {
        let run_id = if verify.attempt == 1 {
            new_run_id()
        } else {
            format!("{}-a{}", new_run_id(), verify.attempt)
        };
        let synced = sync_snapshot(
            env,
            &config,
            &repo,
            &found,
            &run_id,
            args.keep,
            git_req
                .enabled
                .then_some((host.os, git_req.refs.as_slice())),
        )?;
        renderer.note(format_args!(
            "synced {} files ({} sent, {} bytes, {} deleted)",
            synced.files, synced.sent, synced.bytes, synced.deleted
        ));
        report_withheld(renderer, &synced);
        send_env(env, &config, &found, &run_id, &env_bytes)?;
        let (command, translated) = match translated_command(
            env,
            &found,
            &probe,
            remote_root,
            &run_id,
            &args.command,
            &overrides,
        ) {
            Err(Error::TranslationDoubt {
                requested, os, why, ..
            }) => {
                discard_work(env, &found, remote_root, &run_id);
                return Err(Error::TranslationDoubt {
                    requested,
                    os,
                    why,
                    repickable: args.host.is_none() && selection.is_any_os(),
                });
            }
            other => other?,
        };
        if let Some(t) = &translated
            && translation.is_none()
        {
            renderer.note(format_args!("{}: {}", host.name, t.describe()));
        }
        translation = translated;

        let mut extra = gpu_words(&selection, &config, &host);
        if found.kind == crate::transport::Kind::Unix
            && let Some(plan) = fit_plan(&selection, &probe)
        {
            if let Some(note) = crate::fit::note(&host.name, &plan, probe.facts.mem_avail) {
                tracing::info!(host = %host.name, jobs = plan.jobs, natural = plan.natural, "parallelism lowered to fit memory");
                renderer.note(note);
            }
            extra.push(crate::fit::word(selection.fit, &plan));
            extra.extend(crate::fit::mold_word(&plan));
            if plan.reserve > 0 {
                extra.push(format!("reserve-mem:{}", plan.reserve));
            }
        }
        if found.kind == crate::transport::Kind::Unix
            && let Some(key) = selection.mem_id()
        {
            extra.push(format!("mem-key:{key}"));
        }
        extra.push(verify.word());
        extra.push(slot_wait_word(args.wait));
        if found.kind == crate::transport::Kind::Unix {
            extra.push(crate::footprint::room_word());
            extra.push(reserve_option(&config.reserve_of(Some(&host))));
        }
        let priority = pool::priority_word(&config, &host, &found, &probe);
        if let Some(note) = pool::owner_note(&host.name, &probe, priority) {
            renderer.note(format_args!("{note}"));
        }
        let cmd = run_invocation_with(
            &config.for_host(&host),
            priority,
            &repo,
            &run_id,
            args.keep,
            &extra,
            &command,
        );

        renderer.headline(format_args!(
            "running on {} ({arch}, {hostname}) at {}{}{}: {}",
            host.name,
            found.target.address,
            if matched.is_empty() {
                String::new()
            } else {
                format!(" [{}]", needs::summary(&matched))
            },
            if verify.attempt > 1 {
                " (rerun on a rebuilt copy)"
            } else {
                ""
            },
            ssh::shell_join(&args.command)
        ));
        let gate = Gate {
            transport: SshTransport::of(&found, env.settings),
            remote_root,
            run_id: &run_id,
            repo_root: &repo.root,
            manifest: &synced.manifest,
            git_overlay: synced.git_overlay.as_deref(),
        };
        if let Some(c) = &claim {
            c.started();
        }
        let done = std::sync::atomic::AtomicBool::new(false);
        let (streamed, gate_report) = std::thread::scope(|s| {
            let watcher = s.spawn(|| gate.drive(&done));
            let streamed = stream(
                renderer,
                &found,
                env.settings,
                &cmd,
                args.output,
                &Lifeline {
                    remote_root,
                    run_id: &run_id,
                },
            );
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            (
                streamed,
                watcher.join().expect("the verification thread panicked"),
            )
        });
        let (code, interrupted) = streamed?;
        attempts.push(AttemptRecord::new(
            verify.attempt,
            &run_id,
            code,
            &gate_report,
        ));
        if let Some(why) = &gate_report.error {
            // Not a proven mismatch: report it, never rerun on it.
            return Err(Error::Ssh {
                host: host.name.clone(),
                message: format!("copy verification failed: {why}"),
            });
        }
        if gate_report.mismatches.is_empty() {
            tracing::info!(
                checked = gate_report.checked,
                skipped = gate_report.skipped,
                "copy verified"
            );
            break (run_id, code, interrupted);
        }
        // A proven mismatch: remember it, and rerun once (attempt 2 never reruns).
        let mut fresh_state = State::load(&env.paths.state_file())?;
        fresh_state.mark_mismatch(&host.name, &repo.name, &repo.id, crate::state::now_secs());
        if let Err(e) = fresh_state.save(&env.paths.state_file()) {
            tracing::warn!(error = %e, "cannot remember the copy mismatch");
        }
        let rerunning = verify.attempt < MAX_ATTEMPTS;
        warn_mismatch(renderer, &host.name, &repo, &gate_report, rerunning);
        if !rerunning {
            renderer.failed(format_args!(
                "exit 125 on {}: the rebuilt copy did not verify either; goway stops here",
                host.name
            ));
            if let Some(path) = &args.report {
                write_report(
                    path,
                    &RemoteReport {
                        base: Report {
                            host: host.name.clone(),
                            address: found.target.address.clone(),
                            os: found.kind.os().as_str().to_owned(),
                            arch: arch.clone(),
                            hostname: hostname.clone(),
                            command: args.command.clone(),
                            exit_code: crate::error::EXIT_GOWAY_FAILURE,
                            duration_secs: started.elapsed().as_secs_f64(),
                            run_id: run_id.clone(),
                            repo: repo.name.clone(),
                            matched: matched.clone(),
                            rule: rule.clone(),
                        },
                        attempts: attempts.clone(),
                        tool_versions: versions.record.clone(),
                        translation: translation.clone(),
                    },
                )?;
            }
            return Ok(crate::error::EXIT_GOWAY_FAILURE);
        }
        verify = Verify::rerun();
    };
    let elapsed = started.elapsed();
    tracing::info!(host = %host.name, code, ?elapsed, run_id, attempts = attempts.len(), "run finished");
    if interrupted {
        renderer.warn(format_args!(
            "interrupted; the remote job is stopped by its watchdog (run {run_id})"
        ));
    }
    let kept = if args.keep {
        let wsl = (found.kind == crate::transport::Kind::WindowsInterop)
            .then(|| crate::interop::wsl_path_under_root(remote_root, &["work", &run_id, "tree"]))
            .and_then(std::result::Result::ok)
            .map(|p| format!(", from WSL: {}", p.display()))
            .unwrap_or_default();
        format!(" (kept {remote_root}/work/{run_id}{wsl})")
    } else {
        String::new()
    };
    let summary = format!(
        "exit {code} on {} in {:.1}s{kept}",
        host.name,
        elapsed.as_secs_f64()
    );
    if code == 0 {
        renderer.ok(summary);
    } else {
        renderer.failed(summary);
    }
    if let Some(path) = &args.report {
        write_report(
            path,
            &RemoteReport {
                base: Report {
                    host: host.name.clone(),
                    address: found.target.address.clone(),
                    os: found.kind.os().as_str().to_owned(),
                    arch,
                    hostname,
                    command: args.command.clone(),
                    exit_code: code,
                    duration_secs: elapsed.as_secs_f64(),
                    run_id,
                    repo: repo.name.clone(),
                    matched,
                    rule,
                },
                attempts,
                tool_versions: versions.record,
                translation,
            },
        )?;
    }
    Ok(code)
}

/// `--report` of a run on a helper: the usual fields plus every attempt.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RemoteReport {
    /// The final attempt's provenance and exit code.
    #[serde(flatten)]
    pub base: Report,
    /// Every attempt, the first marked invalid when it was rerun.
    pub attempts: Vec<AttemptRecord>,
    /// The versions of the project's tools on this host, from goway
    /// doctor's cache (absent when doctor has not seen this project there).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_versions: Option<crate::drift::Record>,
    /// What the host ran in place of argv[0], when the program was translated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translation: Option<crate::translate::Translation>,
}

/// The command to run on `found` after portable translation (see [`crate::translate`]): the
/// host resolves argv[0]'s candidates (PATH only), and only argv[0] changes. Without an entry
/// for the program the command is returned untouched and nothing is asked of the host.
///
/// # Errors
///
/// [`Error::TranslationDoubt`] (exit 125) when the host cannot say for certain: goway never runs a guess.
pub(crate) fn translated_command(
    env: &Env<'_>,
    found: &Found,
    probe: &pool::Probe,
    remote_root: &str,
    run_id: &str,
    command: &[String],
    overrides: &crate::translate::Overrides,
) -> Result<(Vec<String>, Option<crate::translate::Translation>)> {
    use crate::translate::{self, Outcome, Target};
    let os = probe
        .facts
        .os
        .clone()
        .unwrap_or_else(|| found.kind.os().as_str().to_owned());
    let target = Target::of(&os);
    let Some(plan) = translate::plan(command, target, overrides) else {
        return Ok((command.to_vec(), None));
    };
    let transport = SshTransport::of(found, env.settings);
    let answer = sync::Transport::exchange(
        &transport,
        &Call::new("resolve", &[remote_root, run_id]),
        plan.spec().as_bytes(),
    )
    .map(|b| String::from_utf8_lossy(&b).into_owned());
    let outcome = answer.map_or_else(
        |e| Outcome::Doubt(format!("the host could not be asked: {e}")),
        |text| translate::parse_answer(&text),
    );
    tracing::info!(requested = %plan.requested, ?outcome, "command translation");
    match outcome {
        Outcome::Unchanged => Ok((command.to_vec(), None)),
        Outcome::Translated { program, args } => {
            let t = translate::Translation {
                requested: plan.requested.clone(),
                actual: program.clone(),
                args: args.clone(),
            };
            Ok((translate::apply(command, &program, &args), Some(t)))
        }
        Outcome::Doubt(why) => Err(Error::TranslationDoubt {
            requested: plan.requested.clone(),
            os: target.key(),
            why,
            repickable: false,
        }),
    }
}

/// Sync the work tree to `found` and snapshot it as work dir `run_id`; with
/// `git` (the helper's OS) the copy also gets a `.git` (`--with-git`).
pub(crate) fn sync_snapshot(
    env: &Env<'_>,
    config: &Config,
    repo: &Repo,
    found: &Found,
    run_id: &str,
    keep: bool,
    git: Option<(crate::config::Os, &[String])>,
) -> Result<sync::Stats> {
    let transport = SshTransport::of(found, env.settings);
    let secrets = sync::Secrets::from_config(&config.defaults);
    let overlay = git
        .map(|(os, refs)| crate::gitmeta::prepare(repo, &secrets, os, refs, &env.paths.state_dir))
        .transpose()?;
    let snapshot = sync::Snapshot {
        run_id: run_id.to_owned(),
        meta_b64: label_b64(repo, "work"),
        keep,
    };
    sync::sync_with(
        &transport,
        &config.defaults.remote_root,
        repo,
        &secrets,
        Some(&snapshot),
        overlay.as_ref(),
    )
}

/// Most attempts of one run: the first, and one rerun after a copy that
/// failed verification. The rerun is attempt 2 and attempt 2 never reruns.
pub(crate) const MAX_ATTEMPTS: u8 = 2;

/// How the helper verifies its copy for one attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Verify {
    /// This attempt's number, 1 or [`MAX_ATTEMPTS`]; goway's own count,
    /// passed to the helper explicitly.
    pub attempt: u8,
    /// Verify every file, not only those this sync wrote (distrusted repository).
    pub all: bool,
    /// Rebuild the slot from scratch first.
    pub fresh: bool,
}

impl Verify {
    /// The first attempt; a distrusted repository is verified fully on a fresh slot.
    pub(crate) fn first(distrusted: bool) -> Self {
        Self {
            attempt: 1,
            all: distrusted,
            fresh: distrusted,
        }
    }

    /// The only rerun: a slot rebuilt from scratch.
    pub(crate) fn rerun() -> Self {
        Self {
            attempt: MAX_ATTEMPTS,
            all: false,
            fresh: true,
        }
    }

    /// The word the remote `run` verb takes.
    pub(crate) fn word(self) -> String {
        format!(
            "verify:{}:{}{}",
            self.attempt,
            if self.all { "all" } else { "changed" },
            if self.fresh { ":fresh" } else { "" }
        )
    }
}

/// What the copy-integrity check of one attempt found.
#[derive(Debug, Default)]
pub(crate) struct GateReport {
    /// Files compared with this machine's.
    pub checked: usize,
    /// Files not compared because they changed here since the sync.
    pub skipped: usize,
    /// Paths whose copy on the helper differs (the attempt is invalid).
    pub mismatches: Vec<sync::Mismatch>,
    /// The helper's answer could not be used (not a mismatch, never rerun).
    pub error: Option<String>,
}

/// The control side of the copy-integrity check: while the run's ssh session
/// waits for goway's verdict, this reads the helper's claims over separate
/// calls, compares them with the local files and answers.
pub(crate) struct Gate<'a> {
    /// How to reach the helper.
    pub transport: SshTransport<'a>,
    /// The helper's state root.
    pub remote_root: &'a str,
    /// The run to verify.
    pub run_id: &'a str,
    /// The local work tree.
    pub repo_root: &'a Path,
    /// Where `.git/...` files of a `--with-git` copy are read from.
    pub git_overlay: Option<&'a Path>,
    /// The files this sync was made from.
    pub manifest: &'a sync::Manifest,
}

impl Gate<'_> {
    /// Seconds one `verify-wait` call may block: short before the command
    /// starts (a run that died before it began leaves this call running),
    /// long while it runs (the end of the run is noticed at once).
    const WAIT_START: &'static str = "10";
    const WAIT_RUNNING: &'static str = "50";

    fn call(&self, args: &[&str]) -> std::result::Result<Vec<u8>, String> {
        sync::Transport::output(&self.transport, &Call::new(args[0], &args[1..]))
            .map_err(|e| e.to_string())
    }

    /// Wait for the claims of `phase`; `None` when the run ended without them.
    fn claims(
        &self,
        phase: u8,
        done: &std::sync::atomic::AtomicBool,
    ) -> std::result::Result<Option<Vec<u8>>, String> {
        let window = if phase == 1 {
            Self::WAIT_START
        } else {
            Self::WAIT_RUNNING
        };
        loop {
            if done.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(None);
            }
            let out = self.call(&[
                "verify-wait",
                self.remote_root,
                self.run_id,
                &phase.to_string(),
                window,
            ])?;
            let split = out.iter().position(|b| *b == b'\n').unwrap_or(out.len());
            match &out[..split] {
                b"ready" => return Ok(Some(out[(split + 1).min(out.len())..].to_vec())),
                b"ended" => return Ok(None),
                b"pending" => {}
                _ => return Err("the helper's verify-wait answer is not understood".to_owned()),
            }
        }
    }

    fn verdict(&self, phase: u8, ok: bool) -> std::result::Result<(), String> {
        self.call(&[
            "verify-verdict",
            self.remote_root,
            self.run_id,
            &phase.to_string(),
            if ok { "ok" } else { "bad" },
        ])
        .map(drop)
    }

    /// Verify the helper's copy before the command starts (phase 1) and,
    /// when the command fails, after it (phase 2), until `done` is set.
    pub(crate) fn drive(&self, done: &std::sync::atomic::AtomicBool) -> GateReport {
        let mut report = GateReport::default();
        for phase in 1..=2u8 {
            let bytes = match self.claims(phase, done) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => break,
                Err(e) => {
                    report.error = Some(e);
                    return report;
                }
            };
            match sync::parse_claims(&bytes) {
                Err(e) => {
                    report.error =
                        Some(format!("the helper's verification answer is invalid: {e}"));
                    let _ = self.verdict(phase, false);
                    return report;
                }
                Ok(claims) => {
                    let c = sync::compare_claims_with(
                        self.repo_root,
                        self.git_overlay,
                        self.manifest,
                        &claims,
                    );
                    tracing::info!(
                        phase,
                        checked = c.checked,
                        skipped = c.skipped,
                        bad = c.mismatches.len(),
                        "copy verification"
                    );
                    report.checked += c.checked;
                    report.skipped += c.skipped;
                    let ok = c.mismatches.is_empty();
                    report.mismatches.extend(c.mismatches);
                    if let Err(e) = self.verdict(phase, ok) {
                        report.error = Some(e);
                        return report;
                    }
                    if !ok {
                        return report;
                    }
                }
            }
        }
        report
    }
}

/// One attempt of a run, as `--report` records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttemptRecord {
    /// 1, or 2 for the rerun.
    pub attempt: u8,
    /// The attempt's remote run id.
    pub run_id: String,
    /// The exit code the attempt ended with.
    pub exit_code: u8,
    /// False when the helper's copy failed verification: the exit code says nothing about the code.
    pub valid: bool,
    /// The paths whose copy differed (at most 50).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mismatched: Vec<String>,
}

impl AttemptRecord {
    /// Record `attempt`'s outcome from the gate's report.
    pub(crate) fn new(attempt: u8, run_id: &str, exit_code: u8, gate: &GateReport) -> Self {
        Self {
            attempt,
            run_id: run_id.to_owned(),
            exit_code,
            valid: gate.mismatches.is_empty() && gate.error.is_none(),
            mismatched: gate
                .mismatches
                .iter()
                .take(50)
                .map(|m| m.path.clone())
                .collect(),
        }
    }
}

/// Tell the user a copy failed verification: a goway bug, and what to put in the report.
pub(crate) fn warn_mismatch(
    renderer: Renderer,
    host: &str,
    repo: &Repo,
    gate: &GateReport,
    rerunning: bool,
) {
    let shown: Vec<String> = gate
        .mismatches
        .iter()
        .take(20)
        .map(|m| {
            let size = m.size.map_or_else(String::new, |s| format!(" ({s} bytes)"));
            format!(
                "{}{size} [{}]",
                m.path,
                match m.why {
                    sync::Why::Content => "content",
                    sync::Why::Kind => "kind or link target",
                    sync::Why::Unexpected => "not sent",
                }
            )
        })
        .collect();
    renderer.warn(format_args!(
        "the copy of your tree on {host} did not match this machine: {} file(s) differ: {}{}",
        gate.mismatches.len(),
        shown.join(", "),
        if gate.mismatches.len() > shown.len() {
            ", ..."
        } else {
            ""
        }
    ));
    renderer.warn(
        "this is a goway bug, never your code. Please report it at https://github.com/lognd/goway/issues \
         with: the host name, the repository id below, the paths and sizes above (never file contents), \
         and `goway --version` on both machines",
    );
    renderer.note(format_args!("repository id: {}", repo.id));
    if rerunning {
        renderer.note(format_args!(
            "the slot and its copy on {host} are rebuilt from scratch and the command is rerun once; \
             this repository on {host} gets full verification and a fresh copy every run until 7 days pass without a mismatch \
             (`goway gc --repo {}` clears that, `--trust-copy` skips it for one run)",
            repo.name
        ));
    }
}

/// Tell the user which files stayed on this machine and why.
pub(crate) fn report_withheld(renderer: Renderer, synced: &sync::Stats) {
    let list = |paths: &[String]| {
        let mut shown: Vec<&str> = paths.iter().take(5).map(String::as_str).collect();
        if paths.len() > 5 {
            shown.push("...");
        }
        shown.join(", ")
    };
    if !synced.kept_local.is_empty() {
        renderer.note(format_args!(
            "kept {} secret-looking file(s) on this machine: {} (allow with secret_allow in the config)",
            synced.kept_local.len(),
            list(&synced.kept_local)
        ));
    }
    if !synced.behind_links.is_empty() {
        renderer.warn(format_args!(
            "did not send {} file(s) under symlinked directories: {}",
            synced.behind_links.len(),
            list(&synced.behind_links)
        ));
    }
}

/// Write a `--report` file as pretty JSON.
pub(crate) fn write_report(path: &std::path::Path, report: &impl Serialize) -> Result<()> {
    let text = serde_json::to_string_pretty(report).map_err(|e| Error::Usage(e.to_string()))?;
    crate::config::write_atomic(path, text.as_bytes())
}

/// A base64 `meta.json` label of `kind` for this repository.
pub(crate) fn label_b64(repo: &Repo, kind: &str) -> String {
    let label = Label {
        kind,
        repo: &repo.name,
        repo_id: &repo.id,
        worktree: repo.root.to_string_lossy().into_owned(),
        client: &repo.client,
        updated: crate::state::now_secs(),
    };
    base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&label).unwrap_or_default())
}

/// The `run` option words that make a run hold a GPU slot on `host`: only
/// when the run needs a GPU, with the host's `gpu_jobs` runs per GPU.
pub(crate) fn gpu_words(selection: &Selection, config: &Config, host: &HostConfig) -> Vec<String> {
    if selection.needs_gpu() {
        vec![format!("gpu-slots:{}", config.gpu_jobs_of(host))]
    } else {
        Vec::new()
    }
}

/// The `run` option word that bounds the helper's wait for a build slot by the run's `--wait`.
pub(crate) fn slot_wait_word(wait: std::time::Duration) -> String {
    format!("slot-wait:{}", wait.as_secs())
}

/// The `reserve:` option word (`reserve:auto` or `reserve:BYTES`) for a `win_reserve` setting.
pub(crate) fn reserve_option(setting: &str) -> String {
    format!(
        "reserve:{}",
        crate::config::reserve_word(setting).unwrap_or_else(|| "auto".to_owned())
    )
}

/// The remote `run` invocation for this run (its work dir already exists),
/// with extra option words for the remote `run` verb (the shard detection
/// request, the GPU slot) placed before the command.
pub(crate) fn run_invocation_with(
    config: &Config,
    priority: &str,
    repo: &Repo,
    run_id: &str,
    keep: bool,
    extra: &[String],
    command: &[String],
) -> Call {
    let cache_meta = label_b64(repo, "cache");
    let slots = config.defaults.target_slots.max(1).to_string();
    let keep = if keep { "1" } else { "0" };
    let d = &config.defaults;
    let (max_disk, min_free, cache_size) = d.budget_bytes();
    let ttls = format!(
        "{}:{}:{}:{max_disk}:{min_free}:{cache_size}",
        d.cache_ttl.as_secs(),
        d.orphan_ttl.as_secs(),
        d.kept_ttl.as_secs()
    );
    let (keep_ignored, keep_list) = config.keep_words();
    let mut words: Vec<&str> = vec![
        &config.defaults.remote_root,
        run_id,
        &repo.id,
        keep,
        &slots,
        &cache_meta,
        &ttls,
        priority,
        keep_ignored,
        &keep_list,
    ];
    let limits = d.limits_word();
    words.push(&limits);
    words.extend(extra.iter().map(String::as_str));
    words.push("--");
    words.extend(command.iter().map(String::as_str));
    Call::new("run", &words)
}

/// A flag set when the user presses Ctrl-C. ssh receives the terminal's
/// Ctrl-C itself; goway only waits for it to exit so the exit code stays
/// faithful.
pub(crate) fn interrupt_flag() -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let setter = flag.clone();
    if let Err(e) = ctrlc::set_handler(move || {
        setter.store(true, std::sync::atomic::Ordering::SeqCst);
    }) {
        tracing::debug!(error = %e, "ctrl-c handler not installed");
    }
    flag
}

/// Copy `reader` to our stdout byte for byte until EOF.
fn copy_raw(mut reader: impl std::io::Read) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => crate::render::passthrough(false, &buf[..n]),
        }
    }
}

/// Which run the client keeps alive while it streams.
struct Lifeline<'a> {
    remote_root: &'a str,
    run_id: &'a str,
}

/// Seconds between the bytes the client sends on a run's lifeline.
const HEARTBEAT_SECS: u64 = 5;

/// A second, quiet ssh call that tells the helper this client is alive: a
/// byte on its stdin every [`HEARTBEAT_SECS`]. When goway dies, even by
/// SIGKILL, the pipe's write end closes and the helper stops the job; when
/// the machine sleeps or the network drops, the bytes stop and it stops the
/// job after its timeout. Every helper kind has the verb (`remote.sh` and
/// `remote.ps1`). Never fails the run: without it the run is only as
/// protected as before.
struct Beat {
    child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
    /// When the lifeline's ssh was first seen ended, and how (set by the writer thread).
    ended: std::sync::Arc<std::sync::Mutex<Option<(std::time::Instant, String)>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    writer: Option<std::thread::JoinHandle<()>>,
    /// Longest wall-clock gap between two beats, in milliseconds.
    max_gap_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Beat {
    fn start(found: &Found, settings: &ssh::Settings, life: &Lifeline<'_>) -> Option<Self> {
        let call = Call::new("lifeline", &[life.remote_root, life.run_id]);
        let mut launch = match SshTransport::of(found, settings).command(&call) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "no lifeline for this run");
                return None;
            }
        };
        launch.command.stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = launch
            .spawn(ssh::Input::Pipe)
            .map_err(|e| tracing::warn!(error = %e, "cannot start the run's lifeline"))
            .ok()?;
        let mut pipe = child.stdin.take()?;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let max_gap_ms = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let gap = max_gap_ms.clone();
        let child = std::sync::Arc::new(std::sync::Mutex::new(child));
        let ended = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (watched, seen) = (child.clone(), ended.clone());
        let writer = std::thread::spawn(move || {
            use std::io::Write as _;
            let mut last = std::time::SystemTime::now();
            while !flag.load(std::sync::atomic::Ordering::SeqCst) {
                // A gap far above the beat period means this machine was suspended or starved.
                if let Ok(d) = last.elapsed() {
                    let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
                    gap.fetch_max(ms, std::sync::atomic::Ordering::SeqCst);
                }
                last = std::time::SystemTime::now();
                if pipe.write_all(b".").and_then(|()| pipe.flush()).is_err() {
                    note_end(&watched, &seen);
                    return;
                }
                for _ in 0..HEARTBEAT_SECS * 10 {
                    if flag.load(std::sync::atomic::Ordering::SeqCst) || note_end(&watched, &seen) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        });
        Some(Self {
            child,
            ended,
            stop,
            writer: Some(writer),
            max_gap_ms,
        })
    }
}

impl Beat {
    /// The longest silence between two beats so far (a suspend shows here).
    fn max_gap(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.max_gap_ms.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// Why the lifeline's ssh ended while the job still ran, or `None` while it is
    /// up or when it ended with (at or just before) the job: the helper closes the
    /// lifeline as a finished job's run ends, which is not a break.
    fn broken(&self, job_ended: std::time::Instant) -> Option<String> {
        note_end(&self.child, &self.ended);
        let (at, why) = self.ended.lock().ok()?.clone()?;
        if at + LIFELINE_GRACE >= job_ended {
            tracing::debug!(%why, "lifeline ended with the job; not a break");
            return None;
        }
        Some(why)
    }
}

/// How long before the job's end a lifeline end still counts as part of the end.
const LIFELINE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Record, once, when and how the lifeline's ssh ended; true once it has.
fn note_end(
    child: &std::sync::Mutex<std::process::Child>,
    ended: &std::sync::Mutex<Option<(std::time::Instant, String)>>,
) -> bool {
    let (Ok(mut child), Ok(mut ended)) = (child.lock(), ended.lock()) else {
        return false;
    };
    if ended.is_some() {
        return true;
    }
    match child.try_wait() {
        Ok(Some(status)) => {
            *ended = Some((std::time::Instant::now(), format!("ssh {status}")));
            true
        }
        _ => false,
    }
}

impl Drop for Beat {
    /// The run is over: stop beating and close the lifeline.
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Run `cmd` on the found host with stdio passed through; returns the exit
/// code and whether the user interrupted. A stream that is a terminal goes
/// through the control-sequence filter unless `mode` is raw; any other
/// stream is inherited and so stays byte-exact.
#[allow(clippy::too_many_lines)] // one sequence: spawn, relay, wait, explain a lost link
fn stream(
    renderer: Renderer,
    found: &Found,
    settings: &ssh::Settings,
    cmd: &Call,
    mode: OutputMode,
    life: &Lifeline<'_>,
) -> Result<(u8, bool)> {
    let interrupted = interrupt_flag();
    let watch = lostlink::Watch::start();
    let (out_tail, err_tail) = (lostlink::Tail::default(), lostlink::Tail::default());
    // Before the command starts, so a client that dies at once is covered.
    let beat = Beat::start(found, settings, life);
    let mut launch = SshTransport::of(found, settings).command(cmd)?;
    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        launch.command.env("CARGO_TERM_COLOR", "always");
    }
    let filter_out =
        termfilter::should_filter(mode, std::io::IsTerminal::is_terminal(&std::io::stdout()));
    let filter_err =
        termfilter::should_filter(mode, std::io::IsTerminal::is_terminal(&std::io::stderr()));
    let piped = |filtered: bool| {
        if filtered {
            Stdio::piped()
        } else {
            Stdio::inherit()
        }
    };
    // A Unix helper's stdout starts with the frame mark; whatever its shell
    // startup files printed before it is dropped, so stdout is always read.
    let framed = found.kind == crate::transport::Kind::Unix;
    tracing::debug!(filter_out, filter_err, framed, "remote output handling");
    let ssh_err = |e: std::io::Error| Error::Ssh {
        host: found.target.name.clone(),
        message: format!("cannot run ssh: {e}"),
    };
    launch
        .command
        .stdout(piped(filter_out || framed))
        // Read only when filtered (a terminal): an inherited stderr keeps ssh alive after a
        // SIGKILLed client, which the helper-side cleanup relies on, so no stderr tail then.
        .stderr(piped(filter_err));
    let mut child = launch.spawn(ssh::Input::Inherit).map_err(ssh_err)?;
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let (out_tail, err_tail) = (&out_tail, &err_tail);
    let status = std::thread::scope(|s| {
        if let Some(out) = out {
            let out = lostlink::Tap::new(out, vec![out_tail]);
            s.spawn(move || match (framed, filter_out) {
                (true, true) => termfilter::relay(crate::remote::Framed::new(out), false),
                (true, false) => copy_raw(crate::remote::Framed::new(out)),
                (false, _) => termfilter::relay(out, false),
            });
        }
        if let Some(err) = err {
            let err = lostlink::Tap::new(err, vec![err_tail, out_tail]);
            s.spawn(move || termfilter::relay(err, true));
        }
        child.wait()
    })
    .map_err(ssh_err)?;
    let job_ended = std::time::Instant::now();
    let interrupted = interrupted.load(std::sync::atomic::Ordering::SeqCst);
    let lifeline_broken = beat.as_ref().and_then(|b| b.broken(job_ended));
    // ssh exits 255 when interrupted; report it like the shell would (128+SIGINT).
    let code = if interrupted && status.code() == Some(255) {
        130
    } else {
        exit_code_of(status)
    };
    if interrupted || !matches!(code, 255 | 143) {
        if let Some(why) = lifeline_broken {
            // Only the lifeline broke while the job streamed: the helper may have stopped it.
            renderer.warn(format_args!(
                "the lifeline connection to {} broke while the job ran ({why}); the helper stops a job whose client it considers gone",
                found.target.name
            ));
        }
        return Ok((code, interrupted));
    }
    let probe = probe_host(found, settings);
    let since_output = [out_tail.last(), err_tail.last()]
        .into_iter()
        .flatten()
        .max()
        .map(|t| t.elapsed());
    let evidence = lostlink::Evidence {
        exit: code,
        suspend_gap: watch.suspend_gap(),
        beat_gap: beat.as_ref().map(Beat::max_gap),
        net: watch.net_change(),
        stderr: lostlink::parse_stderr(&err_tail.text()),
        probe,
        lifeline_broken: lifeline_broken.is_some(),
        elapsed: watch.elapsed(),
        since_output,
        wsl: lostlink::under_wsl(),
    };
    let verdict = lostlink::classify(&evidence);
    tracing::warn!(
        host = %found.target.name, code, cause = ?verdict.cause,
        confidence = verdict.confidence.word(), "connection lost while the job ran"
    );
    if code == 255 && probe.unreachable() {
        return Err(Error::Ssh {
            host: found.target.name.clone(),
            message: format!(
                "the connection dropped while the job ran and the host no longer answers (this is not a failure of your command).\n{}",
                verdict.text()
            ),
        });
    }
    if code == 255 || verdict.cause != lostlink::Cause::CommandExit {
        renderer.warn(format_args!(
            "exit {code} may not be the command's own.\n{}",
            verdict.text()
        ));
    }
    Ok((code, interrupted))
}

/// What a trivial ssh command to the host says now (told apart from a
/// command that itself exited 255 after a dropped connection looks alike).
fn probe_host(found: &Found, settings: &ssh::Settings) -> lostlink::Probe {
    let probe = ssh::command(&found.target, settings, ssh::KeyPolicy::Strict, "exit 0")
        .stdin(Stdio::null())
        .output_locked()
        .map_or(lostlink::Probe::Failed, |o| {
            lostlink::parse_probe(o.status.success(), &String::from_utf8_lossy(&o.stderr))
        });
    tracing::debug!(host = %found.target.name, ?probe, "re-probed the host after a lost connection");
    probe
}

#[cfg(test)]
mod tests {
    use super::*;

    // frob:tests crates/goway/src/run.rs::nested_env
    #[test]
    fn nesting_counts_up_and_refuses_at_the_limit() {
        let first = nested_env(None, None, None).unwrap();
        assert_eq!(first, ["GOWAY_DEPTH=1", "GOWAY_CHAIN=origin"]);
        let third = nested_env(Some("2"), Some("origin > a"), Some("b")).unwrap();
        assert_eq!(third, ["GOWAY_DEPTH=3", "GOWAY_CHAIN=origin > a > b"]);
        let Err(Error::TooDeep { depth, chain, .. }) =
            nested_env(Some("4"), Some("origin > a > b > c"), Some("d"))
        else {
            panic!("depth 4 must be refused");
        };
        assert_eq!(depth, 4);
        assert_eq!(chain, "origin > a > b > c > d");
        assert!(nested_env(Some("junk"), None, None).is_err());
        assert!(nested_env(Some(""), None, None).is_ok());
    }

    #[test]
    fn env_pairs_are_validated_and_encoded() {
        let raw = encode_env(&["A=1".to_owned(), "B_2=x y".to_owned()]).unwrap();
        assert_eq!(raw, b"A=1\0B_2=x y\0");
        for bad in ["=1", "1A=2", "A-B=1", "NOEQ"] {
            assert!(encode_env(&[bad.to_owned()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn run_ids_are_unique() {
        assert_ne!(new_run_id(), new_run_id());
    }

    #[cfg(unix)]
    #[test]
    fn exit_codes_map_signals_to_128_plus_n() {
        let status = |script: &str| {
            std::process::Command::new("sh")
                .args(["-c", script])
                .status()
                .unwrap()
        };
        assert_eq!(exit_code_of(status("exit 7")), 7);
        assert_eq!(exit_code_of(status("kill -INT $$")), 130);
    }

    // frob:tests crates/goway/src/run.rs::run_invocation_with
    // frob:tests crates/goway/src/run.rs::sync_snapshot
    #[test]
    fn a_windows_host_reuses_one_target_dir_per_repository_so_the_second_run_is_warm() {
        use crate::sync::pwsh_support::{PwshTransport, pwsh};
        use crate::sync::{Secrets, Snapshot, Transport as _};
        let Some(ps) = pwsh() else { return };
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("remote.ps1");
        std::fs::write(&script, crate::remote::SCRIPT_PS).unwrap();
        let transport = PwshTransport {
            ps: ps.clone(),
            script,
        };
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        crate::repo::init_main(&proj).unwrap();
        std::fs::write(proj.join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
        let repo = Repo::discover(&proj).unwrap();
        let mut config = Config::default();
        config.defaults.remote_root = dir.path().join("root").to_string_lossy().into_owned();
        let root = config.defaults.remote_root.clone();
        let check = "$t = $env:CARGO_TARGET_DIR; Write-Output $t; \
             if (Test-Path (Join-Path $t 'warm')) { Write-Output warm } \
             else { New-Item -ItemType Directory -Force $t | Out-Null; Set-Content (Join-Path $t 'warm') 1; Write-Output cold }";
        let command = vec![
            ps.to_string_lossy().into_owned(),
            "-NoProfile".to_owned(),
            "-Command".to_owned(),
            check.to_owned(),
        ];
        let mut seen = Vec::new();
        for run_id in ["r1", "r2"] {
            let snapshot = Snapshot {
                run_id: run_id.to_owned(),
                meta_b64: label_b64(&repo, "work"),
                keep: false,
            };
            crate::sync::sync(
                &transport,
                &root,
                &repo,
                &Secrets::default(),
                Some(&snapshot),
            )
            .unwrap();
            let call = run_invocation_with(&config, "normal", &repo, run_id, false, &[], &command);
            let out = transport.output(&call).unwrap();
            let lines: Vec<String> = String::from_utf8_lossy(&out)
                .lines()
                .map(|l| l.trim().to_owned())
                .collect();
            seen.push(lines);
        }
        assert_eq!(seen[0][0], seen[1][0], "the same target dir both times");
        assert!(seen[0][0].contains(&repo.id), "{}", seen[0][0]);
        assert_eq!(seen[0][1], "cold");
        assert_eq!(
            seen[1][1], "warm",
            "the second run finds the first run's build"
        );
    }

    // frob:tests crates/goway/src/run.rs::Report
    #[test]
    fn the_report_names_host_os_arch_and_the_commands_exit_code() {
        let report = Report {
            host: "winbox".to_owned(),
            address: "192.0.2.7".to_owned(),
            os: crate::transport::Kind::WindowsSsh.os().as_str().to_owned(),
            arch: "aarch64".to_owned(),
            hostname: "WINBOX".to_owned(),
            command: vec!["cargo".to_owned(), "nextest".to_owned()],
            exit_code: 101,
            duration_secs: 1.5,
            run_id: "r1".to_owned(),
            repo: "p".to_owned(),
            matched: Vec::new(),
            rule: None,
        };
        let json: serde_json::Value = serde_json::to_value(&report).unwrap();
        assert_eq!(json["os"], "windows");
        assert_eq!(json["arch"], "aarch64");
        assert_eq!(json["exit_code"], 101);
    }

    /// A lifeline whose ssh is the shell command `script` (no writer thread: `broken` only reads
    /// the child's status).
    #[cfg(unix)]
    fn beat_running(script: &str) -> Beat {
        let child = std::process::Command::new("sh")
            .args(["-c", script])
            .spawn()
            .unwrap();
        Beat {
            child: std::sync::Arc::new(std::sync::Mutex::new(child)),
            ended: std::sync::Arc::default(),
            stop: std::sync::Arc::default(),
            writer: None,
            max_gap_ms: std::sync::Arc::default(),
        }
    }

    /// Wait until the lifeline's ssh has ended.
    #[cfg(unix)]
    fn wait_ended(beat: &Beat) {
        for _ in 0..200 {
            if note_end(&beat.child, &beat.ended) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the lifeline child did not end");
    }

    // frob:tests crates/goway/src/run.rs::Beat
    #[cfg(unix)]
    #[test]
    fn a_lifeline_that_ends_cleanly_with_the_job_is_not_a_break() {
        let beat = beat_running("exit 0");
        wait_ended(&beat);
        assert_eq!(beat.broken(std::time::Instant::now()), None);
    }

    // frob:tests crates/goway/src/run.rs::Beat
    #[cfg(unix)]
    #[test]
    fn a_lifeline_that_ends_while_the_job_still_runs_is_a_break() {
        let beat = beat_running("exit 0");
        wait_ended(&beat);
        let later = std::time::Instant::now() + LIFELINE_GRACE * 5;
        let why = beat
            .broken(later)
            .expect("a lifeline that ended long before the job");
        assert!(why.contains("exit status: 0"), "{why}");
    }

    // frob:tests crates/goway/src/run.rs::Beat
    #[cfg(unix)]
    #[test]
    fn a_lifeline_that_is_still_up_is_not_a_break() {
        let beat = beat_running("sleep 30");
        assert_eq!(beat.broken(std::time::Instant::now()), None);
    }
}
