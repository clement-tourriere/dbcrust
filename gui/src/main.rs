//! DBCrust desktop app entry point.

use dbcrust_gui::app::App;
use dbcrust_gui_core::ConfigStore;
use dbcrust_gui_core::gui_state::GuiState;

fn main() {
    dbcrust_gui_core::dbcrust_core::tls::install_default_crypto_provider();
    let args: Vec<String> = std::env::args().collect();
    let headless = dbcrust_gui::is_headless(&args);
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
    rune::prewarm_gpu();

    // A headless run (screenshots, checks) never reads the user's files.
    let loaded = (!headless).then(|| {
        // Import the login shell's PATH (Finder/Dock launches get a minimal
        // one) while the settings are read; it is set before any thread that
        // reads the environment exists.
        let login_path = dbcrust_gui_core::env::start_login_shell_path();
        // A GUI never prompts for the secrets passphrase on a terminal it
        // may have been launched from: a locked store is reported as locked.
        dbcrust_gui_core::dbcrust_secrets::set_interactive(false);
        let store = ConfigStore::load();
        let gui_state = GuiState::load();
        login_path.apply();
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
    app.init(move || {
        let mut state = match loaded {
            Some((store, gui_state)) => App::with_loaded(store, gui_state),
            None => App::demo(),
        };
        state.handle = Some(handle);
        state
    })
    .chrome(dbcrust_gui::chrome())
    .standard_menus()
    .keep_running()
    .on_close(dbcrust_gui::app::on_close)
    .run();
}
