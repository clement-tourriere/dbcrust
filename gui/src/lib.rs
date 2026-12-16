//! DBCrust desktop app: a native, GPU-rendered database workbench built
//! with Rune (github.com/anomalyco/rune) on the crates the CLI shares
//! (`dbcrust-gui-core` → `dbcrust-app`, `dbcrust-core`, the drivers).
//!
//! The whole window is a function of [`app::App`] ([`shell::view`]);
//! handlers change the state on the UI thread and backend futures land
//! through [`bridge::Tasks`]. See `gui/ARCHITECTURE.md`.

pub mod app;
pub mod bridge;
pub mod commands;
pub mod conns;
pub mod dialogs;
pub mod explorer;
pub mod files;
pub mod home;
pub mod icons;
pub mod inspector;
pub mod lifecycle;
pub mod menubar;
pub mod menus;
pub mod motion;
pub mod notices;
pub mod palette;
pub mod prefs;
pub mod query;
pub mod scenes;
pub mod secrets;
pub mod settings;
pub mod shell;
pub mod tabs;
pub mod theme;
pub mod tray;
pub mod widgets;
pub mod writes;

#[cfg(test)]
mod editor_tests;
#[cfg(test)]
mod motion_tests;
#[cfg(test)]
mod saved_review_tests;
#[cfg(test)]
mod saved_tests;
#[cfg(test)]
mod test_util;
#[cfg(test)]
mod tests;

use app::App;
use rune::{AppSpec, KeyEvent, Titlebar, Tx};

pub const TITLE: &str = "DBCrust";
/// Desktop application ID shared by Wayland `app_id`, X11 `WM_CLASS`, the
/// `.desktop` file name, AppStream metainfo, single-instance lock, tray icon,
/// and Windows AppUserModelID.
pub const APP_ID: &str = "dev.dbcrust.DBCrust";

/// Keys nothing focused took (and global shortcuts).
fn on_key(s: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.palette.is_none()
        && dialogs::shown(s).is_none()
        && matches!(s.front().map(|t| &t.kind), Some(tabs::TabKind::Home))
        && home::key(s, ev, tx)
    {
        return true;
    }
    if let Some(n) = commands::tab_number(ev) {
        tabs::go_to(s, n);
        return true;
    }
    if let Some(cmd) = commands::for_key(ev) {
        commands::run(s, cmd, tx);
        return true;
    }
    if matches!(ev.key, rune::Key::Escape) && s.menu.is_some() {
        s.menu = None;
        return true;
    }
    false
}

/// The window's spec: size, fonts, view, hooks and the headless scenes.
pub fn spec() -> AppSpec<App> {
    #[cfg(any(feature = "tooling", debug_assertions, test))]
    let scenes = scenes::SCENES;
    #[cfg(not(any(feature = "tooling", debug_assertions, test)))]
    let scenes = &[];
    AppSpec {
        min_size: Some((960.0, 600.0)),
        scenes,
        fonts: theme::FONTS,
        families: theme::FAMILIES,
        setup: Some(app::setup),
        poll: Some(app::poll),
        on_key: Some(on_key),
        ..AppSpec::new(TITLE, (1440.0, 900.0), App::demo, shell::view)
    }
}

/// The hooks of the window's life: closing hides to the tray or quits, and
/// every quit goes through one coordinator ([`lifecycle`]). `keep_running`
/// makes an allowed close hide the window instead of ending the app.
pub fn lifecycle_hooks(app: rune::App<App>) -> rune::App<App> {
    app.keep_running()
        .on_close_request(lifecycle::close_requested)
        .on_quit_request_with_reason(lifecycle::quit_requested)
        .on_quit(lifecycle::on_quit)
        .on_reopen(lifecycle::reopen)
}

/// Which running app a launch belongs to: one per config directory, and
/// debug builds apart from installed ones. `config_dir` is the directory in
/// effect; naming the `default` one (in `DBCRUST_CONFIG_DIR`) is the same
/// instance as naming none. A valid D-Bus name.
pub fn instance_id(
    config_dir: &std::path::Path,
    default: Option<&std::path::Path>,
    debug: bool,
) -> String {
    let resolve = |dir: &std::path::Path| {
        std::fs::canonicalize(dir)
            .or_else(|_| std::path::absolute(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    };
    let mut id = APP_ID.to_string();
    if debug {
        id.push_str(".dev");
    }
    let dir = resolve(config_dir);
    if default.map(resolve).as_deref() != Some(&dir) {
        let key = tray::model::recent_key(&dir.to_string_lossy());
        id.push_str(&format!(".c{key:016x}"));
    }
    id
}

/// The window titlebar: unified 56pt band with macOS traffic lights centred on
/// the toolbar, Windows 11 caption buttons on Windows, and libadwaita-style
/// controls on GNOME Wayland (keeping native WM borders on X11 and KDE/tiling
/// Wayland compositors).
pub fn titlebar() -> Titlebar {
    Titlebar::new(56.0).traffic_lights(18.0, 25.0)
}

/// Headless smoke check for packaged release binaries (no window, no GPU,
/// no user files read or written).
fn self_check() {
    let dark = theme::kit(true);
    let light = theme::kit(false);
    assert!(dark.dark && !light.dark, "theme kits must match appearance");
    assert!(
        !theme::FONTS.is_empty(),
        "embedded app fonts must be loaded"
    );
    assert!(
        !menubar::items().is_empty(),
        "menu bar items must be present"
    );
    let app_spec = spec();
    assert_eq!(app_spec.title, TITLE);
    let demo = App::demo();
    assert!(!demo.tabs.is_empty(), "demo app must open a tab");
}

/// Evaluate lightweight CLI flags (`--version`/`-V`, `--self-check`, and
/// `--list-scenes` in release builds without `tooling`). Returns `Some(stdout)`
/// when the flag handled the invocation and `main` should exit immediately.
pub fn cli_flag_output(args: &[String]) -> Option<String> {
    if is_version_flag(args) {
        return Some(version_line());
    }
    let rest = args.get(1..).unwrap_or(&[]);
    if rest.iter().any(|a| a == "--self-check") {
        self_check();
        return Some("ok".to_string());
    }
    #[cfg(not(any(feature = "tooling", debug_assertions)))]
    if rest.iter().any(|a| a == "--list-scenes") {
        if rest.iter().any(|a| a == "--json") {
            return Some(serde_json::json!(scenes::SCENE_NAMES).to_string());
        }
        return Some(scenes::SCENE_NAMES.join("\n"));
    }
    None
}

/// Handle lightweight CLI flags before initializing windowing or single-instance.
/// Returns `true` if handled and the process should exit cleanly.
pub fn handle_cli_flag(args: &[String]) -> bool {
    if let Some(out) = cli_flag_output(args) {
        println!("{out}");
        return true;
    }
    false
}

/// Is this a headless tooling or check run (`--snap`, `--tree`, `--self-check`, scripts, video)?
pub fn is_headless(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--snap"
                | "--tree"
                | "--script"
                | "--trace"
                | "--video"
                | "--out"
                | "--strip"
                | "--list-scenes"
                | "--self-check"
                | "--first-pixels"
                | "--desktop"
        )
    })
}

/// Did the caller ask for the version (`--version` / `-V`)?
pub fn is_version_flag(args: &[String]) -> bool {
    args.iter()
        .skip(1)
        .any(|a| matches!(a.as_str(), "--version" | "-V"))
}

/// The version line printed by `--version`.
pub fn version_line() -> String {
    format!("dbcrust-gui {}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod cli_flag_tests {
    use super::*;

    #[test]
    fn recognizes_version_and_headless_flags() {
        let args = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert!(is_version_flag(&args(&["dbcrust-gui", "--version"])));
        assert!(is_version_flag(&args(&["dbcrust-gui", "-V"])));
        assert!(!is_version_flag(&args(&["dbcrust-gui", "--list-scenes"])));
        assert!(is_headless(&args(&["dbcrust-gui", "--list-scenes"])));
        assert!(is_headless(&args(&["dbcrust-gui", "--self-check"])));
        assert!(is_headless(&args(&["dbcrust-gui", "--snap", "out.png"])));
        assert!(!is_headless(&args(&["dbcrust-gui"])));
        assert!(version_line().starts_with("dbcrust-gui "));
    }

    #[test]
    fn app_icon_assets_have_valid_headers() {
        let png = include_bytes!("../assets/brand/dbcrust-icon-256.png");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 256);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 256);

        let ico = include_bytes!("../assets/brand/dbcrust.ico");
        assert_eq!(u16::from_le_bytes(ico[0..2].try_into().unwrap()), 0);
        assert_eq!(u16::from_le_bytes(ico[2..4].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(ico[4..6].try_into().unwrap()), 7);
    }

    #[test]
    fn version_and_self_check_flags_work_headlessly() {
        let ver = cli_flag_output(&["dbcrust-gui".into(), "--version".into()]);
        assert_eq!(
            ver.as_deref(),
            Some(concat!("dbcrust-gui ", env!("CARGO_PKG_VERSION")))
        );
        assert_eq!(cli_flag_output(&["dbcrust-gui".into(), "-V".into()]), ver);
        assert_eq!(
            cli_flag_output(&["dbcrust-gui".into(), "--self-check".into()]).as_deref(),
            Some("ok")
        );
        assert_eq!(cli_flag_output(&["dbcrust-gui".into()]), None);
    }

    #[test]
    fn scene_names_constant_matches_scenes_table() {
        let from_table: Vec<&str> = scenes::SCENES.iter().map(|(name, _)| *name).collect();
        assert_eq!(scenes::SCENE_NAMES, from_table.as_slice());
    }
}
