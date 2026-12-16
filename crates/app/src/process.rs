//! Subprocess creation helpers shared by the CLI and the desktop app.
//!
//! On Windows, a release build of the desktop app uses
//! `windows_subsystem = "windows"` and has no attached console. Spawning a
//! console child (`ssh`, `cmd /C …`, credential helpers) without
//! [`CREATE_NO_WINDOW`] would flash an empty console window on screen. In CLI
//! mode the child inherits the user's terminal instead, so interactive
//! credential helpers keep working.

use crate::db::FrontendMode;
use std::sync::atomic::{AtomicU8, Ordering};

/// Win32 `CREATE_NO_WINDOW` process creation flag.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MODE_CLI: u8 = 0;
const MODE_GUI: u8 = 1;
const MODE_LIBRARY: u8 = 2;

static FRONTEND_MODE: AtomicU8 = AtomicU8::new(MODE_CLI);

/// Record the active process front end (the desktop app sets [`FrontendMode::Gui`]
/// at startup so command helpers that do not take a [`FrontendMode`] parameter
/// still suppress console windows on Windows).
pub fn set_frontend_mode(mode: FrontendMode) {
    let raw = match mode {
        FrontendMode::Cli => MODE_CLI,
        FrontendMode::Gui => MODE_GUI,
        FrontendMode::Library => MODE_LIBRARY,
    };
    FRONTEND_MODE.store(raw, Ordering::Relaxed);
}

/// The active process front end (defaults to [`FrontendMode::Cli`]).
pub fn frontend_mode() -> FrontendMode {
    match FRONTEND_MODE.load(Ordering::Relaxed) {
        MODE_GUI => FrontendMode::Gui,
        MODE_LIBRARY => FrontendMode::Library,
        _ => FrontendMode::Cli,
    }
}

/// Whether spawned helper processes should hide their console window on Windows.
pub const fn should_suppress_console_window(mode: FrontendMode) -> bool {
    matches!(mode, FrontendMode::Gui)
}

/// Configure `cmd` so it never flashes a console window when running under
/// [`FrontendMode::Gui`] on Windows.
pub fn configure_std_command(
    cmd: &mut std::process::Command,
    mode: FrontendMode,
) -> &mut std::process::Command {
    #[cfg(windows)]
    if should_suppress_console_window(mode) {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = mode;
    cmd
}

/// Configure a Tokio `cmd` so it never flashes a console window when running
/// under [`FrontendMode::Gui`] on Windows.
pub fn configure_tokio_command(
    cmd: &mut tokio::process::Command,
    mode: FrontendMode,
) -> &mut tokio::process::Command {
    #[cfg(windows)]
    if should_suppress_console_window(mode) {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = mode;
    cmd
}

/// Apply [`configure_std_command`] using the process-wide [`frontend_mode`].
pub fn suppress_console_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    configure_std_command(cmd, frontend_mode())
}

/// Apply [`configure_tokio_command`] using the process-wide [`frontend_mode`].
pub fn suppress_console_window_tokio(
    cmd: &mut tokio::process::Command,
) -> &mut tokio::process::Command {
    configure_tokio_command(cmd, frontend_mode())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case(FrontendMode::Cli, false)]
    #[case(FrontendMode::Library, false)]
    #[case(FrontendMode::Gui, true)]
    fn suppresses_console_window_only_in_gui_mode(
        #[case] mode: FrontendMode,
        #[case] expected: bool,
    ) {
        assert_eq!(should_suppress_console_window(mode), expected);
    }

    #[test]
    fn configure_helpers_leave_command_usable() {
        let mut std_cmd = std::process::Command::new("echo");
        configure_std_command(&mut std_cmd, FrontendMode::Gui);
        configure_std_command(&mut std_cmd, FrontendMode::Cli);

        let mut tokio_cmd = tokio::process::Command::new("echo");
        configure_tokio_command(&mut tokio_cmd, FrontendMode::Gui);
        configure_tokio_command(&mut tokio_cmd, FrontendMode::Cli);
    }
}
