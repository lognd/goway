//! What to do when `goway.exe` is double-clicked: say how to use it and wait, instead of
//! printing help into a window that closes at once.

use std::io::IsTerminal as _;
use std::path::Path;
use std::process::Command;

use crate::render::{self, Renderer};
use crate::spawn::CommandExt as _;

/// Whether this run is a double-click: no arguments, a person at a terminal on both ends, and
/// Explorer as the parent. `parent` is asked last because finding it costs a child process.
fn is_double_click(
    arg_count: usize,
    stdin_terminal: bool,
    stdout_terminal: bool,
    parent: impl FnOnce() -> Option<String>,
) -> bool {
    arg_count <= 1
        && stdin_terminal
        && stdout_terminal
        && parent().is_some_and(|p| p.eq_ignore_ascii_case("explorer"))
}

/// The name of this process's parent (Windows only).
fn parent_process_name() -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    // A full path: a double-click often happens in Downloads, where a planted `powershell.exe`
    // would otherwise be found first.
    let root = std::env::var_os("SystemRoot")?;
    let shell = Path::new(&root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let script = format!(
        "(Get-Process -Id (Get-CimInstance Win32_Process -Filter 'ProcessId={}').ParentProcessId).ProcessName",
        std::process::id()
    );
    let out = Command::new(shell)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output_locked()
        .ok()?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    tracing::debug!(parent = %name, "parent process");
    (out.status.success() && !name.is_empty()).then_some(name)
}

/// The lines shown to someone who double-clicked the program at `exe`.
fn guide(exe: &str) -> [String; 2] {
    let quoted = exe.replace('\'', "''");
    [
        "goway is a command-line program: double-clicking it does nothing.".to_owned(),
        format!(
            "open PowerShell (an ordinary window, not administrator) and run:  & '{quoted}' --help"
        ),
    ]
}

/// When double-clicked, show the guide, wait for Enter and return true.
pub fn handle(renderer: Renderer) -> bool {
    if !is_double_click(
        std::env::args_os().count(),
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        parent_process_name,
    ) {
        return false;
    }
    let exe = std::env::current_exe()
        .map_or_else(|_| "goway.exe".to_owned(), |p| p.display().to_string());
    let [what, how] = guide(&exe);
    renderer.headline(what);
    renderer.next(how);
    let _ = render::ask("press Enter to close ");
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    // frob:tests crates/goway/src/doubleclick.rs::is_double_click
    #[test]
    fn only_a_double_click_pauses() {
        let explorer = || Some("explorer".to_owned());
        assert!(is_double_click(1, true, true, explorer));
        assert!(is_double_click(1, true, true, || Some("Explorer".into())));
        assert!(!is_double_click(2, true, true, explorer), "has arguments");
        assert!(!is_double_click(1, false, true, explorer), "piped in");
        assert!(!is_double_click(1, true, false, explorer), "piped out");
        for shell in ["cmd", "powershell", "pwsh", "bash", "code"] {
            assert!(
                !is_double_click(1, true, true, || Some(shell.into())),
                "{shell}"
            );
        }
        assert!(!is_double_click(1, true, true, || None), "unknown parent");
    }

    // frob:tests crates/goway/src/doubleclick.rs::guide
    #[test]
    fn the_guide_gives_the_exact_command() {
        let [_, how] = guide(r"C:\Users\o'neil\Downloads\goway.exe");
        assert!(how.contains(r"& 'C:\Users\o''neil\Downloads\goway.exe' --help"));
    }
}
