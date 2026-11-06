//! The notification-area icon (Linux StatusNotifierItem, Windows): closing
//! the window keeps DBCrust running there, with its connections and queries.
//! The menu names things only — never URLs, hosts or credentials. Rune has
//! no macOS tray yet: there, closing the window quits as before.

use crate::app::App;
use rune::{Tray, TrayEvent, TrayIcon, TrayItem, TraySpec, Tx};

static ICON: &[u8] = include_bytes!("../assets/brand/dbcrust-tray-color-32.png");
const MAX_SESSIONS: usize = 10;
const MAX_LABEL: usize = 44;

#[derive(Default)]
pub struct TrayState {
    tray: Option<Tray>,
    menu: Vec<TrayItem>,
    tooltip: String,
    pub error: Option<String>,
}

impl TrayState {
    pub fn is_active(&self) -> bool {
        self.tray.is_some()
    }
}

/// The platform has a tray Rune can draw in.
pub fn supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "windows"))
}

/// Closing the window hides it instead of quitting.
pub fn keeps_running(s: &App) -> bool {
    s.tray.is_active() && s.prefs.state.keep_running_in_tray
}

fn icon() -> Option<TrayIcon> {
    let decoder = png::Decoder::new(std::io::Cursor::new(ICON));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    (info.color_type == png::ColorType::Rgba).then(|| TrayIcon::rgba(info.width, info.height, buf))
}

fn short(label: &str) -> String {
    if label.chars().count() <= MAX_LABEL {
        label.to_string()
    } else {
        format!("{}…", label.chars().take(MAX_LABEL - 1).collect::<String>())
    }
}

fn status(s: &App) -> String {
    let mut line = match s.conns.len() {
        0 => "No connections".to_string(),
        1 => "1 connection".to_string(),
        n => format!("{n} connections"),
    };
    match s.running_queries() {
        0 => {}
        1 => line.push_str(" · 1 query running"),
        n => line.push_str(&format!(" · {n} queries running")),
    }
    if s.home.has_running_attempt() {
        line.push_str(" · Connecting…");
    }
    line
}

/// The menu for the state as it is.
pub fn menu(s: &App) -> Vec<TrayItem> {
    let mut m = vec![
        TrayItem::action("status", status(s)).enabled(false),
        TrayItem::Separator,
    ];
    m.push(TrayItem::action("open", "Open DBCrust"));
    m.push(TrayItem::action("new-query", "New query").enabled(s.active_conn.is_some()));
    m.push(TrayItem::action("new-connection", "New connection…"));
    let live: Vec<&str> = s
        .conns
        .iter()
        .filter_map(|c| c.summary.session_name.as_deref())
        .collect();
    let mut sessions: Vec<&str> = s
        .home
        .sessions
        .iter()
        .map(|x| x.name.as_str())
        .filter(|n| !live.contains(n))
        .collect();
    sessions.sort_by_key(|n| n.to_lowercase());
    if !sessions.is_empty() {
        m.push(TrayItem::Separator);
        for name in sessions.into_iter().take(MAX_SESSIONS) {
            m.push(TrayItem::action(
                format!("connect:{name}"),
                format!("Connect to {}", short(name)),
            ));
        }
    }
    if !s.conns.is_empty() {
        m.push(TrayItem::Separator);
        m.push(TrayItem::action("disconnect-all", "Disconnect all"));
    }
    m.push(TrayItem::Separator);
    m.push(TrayItem::action("settings", "Settings…"));
    m.push(TrayItem::action("quit", "Quit DBCrust"));
    m
}

/// Create the icon (from `setup`), when the preference asks for it.
pub fn install(s: &mut App) {
    if s.demo || !supported() || !s.prefs.state.keep_running_in_tray || s.tray.is_active() {
        return;
    }
    let Some(handle) = s.handle.clone() else {
        return;
    };
    let Some(icon) = icon() else {
        s.tray.error = Some("the tray icon could not be decoded".into());
        return;
    };
    let items = menu(s);
    let spec = TraySpec::new("dev.dbcrust.DBCrust", "DBCrust", icon)
        .tooltip(format!("DBCrust — {}", status(s)))
        .menu(items.clone());
    let result = Tray::new(spec, move |ev| match ev {
        TrayEvent::Activate { token } => match token {
            Some(t) => handle.activate(t),
            None => handle.open(),
        },
        TrayEvent::Menu(id) => {
            let shows = id != "quit" && id != "disconnect-all";
            handle.update(move |s: &mut App, tx: &mut Tx| perform(s, &id, tx));
            if shows {
                handle.open();
            }
        }
        _ => {}
    });
    match result {
        Ok(tray) => {
            s.tray.tray = Some(tray);
            s.tray.menu = items;
            s.tray.error = None;
        }
        Err(e) => s.tray.error = Some(e.to_string()),
    }
}

/// Remove the icon (the preference was turned off).
pub fn uninstall(s: &mut App) {
    s.tray.tray = None;
    s.tray.menu.clear();
}

fn perform(s: &mut App, id: &str, tx: &mut Tx) {
    use crate::commands::{self, Command};
    match id {
        "open" => {}
        "new-query" => commands::run(s, Command::NewQuery, tx),
        "new-connection" => commands::run(s, Command::NewConnection, tx),
        "disconnect-all" => {
            let ids = s.conns.iter().map(|c| c.id).collect();
            crate::lifecycle::request_disconnect(s, ids);
        }
        "settings" => commands::run(s, Command::OpenSettings, tx),
        "quit" => crate::lifecycle::request_quit(s, tx),
        other => {
            if let Some(name) = other.strip_prefix("connect:") {
                crate::conns::connect(
                    s,
                    dbcrust_gui_core::ConnectRequest::session(name),
                    name.to_string(),
                );
            }
        }
    }
}

/// From `poll`: keep the menu and tooltip in step with the state.
pub fn sync(s: &mut App) {
    let Some(tray) = &s.tray.tray else { return };
    let items = menu(s);
    if items != s.tray.menu {
        tray.set_menu(items.clone());
        s.tray.menu = items;
    }
    let tooltip = format!("DBCrust — {}", status(s));
    if tooltip != s.tray.tooltip {
        tray.set_tooltip(tooltip.clone());
        s.tray.tooltip = tooltip;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_decodes_and_the_menu_names_no_url() {
        let icon = icon().expect("the bundled icon decodes");
        let _ = icon;
        let s = App::demo();
        let m = menu(&s);
        assert!(
            m.iter()
                .all(|i| !matches!(i, TrayItem::Action { label, .. } if label.contains("://")))
        );
        assert!(matches!(m.last(), Some(TrayItem::Action { id, .. }) if id == "quit"));
    }
}
