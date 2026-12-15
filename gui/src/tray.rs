//! The tray icon (macOS menu bar, Windows notification area, Linux
//! StatusNotifierItem): closing the window keeps DBCrust running there, with
//! its connections and queries. What the menu says and what closing does are
//! pure ([`model`]); this module talks to Rune.

pub mod model;

use crate::app::App;
use crate::commands::{self, Command};
use dbcrust_gui_core::DatabaseTypeExt;
use dbcrust_gui_core::launcher::{self, Filter};
use model::{
    HostGrace, MenuEntry, TrayCommand, TrayConnection, TrayRecent, TraySession, TraySnapshot,
};
use rune::{Tray, TrayError, TrayEvent, TrayIcon, TrayItem, TraySpec, Tx};

const TEMPLATE_18: &[u8] = include_bytes!("../assets/brand/dbcrust-tray-template-18.png");
const TEMPLATE_36: &[u8] = include_bytes!("../assets/brand/dbcrust-tray-template-36.png");
const COLOR: [&[u8]; 5] = [
    include_bytes!("../assets/brand/dbcrust-tray-color-16.png"),
    include_bytes!("../assets/brand/dbcrust-tray-color-20.png"),
    include_bytes!("../assets/brand/dbcrust-tray-color-24.png"),
    include_bytes!("../assets/brand/dbcrust-tray-color-32.png"),
    include_bytes!("../assets/brand/dbcrust-tray-color-48.png"),
];

#[derive(Default)]
pub struct TrayState {
    tray: Option<Tray>,
    /// What the menu and tooltip were last built from.
    shown: TraySnapshot,
    status: String,
    /// Why there is no icon although one was asked for.
    pub error: Option<String>,
    /// The window is hidden behind the icon.
    pub hidden: bool,
    /// The wait for a lost tray host.
    pub grace: HostGrace,
    /// Scenes and tests: an icon no platform draws, with this
    /// [`TrayState::host_shown`].
    pub stand_in: Option<Option<bool>>,
}

impl TrayState {
    fn exists(&self) -> bool {
        self.stand_in.is_some() || self.tray.is_some()
    }

    /// Whether something draws the icon (`None`: not known yet).
    pub fn host_shown(&self) -> Option<bool> {
        match self.stand_in {
            Some(shown) => shown,
            None => self.tray.as_ref().and_then(Tray::host_shown),
        }
    }

    /// A hidden window would have a way back.
    pub fn ready(&self) -> bool {
        model::ready(self.exists(), self.host_shown())
    }
}

/// The platform has a tray Rune can draw in.
pub fn supported() -> bool {
    cfg!(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "linux"
    ))
}

/// The macOS template glyph (tinted by the menu bar), 18 pt.
fn template_icon() -> Result<TrayIcon, TrayError> {
    Ok(TrayIcon::from_png(TEMPLATE_18)?
        .with_representation(TrayIcon::from_png(TEMPLATE_36)?)
        .point_size(18.0, 18.0)
        .template(true))
}

/// The colour icon, one representation per size a notification area draws.
fn color_icon() -> Result<TrayIcon, TrayError> {
    let [first, rest @ ..] = COLOR;
    let mut icon = TrayIcon::from_png(first)?;
    for png in rest {
        icon = icon.with_representation(TrayIcon::from_png(png)?);
    }
    Ok(icon)
}

fn icon() -> Result<TrayIcon, TrayError> {
    if cfg!(target_os = "macos") {
        template_icon()
    } else {
        color_icon()
    }
}

/// Everything the menu shows, copied out of the app state. Names only.
pub fn snapshot(s: &App) -> TraySnapshot {
    let open = |name: &str| {
        s.conns
            .iter()
            .any(|c| c.summary.session_name.as_deref() == Some(name))
    };
    TraySnapshot {
        connections: s
            .conns
            .iter()
            .map(|c| TrayConnection {
                id: c.id.as_u64(),
                label: model::safe_label(
                    c.summary.session_name.as_deref(),
                    &c.summary.database,
                    c.summary.type_name(),
                ),
                engine: c.summary.type_name().to_string(),
                read_only: c.summary.read_only,
            })
            .collect(),
        running_queries: s.running_queries(),
        connecting: s.home.has_running_attempt(),
        quitting: s.quitting,
        sessions: s
            .home
            .sessions
            .iter()
            .map(|x| TraySession {
                name: x.name.clone(),
                label: model::safe_label(Some(&x.name), &x.database, x.db_type.display_name()),
                open: open(&x.name),
            })
            .collect(),
        recents: s
            .home
            .recents
            .iter()
            // The Connections page lists these under their session.
            .filter(|r| {
                !s.home
                    .sessions
                    .iter()
                    .any(|x| x.db_type == r.db_type && x.target == r.display_name)
            })
            .map(|r| TrayRecent {
                key: model::recent_key(&r.url),
                label: model::safe_label(
                    None,
                    &model::url_database(&r.url),
                    r.db_type.display_name(),
                ),
            })
            .collect(),
    }
}

/// The model's menu as Rune draws it, chords from the command catalogue.
fn native(entries: &[MenuEntry]) -> Vec<TrayItem> {
    entries
        .iter()
        .enumerate()
        .map(|(i, entry)| match entry {
            // An id no command parses.
            MenuEntry::Label(label) => {
                TrayItem::action(format!("label:{i}"), label.clone()).enabled(false)
            }
            MenuEntry::Action {
                command,
                label,
                enabled,
                checked,
            } => {
                let item = if *checked {
                    TrayItem::check(command.id(), label.clone(), true)
                } else {
                    TrayItem::action(command.id(), label.clone())
                }
                .enabled(*enabled);
                match command.command().and_then(crate::menubar::equivalent) {
                    Some(shortcut) => item.key_equivalent(shortcut),
                    None => item,
                }
            }
            MenuEntry::Submenu {
                label,
                enabled,
                items,
            } => TrayItem::submenu(label.clone(), native(items)).enabled(*enabled),
            MenuEntry::Separator => TrayItem::Separator,
        })
        .collect()
}

fn tooltip(status: &str) -> String {
    format!("DBCrust — {status}")
}

/// Create the icon (from `setup`, or Settings), when the preference asks for
/// it.
pub fn install(s: &mut App) {
    if s.demo || !supported() || !s.prefs.state.keep_running_in_tray || s.tray.exists() {
        return;
    }
    let Some(handle) = s.handle.clone() else {
        return;
    };
    let shown = snapshot(s);
    let status = model::status_text(&shown);
    let result = icon().and_then(|icon| {
        let spec = TraySpec::new("dev.dbcrust.DBCrust", "DBCrust", icon)
            .tooltip(tooltip(&status))
            .menu(native(&model::build_menu(&shown)))
            // The macOS habit; elsewhere a click brings the window up.
            .menu_on_primary_click(cfg!(target_os = "macos"));
        // Linux and Windows call this on the tray's own thread.
        Tray::new(spec, move |event| match event {
            TrayEvent::Activate { token } => {
                handle.update(move |s: &mut App, _| crate::lifecycle::reveal(s, token))
            }
            TrayEvent::MenuOpened => handle.wake(),
            TrayEvent::Menu(id) => handle.update(move |s: &mut App, tx: &mut Tx| {
                if let Some(command) = TrayCommand::parse(&id) {
                    perform(s, command, tx);
                }
            }),
            TrayEvent::HostChanged(shown) => handle.update(move |s: &mut App, tx: &mut Tx| {
                crate::lifecycle::host_changed(s, shown, tx)
            }),
            _ => {}
        })
    });
    match result {
        Ok(tray) => {
            tray.set_accessibility_label(format!("DBCrust, {status}"));
            s.tray.tray = Some(tray);
            s.tray.shown = shown;
            s.tray.status = status;
            s.tray.error = None;
        }
        Err(e) => {
            tracing::warn!("no tray icon: {e}");
            s.tray.error = Some(e.to_string());
        }
    }
}

/// Take the icon down.
pub fn remove(s: &mut App) {
    s.tray.tray = None;
    s.tray.grace.cancel();
    s.tray.stand_in = None;
}

/// The preference was turned off: a hidden window comes back first.
pub fn uninstall(s: &mut App) {
    if s.tray.hidden {
        crate::lifecycle::reveal(s, None);
    }
    remove(s);
    s.tray.error = None;
}

/// A menu pick. An entry whose target is gone only brings the window up.
pub fn perform(s: &mut App, command: TrayCommand, tx: &mut Tx) {
    if s.quitting {
        return;
    }
    // Asked about quitting: show the question instead of acting behind it.
    if s.question.is_some() && !matches!(command, TrayCommand::Open | TrayCommand::Quit) {
        crate::lifecycle::reveal(s, None);
        return;
    }
    if command.shows_window() {
        crate::lifecycle::reveal(s, None);
        s.menu = None;
        s.palette = None;
    }
    let live = |s: &App, id: u64| s.conns.iter().find(|c| c.id.as_u64() == id).map(|c| c.id);
    match command {
        TrayCommand::Open => {}
        TrayCommand::NewQuery => commands::run(s, Command::NewQuery, tx),
        TrayCommand::NewConnection => commands::run(s, Command::NewConnection, tx),
        TrayCommand::AllConnections => show_list(s),
        TrayCommand::ConnectSession(name) => connect_session(s, &name),
        TrayCommand::ConnectRecent(key) => connect_recent(s, key),
        TrayCommand::OpenConnection(id) => {
            if let Some(id) = live(s, id) {
                crate::tabs::open_workspace(s, id);
            }
        }
        TrayCommand::ConnectionNewQuery(id) => {
            if let Some(id) = live(s, id) {
                crate::conns::set_active(s, id);
                commands::run(s, Command::NewQuery, tx);
            }
        }
        TrayCommand::Disconnect(id) => {
            if let Some(id) = live(s, id) {
                crate::lifecycle::request_disconnect(s, vec![id]);
            }
        }
        TrayCommand::DisconnectAll => {
            let ids = s.conns.iter().map(|c| c.id).collect();
            crate::lifecycle::request_disconnect(s, ids);
        }
        TrayCommand::Settings => commands::run(s, Command::OpenSettings, tx),
        TrayCommand::Quit => crate::lifecycle::request_quit(s, tx),
    }
}

/// The Connections page with nothing filtered out.
fn show_list(s: &mut App) {
    crate::tabs::show_home(s);
    s.home.pane = crate::home::Pane::Details;
    s.home.filter = Filter::All;
    s.home.search = rune::TextEdit::new("");
}

/// Connect a list entry where its progress and failure show.
fn connect_entry(s: &mut App, key: String) {
    show_list(s);
    crate::home::select(s, key.clone());
    crate::home::connect_key(s, &key, None);
}

fn connect_session(s: &mut App, name: &str) {
    let open = s
        .conns
        .iter()
        .find(|c| c.summary.session_name.as_deref() == Some(name))
        .map(|c| c.id);
    if let Some(id) = open {
        crate::tabs::open_workspace(s, id);
    } else if s.home.sessions.iter().any(|x| x.name == name) {
        connect_entry(s, launcher::session_key(name));
    }
}

fn connect_recent(s: &mut App, key: u64) {
    let Some(url) = s
        .home
        .recents
        .iter()
        .find(|r| model::recent_key(&r.url) == key)
        .map(|r| r.url.clone())
    else {
        return;
    };
    show_list(s);
    let mut entry = launcher::recent_key(&url);
    // A recent of a running container is listed as the container.
    if s.home.listing().entry(&entry).is_none() {
        if let Some(rest) = url.strip_prefix("docker://") {
            let authority = rest.split(['/', '?']).next().unwrap_or_default();
            let container = authority.rsplit('@').next().unwrap_or_default();
            entry = launcher::docker_key(container);
        }
    }
    connect_entry(s, entry);
}

/// From `poll`: keep the menu and tooltip in step with the state.
pub fn sync(s: &mut App) {
    if !s.tray.exists() {
        return;
    }
    let shown = snapshot(s);
    if shown == s.tray.shown {
        return;
    }
    let status = model::status_text(&shown);
    if let Some(tray) = &s.tray.tray {
        tray.set_menu(native(&model::build_menu(&shown)));
        if status != s.tray.status {
            tray.set_tooltip(tooltip(&status));
            tray.set_accessibility_label(format!("DBCrust, {status}"));
        }
    }
    s.tray.shown = shown;
    s.tray.status = status;
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    /// The size a PNG declares in its header.
    fn declared(png: &[u8]) -> (u32, u32) {
        let word =
            |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().expect("a PNG header"));
        (word(16), word(20))
    }

    #[rstest]
    #[case(TEMPLATE_18, 18)]
    #[case(TEMPLATE_36, 36)]
    #[case(COLOR[0], 16)]
    #[case(COLOR[1], 20)]
    #[case(COLOR[2], 24)]
    #[case(COLOR[3], 32)]
    #[case(COLOR[4], 48)]
    fn icons_decode_at_their_declared_size(#[case] png: &[u8], #[case] size: u32) {
        assert_eq!(declared(png), (size, size));
        TrayIcon::from_png(png).expect("decodes");
    }

    #[test]
    fn both_platform_icons_load() {
        template_icon().expect("the macOS template");
        color_icon().expect("the colour icon");
    }

    #[test]
    fn menu_chords_are_the_catalogue_s() {
        fn chords(items: &[TrayItem], out: &mut Vec<String>) {
            for item in items {
                if let Some(shortcut) = item.key_equivalent_shortcut() {
                    out.push(shortcut.to_string());
                }
                if let TrayItem::Submenu { items, .. } = item {
                    chords(items, out);
                }
            }
        }
        let mut found = Vec::new();
        chords(
            &native(&model::build_menu(&TraySnapshot::default())),
            &mut found,
        );
        let expected: Vec<String> = [
            Command::NewQuery,
            Command::NewConnection,
            Command::OpenSettings,
            Command::Quit,
        ]
        .into_iter()
        .map(|c| crate::menubar::equivalent(c).expect("a chord").to_string())
        .collect();
        assert_eq!(found, expected);
        // Ctrl off macOS, never the Windows key.
        let primary = if cfg!(target_os = "macos") {
            "super+"
        } else {
            "ctrl+"
        };
        assert!(found.iter().all(|c| c.starts_with(primary)), "{found:?}");
    }
}
