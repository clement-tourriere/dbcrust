//! Quitting, disconnecting and the theme toggle: ask before throwing away a
//! running statement, and save what is pending before the process ends.

use crate::app::App;
use crate::dialogs::{Confirm, ConfirmAction, Dialog};
use dbcrust_gui_core::ConnectionId;
use dbcrust_gui_core::gui_state::ThemeModeSetting;
use rune::Tx;
use std::time::{Duration, Instant};

pub const DOCS_URL: &str = "https://clement-tourriere.github.io/dbcrust/";
pub const GITHUB_URL: &str = "https://github.com/clement-tourriere/dbcrust";

/// How long quitting waits for pending writes.
const FINAL_SAVE: Duration = Duration::from_secs(2);

/// ⌘Q, the close button, the Dock: confirm while statements run.
pub fn request_quit(s: &mut App, tx: &mut Tx) {
    let running = s.running_queries();
    if running > 0 && !s.quitting {
        let body = if running == 1 {
            "A query is still running. Quitting cancels it.".to_string()
        } else {
            format!("{running} queries are still running. Quitting cancels them.")
        };
        s.dialog = Some(Dialog::Confirm(Confirm {
            title: "Quit while a query is running?".into(),
            body,
            confirm: "Quit".into(),
            danger: true,
            action: ConfirmAction::Quit,
        }));
        if let Some(h) = &s.handle {
            h.open();
        }
        return;
    }
    finish_quit(s, tx);
}

/// The window's close button: with the tray icon on, the window hides and
/// everything keeps running; otherwise this is a quit.
pub fn window_closing(s: &mut App, tx: &mut Tx) {
    if crate::tray::keeps_running(s) && !s.quitting {
        if !s.demo {
            crate::tabs::snapshot(s);
            let _ = s.prefs.flush_blocking();
        }
        return;
    }
    request_quit(s, tx);
}

/// Save what is pending (within a deadline), close every connection, quit.
pub fn finish_quit(s: &mut App, tx: &mut Tx) {
    s.quitting = true;
    if !s.demo {
        crate::tabs::snapshot(s);
        let deadline = Instant::now() + FINAL_SAVE;
        if let Err(e) = s.store.save_settings_until_clean(deadline) {
            tracing::warn!("settings not saved at quit: {e}");
        }
        if let Err(e) = s.prefs.flush_blocking() {
            tracing::warn!("gui_state.toml not saved at quit: {e}");
        }
    }
    crate::conns::disconnect_all(s);
    tx.quit();
}

/// Disconnect `ids`, asking first if a statement runs on them.
pub fn request_disconnect(s: &mut App, ids: Vec<ConnectionId>) {
    let running: usize = s
        .tabs
        .iter()
        .filter(|t| matches!(&t.kind, crate::tabs::TabKind::Query(q) if q.is_running() && q.conn.is_some_and(|c| ids.contains(&c))))
        .count();
    if running == 0 {
        for id in ids {
            crate::conns::disconnect(s, id);
        }
        return;
    }
    let body = if ids.len() == 1 {
        let label = s
            .conn(ids[0])
            .map(|l| l.summary.label.clone())
            .unwrap_or_default();
        format!("A query is still running on “{label}”. Disconnecting cancels it.")
    } else {
        format!(
            "{running} queries are still running. Disconnecting {} connections cancels them.",
            ids.len()
        )
    };
    s.dialog = Some(Dialog::Confirm(Confirm {
        title: "Disconnect while a query is running?".into(),
        body,
        confirm: "Disconnect".into(),
        danger: true,
        action: ConfirmAction::Disconnect(ids),
    }));
}

/// ⌘⌥T: switch between light and dark (the mode becomes explicit).
pub fn toggle_theme(s: &mut App, tx: &mut Tx) {
    let dark_now = s.dark(s.system_dark.get());
    tx.color_motion(rune::tok::motion::CALM);
    s.prefs.change(|g| {
        g.theme_mode = if dark_now {
            ThemeModeSetting::Light
        } else {
            ThemeModeSetting::Dark
        }
    });
}
