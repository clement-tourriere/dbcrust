//! Process environment for a desktop launch.
//!
//! Apps started from Finder/Dock/launchers inherit a minimal `PATH`, so SSH
//! tunnel patterns using command substitution (`jq`, `owl`, …), password
//! commands, and Vault credential processes fail to find their tools. The
//! login shell's `PATH` is imported once at startup, with a timeout so a slow
//! or interactive profile cannot hang the launch.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const PATH_BEGIN: &str = "__DBCRUST_PATH_BEGIN__";
const PATH_END: &str = "__DBCRUST_PATH_END__";

/// Run `command`, returning its stdout if it exits successfully within
/// `timeout`. The child is killed on timeout. Stdin is closed so nothing can
/// prompt.
pub fn output_with_timeout(command: &mut Command, timeout: Duration) -> Option<Vec<u8>> {
    spawn_with_timeout(command, timeout)?.wait()
}

/// A command started by [`spawn_with_timeout`], running while the caller
/// does something else.
pub struct PendingOutput {
    child: Child,
    output: mpsc::Receiver<Vec<u8>>,
    deadline: Instant,
}

/// Start `command` (stdin closed, stdout captured) without waiting for it;
/// [`PendingOutput::wait`] collects its stdout. `timeout` counts from now.
pub fn spawn_with_timeout(command: &mut Command, timeout: Duration) -> Option<PendingOutput> {
    dbcrust_app::process::configure_std_command(command, dbcrust_app::db::FrontendMode::Gui);
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let (sender, output) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout.read_to_end(&mut buffer);
        let _ = sender.send(buffer);
    });
    Some(PendingOutput {
        child,
        output,
        deadline,
    })
}

impl PendingOutput {
    /// The command's stdout if it exited successfully before the deadline;
    /// otherwise it is killed and `None` is returned.
    pub fn wait(mut self) -> Option<Vec<u8>> {
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < self.deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Ok(None) | Err(_) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break None;
                }
            }
        };
        // The reader is never joined: a background process started by the
        // command may hold the pipe open long after the command is gone, so the
        // output too is only waited for until the deadline.
        match status {
            Some(status) if status.success() => {
                let left = self.deadline.saturating_duration_since(Instant::now());
                self.output
                    .recv_timeout(left.max(Duration::from_millis(50)))
                    .ok()
            }
            _ => None,
        }
    }
}

/// Import the login shell's `PATH` (macOS/Linux). Must run before any other
/// thread is spawned: it mutates the process environment.
pub fn import_login_shell_path() {
    start_login_shell_path().apply();
}

/// The login shell's `PATH`, being read (see [`start_login_shell_path`]).
pub struct LoginShellPath {
    shell: String,
    pending: Option<PendingOutput>,
}

/// Start reading the login shell's `PATH` and return at once, so the caller
/// can do its own startup work (reading config files) while the shell runs
/// its profile. [`LoginShellPath::apply`] waits for it (bounded) and sets it.
pub fn start_login_shell_path() -> LoginShellPath {
    if cfg!(windows) {
        return LoginShellPath {
            shell: String::new(),
            pending: None,
        };
    }
    let shell = resolve_login_shell(std::env::var("SHELL").ok().as_deref());
    let print_path = print_path_command(&shell);
    let pending = spawn_with_timeout(
        Command::new(&shell).args(["-l", "-c", &print_path]),
        Duration::from_secs(3),
    );
    LoginShellPath { shell, pending }
}

impl LoginShellPath {
    /// Wait for the shell (until 3 s after it started) and import its
    /// `PATH`. Must run before any other thread that reads the environment
    /// exists: it mutates the process environment.
    pub fn apply(self) {
        if cfg!(windows) {
            return;
        }
        let imported = self.pending.and_then(PendingOutput::wait).and_then(|out| {
            let text = String::from_utf8_lossy(&out);
            extract_marked_path(&text).map(ToString::to_string)
        });
        if imported.is_none() {
            tracing::warn!("could not read PATH from login shell {}", self.shell);
        }
        let existing = std::env::var("PATH").ok();
        let extra = linux_fallback_dirs();
        if let Some(merged) = merge_paths(existing.as_deref(), imported.as_deref(), &extra) {
            // SAFETY: documented precondition — called at startup before any
            // other thread that reads the environment exists (the only one
            // alive reads the shell's stdout).
            unsafe { std::env::set_var("PATH", merged) };
        }
    }
}

fn default_shell() -> &'static str {
    if cfg!(target_os = "macos") {
        "/bin/zsh"
    } else {
        "/bin/sh"
    }
}

fn resolve_login_shell(env_shell: Option<&str>) -> String {
    let Some(raw) = env_shell.map(str::trim).filter(|s| !s.is_empty()) else {
        return default_shell().to_string();
    };
    let name = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if matches!(name, "" | "nologin" | "false") {
        return default_shell().to_string();
    }
    raw.to_string()
}

fn print_path_command(shell: &str) -> String {
    let name = Path::new(shell)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if name.contains("fish") {
        format!("printf '{PATH_BEGIN}'; string join : $PATH; printf '{PATH_END}'")
    } else {
        format!("printf '%s%s%s' '{PATH_BEGIN}' \"$PATH\" '{PATH_END}'")
    }
}

/// Extract the `PATH` printed between our sentinel markers, ignoring any
/// banner or greeting a login profile writes to stdout before running `-c`.
fn extract_marked_path(raw: &str) -> Option<&str> {
    let start = raw.rfind(PATH_BEGIN)? + PATH_BEGIN.len();
    let rest = &raw[start..];
    let end = rest.find(PATH_END)?;
    let path = rest[..end].trim_matches(|c| matches!(c, '\r' | '\n'));
    (!path.is_empty()).then_some(path)
}

/// On Linux `.desktop` launches, `~/.local/bin` may not be in the display
/// manager's inherited `PATH` and some non-interactive shells skip adding it;
/// include it if the directory exists.
fn linux_fallback_dirs() -> Vec<PathBuf> {
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let local_bin = PathBuf::from(home).join(".local").join("bin");
    if local_bin.is_dir() {
        vec![local_bin]
    } else {
        Vec::new()
    }
}

/// Combine `imported`, `existing`, and `extra` into a deduplicated `:`-joined
/// `PATH`, keeping the login shell's entries first so user tools take priority.
fn merge_paths(
    existing: Option<&str>,
    imported: Option<&str>,
    extra: &[PathBuf],
) -> Option<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    let mut push = |entry: &str| {
        if !entry.is_empty() && seen.insert(entry.to_string()) {
            out.push(entry.to_string());
        }
    };
    if let Some(p) = imported {
        for part in p.split(':') {
            push(part);
        }
    }
    if let Some(p) = existing {
        for part in p.split(':') {
            push(part);
        }
    }
    for dir in extra {
        if let Some(s) = dir.to_str() {
            push(s);
        }
    }
    (!out.is_empty()).then(|| out.join(":"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn captures_stdout_and_enforces_timeout() {
        let out = output_with_timeout(
            Command::new("/bin/sh").args(["-c", "printf hello"]),
            Duration::from_secs(5),
        );
        assert_eq!(out.as_deref(), Some(&b"hello"[..]));

        let started = Instant::now();
        let slow = output_with_timeout(
            Command::new("/bin/sh").args(["-c", "sleep 5"]),
            Duration::from_millis(100),
        );
        assert!(slow.is_none());
        assert!(started.elapsed() < Duration::from_secs(3));

        let failing = output_with_timeout(
            Command::new("/bin/sh").args(["-c", "exit 3"]),
            Duration::from_secs(5),
        );
        assert!(failing.is_none());
    }

    #[test]
    fn a_background_process_holding_stdout_does_not_outlive_the_deadline() {
        let started = Instant::now();
        let out = output_with_timeout(
            Command::new("/bin/sh").args(["-c", "sleep 5 & printf hello"]),
            Duration::from_millis(300),
        );
        assert!(out.is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_started_command_runs_while_the_caller_works() {
        let started = Instant::now();
        let pending = spawn_with_timeout(
            Command::new("/bin/sh").args(["-c", "sleep 0.3; printf done"]),
            Duration::from_secs(5),
        )
        .expect("spawned");
        // Spawning does not wait for the command
        assert!(started.elapsed() < Duration::from_millis(250));
        assert_eq!(pending.wait().as_deref(), Some(&b"done"[..]));

        // The deadline counts from the start, not from `wait`
        let pending = spawn_with_timeout(
            Command::new("/bin/sh").args(["-c", "sleep 5"]),
            Duration::from_millis(100),
        )
        .expect("spawned");
        std::thread::sleep(Duration::from_millis(150));
        let waited = Instant::now();
        assert!(pending.wait().is_none());
        assert!(waited.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn resolves_login_shell_safely() {
        assert_eq!(resolve_login_shell(None), default_shell());
        assert_eq!(resolve_login_shell(Some("")), default_shell());
        assert_eq!(
            resolve_login_shell(Some("/usr/sbin/nologin")),
            default_shell()
        );
        assert_eq!(resolve_login_shell(Some("/bin/false")), default_shell());
        assert_eq!(resolve_login_shell(Some("/bin/bash")), "/bin/bash");
        assert_eq!(resolve_login_shell(Some("/usr/bin/fish")), "/usr/bin/fish");
    }

    #[test]
    fn extracts_marked_path_ignoring_profile_banners() {
        let noisy =
            format!("Welcome to Linux!\n{PATH_BEGIN}/home/u/.local/bin:/usr/bin{PATH_END}\n");
        assert_eq!(
            extract_marked_path(&noisy),
            Some("/home/u/.local/bin:/usr/bin")
        );
        assert_eq!(extract_marked_path("only a banner"), None);
        assert_eq!(
            extract_marked_path(&format!("{PATH_BEGIN}{PATH_END}")),
            None
        );

        let cmd = format!("printf 'banner\\n'; {}", print_path_command("/bin/sh"));
        let out = output_with_timeout(
            Command::new("/bin/sh").args(["-c", &cmd]),
            Duration::from_secs(5),
        )
        .expect("shell ran");
        let text = String::from_utf8_lossy(&out);
        let parsed = extract_marked_path(&text);
        assert!(parsed.is_some());
    }

    #[test]
    fn merges_paths_deduplicating_and_keeping_fallback_dirs() {
        let extra = vec![PathBuf::from("/home/u/.local/bin")];
        let merged = merge_paths(
            Some("/usr/bin:/bin"),
            Some("/home/u/.cargo/bin:/usr/bin"),
            &extra,
        )
        .unwrap();
        assert_eq!(
            merged,
            "/home/u/.cargo/bin:/usr/bin:/bin:/home/u/.local/bin"
        );

        // Even when the login shell fails, existing PATH and ~/.local/bin survive
        let fallback = merge_paths(Some("/usr/bin"), None, &extra).unwrap();
        assert_eq!(fallback, "/usr/bin:/home/u/.local/bin");
    }
}
