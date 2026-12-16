//! Thin `dbc` launcher for `dbcrust`.
//!
//! Resolves `dbcrust` next to this executable's canonical path (following
//! symlinks), then falls back to `PATH`, and exits with code 127 if neither
//! yields a runnable binary. On Unix it replaces itself via `exec` with
//! `argv[0] = "dbc"`; on Windows it installs a non-inheritable Ctrl-C handler,
//! spawns `dbcrust.exe`, and forwards its exit code.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(windows)]
const TARGET_BIN: &str = "dbcrust.exe";
#[cfg(not(windows))]
const TARGET_BIN: &str = "dbcrust";

fn main() {
    let exe = std::env::current_exe().ok();
    let path_env = std::env::var_os("PATH");
    launch(
        exe.as_deref(),
        path_env.as_deref(),
        std::env::args_os().skip(1),
    );
}

fn launch<I>(current_exe: Option<&Path>, path_env: Option<&OsStr>, args: I) -> !
where
    I: IntoIterator<Item = OsString>,
{
    let Some(target) = resolve_dbcrust(current_exe, path_env) else {
        match current_exe {
            Some(exe) => eprintln!(
                "dbc: could not find '{TARGET_BIN}' next to '{}' or in PATH",
                exe.display()
            ),
            None => eprintln!("dbc: could not find '{TARGET_BIN}' in PATH"),
        }
        std::process::exit(127);
    };

    exec_target(&target, args)
}

fn resolve_dbcrust(current_exe: Option<&Path>, path_env: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(exe) = current_exe {
        if let Some(sibling) = sibling_candidate(exe) {
            return Some(sibling);
        }
    }
    path_env.and_then(path_candidate)
}

fn sibling_candidate(current_exe: &Path) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(current_exe).unwrap_or_else(|_| current_exe.to_path_buf());
    let candidate = strip_verbatim_drive(resolved.parent()?.join(TARGET_BIN));
    is_runnable(&candidate).then_some(candidate)
}

fn path_candidate(path_env: &OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(TARGET_BIN);
        if is_runnable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_runnable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(windows)]
fn strip_verbatim_drive(path: PathBuf) -> PathBuf {
    // `canonicalize` on Windows returns `\\?\C:\...`; strip the verbatim prefix
    // for regular drive paths so the child sees a normal Windows path.
    if let Some(s) = path.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

#[cfg(not(windows))]
fn strip_verbatim_drive(path: PathBuf) -> PathBuf {
    path
}

#[cfg(unix)]
fn exec_target<I>(target: &Path, args: I) -> !
where
    I: IntoIterator<Item = OsString>,
{
    use std::os::unix::process::CommandExt;

    let err = Command::new(target).arg0("dbc").args(args).exec();
    let code = if err.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    };
    eprintln!("dbc: failed to execute '{}': {err}", target.display());
    std::process::exit(code);
}

#[cfg(windows)]
mod win_ctrl {
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }

    unsafe extern "system" fn ctrl_handler(ctrl_type: u32) -> i32 {
        // Keep the launcher alive while Ctrl-C/Ctrl-Break reaches the child in
        // the same console group; do not use SetConsoleCtrlHandler(NULL, TRUE),
        // which sets an inheritable ignore flag on child processes.
        i32::from(matches!(ctrl_type, CTRL_C_EVENT | CTRL_BREAK_EVENT))
    }

    pub fn install() {
        // SAFETY: `ctrl_handler` matches the Win32 PHANDLER_ROUTINE ABI and is static.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(ctrl_handler), 1);
        }
    }
}

#[cfg(windows)]
fn exec_target<I>(target: &Path, args: I) -> !
where
    I: IntoIterator<Item = OsString>,
{
    win_ctrl::install();
    let mut child = match Command::new(target)
        .env("DBCRUST_INVOKED_AS", "dbc")
        .args(args)
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            let code = if err.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            };
            eprintln!("dbc: failed to start '{}': {err}", target.display());
            std::process::exit(code);
        }
    };
    match child.wait() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(err) => {
            eprintln!(
                "dbc: failed while waiting for '{}': {err}",
                target.display()
            );
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "dbcrust_dbc_test_{}_{}_{}",
                std::process::id(),
                n,
                label
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_executable(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, contents).expect("write fake executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod +x");
        }
    }

    #[test]
    fn sibling_wins_over_path() {
        let dir = TempDir::new("sibling");
        let real = dir.path().join("real");
        let other = dir.path().join("other");
        let dbc = real.join("dbc");
        let sibling = real.join(TARGET_BIN);
        let on_path = other.join(TARGET_BIN);
        write_executable(&dbc, "");
        write_executable(&sibling, "");
        write_executable(&on_path, "");

        let found = resolve_dbcrust(Some(&dbc), Some(other.as_os_str())).expect("found");
        assert_eq!(
            std::fs::canonicalize(&found).unwrap(),
            std::fs::canonicalize(&sibling).unwrap()
        );
    }

    #[test]
    fn missing_sibling_falls_back_to_path() {
        let dir = TempDir::new("fallback");
        let isolated = dir.path().join("isolated");
        let bin = dir.path().join("bin");
        let dbc = isolated.join("dbc");
        let on_path = bin.join(TARGET_BIN);
        write_executable(&dbc, "");
        write_executable(&on_path, "");

        let found = resolve_dbcrust(Some(&dbc), Some(bin.as_os_str())).expect("found on PATH");
        assert_eq!(found, on_path);
    }

    #[test]
    fn missing_sibling_and_path_returns_none() {
        let dir = TempDir::new("missing");
        let dbc = dir.path().join("dbc");
        write_executable(&dbc, "");

        assert_eq!(resolve_dbcrust(Some(&dbc), Some(OsStr::new(""))), None);
        assert_eq!(resolve_dbcrust(Some(&dbc), None), None);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_install_dir_and_binary_resolve_to_real_sibling() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("symlink");
        let real = dir.path().join("real");
        let dbc = real.join("dbc");
        let sibling = real.join(TARGET_BIN);
        write_executable(&dbc, "");
        write_executable(&sibling, "");

        let sym_dir = dir.path().join("sym-dir");
        symlink(&real, &sym_dir).expect("symlink dir");
        let sym_bin = dir.path().join("links/dbc");
        std::fs::create_dir_all(sym_bin.parent().unwrap()).unwrap();
        symlink(&dbc, &sym_bin).expect("symlink bin");

        let real_sibling = std::fs::canonicalize(&sibling).unwrap();
        let via_dir = resolve_dbcrust(Some(&sym_dir.join("dbc")), Some(OsStr::new(""))).unwrap();
        let via_bin = resolve_dbcrust(Some(&sym_bin), Some(OsStr::new(""))).unwrap();
        assert_eq!(std::fs::canonicalize(via_dir).unwrap(), real_sibling);
        assert_eq!(std::fs::canonicalize(via_bin).unwrap(), real_sibling);
    }

    /// Subprocess entry point invoked by the end-to-end tests below so `exec`
    /// and `process::exit` run in an isolated child process.
    #[test]
    fn launcher_subprocess_helper() {
        if std::env::var_os("DBC_TEST_SUBPROCESS").is_none() {
            return;
        }
        let fake_exe = std::env::var_os("DBC_TEST_EXE").map(PathBuf::from);
        let path_env = std::env::var_os("DBC_TEST_PATH");
        let count: usize = std::env::var("DBC_TEST_ARGC")
            .unwrap_or_else(|_| "0".into())
            .parse()
            .expect("valid argc");
        let args: Vec<OsString> = (0..count)
            .map(|i| std::env::var_os(format!("DBC_TEST_ARG_{i}")).expect("test arg"))
            .collect();
        launch(fake_exe.as_deref(), path_env.as_deref(), args);
    }

    #[cfg(unix)]
    fn run_launcher(
        fake_exe: &Path,
        path_env: &OsStr,
        args: &[&str],
        stdin_data: &[u8],
        extra_env: &[(&str, &str)],
    ) -> std::process::Output {
        use std::io::Write;
        use std::process::Stdio;

        let mut cmd = Command::new(std::env::current_exe().expect("test binary"));
        cmd.args([
            "--exact",
            "tests::launcher_subprocess_helper",
            "--nocapture",
        ])
        .env("DBC_TEST_SUBPROCESS", "1")
        .env("DBC_TEST_EXE", fake_exe)
        .env("DBC_TEST_PATH", path_env)
        .env("DBC_TEST_ARGC", args.len().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        for (i, arg) in args.iter().enumerate() {
            cmd.env(format!("DBC_TEST_ARG_{i}"), arg);
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().expect("spawn helper");
        if !stdin_data.is_empty() {
            child
                .stdin
                .as_mut()
                .expect("stdin")
                .write_all(stdin_data)
                .expect("write stdin");
        }
        drop(child.stdin.take());
        child.wait_with_output().expect("wait helper")
    }

    #[cfg(unix)]
    const FAKE_DBCRUST_SH: &str = r#"#!/bin/sh
printf 'ARGV0=%s\n' "$0"
printf 'ARGC=%s\n' "$#"
i=0
for arg in "$@"; do
    printf 'ARG%d=<%s>\n' "$i" "$arg"
    i=$((i + 1))
done
if [ -n "${FAKE_ECHO_STDIN:-}" ]; then
    printf 'STDIN='
    cat
fi
exit "${FAKE_EXIT:-0}"
"#;

    #[cfg(unix)]
    #[test]
    fn forwards_spaces_unicode_empty_args_and_argv0() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("e2e-args");
        let real = dir.path().join("real");
        let dbc = real.join("dbc");
        write_executable(&dbc, "");
        write_executable(&real.join("dbcrust"), FAKE_DBCRUST_SH);

        let out = run_launcher(
            &dbc,
            OsStr::new(""),
            &["hello world", "", "héllo 🌍", "--flag=a b"],
            b"",
            &[],
        );
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(stdout.contains("ARGC=4\n"), "stdout: {stdout}");
        assert!(stdout.contains("ARG0=<hello world>\n"), "stdout: {stdout}");
        assert!(stdout.contains("ARG1=<>\n"), "stdout: {stdout}");
        assert!(stdout.contains("ARG2=<héllo 🌍>\n"), "stdout: {stdout}");
        assert!(stdout.contains("ARG3=<--flag=a b>\n"), "stdout: {stdout}");

        // Verify kernel argv[0] = "dbc" against an actual ELF executable
        // (`/bin/sh` — shebang scripts overwrite $0 with the script path).
        let argv0_dir = dir.path().join("argv0");
        let argv0_dbc = argv0_dir.join("dbc");
        write_executable(&argv0_dbc, "");
        symlink("/bin/sh", argv0_dir.join("dbcrust")).expect("symlink /bin/sh");
        let out = run_launcher(
            &argv0_dbc,
            OsStr::new(""),
            &["-c", r#"printf 'ARGV0=%s\n' "$0""#],
            b"",
            &[],
        );
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(stdout.contains("ARGV0=dbc\n"), "stdout: {stdout}");
    }

    #[cfg(unix)]
    #[test]
    fn passes_stdin_stdout_and_exit_codes_through() {
        let dir = TempDir::new("e2e-io");
        let real = dir.path().join("real");
        let dbc = real.join("dbc");
        write_executable(&dbc, "");
        write_executable(&real.join("dbcrust"), FAKE_DBCRUST_SH);

        for code in [0, 3, 42] {
            let code_str = code.to_string();
            let out = run_launcher(
                &dbc,
                OsStr::new(""),
                &["-c", "SELECT 1"],
                b"SELECT 'piped';\n",
                &[("FAKE_ECHO_STDIN", "1"), ("FAKE_EXIT", &code_str)],
            );
            assert_eq!(out.status.code(), Some(code));
            let stdout = String::from_utf8(out.stdout).unwrap();
            assert!(
                stdout.contains("STDIN=SELECT 'piped';\n"),
                "stdout: {stdout}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_install_dir_execs_sibling_without_path() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("e2e-symlink");
        let real = dir.path().join("real");
        let dbc = real.join("dbc");
        write_executable(&dbc, "");
        write_executable(&real.join("dbcrust"), FAKE_DBCRUST_SH);

        let sym_dir = dir.path().join("linked-bin");
        symlink(&real, &sym_dir).expect("symlink dir");

        let out = run_launcher(
            &sym_dir.join("dbc"),
            OsStr::new(""),
            &["--version"],
            b"",
            &[],
        );
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(stdout.contains("ARGC=1\n"), "stdout: {stdout}");
        assert!(stdout.contains("ARG0=<--version>\n"), "stdout: {stdout}");
    }

    #[cfg(unix)]
    #[test]
    fn missing_sibling_uses_path_or_exits_127() {
        let dir = TempDir::new("e2e-missing");
        let isolated = dir.path().join("isolated");
        let path_dir = dir.path().join("on-path");
        let dbc = isolated.join("dbc");
        write_executable(&dbc, "");
        write_executable(&path_dir.join("dbcrust"), FAKE_DBCRUST_SH);

        // Falls back to PATH when sibling is missing
        let ok = run_launcher(&dbc, path_dir.as_os_str(), &["ok"], b"", &[]);
        assert_eq!(ok.status.code(), Some(0));
        assert!(String::from_utf8_lossy(&ok.stdout).contains("ARG0=<ok>\n"));

        // Exits 127 with a clear message when neither sibling nor PATH has dbcrust
        let missing = run_launcher(&dbc, OsStr::new(""), &["ok"], b"", &[]);
        assert_eq!(missing.status.code(), Some(127));
        let stderr = String::from_utf8_lossy(&missing.stderr);
        assert!(stderr.contains("dbcrust"), "stderr: {stderr}");
    }
}
