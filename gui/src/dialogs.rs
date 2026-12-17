//! Modal dialogs: confirmations ("Delete “prod”?"), naming a session or a
//! saved query, choosing another database of a server, and About.

use crate::app::App;
use crate::icons;
use dbcrust_gui_core::dbcrust_app::config::NamedQueryScope;
use dbcrust_gui_core::{ConnectionId, DatabaseType, DatabaseTypeExt, TabId};
use rune::{Cursor, Cx, El, ScrollSpec, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog as KitDialog, Kit, SegmentedControl, Spinner,
    TextInput,
};

/// What a confirmation does once confirmed.
#[derive(Clone, Debug, PartialEq)]
pub enum ConfirmAction {
    DeleteSession(String, String),
    RemoveRecent(String, String),
    Disconnect(Vec<ConnectionId>),
    /// Close these tabs, then show the second.
    CloseTabs(Vec<TabId>, Option<TabId>),
    Quit,
    /// Quit although the final save failed; `running` statements were running
    /// when that was asked.
    QuitAnyway {
        running: usize,
    },
    /// Quit although a saved query has unsaved edits, as above.
    QuitWithoutEdits {
        running: usize,
    },
    /// Save the connection over the session of this name.
    ReplaceSession(ConnectionId, String),
    ClearRecents,
    ClearVaultCache,
    DeleteSavedQuery(String),
    DeleteTunnel(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Confirm {
    pub title: String,
    pub body: String,
    pub confirm: String,
    pub danger: bool,
    pub action: ConfirmAction,
}

pub enum Dialog {
    Confirm(Confirm),
    SaveSession {
        conn: ConnectionId,
        name: TextEdit,
        error: Option<String>,
    },
    SaveQuery {
        tab: TabId,
        name: TextEdit,
        engine: Option<DatabaseType>,
        global: bool,
        error: Option<String>,
    },
    OpenDatabase {
        conn: ConnectionId,
        filter: TextEdit,
        list: Option<Result<Vec<String>, String>>,
        current: String,
    },
    /// Said once, before the first close that hides the window.
    FirstClose {
        title: String,
        body: String,
    },
    /// Unlock or create the passphrase for the encrypted secret store.
    Secrets(Box<crate::secrets::SecretsDialog>),
    About,
}

/// Is a question about quitting waiting for its answer?
pub fn asking_to_quit(s: &App) -> bool {
    matches!(
        s.question,
        Some(Dialog::Confirm(Confirm {
            action: ConfirmAction::Quit
                | ConfirmAction::QuitAnyway { .. }
                | ConfirmAction::QuitWithoutEdits { .. },
            ..
        }))
    )
}

/// The dialog on screen: a question about quitting sits above the others.
pub fn shown(s: &App) -> Option<&Dialog> {
    s.question.as_ref().or(s.dialog.as_ref())
}

/// Put the dialog away without doing what it asks.
fn dismiss(s: &mut App) {
    let asked_to_quit = asking_to_quit(s);
    if s.question.take().is_none() {
        if matches!(s.dialog, Some(Dialog::Secrets(_))) {
            crate::secrets::cancel(s);
        } else {
            s.dialog = None;
        }
        return;
    }
    if asked_to_quit {
        // Tell the system its quit request is over.
        if let Some(h) = &s.handle {
            h.cancel_quit();
        }
    }
}

pub fn open_save_session(s: &mut App) {
    match s.active() {
        Some(l) => {
            let (id, name) = (
                l.id,
                l.summary
                    .session_name
                    .clone()
                    .unwrap_or_else(|| l.summary.label.clone()),
            );
            open_save_session_for(s, id, name);
        }
        None => {
            s.notices.info("Connect to a database first", None);
        }
    }
}

pub fn open_save_session_for(s: &mut App, conn: ConnectionId, name: String) {
    let mut edit = TextEdit::new(name.clone());
    edit.set_selection(0, name.len());
    edit.focused = true;
    s.dialog = Some(Dialog::SaveSession {
        conn,
        name: edit,
        error: None,
    });
}

pub fn open_save_query(s: &mut App, tab: TabId, title: String, engine: Option<DatabaseType>) {
    let suggestion = if title.starts_with("Query ") {
        String::new()
    } else {
        title
    };
    let mut edit = TextEdit::new(suggestion.clone());
    edit.set_selection(0, suggestion.len());
    edit.focused = true;
    s.dialog = Some(Dialog::SaveQuery {
        tab,
        name: edit,
        global: engine.is_none(),
        engine,
        error: None,
    });
}

pub fn open_database(s: &mut App, conn: ConnectionId) {
    let Some(live) = s.conn(conn) else { return };
    let current = live.summary.database.clone();
    let Some(handle) = live.handle.clone() else {
        return;
    };
    let mut filter = TextEdit::new("");
    filter.focused = true;
    s.dialog = Some(Dialog::OpenDatabase {
        conn,
        filter,
        list: None,
        current,
    });
    s.tasks.spawn(handle.list_databases(), move |s, result, _| {
        if let Some(Dialog::OpenDatabase { conn: c, list, .. }) = s.dialog.as_mut() {
            if *c == conn {
                *list = Some(result.map_err(|e| e.to_string()));
            }
        }
    });
}

pub(crate) fn confirm(s: &mut App, tx: &mut Tx) {
    let Some(Dialog::Confirm(c)) = s.question.take().or_else(|| s.dialog.take()) else {
        return;
    };
    match c.action {
        ConfirmAction::DeleteSession(name, key) => crate::home::delete_session(s, name, key),
        ConfirmAction::RemoveRecent(recent, key) => crate::home::remove_recent(s, recent, key),
        ConfirmAction::Disconnect(ids) => {
            for id in ids {
                crate::conns::disconnect(s, id);
            }
        }
        ConfirmAction::CloseTabs(ids, front) => crate::tabs::close_all(s, ids, front, tx),
        ConfirmAction::Quit => crate::lifecycle::finish_quit(s, tx),
        ConfirmAction::QuitAnyway { running } => crate::lifecycle::quit_anyway(s, running, tx),
        ConfirmAction::QuitWithoutEdits { running } => {
            crate::lifecycle::quit_without_edits(s, running, tx)
        }
        ConfirmAction::ReplaceSession(conn, name) => crate::conns::save_session(s, conn, name),
        ConfirmAction::ClearRecents => crate::settings::clear_recents(s),
        ConfirmAction::ClearVaultCache => crate::settings::clear_vault_cache(s),
        ConfirmAction::DeleteSavedQuery(key) => crate::settings::saved_queries::delete(s, key),
        ConfirmAction::DeleteTunnel(pattern) => crate::settings::tunnels::delete(s, pattern),
    }
}

fn dialog_edit(s: &mut App) -> &mut TextEdit {
    match s.dialog.as_mut() {
        Some(Dialog::SaveSession { name, .. }) | Some(Dialog::SaveQuery { name, .. }) => name,
        Some(Dialog::OpenDatabase { filter, .. }) => filter,
        _ => &mut s.scratch_edit,
    }
}

pub(crate) fn submit_session(s: &mut App) {
    let Some(Dialog::SaveSession { conn, name, error }) = s.dialog.as_mut() else {
        return;
    };
    let n = name.text.trim().to_string();
    if n.is_empty() {
        *error = Some("Give the session a name.".into());
        return;
    }
    let conn = *conn;
    s.dialog = None;
    if s.store.read(|c| c.get_session(&n).is_none()) {
        crate::conns::save_session(s, conn, n);
        return;
    }
    s.dialog = Some(Dialog::Confirm(Confirm {
        title: format!("Replace “{n}”?"),
        body: "A saved connection of this name already exists. This connection takes its place."
            .into(),
        confirm: "Replace".into(),
        danger: true,
        action: ConfirmAction::ReplaceSession(conn, n),
    }));
}

fn submit_query(s: &mut App) {
    let Some(Dialog::SaveQuery {
        tab,
        name,
        engine,
        global,
        error,
    }) = s.dialog.as_mut()
    else {
        return;
    };
    let n = name.text.trim().to_string();
    if n.is_empty() {
        *error = Some("Enter a name for the saved query.".into());
        return;
    }
    let scope = match (global, engine.clone()) {
        (false, Some(e)) => NamedQueryScope::DatabaseType(e),
        _ => NamedQueryScope::Global,
    };
    let tab = *tab;
    match crate::files::save_named(s, tab, n, scope) {
        Ok(()) => s.dialog = None,
        Err(e) => {
            if let Some(Dialog::SaveQuery { error, .. }) = s.dialog.as_mut() {
                *error = Some(e);
            }
        }
    }
}

fn footer(k: &Kit, cancel: &str, ok: El) -> El {
    row()
        .w_full()
        .px(16.0)
        .pb(16.0)
        .pt(6.0)
        .gap(8.0)
        .justify_end()
        .child(
            Button::new(cancel.to_string())
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut App| dismiss(s))
                .build(k),
        )
        .child(ok)
}

pub fn view(s: &App, k: &Kit, _cx: &mut Cx<App>, layer: &mut Vec<El>) {
    let Some(d) = shown(s) else { return };
    let c = &k.c;
    match d {
        Dialog::Confirm(conf) => {
            let ok = Button::new(conf.confirm.clone())
                .variant(if conf.danger {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Submit
                })
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut App, tx: &mut Tx| confirm(s, tx))
                .build(k);
            let cancel = if matches!(
                conf.action,
                ConfirmAction::Quit
                    | ConfirmAction::QuitAnyway { .. }
                    | ConfirmAction::QuitWithoutEdits { .. }
                    | ConfirmAction::Disconnect(_)
                    | ConfirmAction::CloseTabs(..)
            ) {
                "Keep working"
            } else {
                "Cancel"
            };
            KitDialog::new("confirm", conf.title.clone())
                .open(true)
                .fit()
                .width(440.0)
                .description(conf.body.clone())
                .child(footer(k, cancel, ok))
                .on_close(|s: &mut App| dismiss(s))
                .build(k, layer);
        }
        Dialog::FirstClose { title, body } => {
            let buttons = row()
                .w_full()
                .px(16.0)
                .pb(16.0)
                .pt(6.0)
                .gap(8.0)
                .justify_end()
                .child(
                    Button::new("Quit DBCrust")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Regular)
                        .on_press(|s: &mut App, tx: &mut Tx| crate::lifecycle::quit_chosen(s, tx))
                        .build(k),
                )
                .child(
                    Button::new("Keep running")
                        .variant(ButtonVariant::Submit)
                        .control_size(ControlSize::Regular)
                        .on_press(|s: &mut App| crate::lifecycle::keep_running_chosen(s))
                        .build(k),
                );
            KitDialog::new("first-close", title.clone())
                .open(true)
                .fit()
                .width(460.0)
                .description(body.clone())
                .child(buttons)
                // Esc keeps the window; the next close asks again.
                .on_close(|s: &mut App| dismiss(s))
                .build(k, layer);
        }
        Dialog::SaveSession { conn, name, error } => {
            let endpoint = s
                .conn(*conn)
                .map(|l| l.summary.target())
                .unwrap_or_default();
            let mut body = col()
                .w_full()
                .px(16.0)
                .gap(8.0)
                .child(
                    TextInput::new(name)
                        .width(None)
                        .placeholder("Session name")
                        .label("Session name")
                        .on_edit(|s: &mut App| dialog_edit(s))
                        .on_submit(|s: &mut App, _tx: &mut Tx| submit_session(s))
                        .build(k),
                )
                .child(
                    text(format!(
                        "Reconnect to {endpoint} from the Connections page, without the password."
                    ))
                    .font(k.ty.text_small)
                    .color(c.text_muted)
                    .wrap(),
                );
            if let Some(e) = error {
                body = body.child(text(e.clone()).font(k.ty.text_small).color(c.danger.fg));
            }
            let ok = Button::new("Save session")
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut App| submit_session(s))
                .build(k);
            KitDialog::new("save-session", "Save connection as session")
                .open(true)
                .fit()
                .width(440.0)
                .child(body)
                .child(footer(k, "Cancel", ok))
                .on_close(|s: &mut App| s.dialog = None)
                .build(k, layer);
        }
        Dialog::SaveQuery {
            name,
            engine,
            global,
            error,
            ..
        } => {
            let mut body = col().w_full().px(16.0).gap(10.0).child(
                TextInput::new(name)
                    .width(None)
                    .placeholder("monthly_revenue")
                    .label("Name")
                    .on_edit(|s: &mut App| dialog_edit(s))
                    .on_submit(|s: &mut App, _tx: &mut Tx| submit_query(s))
                    .build(k),
            );
            if let Some(e) = engine {
                let labels = [
                    format!("{} connections", e.display_name()),
                    "Every connection".to_string(),
                ];
                body = body.child(
                    row()
                        .gap(10.0)
                        .center_y()
                        .child(
                            text("Available on")
                                .font(k.ty.text_small)
                                .color(c.text_muted),
                        )
                        .child(
                            SegmentedControl::new(&labels, Some(if *global { 1 } else { 0 }))
                                .label("Scope")
                                .fit()
                                .on_pick(|s: &mut App, i, _tx: &mut Tx| {
                                    if let Some(Dialog::SaveQuery { global, .. }) =
                                        s.dialog.as_mut()
                                    {
                                        *global = i == 1;
                                    }
                                })
                                .build(k),
                        ),
                );
            }
            body = body.child(text("Saved queries are shared with the command line (\\n name). Use $1, $2 for parameters.").font(k.ty.text_small).color(c.text_muted).wrap());
            if let Some(e) = error {
                body = body.child(
                    text(e.clone())
                        .font(k.ty.text_small)
                        .color(c.danger.fg)
                        .wrap(),
                );
            }
            let ok = Button::new("Save query")
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Regular)
                .icon(&icons::BOOKMARK)
                .on_press(|s: &mut App| submit_query(s))
                .build(k);
            KitDialog::new("save-query", "Save query")
                .open(true)
                .fit()
                .width(460.0)
                .child(body)
                .child(footer(k, "Cancel", ok))
                .on_close(|s: &mut App| s.dialog = None)
                .build(k, layer);
        }
        Dialog::OpenDatabase {
            conn,
            filter,
            list,
            current,
        } => {
            let conn = *conn;
            let q = filter.text.trim().to_lowercase();
            let mut rows = col().w_full().gap(1.0);
            let mut footer_text = String::new();
            match list {
                None => {
                    rows = rows.child(
                        row()
                            .gap(8.0)
                            .center_y()
                            .padding(12.0)
                            .child(Spinner::new().size(14.0).build(k))
                            .child(
                                text("Listing databases…")
                                    .font(k.ty.text_small)
                                    .color(c.text_muted),
                            ),
                    )
                }
                Some(Err(e)) => {
                    rows = rows.child(
                        text(e.clone())
                            .font(k.ty.text_small)
                            .color(c.danger.fg)
                            .wrap()
                            .padding(12.0),
                    )
                }
                Some(Ok(dbs)) => {
                    let shown: Vec<&String> = dbs
                        .iter()
                        .filter(|d| q.is_empty() || d.to_lowercase().contains(&q))
                        .collect();
                    for d in shown.iter().take(200) {
                        let name = (*d).clone();
                        let is_current = *d == current;
                        rows = rows.child(
                            row()
                                .w_full()
                                .h(32.0)
                                .px(10.0)
                                .gap(8.0)
                                .radius(6.0)
                                .center_y()
                                .cursor(Cursor::Pointer)
                                .hover(c.hover)
                                .child(icon(&icons::DATABASE, 13.0).color(c.icon_muted))
                                .child(
                                    text(name.clone())
                                        .font(rune::TextStyle {
                                            size: 12.5,
                                            ..k.ty.mono
                                        })
                                        .color(c.text_base)
                                        .grow(1.0),
                                )
                                .child(if is_current {
                                    text("current").font(k.ty.text_xsmall).color(c.text_faint)
                                } else {
                                    el()
                                })
                                .on_press(move |s: &mut App| {
                                    s.dialog = None;
                                    crate::conns::open_database(s, conn, name.clone());
                                }),
                        );
                    }
                    footer_text = match (shown.len(), dbs.len()) {
                        (0, _) => "No database matches".into(),
                        (n, _) if n > 200 => format!("{} more — type to narrow the list", n - 200),
                        (_, total) => format!("{total} databases on this server"),
                    };
                }
            }
            let body = col()
                .w_full()
                .px(16.0)
                .pb(14.0)
                .gap(10.0)
                .child(
                    TextInput::new(filter)
                        .width(None)
                        .placeholder("Filter databases")
                        .leading_icon(&icons::SEARCH)
                        .on_edit(|s: &mut App| dialog_edit(s))
                        .build(k),
                )
                .child(
                    col()
                        .w_full()
                        .max_h(320.0)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .child(rows),
                )
                .child(text(footer_text).font(k.ty.text_small).color(c.text_faint));
            KitDialog::new("open-database", "Open database")
                .open(true)
                .fit()
                .width(440.0)
                .child(body)
                .on_close(|s: &mut App| s.dialog = None)
                .build(k, layer);
        }
        Dialog::Secrets(d) => crate::secrets::view(d, k, layer),
        Dialog::About => {
            let body = col()
                .w_full()
                .px(24.0)
                .pb(20.0)
                .gap(10.0)
                .items_center()
                .child(row().size(56.0, 56.0).radius(14.0).fill(rune_theme_opencode::brand(k.dark)).center().child(icon(&icons::DATABASE, 28.0).color(rune::Color::WHITE)))
                .child(text("DBCrust").font(crate::theme::ty::PAGE_TITLE).color(c.text_base))
                .child(text(format!("Version {}", env!("CARGO_PKG_VERSION"))).font(k.ty.ui).color(c.text_muted))
                .child(text("A fast database workbench for PostgreSQL, MySQL, SQLite, ClickHouse, MongoDB and more.").font(k.ty.text_small).color(c.text_muted).wrap().align(rune::Align::Center))
                .child(text("MIT license · Built with Rune").font(k.ty.text_small).color(c.text_faint))
                .child(
                    row()
                        .gap(8.0)
                        .mt(6.0)
                        .child(Button::new("Documentation").variant(ButtonVariant::Outline).control_size(ControlSize::Small).icon(&icons::BOOK).on_press(|_: &mut App, tx: &mut Tx| { let _ = tx.open_url(crate::lifecycle::DOCS_URL); }).build(k))
                        .child(Button::new("GitHub").variant(ButtonVariant::Outline).control_size(ControlSize::Small).icon(&icons::EXTERNAL).on_press(|_: &mut App, tx: &mut Tx| { let _ = tx.open_url(crate::lifecycle::GITHUB_URL); }).build(k)),
                );
            KitDialog::new("about", "About DBCrust")
                .open(true)
                .fit()
                .width(420.0)
                .child(body)
                .on_close(|s: &mut App| s.dialog = None)
                .build(k, layer);
        }
    }
}
