//! The app's state and its frame hooks (`init`, `setup`, `poll`; closing and
//! quitting are in [`crate::lifecycle`]). Everything the window shows is read from [`App`]; handlers
//! change it on the UI thread, and background work lands through
//! [`crate::bridge::Tasks`].

use crate::bridge::Tasks;
use crate::conns::Live;
use crate::dialogs::Dialog;
use crate::home::Home;
use crate::notices::Notices;
use crate::palette::Palette;
use crate::prefs::Prefs;
use crate::settings::SettingsState;
use crate::tabs::{Tab, TabKind};
use dbcrust_gui_core::history::QueryHistory;
use dbcrust_gui_core::{ConfigStore, ConnectionId, TabId};
use rune::{PointerPress, Tx, Waker};
use rune_kit::PaneState;
use std::time::Duration;

/// One open menu (dropdown or context menu) at a time, by id; context menus
/// also carry where the pointer was.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenMenu {
    pub id: String,
    pub at: Option<PointerPress>,
}

pub struct App {
    pub store: ConfigStore,
    pub tasks: Tasks,
    pub prefs: Prefs,
    /// Live connections, in opening order.
    pub conns: Vec<Live>,
    /// The connection new query tabs and the palette's tables use.
    pub active_conn: Option<ConnectionId>,
    /// Accent slots handed out so far (one per connection, never reused
    /// while the app runs, so colours stay put).
    pub next_accent: usize,
    pub tabs: Vec<Tab>,
    pub active_tab: TabId,
    /// Most recently used tabs first (closing the front tab goes back).
    pub tab_mru: Vec<TabId>,
    pub closed_tabs: Vec<crate::tabs::ClosedTab>,
    pub next_query_number: u32,
    pub sidebar: PaneState,
    pub explorer: crate::explorer::Explorer,
    pub home: Home,
    pub settings: SettingsState,
    pub history: QueryHistory,
    pub palette: Option<Palette>,
    pub menu: Option<OpenMenu>,
    pub dialog: Option<Dialog>,
    /// A question about closing or quitting. It shows above `dialog`, so
    /// nothing opening a dialog can replace it: it can hold a quit the system
    /// is waiting for.
    pub question: Option<Dialog>,
    pub notices: Notices,
    /// Seconds since launch, as of the last frame (virtual when headless).
    pub clock: f64,
    /// A quit was asked and is waiting for a dialog or a save.
    pub quitting: bool,
    /// Stand-in edit for a text field whose tab went away mid-frame.
    pub scratch_edit: rune::TextEdit,
    /// Headless demo run (`--snap`, `--scene`): no real files or databases.
    pub demo: bool,
    /// The window, to hide it and bring it back.
    pub handle: Option<rune::AppHandle<App>>,
    /// The window title as last set.
    pub window_title: String,
    /// The tray icon, and whether the window is hidden behind it.
    pub tray: crate::tray::TrayState,
    /// The OS appearance as the last frame saw it (handlers have no `Cx`).
    pub system_dark: std::cell::Cell<bool>,
    /// `.sql` files and exports on their way to disk; a quit waits for them.
    pub writes: crate::writes::FileWrites,
    /// Optional secret-store override for tests (defaults to `dbcrust_secrets::default_store()`).
    pub secret_store: Option<std::sync::Arc<dbcrust_gui_core::dbcrust_secrets::SecretStore>>,
}

impl App {
    /// The real app, on the config and desktop state `main` loaded.
    pub fn with_loaded(store: ConfigStore, gui: dbcrust_gui_core::gui_state::GuiState) -> App {
        App::with(store, gui, false)
    }

    /// A headless run: an empty in-memory config, nothing read or written.
    pub fn demo() -> App {
        let store =
            ConfigStore::from_config(dbcrust_gui_core::dbcrust_app::config::Config::default());
        App::with(
            store,
            dbcrust_gui_core::gui_state::GuiState::default(),
            true,
        )
    }

    fn with(store: ConfigStore, gui: dbcrust_gui_core::gui_state::GuiState, demo: bool) -> App {
        let sidebar_width = gui.sidebar_width.clamp(220.0, 520.0);
        let mut sidebar = PaneState::new(sidebar_width).range(220.0, 520.0);
        if !gui.sidebar_visible {
            sidebar.set_open(false);
        }
        let home_tab = TabId::next();
        let prefs = Prefs::new(gui, demo);
        let home = Home::new(&store, &prefs);
        let mut app = App {
            store,
            tasks: Tasks::new(),
            prefs,
            conns: Vec::new(),
            active_conn: None,
            next_accent: 0,
            tabs: vec![Tab {
                id: home_tab,
                kind: TabKind::Home,
            }],
            active_tab: home_tab,
            tab_mru: vec![home_tab],
            closed_tabs: Vec::new(),
            next_query_number: 1,
            sidebar,
            explorer: crate::explorer::Explorer::default(),
            home,
            settings: SettingsState::default(),
            history: QueryHistory::new(),
            palette: None,
            menu: None,
            dialog: None,
            question: None,
            notices: Notices::default(),
            clock: 0.0,
            quitting: false,
            scratch_edit: rune::TextEdit::new(""),
            demo,
            handle: None,
            tray: crate::tray::TrayState::default(),
            window_title: String::new(),
            system_dark: std::cell::Cell::new(true),
            writes: Default::default(),
            secret_store: None,
        };
        if demo {
            app.home.docker = dbcrust_gui_core::launcher::DockerListState::Ready {
                containers: Vec::new(),
                context: None,
            };
            app.home.recents.clear();
            app.home.sessions.clear();
        }
        crate::tabs::restore_drafts(&mut app);
        app
    }

    /// Light or dark, as the window should draw now.
    pub fn dark(&self, system_dark: bool) -> bool {
        crate::theme::is_dark(self.prefs.state.theme_mode, system_dark)
    }

    pub fn conn(&self, id: ConnectionId) -> Option<&Live> {
        self.conns.iter().find(|c| c.id == id)
    }

    pub fn conn_mut(&mut self, id: ConnectionId) -> Option<&mut Live> {
        self.conns.iter_mut().find(|c| c.id == id)
    }

    pub fn active(&self) -> Option<&Live> {
        self.active_conn.and_then(|id| self.conn(id))
    }

    pub fn tab(&self, id: TabId) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn tab_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    pub fn front(&self) -> Option<&Tab> {
        self.tab(self.active_tab)
    }

    pub fn query(&self, id: TabId) -> Option<&crate::query::QueryTab> {
        match &self.tab(id)?.kind {
            TabKind::Query(q) => Some(q),
            _ => None,
        }
    }

    pub fn query_mut(&mut self, id: TabId) -> Option<&mut crate::query::QueryTab> {
        match &mut self.tab_mut(id)?.kind {
            TabKind::Query(q) => Some(q),
            _ => None,
        }
    }

    /// The query tab in front, if the front tab is one.
    pub fn front_query(&self) -> Option<(TabId, &crate::query::QueryTab)> {
        let id = self.active_tab;
        self.query(id).map(|q| (id, q))
    }

    pub fn toggle_menu(&mut self, id: &str) {
        if self.menu.as_ref().is_some_and(|m| m.id == id) {
            self.menu = None;
        } else {
            self.menu = Some(OpenMenu {
                id: id.to_string(),
                at: None,
            });
        }
    }

    pub fn menu_open(&self, id: &str) -> bool {
        self.menu.as_ref().is_some_and(|m| m.id == id)
    }

    pub fn context_menu(&mut self, id: impl Into<String>, at: PointerPress) {
        self.menu = Some(OpenMenu {
            id: id.into(),
            at: Some(at),
        });
    }

    /// Running statements across every tab.
    pub fn running_queries(&self) -> usize {
        self.tabs.iter().map(|t| t.running_on().count()).sum()
    }
}

/// `AppSpec::setup`: background results wake the window.
pub fn setup(s: &mut App, waker: Waker) {
    s.tasks.set_waker(waker);
    if !s.demo {
        crate::home::refresh(s);
        crate::tray::install(s);
    }
}

/// Before every frame: apply background results and tick timers. True when
/// something the view shows changed.
pub fn poll(s: &mut App, clock: f64, tx: &mut Tx) -> bool {
    s.clock = clock;
    let mut changed = false;
    for job in s.tasks.drain() {
        job(s, tx);
        changed = true;
    }
    changed |= crate::lifecycle::tick(s, tx);
    changed |= s.notices.expire(clock);
    if let Some(next) = s.notices.next_expiry() {
        tx.wake_after(Duration::from_secs_f64((next - clock).max(0.05)));
    }
    // Elapsed times of running statements and connection attempts.
    if s.running_queries() > 0 || s.home.has_running_attempt() {
        tx.wake_after(Duration::from_millis(100));
        changed = true;
    }
    changed |= s.prefs.tick(&s.tasks, clock, tx);
    changed |= crate::settings::tick(s, clock, tx);
    changed |= crate::tabs::autosave_tick(s, clock, tx);
    changed |= crate::tabs::commit_blurred_renames(s);
    changed |= crate::query::completion::close_unfocused(s);
    changed |= crate::query::completion::forget_hidden_hint(s);
    crate::tray::sync(s);
    let title = match s.front() {
        Some(t) if !matches!(t.kind, TabKind::Home) => format!("{} — DBCrust", t.title()),
        _ => "DBCrust".to_string(),
    };
    if title != s.window_title {
        tx.set_title(title.clone());
        s.window_title = title;
    }
    changed
}
