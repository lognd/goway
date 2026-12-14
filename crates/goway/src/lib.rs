//! goway: run a command on another machine, natively, from the current git
//! work tree. See docs/design.md for the problem tree.

pub mod access;
pub mod add;
pub mod changelog;
pub mod circle;
pub mod circle_admin;
pub mod circle_push;
pub mod cli;
pub mod cmakeapi;
pub mod config;
pub mod detect;
pub mod doctor;
pub mod doubleclick;
pub mod drift;
pub mod ecotools;
pub mod error;
pub mod facts;
pub mod fit;
pub mod footprint;
pub mod gc;
pub mod gitmeta;
pub mod hosts;
pub mod interop;
pub mod lanfw;
pub mod lanpair;
pub mod local;
pub mod lostlink;
pub mod needs;
pub mod paths;
pub mod pool;
pub mod project;
pub mod queue;
pub mod remote;
pub mod remotesys;
pub mod render;
pub mod repo;
pub mod resolve;
pub mod run;
pub mod runners;
pub mod session;
pub mod shard;
pub mod spawn;
pub mod ssh;
pub mod sshenv;
pub mod sshsetup;
pub mod state;
pub mod status;
pub mod sync;
pub mod termfilter;
pub mod translate;
pub mod transport;
pub mod uninstall;
pub mod winadmin;

use std::process::ExitCode;

use cli::{ChangesCommand, Cli, Command, ConfigCommand, HostCommand};
use config::Config;
use error::{Error, Result};
use paths::Paths;
use render::Renderer;

/// Install the tracing subscriber: `-v` levels, overridable by `GOWAY_LOG`.
pub fn init_tracing(verbose: u8) {
    let level = match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_env("GOWAY_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(format!("goway={level}")));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .try_init();
}

/// Run a parsed command line and turn the outcome into the process exit code.
pub fn main_with(cli: &Cli) -> ExitCode {
    init_tracing(cli.verbose);
    let renderer = Renderer::new(cli.color).with_plain(cli.plain);
    // Only the verb: arguments can carry --env values.
    tracing::debug!(verb = cli.command.verb(), "dispatch");
    match dispatch(&cli.command, renderer) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            tracing::debug!(?error, "goway failed");
            renderer.error(&error);
            ExitCode::from(error.exit_code())
        }
    }
}

fn dispatch(command: &Command, renderer: Renderer) -> Result<u8> {
    let paths = Paths::from_env();
    match command {
        Command::Add(args) => {
            let settings = ssh::Settings::from_paths(&paths);
            add::add(
                &paths,
                renderer,
                args,
                &resolve::SystemLookup,
                &resolve::SshProber {
                    settings: settings.clone(),
                },
                &settings,
            )
        }
        Command::Uninstall(args) => {
            let settings = ssh::Settings::from_paths(&paths);
            uninstall::uninstall(
                &paths,
                renderer,
                args,
                &resolve::SystemLookup,
                &resolve::SshProber {
                    settings: settings.clone(),
                },
                &settings,
            )
        }
        Command::Run(args) => run_command(&paths, renderer, args),
        Command::Status { refresh } => {
            let settings = ssh::Settings::from_paths(&paths);
            status::status(
                &paths,
                renderer,
                &resolve::SystemLookup,
                &resolve::SshProber { settings },
                *refresh,
            )
        }
        Command::Gc(args) => {
            let settings = ssh::Settings::from_paths(&paths);
            gc::gc(
                &paths,
                renderer,
                args,
                &resolve::SystemLookup,
                &resolve::SshProber { settings },
            )
        }
        Command::Doctor(args) => {
            let settings = ssh::Settings::from_paths(&paths);
            doctor::doctor(
                &paths,
                renderer,
                args,
                &resolve::SystemLookup,
                &resolve::SshProber {
                    settings: settings.clone(),
                },
                &settings,
            )
        }
        Command::Host(HostCommand::List) => host_list(&paths, renderer),
        Command::Host(HostCommand::Remove { name }) => host_remove(&paths, renderer, name),
        Command::Host(HostCommand::Add(args)) => {
            hosts::add(&paths, renderer, args, &resolve::SystemLookup)
        }
        Command::Ssh(cli::SshCommand::Setup(args)) => {
            sshsetup::setup(&paths, renderer, args, &resolve::SystemLookup)
        }
        Command::Changes {
            command: None | Some(ChangesCommand::List),
        } => changelog::show(&paths, renderer),
        Command::Changes {
            command: Some(ChangesCommand::Undo { last, all }),
        } => changelog::undo_command(&paths, renderer, *last, *all),
        Command::Circle(command) => circle::run(&paths, renderer, command).map(|()| 0),
        Command::Config(ConfigCommand::Path) => {
            renderer.table(&[
                vec!["what".to_owned(), "path".to_owned()],
                vec![
                    "config".to_owned(),
                    paths.config_file().display().to_string(),
                ],
                vec![
                    "known_hosts".to_owned(),
                    paths.known_hosts().display().to_string(),
                ],
                vec!["state".to_owned(), paths.state_file().display().to_string()],
            ]);
            Ok(0)
        }
    }
}

/// `goway run`: hand the command its nesting depth, then run it.
fn run_command(paths: &Paths, renderer: Renderer, args: &cli::RunArgs) -> Result<u8> {
    let settings = ssh::Settings::from_paths(paths);
    let cwd = std::env::current_dir().map_err(|e| Error::io("read", ".", e))?;
    let env = run::Env {
        paths,
        lookup: &resolve::SystemLookup,
        prober: &resolve::SshProber {
            settings: settings.clone(),
        },
        settings: &settings,
        cwd: &cwd,
    };
    // Every command goway starts learns how deep it is, locally and
    // on a helper (the pairs travel like --env), so recursion ends.
    let mut nested = args.env.clone();
    nested.extend(run::nested_env_here()?);
    let args = cli::RunArgs {
        host: args.host.clone(),
        keep: args.keep,
        report: args.report.clone(),
        shard: args.shard,
        any_os: args.any_os,
        ignore_footprint: args.ignore_footprint,
        each_os: args.each_os,
        output: args.output,
        needs: args.needs.clone(),
        prefers: args.prefers.clone(),
        trust_copy: args.trust_copy,
        with_git: args.with_git,
        with_refs: args.with_refs.clone(),
        wait: args.wait,
        env: nested,
        command: args.command.clone(),
    };
    run::run(&env, renderer, &args)
}

/// `goway host list`: the configured pool and each host's cached address.
fn host_list(paths: &Paths, renderer: Renderer) -> Result<u8> {
    let config = Config::load(&paths.config_file())?;
    let state = state::State::load(&paths.state_file())?;
    if config.hosts.is_empty() {
        renderer.note(format_args!(
            "no hosts configured in {}; add one with `goway host add NAME`",
            paths.config_file().display()
        ));
        return Ok(0);
    }
    let mut rows = vec![vec![
        "host".to_owned(),
        "port".to_owned(),
        "user".to_owned(),
        "last address".to_owned(),
    ]];
    for host in &config.hosts {
        rows.push(vec![
            host.name.clone(),
            config.port_of(host).to_string(),
            host.user.clone().unwrap_or_else(|| "-".to_owned()),
            state
                .get(&host.name)
                .map_or_else(|| "-".to_owned(), |s| s.address.clone()),
        ]);
    }
    renderer.table(&rows);
    Ok(0)
}

/// `goway host remove`: drop the host from config, state and `known_hosts`.
fn host_remove(paths: &Paths, renderer: Renderer, name: &str) -> Result<u8> {
    config::remove_host(&paths.config_file(), name)?;
    let mut state = state::State::load(&paths.state_file())?;
    state.forget(name);
    state.save(&paths.state_file())?;
    // Recorded in the change log, so the removal of the pinned key can be listed and undone.
    hosts::forget_key(&paths.known_hosts(), &config::key_alias(name));
    renderer.ok(format_args!("removed host {name}"));
    Ok(0)
}
