//! What to do when `goway-setup.exe` is double-clicked: say what to run and wait, instead of
//! printing a usage error into a window that closes at once.

use std::io::IsTerminal as _;

use crate::render::Renderer;

/// Whether this run is a double-click: no arguments, a person at a terminal on both ends, and a
/// console Windows opened for this process alone. A shell, a pipe or a script never matches.
fn is_double_click(
    arg_count: usize,
    stdin_terminal: bool,
    stdout_terminal: bool,
    owns_console: bool,
) -> bool {
    arg_count <= 1 && stdin_terminal && stdout_terminal && owns_console
}

/// The commands offered to someone who double-clicked the installer at `exe`.
fn commands(exe: &str) -> [(&'static str, String); 2] {
    let quoted = exe.replace('\'', "''");
    [
        ("to send jobs from this laptop", "install"),
        ("to let this laptop run jobs (a helper)", "install --host"),
    ]
    .map(|(what, args)| (what, format!("& '{quoted}' {args}")))
}

/// When double-clicked, show what to run, wait for Enter and return true.
#[must_use]
pub fn handle(r: Renderer) -> bool {
    if !is_double_click(
        std::env::args_os().count(),
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        crate::windows::owns_console_alone(),
    ) {
        return false;
    }
    let exe = std::env::current_exe().map_or_else(
        |_| "goway-setup.exe".to_owned(),
        |p| p.display().to_string(),
    );
    r.notice("goway-setup is a command-line installer: double-clicking it installs nothing.");
    r.notice("open PowerShell (an ordinary window is enough) and run one of these:");
    for (what, command) in commands(&exe) {
        r.notice(&format!("{what}:  {command}"));
    }
    r.notice("the helper install asks Windows for administrator rights itself (say yes).");
    r.prompt("Press Enter to close this window. ");
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    true
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    // frob:tests crates/goway-setup/src/doubleclick.rs::is_double_click
    #[test]
    fn only_a_double_click_pauses() {
        assert!(is_double_click(1, true, true, true));
        assert!(!is_double_click(2, true, true, true), "has arguments");
        assert!(!is_double_click(1, false, true, true), "piped in");
        assert!(!is_double_click(1, true, false, true), "piped out");
        assert!(!is_double_click(1, true, true, false), "run from a shell");
    }

    // frob:tests crates/goway-setup/src/doubleclick.rs::commands
    #[test]
    fn the_offered_commands_are_exact_and_parse() {
        for (_, command) in commands(r"C:\Users\o'neil\Downloads\goway-setup.exe") {
            let rest = command
                .strip_prefix(r"& 'C:\Users\o''neil\Downloads\goway-setup.exe' ")
                .expect("quoted path");
            let argv = std::iter::once("goway-setup").chain(rest.split(' '));
            assert!(crate::cli::Cli::try_parse_from(argv).is_ok(), "{command}");
        }
    }
}
