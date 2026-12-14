//! `goway circle firewall`: the rules LAN pairing and discovery need.
//!
//! By default the exact commands are only printed. `--apply` (Linux and macOS) runs them, which
//! is the person's explicit consent; on Windows `goway-setup install --host --lan-pairing` adds
//! journaled rules instead. The ufw, firewalld and Windows rules admit one subnet; the macOS
//! rule allows the program from any source. `--apply` writes each command to
//! the change log before running it (`docs/changes.md`).

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::Command;

use goway_journal::{ActionKind, LAN_PORT};

use crate::cli::CircleFirewallArgs;
use crate::error::{Error, Result};
use crate::paths::Paths;
use crate::render::Renderer;
use crate::spawn::CommandExt as _;

/// The firewall in front of this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Firewall {
    /// Windows Defender Firewall.
    Windows,
    /// The macOS application firewall, which allows programs rather than ports.
    MacOs,
    /// Linux with firewalld.
    Firewalld,
    /// Linux with ufw.
    Ufw,
    /// Linux with neither.
    Unknown,
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|w| (*w).to_owned()).collect()
}

/// The commands that open (or with `remove`, close) pairing and discovery for `subnet`.
pub fn commands(firewall: &Firewall, subnet: &str, exe: &Path, remove: bool) -> Vec<Vec<String>> {
    let port = LAN_PORT.to_string();
    let mut out = Vec::new();
    match firewall {
        Firewall::Windows => {
            for proto in ["TCP", "UDP"] {
                let name = format!("goway LAN pairing (manual, {proto})");
                out.push(if remove {
                    words(&["Remove-NetFirewallRule", "-Name", &name])
                } else {
                    words(&[
                        "New-NetFirewallRule",
                        "-Name",
                        &name,
                        "-DisplayName",
                        &name,
                        "-Direction",
                        "Inbound",
                        "-Action",
                        "Allow",
                        "-Protocol",
                        proto,
                        "-LocalPort",
                        &port,
                        "-Profile",
                        "Private",
                        "-RemoteAddress",
                        "LocalSubnet",
                    ])
                });
            }
        }
        Firewall::Ufw => {
            for proto in ["tcp", "udp"] {
                let mut c = words(&["sudo", "ufw"]);
                if remove {
                    c.extend(words(&["delete"]));
                }
                c.extend(words(&[
                    "allow", "from", subnet, "to", "any", "port", &port, "proto", proto,
                ]));
                out.push(c);
            }
        }
        Firewall::Firewalld => {
            let verb = if remove { "remove" } else { "add" };
            for proto in ["tcp", "udp"] {
                let rule = format!(
                    "--{verb}-rich-rule=rule family=\"ipv4\" source address=\"{subnet}\" \
                     port port=\"{port}\" protocol=\"{proto}\" accept"
                );
                out.push(words(&["sudo", "firewall-cmd", "--permanent", &rule]));
            }
            out.push(words(&["sudo", "firewall-cmd", "--reload"]));
        }
        Firewall::MacOs => {
            let tool = "/usr/libexec/ApplicationFirewall/socketfilterfw";
            let exe = exe.display().to_string();
            let verbs: &[&str] = if remove {
                &["--remove"]
            } else {
                &["--add", "--unblockapp"]
            };
            for verb in verbs {
                out.push(words(&["sudo", tool, verb, &exe]));
            }
        }
        Firewall::Unknown => {}
    }
    out
}

/// One command as a line that can be pasted into the shell of `firewall`'s system.
fn paste_line(firewall: &Firewall, argv: &[String]) -> String {
    let plain = |w: &str| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./=:".contains(c))
    };
    argv.iter()
        .map(|w| {
            if plain(w) {
                w.clone()
            } else if *firewall == Firewall::Windows {
                format!("'{}'", w.replace('\'', "''"))
            } else {
                format!("'{}'", w.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A private IPv4 network written as `address/prefix`, normalized to its network address.
pub fn private_network(text: &str) -> Option<String> {
    let (ip, prefix) = text.split_once('/')?;
    let ip: Ipv4Addr = ip.parse().ok()?;
    let prefix: u32 = prefix.parse().ok()?;
    let narrowest_block = match ip.octets() {
        [10, ..] => 8,
        [172, 16..=31, ..] => 12,
        [192, 168, ..] | [169, 254, ..] => 16,
        _ => return None,
    };
    if !(narrowest_block..=32).contains(&prefix) {
        return None;
    }
    let mask = u32::MAX << (32 - prefix);
    Some(format!("{}/{prefix}", Ipv4Addr::from(u32::from(ip) & mask)))
}

/// The network of `local` in the output of `ip -o -4 addr show`.
pub fn subnet_of(ip_addr_output: &str, local: IpAddr) -> Option<String> {
    let local = local.to_string();
    ip_addr_output
        .split_whitespace()
        .find(|w| w.split_once('/').is_some_and(|(ip, _)| ip == local))
        .and_then(private_network)
}

fn on_path(program: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain([PathBuf::from("/usr/sbin"), PathBuf::from("/sbin")])
        .any(|dir| dir.join(program).is_file())
}

fn detect_firewall() -> Firewall {
    if cfg!(windows) {
        Firewall::Windows
    } else if cfg!(target_os = "macos") {
        Firewall::MacOs
    } else if on_path("firewall-cmd") {
        Firewall::Firewalld
    } else if on_path("ufw") {
        Firewall::Ufw
    } else {
        Firewall::Unknown
    }
}

fn detect_subnet() -> Option<String> {
    let local = crate::lanpair::lan_ip()?;
    let out = Command::new("ip")
        .args(["-o", "-4", "addr", "show"])
        .output_locked()
        .ok()?;
    subnet_of(&String::from_utf8_lossy(&out.stdout), local)
}

/// Run one command, its input and output left to the terminal (sudo asks for a password there).
fn run_command(argv: &[String]) -> std::io::Result<bool> {
    Ok(Command::new(&argv[0])
        .args(&argv[1..])
        .status_locked()?
        .success())
}

/// `goway circle firewall`.
pub fn firewall_cli(paths: &Paths, renderer: Renderer, args: &CircleFirewallArgs) -> Result<()> {
    let firewall = detect_firewall();
    let exe = std::env::current_exe().map_err(|e| Error::Usage(e.to_string()))?;
    let subnet = match &args.from {
        Some(text) => Some(private_network(text).ok_or_else(|| {
            Error::Usage(format!(
                "`{text}` is not a private IPv4 network such as 192.168.1.0/24"
            ))
        })?),
        None => None,
    };
    let subnet = subnet.or_else(|| {
        matches!(firewall, Firewall::Ufw | Firewall::Firewalld)
            .then(detect_subnet)
            .flatten()
    });
    handle(
        renderer,
        &firewall,
        subnet.as_deref(),
        &exe,
        args,
        &paths.config_dir,
        &mut run_command,
    )
}

fn handle(
    renderer: Renderer,
    firewall: &Firewall,
    subnet: Option<&str>,
    exe: &Path,
    args: &CircleFirewallArgs,
    config_dir: &Path,
    run: &mut dyn FnMut(&[String]) -> std::io::Result<bool>,
) -> Result<()> {
    if *firewall == Firewall::Unknown {
        renderer.note(format!(
            "no firewalld or ufw found; if something else filters incoming traffic, allow TCP and \
             UDP port {LAN_PORT} from your local network"
        ));
        return Ok(());
    }
    let needs_subnet = matches!(firewall, Firewall::Ufw | Firewall::Firewalld);
    if args.apply {
        if *firewall == Firewall::Windows {
            return Err(Error::Usage(
                "--apply is not used on Windows: run `goway-setup install --host --lan-pairing`, or \
                 paste the printed commands into an administrator PowerShell"
                    .into(),
            ));
        }
        if needs_subnet && subnet.is_none() {
            return Err(Error::Usage(
                "could not tell which network this machine is on; pass --from 192.168.1.0/24 (yours)"
                    .into(),
            ));
        }
    }
    let list = commands(
        firewall,
        subnet.unwrap_or("<your network, such as 192.168.1.0/24>"),
        exe,
        args.remove,
    );
    if args.apply {
        // How to take it back, for the change log: the same command with `--remove` flipped.
        let mut undo = String::from("goway circle firewall --apply");
        if !args.remove {
            undo.push_str(" --remove");
        }
        if let Some(net) = subnet.filter(|_| needs_subnet) {
            undo.push_str(" --from ");
            undo.push_str(net);
        }
        for argv in &list {
            let line = paste_line(firewall, argv);
            // Recorded before it runs: a change the log does not hold must not happen.
            crate::changelog::record_action(
                config_dir,
                ActionKind::RunFix,
                &line,
                crate::changelog::LOCAL_HOST,
                "firewall rules for LAN pairing (circle firewall --apply)",
                Some(&undo),
            )?;
            renderer.note(format!("running {line}"));
            if !run(argv).map_err(|e| Error::Usage(format!("cannot run {line}: {e}")))? {
                return Err(Error::Usage(format!("failed: {line}")));
            }
        }
        renderer.ok("firewall updated");
    } else {
        renderer.headline(if *firewall == Firewall::Windows {
            "nothing was changed; paste into an administrator PowerShell:"
        } else {
            "nothing was changed; paste into a terminal (or add --apply):"
        });
        for argv in &list {
            renderer.line(paste_line(firewall, argv));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::ColorWhen;

    fn args(apply: bool, remove: bool) -> CircleFirewallArgs {
        CircleFirewallArgs {
            apply,
            remove,
            from: None,
        }
    }

    fn run(firewall: &Firewall, subnet: Option<&str>, apply: bool) -> (Result<()>, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        run_in(dir.path(), firewall, subnet, apply)
    }

    fn run_in(
        config_dir: &Path,
        firewall: &Firewall,
        subnet: Option<&str>,
        apply: bool,
    ) -> (Result<()>, Vec<String>) {
        let mut ran = Vec::new();
        let out = handle(
            Renderer::new(ColorWhen::Never),
            firewall,
            subnet,
            Path::new("/usr/bin/goway"),
            &args(apply, false),
            config_dir,
            &mut |argv| {
                ran.push(argv.join(" "));
                Ok(true)
            },
        );
        (out, ran)
    }

    // frob:tests crates/goway/src/lanfw.rs::handle
    #[test]
    fn nothing_runs_without_apply() {
        for fw in [
            Firewall::Windows,
            Firewall::MacOs,
            Firewall::Firewalld,
            Firewall::Ufw,
        ] {
            let (out, ran) = run(&fw, Some("192.168.1.0/24"), false);
            out.unwrap();
            assert!(ran.is_empty(), "{fw:?}");
        }
        assert!(run(&Firewall::Windows, None, true).0.is_err());
        assert!(run(&Firewall::Ufw, None, true).1.is_empty());
    }

    // frob:tests crates/goway/src/lanfw.rs::commands
    #[test]
    fn apply_runs_subnet_scoped_rules() {
        let (out, ran) = run(&Firewall::Ufw, Some("192.168.1.0/24"), true);
        out.unwrap();
        assert_eq!(
            ran,
            [
                "sudo ufw allow from 192.168.1.0/24 to any port 47811 proto tcp",
                "sudo ufw allow from 192.168.1.0/24 to any port 47811 proto udp",
            ]
        );
        let win = commands(&Firewall::Windows, "", Path::new("g"), false);
        for rule in &win {
            let line = paste_line(&Firewall::Windows, rule);
            assert!(
                line.contains("-Profile Private -RemoteAddress LocalSubnet"),
                "{line}"
            );
        }
        let fwd = commands(&Firewall::Firewalld, "10.0.0.0/8", Path::new("g"), true);
        assert!(fwd[0][3].starts_with("--remove-rich-rule=rule"));
        assert!(fwd[0][3].contains("source address=\"10.0.0.0/8\""));
    }

    // frob:tests crates/goway/src/lanfw.rs::handle
    #[test]
    fn apply_is_recorded_before_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (out, ran) = run_in(dir.path(), &Firewall::Ufw, Some("192.168.1.0/24"), true);
        out.unwrap();
        let log = std::fs::read_to_string(crate::changelog::journal_path(dir.path())).unwrap();
        for command in &ran {
            assert!(log.contains(command), "{log}");
        }
        assert!(
            log.contains("--apply --remove --from 192.168.1.0/24"),
            "{log}"
        );

        // A log that cannot be written stops the change.
        let blocked = dir.path().join("a-file");
        std::fs::write(&blocked, "").unwrap();
        let (out, ran) = run_in(&blocked, &Firewall::Ufw, Some("192.168.1.0/24"), true);
        assert!(out.is_err());
        assert!(ran.is_empty(), "{ran:?}");
    }

    // frob:tests crates/goway/src/lanfw.rs::private_network
    #[test]
    fn only_private_networks_are_accepted() {
        assert_eq!(
            private_network("192.168.1.57/24").as_deref(),
            Some("192.168.1.0/24")
        );
        for bad in [
            "0.0.0.0/0",
            "8.8.8.0/24",
            "10.0.0.0/4",
            "192.168.1.0",
            "x/24",
            "10.0.0.0/33",
        ] {
            assert_eq!(private_network(bad), None, "{bad}");
        }
        let text = "1: lo    inet 127.0.0.1/8 scope host lo\n2: wl0    inet 192.168.4.20/22 brd 192.168.7.255";
        assert_eq!(
            subnet_of(text, "192.168.4.20".parse().unwrap()).as_deref(),
            Some("192.168.4.0/22")
        );
    }
}
