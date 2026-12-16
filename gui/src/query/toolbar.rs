//! The bar above the editor: which connection the tab runs on, Run /
//! Cancel, Run all, Explain, and the tab's saved queries, history and file.

use super::QueryTab;
use crate::app::App;
use crate::commands::Command;
use crate::icons;
use crate::menus::{self, Entry};
use crate::widgets;
use dbcrust_gui_core::TabId;
use dbcrust_gui_core::dbcrust_core::named_query::Signature;
use dbcrust_gui_core::history::preview_sql;
use rune::{Cx, El, Tx, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};

pub fn view(
    s: &App,
    tab: TabId,
    q: &QueryTab,
    k: &Kit,
    cx: &mut Cx<App>,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let narrow = cx.layout_size("query-bar").is_some_and(|[w, _]| w < 760.0);
    let mut bar = row()
        .key("query-bar")
        .w_full()
        .h(44.0)
        .px(10.0)
        .gap(6.0)
        .center_y();
    bar = bar.child(connection_picker(s, tab, q, k, layer));
    if let Some(live) = q.conn.and_then(|id| s.conn(id)) {
        if let Some(env) = &live.env {
            bar = bar.child(widgets::env_tag(k, env));
        }
        if live.summary.read_only {
            bar = bar.child(widgets::read_only_chip(k));
        }
    }
    if let Some(super::SaveTarget::Saved { name, .. }) = &q.target {
        bar = bar.child(widgets::editing_chip(k, name));
    }
    bar = bar.child(el().grow(1.0));

    // Run / Cancel, then Run all and Explain.
    let target = super::run::target(s, q);
    if let Some(r) = &q.running {
        bar = bar.child(
            Button::new(if r.cancel_requested {
                "Cancelling…"
            } else {
                "Cancel"
            })
            .variant(ButtonVariant::Danger)
            .control_size(ControlSize::Regular)
            .icon(&icons::STOP)
            .disabled(r.cancel_requested)
            .shortcut(Command::CancelQuery.shortcut().unwrap_or_default())
            .on_press(move |s: &mut App| super::run::cancel(s, tab))
            .build(k),
        );
    } else {
        if let Some(detail) = &target.detail {
            bar = bar.child(
                text(detail.clone())
                    .font(k.ty.text_small)
                    .color(c.text_faint)
                    .mr(2.0),
            );
        }
        let help = if q.conn.is_none() {
            "Choose a connection to run queries".to_string()
        } else if q.text().trim().is_empty() {
            "Write a statement to run".into()
        } else {
            target.label.to_string()
        };
        bar = bar.child(
            Button::new(target.label)
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Regular)
                .icon(&icons::PLAY)
                .disabled(!target.enabled)
                .help(help)
                .shortcut(Command::RunStatement.shortcut().unwrap_or_default())
                .on_press(move |s: &mut App, tx: &mut Tx| super::run::run_current(s, tab, tx))
                .build(k)
                .key("run"),
        );
    }
    let idle = q.running.is_none() && q.conn.is_some() && !q.text().trim().is_empty();
    if !narrow {
        bar = bar.child(
            Button::new("Run all")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Regular)
                .icon(&icons::PLAY_ALL)
                .disabled(!idle)
                .help("Run every statement of the selection (or the editor), stopping at the first error")
                .shortcut(Command::RunAll.shortcut().unwrap_or_default())
                .on_press(move |s: &mut App, tx: &mut Tx| super::run::run_all(s, tab, tx))
                .build(k),
        );
    }
    bar = bar.child(explain_menu(s, tab, q, idle, narrow, k, layer));
    bar = bar.child(widgets::vrule(k, 18.0).mx(4.0));
    bar = bar.child(saved_menu(s, tab, q, k, layer));
    bar = bar.child(history_menu(s, tab, k, layer));
    bar = bar.child(save_button(tab, q, k));
    bar = bar.child(more_menu(s, tab, k, layer));
    bar
}

fn connection_picker(s: &App, tab: TabId, q: &QueryTab, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let id = format!("conn-picker:{}", tab.as_u64());
    let live = q.conn.and_then(|id| s.conn(id));
    let face = match live {
        Some(l) => row()
            .gap(8.0)
            .center_y()
            .child(widgets::accent_dot(k, l.accent, 7.0))
            .child(widgets::engine_badge(k, &l.summary.db_type, 18.0))
            .child(
                text(l.summary.label.clone())
                    .font(k.ty.ui_medium)
                    .color(c.text_base)
                    .truncate()
                    .max_w(220.0),
            ),
        None => row()
            .gap(8.0)
            .center_y()
            .child(icon(&icons::UNPLUG, 14.0).color(c.warning.icon))
            .child(
                text("Choose a connection")
                    .font(k.ty.ui_medium)
                    .color(c.warning.fg),
            ),
    };
    let help = match live {
        Some(l) => format!(
            "This tab runs on “{}” ({}) · {}. Click to run it on another connection.",
            l.summary.label,
            l.summary.type_name(),
            l.summary.target()
        ),
        None => "Choose the connection this tab runs on".to_string(),
    };
    let trigger = row()
        .key("picker")
        .role("button")
        .label("Connection")
        .h(30.0)
        .pl(8.0)
        .pr(6.0)
        .gap(6.0)
        .radius(7.0)
        .center_y()
        .cursor(rune::Cursor::Pointer)
        .hover(c.hover)
        .help(help)
        .child(face)
        .child(icon(&icons::CHEVRONS_UP_DOWN, 12.0).color(c.icon_faint))
        .on_press({
            let id = id.clone();
            move |s: &mut App| s.toggle_menu(&id)
        });
    let current = q.conn;
    let busy = q.is_running();
    let conns: Vec<_> = s
        .conns
        .iter()
        .map(|l| {
            (
                l.id,
                l.summary.label.clone(),
                l.summary.target(),
                l.summary.read_only,
                l.accent,
            )
        })
        .collect();
    let dark = k.dark;
    menus::dropdown(
        s,
        k,
        &id,
        trigger,
        move || {
            let mut entries: Vec<Entry> = Vec::new();
            if conns.is_empty() {
                entries.push(Entry::Label("No open connections".into()));
            } else if busy {
                entries.push(Entry::Label(
                    "Cancel the running statement to switch".into(),
                ));
            } else {
                entries.push(Entry::Label("Run this tab on".into()));
            }
            for (cid, label, target, ro, accent) in conns {
                let mut item = menus::item(
                    if ro {
                        format!("{label}  ·  read-only")
                    } else {
                        label
                    },
                    move |s, _| {
                        let key = s
                            .conns
                            .iter()
                            .find(|c| c.id == cid)
                            .map(|c| c.summary.display_url.clone());
                        let switched = s
                            .query_mut(tab)
                            .is_some_and(|q| q.switch_connection(cid, key));
                        if switched {
                            crate::conns::set_active(s, cid);
                        }
                    },
                )
                .lead(
                    el().size(7.0, 7.0)
                        .radius(3.5)
                        .fill(crate::theme::accent(accent, dark)),
                )
                .shortcut(target)
                .disabled(busy)
                .checked(current == Some(cid));
                if current == Some(cid) {
                    item = item.checked(true);
                }
                entries.push(item.into());
            }
            entries.push(Entry::Separator);
            entries.push(menus::command(Command::NewConnection, true).into());
            entries
        },
        380.0,
        layer,
    )
}

fn explain_menu(
    s: &App,
    tab: TabId,
    q: &QueryTab,
    idle: bool,
    narrow: bool,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let id = format!("explain:{}", tab.as_u64());
    let analyze_ok = q
        .conn
        .and_then(|c| s.conn(c))
        .is_some_and(|l| l.summary.supports_explain_analyze());
    let trigger = Button::new(if narrow { "" } else { "Explain" })
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Regular)
        .icon(&icons::PLAN)
        .disabled(!idle)
        .help("Show the query plan")
        .shortcut(Command::ExplainStatement.shortcut().unwrap_or_default())
        .on_press({
            let id = id.clone();
            move |s: &mut App| s.toggle_menu(&id)
        })
        .build(k)
        .key("explain-button");
    menus::dropdown(
        s,
        k,
        &id,
        trigger,
        move || {
            vec![
                menus::command(Command::ExplainStatement, true).into(),
                menus::item(
                    if analyze_ok {
                        "Explain analyze (runs the statement)"
                    } else {
                        "Explain analyze (PostgreSQL only)"
                    },
                    move |s, tx| super::run::explain(s, tab, true, tx),
                )
                .icon(&icons::GAUGE)
                .shortcut(Command::ExplainAnalyze.shortcut().unwrap_or_default())
                .disabled(!analyze_ok)
                .into(),
            ]
        },
        260.0,
        layer,
    )
}

fn saved_menu(s: &App, tab: TabId, q: &QueryTab, k: &Kit, layer: &mut Vec<El>) -> El {
    let id = format!("saved:{}", tab.as_u64());
    let trigger = widgets::icon_button(k, &icons::BOOKMARK, "Saved queries", {
        let id = id.clone();
        move |s: &mut App, _| s.toggle_menu(&id)
    })
    .key("saved-button");
    let open = s.menu_open(&id);
    let queries = if open {
        super::callable(s, q)
    } else {
        Default::default()
    };
    menus::dropdown(
        s,
        k,
        &id,
        trigger,
        move || {
            let mut entries: Vec<Entry> = Vec::new();
            if queries.is_empty() {
                entries.push(Entry::Label(
                    "No saved queries yet — Save keeps the current query here".into(),
                ));
            } else {
                entries.push(Entry::Label("Saved queries · click to insert".into()));
            }
            for nq in queries.iter().take(40) {
                let key = nq.key.clone();
                let hint = Signature::of(&nq.query).hint();
                let mut item = menus::item(nq.name.clone(), move |s, _| {
                    crate::files::use_saved_query(s, tab, &key)
                })
                .description(preview_sql(&nq.query, 60));
                if !hint.is_empty() {
                    item = item.badge(hint);
                }
                entries.push(item.into());
            }
            entries.push(Entry::Separator);
            entries.push(menus::command(Command::ManageSavedQueries, true).into());
            entries
        },
        360.0,
        layer,
    )
}

fn history_menu(s: &App, tab: TabId, k: &Kit, layer: &mut Vec<El>) -> El {
    let id = format!("history:{}", tab.as_u64());
    let trigger = widgets::icon_button(k, &icons::HISTORY, "History", {
        let id = id.clone();
        move |s: &mut App, _| s.toggle_menu(&id)
    })
    .key("history-button");
    let open = s.menu_open(&id);
    let entries_data = if open {
        s.history.recent(60)
    } else {
        Vec::new()
    };
    menus::dropdown(
        s,
        k,
        &id,
        trigger,
        move || {
            let mut entries: Vec<Entry> = Vec::new();
            if entries_data.is_empty() {
                entries.push(Entry::Label("Nothing run yet".into()));
            } else {
                entries.push(Entry::Label("Recent statements · click to load".into()));
            }
            let now = chrono::Local::now();
            for h in entries_data {
                let sql = h.sql.clone();
                let mut detail = format!(
                    "{} · {}",
                    h.age_label(now),
                    dbcrust_gui_core::history::format_duration(h.elapsed)
                );
                if let Some(rows) = h.rows {
                    detail.push_str(&format!(" · {rows} rows"));
                }
                let glyph = match &h.outcome {
                    dbcrust_gui_core::history::HistoryOutcome::Ok => &icons::CIRCLE_CHECK,
                    dbcrust_gui_core::history::HistoryOutcome::Error(_) => &icons::CIRCLE_X,
                    dbcrust_gui_core::history::HistoryOutcome::Cancelled => &icons::BAN,
                };
                entries.push(
                    menus::icon_item(glyph, h.preview(60), move |s, _| {
                        if let Some(q) = s.query_mut(tab) {
                            q.set_text(sql.clone());
                        }
                    })
                    .badge(detail)
                    .into(),
                );
            }
            entries
        },
        420.0,
        layer,
    )
}

fn save_button(tab: TabId, q: &QueryTab, k: &Kit) -> El {
    let help = match &q.target {
        Some(super::SaveTarget::File(p)) => format!("Save to {}", p.display()),
        Some(super::SaveTarget::Saved { name, .. }) => format!("Save to the saved query “{name}”"),
        None => "Save this query…".into(),
    };
    let _ = tab;
    rune_kit::IconButton::new(&icons::SAVE)
        .variant(rune_kit::IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label(help.clone())
        .help(help)
        .shortcut(Command::SaveQuery.shortcut().unwrap_or_default())
        .disabled(q.text().trim().is_empty() && q.target.is_none())
        .on_press(move |s: &mut App, tx: &mut Tx| crate::files::save(s, tx))
        .build(k)
}

fn more_menu(s: &App, tab: TabId, k: &Kit, layer: &mut Vec<El>) -> El {
    let id = format!("more:{}", tab.as_u64());
    let trigger = widgets::icon_button(k, &icons::MORE, "More", {
        let id = id.clone();
        move |s: &mut App, _| s.toggle_menu(&id)
    })
    .key("more-button");
    menus::dropdown(
        s,
        k,
        &id,
        trigger,
        move || {
            vec![
                menus::command(Command::FormatSql, true).into(),
                Entry::Separator,
                menus::command(Command::OpenSqlFile, true).into(),
                menus::command(Command::SaveQueryAs, true).into(),
                menus::item("Save to a .sql file…", move |s, tx| {
                    crate::files::save_to_file(s, tab, tx)
                })
                .icon(&icons::FILE_TEXT)
                .into(),
                Entry::Separator,
                menus::command(Command::RenameTab, true).into(),
            ]
        },
        240.0,
        layer,
    )
}
