//! DBCrust desktop app entry point.

#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use dbcrust_gui::app::App;
use dbcrust_gui_core::ConfigStore;
use dbcrust_gui_core::gui_state::GuiState;

#[cfg(target_os = "windows")]
fn attach_parent_console_if_needed() {
    // Release builds use `windows_subsystem = "windows"` so double-clicking
    // never flashes a terminal. When invoked from a terminal with CLI/headless
    // flags (`--version`, `--list-scenes`, `--snap`…), attach to the parent
    // console while preserving any standard handles the caller redirected.
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const FILE_TYPE_UNKNOWN: u32 = 0;

    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> *mut std::ffi::c_void;
        fn SetStdHandle(n_std_handle: u32, h_handle: *mut std::ffi::c_void) -> i32;
        fn GetFileType(h_file: *mut std::ffi::c_void) -> u32;
    }

    // SAFETY: standard kernel32 calls at process startup before spawning
    // threads; redirected standard handles are preserved unchanged.
    unsafe {
        let saved_out = GetStdHandle(STD_OUTPUT_HANDLE);
        let saved_err = GetStdHandle(STD_ERROR_HANDLE);
        let out_valid = !saved_out.is_null() && GetFileType(saved_out) != FILE_TYPE_UNKNOWN;
        let err_valid = !saved_err.is_null() && GetFileType(saved_err) != FILE_TYPE_UNKNOWN;
        if out_valid && err_valid {
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
            if out_valid {
                SetStdHandle(STD_OUTPUT_HANDLE, saved_out);
            }
            if err_valid {
                SetStdHandle(STD_ERROR_HANDLE, saved_err);
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let version = dbcrust_gui::is_version_flag(&args);
    let headless = dbcrust_gui::is_headless(&args);
    #[cfg(target_os = "windows")]
    if version || headless {
        attach_parent_console_if_needed();
    }
    if version {
        println!("{}", dbcrust_gui::version_line());
        return;
    }

    dbcrust_gui_core::dbcrust_core::tls::install_default_crypto_provider();
    if dbcrust_gui::handle_cli_flag(&args) {
        return;
    }
    dbcrust_gui_core::dbcrust_app::process::set_frontend_mode(
        dbcrust_gui_core::dbcrust_app::db::FrontendMode::Gui,
    );
    rune::set_app_id(dbcrust_gui::APP_ID);
    #[cfg(target_os = "linux")]
    if !headless {
        let _ = rune::set_app_icon(include_bytes!("../assets/brand/dbcrust-icon-256.png"));
    }
    #[cfg(target_os = "windows")]
    if !headless {
        rune::set_app_icon_resource(1);
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("DBCRUST_GUI_LOG")
                .unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .try_init();
    if headless {
        // Demo data only: point DBCrust at an empty config directory, so no
        // session, recent entry or secret of the user's ever shows up.
        let dir = std::env::temp_dir().join(format!("dbcrust-gui-headless-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // SAFETY: first thing in `main`, before any other thread exists.
        unsafe {
            std::env::set_var("DBCRUST_CONFIG_DIR", &dir);
            std::env::set_var("RUST_TEST_MODE", "1");
        }
    }
    if !headless {
        // Finder and Dock launches get a minimal PATH: take the login
        // shell's. It changes the environment, so it comes before anything
        // that starts a thread.
        dbcrust_gui_core::env::start_login_shell_path().apply();
    }
    // A second launch brings the running window forward and ends here.
    if !headless {
        // No argument is a link: any launch reopens the window.
        rune::url_schemes(std::iter::empty::<&str>());
        use dbcrust_gui_core::dbcrust_secrets::paths;
        let default = paths::home_config_dir();
        let dir = paths::config_directory()
            .ok()
            .or_else(|| default.clone())
            .unwrap_or_default();
        let id = dbcrust_gui::instance_id(&dir, default.as_deref(), cfg!(debug_assertions));
        if !rune::single_instance(&id) {
            return;
        }
    }
    rune::prewarm_gpu();

    // A headless run (screenshots, checks) never reads the user's files.
    let loaded = (!headless).then(|| {
        // A GUI never prompts for the secrets passphrase on a terminal it
        // may have been launched from: a locked store is reported as locked.
        dbcrust_gui_core::dbcrust_secrets::set_interactive(false);
        let store = ConfigStore::load();
        let gui_state = GuiState::load();
        dbcrust_gui_core::dbcrust_core::database::set_query_timeout_seconds(
            store.read(|config| config.query_timeout_seconds),
        );
        (store, gui_state)
    });

    let mut app = rune::App::new(dbcrust_gui::spec());
    for item in dbcrust_gui::menubar::items() {
        app = app.menu_item(item);
    }
    let handle = app.handle();
    let app = app
        .init(move || {
            let mut state = match loaded {
                Some((store, gui_state)) => App::with_loaded(store, gui_state),
                None => App::demo(),
            };
            state.handle = Some(handle);
            state
        })
        .titlebar(dbcrust_gui::titlebar())
        .standard_menus();
    dbcrust_gui::lifecycle_hooks(app).run();
}
