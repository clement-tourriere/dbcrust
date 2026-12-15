//! The window's life and the app's end: closing hides to the tray or quits,
//! a hidden window always has a way back, and every user quit goes through
//! one coordinator that asks before throwing away a running statement and
//! never loses what could not be saved without saying so. Disconnecting and
//! the theme toggle live here too.
//!
//! The decisions are pure ([`crate::tray::model`]); this module applies them.

use crate::app::App;
use crate::dialogs::{Confirm, ConfirmAction, Dialog, asking_to_quit};
use crate::settings::saved_queries::unsaved_edits;
use crate::tray::model::{CloseContext, CloseDecision, Wording, close_decision};
use crate::writes::bounded;
use dbcrust_gui_core::ConnectionId;
use dbcrust_gui_core::gui_state::ThemeModeSetting;
use rune::{CloseResponse, QuitReason, QuitResponse, Tx};
use std::time::{Duration, Instant};

pub const DOCS_URL: &str = "https://clement-tourriere.github.io/dbcrust/";
pub const GITHUB_URL: &str = "https://github.com/clement-tourriere/dbcrust";

/// How long quitting waits for pending writes. Tests run beside each other on
/// loaded machines, where a slow disk is not what they are about.
const FINAL_SAVE: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 2 });

// ----- The window -----

fn close_context(s: &App) -> CloseContext {
    CloseContext {
        quitting: s.quitting,
        asking: is_asking(s),
        keep_running: s.prefs.state.keep_running_in_tray,
        ready: s.tray.ready(),
        notice_shown: s.prefs.state.tray_notice_shown,
        queries_running: s.running_queries() > 0,
    }
}

/// Is a question about closing or quitting on screen?
fn is_asking(s: &App) -> bool {
    s.question.is_some()
}

/// Put a question up, with nothing over it that could act behind its back.
fn ask(s: &mut App, question: Dialog) {
    s.menu = None;
    s.palette = None;
    s.question = Some(question);
}

/// `App::on_close_request`: the close button, Alt+F4, ⌘W — before the window
/// goes. `Close` hides it (the app is built with `keep_running`); everything
/// else keeps it, and quits or asks from here.
pub fn close_requested(s: &mut App, tx: &mut Tx) -> CloseResponse {
    match close_decision(close_context(s)) {
        CloseDecision::Quit if s.quitting => CloseResponse::Close,
        CloseDecision::Quit => {
            finish_quit(s, tx);
            CloseResponse::Defer
        }
        CloseDecision::Ignore => CloseResponse::Defer,
        CloseDecision::ExplainFirst => {
            let question = first_close_dialog(s);
            ask(s, question);
            CloseResponse::Defer
        }
        CloseDecision::Hide => {
            put_away(s);
            CloseResponse::Close
        }
        CloseDecision::ConfirmQuit => {
            ask_quit(s);
            CloseResponse::Defer
        }
    }
}

/// What happens around a hide: keep the drafts, leave the Dock if asked.
fn put_away(s: &mut App) {
    crate::tabs::snapshot(s);
    if let Err(e) = save_state(s) {
        // Still running: the writer tries again.
        tracing::warn!("gui_state.toml not saved while hiding: {e}");
    }
    s.tray.hidden = true;
    s.menu = None;
    s.palette = None;
    if s.prefs.state.hide_dock_icon_when_closed {
        if let Some(h) = &s.handle {
            h.set_dock_icon(false);
        }
    }
}

/// The one way a hidden (or buried) window comes back. `token` is the
/// Wayland activation token a tray click brought.
pub fn reveal(s: &mut App, token: Option<String>) {
    s.tray.hidden = false;
    s.tray.grace.cancel();
    if let Some(h) = &s.handle {
        h.set_dock_icon(true);
        match token {
            Some(token) => h.activate(token),
            None => h.open(),
        }
    }
}

/// `App::on_reopen`: the Dock icon, or the app launched again.
pub fn reopen(s: &mut App, _has_visible_windows: bool, _tx: &mut Tx) -> bool {
    reveal(s, None);
    true
}

/// The tray's host appeared or went away (Linux, Windows).
pub fn host_changed(s: &mut App, shown: bool, tx: &mut Tx) {
    let now = Instant::now();
    s.tray.grace.host_changed(shown, s.tray.hidden, now);
    if let Some(wait) = s.tray.grace.remaining(now) {
        tx.wake_after(wait);
    }
}

/// From `poll`: a hidden app whose tray host did not come back shows its
/// window (without taking the focus).
pub fn tick(s: &mut App, tx: &mut Tx) -> bool {
    let now = Instant::now();
    if !s.tray.grace.expired(now) {
        if let Some(wait) = s.tray.grace.remaining(now) {
            tx.wake_after(wait);
        }
        return false;
    }
    if !s.tray.hidden || s.tray.host_shown() == Some(true) {
        return false;
    }
    s.tray.hidden = false;
    if let Some(h) = &s.handle {
        h.set_dock_icon(true);
        h.show();
    }
    // A toast's title is one line, cut short: the sentence runs into the body.
    s.notices.warning(
        "The tray icon is gone",
        "So DBCrust's window is back. Closing it now quits DBCrust.",
    );
    true
}

// ----- The first close -----

/// "Keep DBCrust running in the …?"
pub(crate) fn first_close_dialog(s: &App) -> Dialog {
    let wording = Wording::current(s.prefs.state.hide_dock_icon_when_closed);
    Dialog::FirstClose {
        title: format!("Keep DBCrust running in the {}?", wording.area),
        body: wording.first_close_message(),
    }
}

/// "Keep running" in the first-close dialog.
pub fn keep_running_chosen(s: &mut App) {
    s.question = None;
    s.prefs.change(|g| g.tray_notice_shown = true);
    // The tray may have gone while the question was up.
    if !s.tray.ready() {
        s.notices.warning(
            "The window stays open",
            "No tray icon is showing, so there would be no way back to it.",
        );
        return;
    }
    put_away(s);
    if let Some(h) = &s.handle {
        h.hide();
    }
}

/// "Quit DBCrust" in the first-close dialog.
pub fn quit_chosen(s: &mut App, tx: &mut Tx) {
    s.question = None;
    s.prefs.change(|g| g.tray_notice_shown = true);
    request_quit(s, tx);
}

// ----- Quitting -----

/// ⌘Q, Ctrl+Q, the palette, the tray's Quit.
pub fn request_quit(s: &mut App, tx: &mut Tx) {
    if s.quitting {
        return;
    }
    // Only the question's buttons act: another Quit is not an answer
    if asking_to_quit(s) {
        reveal(s, None);
        return;
    }
    if s.running_queries() > 0 {
        ask_quit(s);
        return;
    }
    finish_quit(s, tx);
}

/// `App::on_quit_request_with_reason`: a quit the system asked for (the Dock,
/// the standard Quit menu item, logout).
pub fn quit_requested(s: &mut App, reason: QuitReason, _tx: &mut Tx) -> QuitResponse {
    // A session end goes through; `on_quit` saves.
    if reason.is_session_end() || s.quitting {
        return QuitResponse::Quit;
    }
    if asking_to_quit(s) {
        reveal(s, None);
        return QuitResponse::Defer;
    }
    if s.running_queries() > 0 {
        ask_quit(s);
        return QuitResponse::Defer;
    }
    if let Some(name) = unsaved_edits(s) {
        ask_quit_without_edits(s, &name);
        return QuitResponse::Defer;
    }
    match final_save(s) {
        Ok(()) => {
            s.quitting = true;
            QuitResponse::Quit
        }
        Err(e) => {
            ask_quit_unsaved(s, &e);
            QuitResponse::Defer
        }
    }
}

/// `App::on_quit`: whatever way the app ends, save once and close every
/// connection.
pub fn on_quit(s: &mut App, _tx: &mut Tx) {
    if !s.quitting {
        s.quitting = true;
        if let Err(e) = final_save(s) {
            tracing::warn!("not saved at quit: {e}");
        }
    }
    crate::conns::disconnect_all(s);
    crate::tray::remove(s);
}

pub(crate) fn ask_quit(s: &mut App) {
    let body = match s.running_queries() {
        0 | 1 => "A query is still running. Quitting cancels it.".to_string(),
        running => format!("{running} queries are still running. Quitting cancels them."),
    };
    reveal(s, None);
    ask(
        s,
        Dialog::Confirm(Confirm {
            title: "Quit while a query is running?".into(),
            body,
            confirm: "Quit".into(),
            danger: true,
            action: ConfirmAction::Quit,
        }),
    );
}

fn ask_quit_without_edits(s: &mut App, name: &str) {
    reveal(s, None);
    let running = s.running_queries();
    let what = if name.is_empty() {
        "the new saved query".to_string()
    } else {
        format!("the saved query “{name}”")
    };
    ask(
        s,
        Dialog::Confirm(Confirm {
            title: "Quit with unsaved changes?".into(),
            body: format!("Your edits to {what} are not saved. Quitting now loses them."),
            confirm: "Quit anyway".into(),
            danger: true,
            action: ConfirmAction::QuitWithoutEdits { running },
        }),
    );
}

fn ask_quit_unsaved(s: &mut App, error: &str) {
    reveal(s, None);
    let running = s.running_queries();
    ask(
        s,
        Dialog::Confirm(Confirm {
            title: "Couldn’t save before quitting".into(),
            body: format!(
                "{error} Quitting now loses what is not saved: the text of your query tabs or recent settings changes."
            ),
            confirm: "Quit anyway".into(),
            danger: true,
            action: ConfirmAction::QuitAnyway { running },
        }),
    );
}

/// "Quit anyway": the save is given up, but not work started since the
/// question was asked.
pub fn quit_anyway(s: &mut App, acknowledged: usize, tx: &mut Tx) {
    if s.running_queries() > acknowledged {
        ask_quit(s);
    } else {
        quit_now(s, tx);
    }
}

/// Write the state file, within a deadline.
fn save_state(s: &mut App) -> Result<(), String> {
    let Some((revision, write)) = s.prefs.pending_write() else {
        return Ok(());
    };
    bounded(FINAL_SAVE, write)?;
    s.prefs.wrote(revision);
    Ok(())
}

/// Write what is pending and wait for the files and saved queries being
/// written, within a deadline: the disk work runs on a thread of its own.
fn final_save(s: &mut App) -> Result<(), String> {
    crate::tabs::snapshot(s);
    let deadline = Instant::now() + FINAL_SAVE;
    let store = (!s.demo).then(|| s.store.clone());
    let state = s.prefs.pending_write();
    let revision = state.as_ref().map(|(revision, _)| *revision);
    let writes = s.writes.clone();
    let saved = bounded(FINAL_SAVE, move || {
        // All are tried: one failing does not cost the others.
        let settings = store.map_or(Ok(()), |store| {
            store
                .save_settings_until_clean(deadline)
                .map_err(|e| e.to_string())
        });
        let state = state.map_or(Ok(()), |(_, write)| write());
        let writes = writes.wait(deadline);
        settings.and(state).and(writes)
    });
    // Sessions written by now still have their final labels to write
    crate::home::finish_session_labels(s);
    saved?;
    if let Some(revision) = revision {
        s.prefs.wrote(revision);
    }
    if let Some((revision, write)) = s.prefs.pending_write() {
        bounded(FINAL_SAVE, write)?;
        s.prefs.wrote(revision);
    }
    Ok(())
}

/// Quit, unless a saved query has edits nobody saved: that is asked first.
pub fn finish_quit(s: &mut App, tx: &mut Tx) {
    match unsaved_edits(s) {
        Some(name) => ask_quit_without_edits(s, &name),
        None => save_and_quit(s, tx),
    }
}

/// "Quit anyway" for unsaved saved-query edits: everything else is saved.
pub fn quit_without_edits(s: &mut App, acknowledged: usize, tx: &mut Tx) {
    if s.running_queries() > acknowledged {
        ask_quit(s);
    } else {
        save_and_quit(s, tx);
    }
}

/// Save, then quit; say so instead when saving fails.
fn save_and_quit(s: &mut App, tx: &mut Tx) {
    match final_save(s) {
        Ok(()) => quit_now(s, tx),
        Err(e) => ask_quit_unsaved(s, &e),
    }
}

/// End the process: the save is done, or the user chose to go without it.
pub fn quit_now(s: &mut App, tx: &mut Tx) {
    s.quitting = true;
    crate::conns::disconnect_all(s);
    tx.quit();
}

// ----- Connections and theme -----

/// Disconnect `ids`, asking first if a statement runs on them.
pub fn request_disconnect(s: &mut App, ids: Vec<ConnectionId>) {
    let running = s
        .tabs
        .iter()
        .flat_map(|t| t.running_on())
        .filter(|conn| ids.contains(conn))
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
    // Asked from the tray, the window may be hidden.
    reveal(s, None);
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
