//! The results panel under the editor: the result grids of the last run
//! (one tab per statement that returned rows), its plan, or its error —
//! honest about LIMITs DBCrust added, stale results and local sorting.

use super::{Failure, Outcome, Output, QueryTab, RunKind, grid};
use crate::app::App;
use crate::icons;
use crate::menus::{self, Entry};
use crate::theme;
use crate::widgets;
use crate::writes::Written;
use dbcrust_gui_core::export::{self, ExportFormat};
use dbcrust_gui_core::history::format_duration;
use dbcrust_gui_core::types::ResultSet;
use dbcrust_gui_core::{GuiError, TabId};
use grid::Host;
use rune::{Cx, El, FileDialogOptions, Icon, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Spinner};
use std::sync::Arc;

pub fn view(
    s: &App,
    tab: TabId,
    q: &QueryTab,
    k: &Kit,
    _cx: &mut Cx<App>,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let surf = theme::surfaces(k);
    let body: El = match (&q.output, &q.running) {
        (Output::Nothing, Some(r)) => running_state(s, tab, r, k),
        (Output::Nothing, None) => idle_state(s, q, k),
        (Output::Failed(f), _) => failure_page(s, tab, f, k),
        (Output::Plan(raw), _) => col()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(stale_banner(s, q, k, "plan"))
            .child(super::explain::view(s, tab, raw, k, layer)),
        (
            Output::Results {
                outcomes,
                failure,
                shown,
                total_elapsed,
            },
            _,
        ) => results_body(
            s,
            tab,
            q,
            outcomes,
            failure.as_ref(),
            *shown,
            *total_elapsed,
            k,
            layer,
        ),
    };
    let mut panel = col()
        .key("results")
        .w_full()
        .grow(1.0)
        .min_h(super::editor::MIN_RESULTS)
        .fill(surf.panel);
    if let Some(f) = &q.failed {
        panel = panel.child(failure_banner(tab, f, Kept::Previous, k));
    }
    panel = panel.child(body);
    // A run over previous output: keep it on screen, dimmed, under a bar.
    if let (Some(r), false) = (&q.running, matches!(q.output, Output::Nothing)) {
        panel = col()
            .key("results-running")
            .w_full()
            .grow(1.0)
            .min_h(super::editor::MIN_RESULTS)
            .fill(surf.panel)
            .child(running_bar(s, tab, r, k))
            .child(
                col()
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .opacity(0.5)
                    .inert()
                    .child(panel),
            );
    }
    let _ = c;
    panel
}

fn elapsed(r: &super::Running) -> String {
    format_duration(r.started.elapsed())
}

fn cancel_button(tab: TabId, r: &super::Running, k: &Kit) -> El {
    let label = if r.cancel_requested {
        "Cancelling…"
    } else {
        "Cancel"
    };
    Button::new(label)
        .variant(ButtonVariant::Danger)
        .control_size(ControlSize::Small)
        .icon(&icons::STOP)
        .disabled(r.cancel_requested)
        .help(
            crate::commands::Command::CancelQuery
                .shortcut()
                .unwrap_or_default(),
        )
        .on_press(move |s: &mut App| super::run::cancel(s, tab))
        .build(k)
}

fn running_text(r: &super::Running) -> String {
    match r.kind {
        RunKind::Explain { analyze: true } => format!("Analyzing the plan… {}", elapsed(r)),
        RunKind::Explain { analyze: false } => format!("Planning… {}", elapsed(r)),
        RunKind::Statements if r.total > 1 => format!(
            "Running statement {} of {}… {}",
            (r.done + 1).min(r.total),
            r.total,
            elapsed(r)
        ),
        RunKind::Statements => format!("Running… {}", elapsed(r)),
    }
}

fn running_state(_s: &App, tab: TabId, r: &super::Running, k: &Kit) -> El {
    col()
        .w_full()
        .grow(1.0)
        .center()
        .gap(14.0)
        .child(Spinner::new().size(20.0).build(k))
        .child(
            text(running_text(r))
                .font(k.ty.ui.features("'tnum' 1"))
                .color(k.c.text_muted),
        )
        .child(cancel_button(tab, r, k))
}

fn running_bar(_s: &App, tab: TabId, r: &super::Running, k: &Kit) -> El {
    row()
        .key("running-bar")
        .w_full()
        .h(36.0)
        .px(12.0)
        .gap(10.0)
        .center_y()
        .fill(k.c.layer_01)
        .child(Spinner::new().size(14.0).build(k))
        .child(
            text(running_text(r))
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .grow(1.0),
        )
        .child(cancel_button(tab, r, k))
}

fn idle_state(s: &App, q: &QueryTab, k: &Kit) -> El {
    let c = &k.c;
    use crate::commands::Command;
    let hint = |cmd: Command, what: &str| {
        let caps = cmd.chords().first().map(|ch| ch.caps()).unwrap_or_default();
        let caps: Vec<&str> = caps.iter().map(String::as_str).collect();
        row()
            .gap(10.0)
            .center_y()
            .child(row().w(96.0).justify_end().child(widgets::keys(k, &caps)))
            .child(text(what.to_string()).font(k.ty.ui).color(c.text_muted))
    };
    if q.conn.is_none() {
        let body = if s.conns.is_empty() {
            "Open a connection, then this tab can run its SQL there."
        } else {
            "Pick one of the open connections in the toolbar to run this SQL."
        };
        return widgets::empty_state(k, &icons::UNPLUG, "This tab has no connection", body, None);
    }
    col()
        .w_full()
        .grow(1.0)
        .center()
        .gap(10.0)
        .child(
            text("Results appear here")
                .font(k.ty.body_medium)
                .color(c.text_base)
                .mb(6.0),
        )
        .child(hint(
            Command::RunStatement,
            "Run the statement under the cursor",
        ))
        .child(hint(Command::RunAll, "Run every statement"))
        .child(hint(Command::ExplainStatement, "Explain its plan"))
        .child(hint(Command::CommandPalette, "Everything else"))
}

/// How an error reads: a title, an explanation, and how loud it is.
pub struct ErrorCopy {
    pub title: String,
    pub note: Option<&'static str>,
    pub icon: &'static Icon,
    pub tone: Tone,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Failure,
    Blocked,
    Notice,
}

pub fn error_copy(e: &GuiError) -> ErrorCopy {
    match e {
        GuiError::Query(_) => ErrorCopy {
            title: "Query failed".into(),
            note: None,
            icon: &icons::CIRCLE_X,
            tone: Tone::Failure,
        },
        GuiError::ReadOnly(_) => ErrorCopy {
            title: "Blocked by read-only mode".into(),
            note: Some(
                "Turn off read-only mode for this connection to run statements that change data.",
            ),
            icon: &icons::BAN,
            tone: Tone::Blocked,
        },
        GuiError::Cancelled { abandoned: false } => ErrorCopy {
            title: "Statement cancelled".into(),
            note: None,
            icon: &icons::INFO,
            tone: Tone::Notice,
        },
        GuiError::Cancelled { abandoned: true } => ErrorCopy {
            title: "Stopped waiting — the server may still finish the statement".into(),
            note: Some(
                "This database cannot cancel a running statement; DBCrust stopped waiting for it.",
            ),
            icon: &icons::INFO,
            tone: Tone::Notice,
        },
        GuiError::Disconnected => ErrorCopy {
            title: "Connection closed".into(),
            note: Some("Choose a connection for this tab to run the statement again."),
            icon: &icons::UNPLUG,
            tone: Tone::Blocked,
        },
        GuiError::Connection(_) => ErrorCopy {
            title: "Connection failed".into(),
            note: None,
            icon: &icons::CIRCLE_X,
            tone: Tone::Failure,
        },
        GuiError::SavedQuery(_) => ErrorCopy {
            title: "Saved query not run".into(),
            note: None,
            icon: &icons::BOOKMARK,
            tone: Tone::Blocked,
        },
        GuiError::Unsupported(_) => ErrorCopy {
            title: "Not available for this database".into(),
            note: None,
            icon: &icons::BAN,
            tone: Tone::Blocked,
        },
        GuiError::Storage(_) | GuiError::Docker(_) | GuiError::Vault(_) => ErrorCopy {
            title: "Something went wrong".into(),
            note: None,
            icon: &icons::CIRCLE_X,
            tone: Tone::Failure,
        },
    }
}

fn tone_colors(k: &Kit, tone: Tone) -> (rune::Color, rune::Color, rune::Color) {
    let c = &k.c;
    match tone {
        Tone::Failure => (c.danger.icon, c.danger.bg, c.danger.fg),
        Tone::Blocked => (c.warning.icon, c.warning.bg, c.warning.fg),
        Tone::Notice => (c.icon_muted, c.layer_01, c.text_base),
    }
}

fn preview_sql(sql: &str, lines: usize) -> String {
    let mut out: Vec<&str> = sql.trim().lines().take(lines).collect();
    if sql.trim().lines().count() > lines {
        out.push("…");
    }
    out.join("\n")
}

/// A tab bound to a saved query that has parameters runs it as written: the
/// error is likely `$1` itself, so say how to run it with values.
fn bound_note(s: &App, tab: TabId, f: &Failure) -> Option<String> {
    use dbcrust_gui_core::dbcrust_core::named_query::{Signature, is_callable_name};
    if !matches!(f.error, GuiError::Query(_)) {
        return None;
    }
    let q = s.query(tab)?;
    let super::SaveTarget::Saved { name, key } = q.target.as_ref()? else {
        return None;
    };
    let signature = Signature::of(q.saved_text.as_deref()?);
    if !signature.has_parameters() {
        return None;
    }
    // Calling by name works only for a name that reads as a call and that
    // this connection resolves to this very query.
    let callable = super::callable(s, q);
    let by_name = is_callable_name(name) && callable.iter().any(|c| &c.key == key);
    Some(if by_name {
        format!(
            "This tab runs the saved query as written. To run it with values, call it by name: {name} {}",
            signature.hint()
        )
    } else {
        "This tab runs the saved query as written, with its parameters unfilled. Write values in their place to run it here.".to_string()
    })
}

fn failure_page(s: &App, tab: TabId, f: &Failure, k: &Kit) -> El {
    let c = &k.c;
    let copy = error_copy(&f.error);
    let (ink, fill, _) = tone_colors(k, copy.tone);
    let message = f.error.to_string();
    let mut card = col().key("error").w_full().max_w(760.0).gap(12.0).child(
        row()
            .gap(10.0)
            .center_y()
            .child(icon(copy.icon, 18.0).color(ink))
            .child(
                text(copy.title.clone())
                    .font(k.ty.body_medium)
                    .color(c.text_base),
            ),
    );
    if let Some(note) = copy.note {
        card = card.child(text(note).font(k.ty.ui).color(c.text_muted).wrap());
    }
    if let Some(note) = bound_note(s, tab, f) {
        card = card.child(text(note).font(k.ty.ui).color(c.text_muted).wrap());
    }
    let show_message = !matches!(f.error, GuiError::Cancelled { .. } | GuiError::Disconnected);
    if show_message {
        card = card.child(
            row()
                .w_full()
                .radius(8.0)
                .fill(fill)
                .clip_rounded(8.0)
                .child(el().w(3.0).h_full().fill(ink))
                .child(
                    text(message.clone())
                        .font(TextStyle {
                            size: 12.5,
                            line_height: 19.0,
                            ..k.ty.mono
                        })
                        .color(c.text_base)
                        .wrap()
                        .selectable(true)
                        .selection_color(k.selection())
                        .padding(12.0)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                ),
        );
    }
    if !f.sql.trim().is_empty() {
        card = card.child(
            col()
                .gap(6.0)
                .child(widgets::eyebrow(
                    k,
                    &match &f.saved {
                        Some(name) => format!("Statement · saved query “{name}”"),
                        None => "Statement".to_string(),
                    },
                    None,
                ))
                .child(
                    text(preview_sql(&f.sql, 12))
                        .font(TextStyle {
                            size: 12.0,
                            line_height: 18.0,
                            ..k.ty.mono
                        })
                        .color(c.text_muted)
                        .selectable(true)
                        .wrap(),
                ),
        );
    }
    if copy.tone != Tone::Notice {
        let text_to_copy = message;
        card = card.child(
            row().gap(8.0).child(
                Button::new("Copy error")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Small)
                    .icon(&icons::COPY)
                    .on_press(move |s: &mut App, tx: &mut Tx| {
                        tx.copy(text_to_copy.clone());
                        s.notices.copied("Copied the error");
                    })
                    .build(k),
            ),
        );
    }
    let _ = tab;
    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .child(col().w_full().padding(24.0).child(card))
}

fn stale_banner(_s: &App, q: &QueryTab, k: &Kit, what: &str) -> El {
    if !q.is_stale() || q.is_running() {
        return el();
    }
    let c = &k.c;
    let reason = match &q.ran {
        Some((_, conn)) if *conn != q.conn => "The connection changed after this ran.",
        _ => "The SQL was edited after this ran.",
    };
    row()
        .key("stale")
        .w_full()
        .h(30.0)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .fill(c.layer_01)
        .child(icon(&icons::CLOCK, 13.0).color(c.icon_muted))
        .child(
            text(format!(
                "Results from the previous run · {reason} Run again to refresh the {what}."
            ))
            .font(k.ty.text_small)
            .color(c.text_muted)
            .truncate(),
        )
}

/// What is shown under a failure's banner.
#[derive(Clone, Copy)]
enum Kept {
    /// The results of the run before: this one produced nothing.
    Previous,
    /// This many statements of the batch completed.
    Completed(usize),
}

fn failure_banner(tab: TabId, f: &Failure, kept: Kept, k: &Kit) -> El {
    let c = &k.c;
    let copy = error_copy(&f.error);
    let (ink, fill, _) = tone_colors(k, copy.tone);
    let note = match kept {
        Kept::Previous => "Showing the previous results".to_string(),
        Kept::Completed(1) => "Showing the results of the statement that completed".to_string(),
        Kept::Completed(n) => format!("Showing the results of the {n} statements that completed"),
    };
    let message = f.error.to_string();
    let to_copy = message.clone();
    row()
        .key("failure-banner")
        .w_full()
        .px(12.0)
        .py(8.0)
        .gap(10.0)
        .items_start()
        .fill(fill)
        .child(icon(copy.icon, 15.0).color(ink).mt(2.0))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(format!("{} · {note}", copy.title))
                        .font(k.ty.text_small_medium)
                        .color(c.text_base)
                        .truncate(),
                )
                .child(
                    text(message)
                        .font(TextStyle {
                            size: 12.0,
                            line_height: 17.0,
                            ..k.ty.mono
                        })
                        .color(c.text_muted)
                        .max_lines(3)
                        .wrap(),
                ),
        )
        .child(
            Button::new("Copy error")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App, tx: &mut Tx| {
                    tx.copy(to_copy.clone());
                    s.notices.copied("Copied the error");
                })
                .build(k),
        )
        .child(widgets::icon_button(
            k,
            &icons::X,
            "Dismiss",
            move |s: &mut App, _| {
                let Some(q) = s.query_mut(tab) else { return };
                match (kept, &mut q.output) {
                    (Kept::Previous, _) => q.failed = None,
                    (_, Output::Results { failure, .. }) => *failure = None,
                    _ => {}
                }
            },
        ))
}

#[allow(clippy::too_many_arguments)]
fn results_body(
    s: &App,
    tab: TabId,
    q: &QueryTab,
    outcomes: &[Outcome],
    failure: Option<&Failure>,
    shown: usize,
    total: std::time::Duration,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let surf = theme::surfaces(k);
    let current = outcomes.get(shown);
    let mut bar = row()
        .key("results-bar")
        .w_full()
        .h(38.0)
        .px(8.0)
        .gap(4.0)
        .center_y()
        .fill(surf.panel);
    // One tab per statement, when there are several.
    if outcomes.len() > 1 {
        let mut tabs = row().gap(2.0).center_y().shrink().min_w(0.0).clip_soft(0.0);
        for (i, o) in outcomes.iter().enumerate() {
            let label = match o {
                Outcome::Rows(rs) => format!("{} · {} rows", i + 1, rs.row_count()),
                Outcome::Done { .. } => format!("{} · ok", i + 1),
            };
            let active = i == shown;
            let sql = match o {
                Outcome::Rows(rs) => rs.sql.clone(),
                Outcome::Done { sql, .. } => sql.clone(),
            };
            tabs = tabs.child(
                row()
                    .key(format!("set{i}"))
                    .h(26.0)
                    .px(10.0)
                    .radius(6.0)
                    .center_y()
                    .fill(if active {
                        c.layer_02
                    } else {
                        rune::Color::TRANSPARENT
                    })
                    .hover(c.hover)
                    .cursor(rune::Cursor::Pointer)
                    .help(dbcrust_gui_core::history::preview_sql(&sql, 120))
                    .child(
                        text(label)
                            .font(if active {
                                k.ty.text_small_medium
                            } else {
                                k.ty.text_small
                            })
                            .color(if active { c.text_base } else { c.text_muted }),
                    )
                    .on_press(move |s: &mut App| show_set(s, tab, i)),
            );
        }
        bar = bar.child(tabs).child(widgets::vrule(k, 16.0).mx(6.0));
    }
    let stats = match current {
        Some(Outcome::Rows(rs)) => {
            let mut t = format!(
                "{} {} · {}",
                rs.row_count(),
                if rs.row_count() == 1 { "row" } else { "rows" },
                format_duration(rs.elapsed)
            );
            if outcomes.len() > 1 {
                t.push_str(&format!(
                    " · {} statements in {}",
                    outcomes.len(),
                    format_duration(total)
                ));
            }
            t
        }
        Some(Outcome::Done { elapsed, .. }) => {
            format!("Statement executed · {}", format_duration(*elapsed))
        }
        None => String::new(),
    };
    bar = bar.child(
        text(stats)
            .font(k.ty.text_small)
            .color(c.text_muted)
            .px(4.0)
            .shrink()
            .min_w(0.0)
            .truncate(),
    );
    if let Some(Outcome::Rows(rs)) = current {
        if let Some((label, help)) = limit_badge(rs) {
            bar =
                bar.child(
                    row()
                        .h(20.0)
                        .px(7.0)
                        .radius(5.0)
                        .center_y()
                        .fill(if rs.is_truncated() {
                            c.warning.bg
                        } else {
                            c.layer_01
                        })
                        .help(help)
                        .child(text(label).font(k.ty.text_xsmall_medium).color(
                            if rs.is_truncated() {
                                c.warning.fg
                            } else {
                                c.text_muted
                            },
                        )),
                );
        }
    }
    bar = bar.child(el().grow(1.0));
    if let (Some(Outcome::Rows(rs)), Some((j, dir))) = (current, q.grid.sort) {
        let name = rs.columns.get(j).cloned().unwrap_or_default();
        let arrow = if dir == grid::Dir::Asc { "↑" } else { "↓" };
        bar = bar
            .child(
                text(format!("Sorted by {name} {arrow} · loaded rows only"))
                    .font(k.ty.text_small)
                    .color(c.text_faint)
                    .help("Sorting reorders the rows already loaded; it does not run the query again."),
            )
            .child(
                Button::new("Clear")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| grid::clear_sort(s, Host::Query(tab)))
                    .build(k),
            );
    }
    if let Some(Outcome::Rows(rs)) = current {
        bar = bar
            .child(copy_menu(s, tab, rs, k, layer))
            .child(export_menu(s, tab, rs, k, layer));
    }

    let content: El = match current {
        Some(Outcome::Rows(rs))
            if rs.columns.is_empty() || rs.rows.is_empty() && !rs.columns.is_empty() =>
        {
            if rs.rows.is_empty() {
                col().w_full().grow(1.0).child(header_only(rs, k)).child(
                    col()
                        .w_full()
                        .grow(1.0)
                        .center()
                        .child(text("No rows").font(k.ty.ui).color(c.text_faint)),
                )
            } else {
                grid::view(s, Host::Query(tab), rs, k, layer)
            }
        }
        Some(Outcome::Rows(rs)) => grid::view(s, Host::Query(tab), rs, k, layer),
        Some(Outcome::Done { sql, elapsed }) => col()
            .w_full()
            .grow(1.0)
            .center()
            .gap(8.0)
            .child(icon(&icons::CIRCLE_CHECK, 20.0).color(c.success.icon))
            .child(
                text(format!(
                    "Statement executed · {}",
                    format_duration(*elapsed)
                ))
                .font(k.ty.ui_medium)
                .color(c.text_base),
            )
            .child(
                text(dbcrust_gui_core::history::preview_sql(sql, 140))
                    .font(TextStyle {
                        size: 12.0,
                        ..k.ty.mono
                    })
                    .color(c.text_faint)
                    .truncate()
                    .max_w(640.0),
            ),
        None => el(),
    };
    let mut body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(bar)
        .child(widgets::rule(k));
    if let Some(f) = failure {
        body = body.child(failure_banner(tab, f, Kept::Completed(outcomes.len()), k));
    }
    body.child(stale_banner(s, q, k, "results")).child(content)
}

/// Column names over an empty result.
fn header_only(rs: &ResultSet, k: &Kit) -> El {
    let c = &k.c;
    row()
        .w_full()
        .h(grid::HEADER_H)
        .px(10.0)
        .gap(20.0)
        .center_y()
        .fill(theme::surfaces(k).chrome)
        .clip_soft(0.0)
        .children(rs.columns.iter().map(|t| {
            text(t.clone())
                .font(k.ty.text_small_medium)
                .color(c.text_muted)
        }))
}

fn show_set(s: &mut App, tab: TabId, i: usize) {
    let Some(q) = s.query_mut(tab) else { return };
    let Output::Results {
        outcomes, shown, ..
    } = &mut q.output
    else {
        return;
    };
    *shown = i;
    if let Some(Outcome::Rows(rs)) = outcomes.get(i) {
        let rs = rs.clone();
        q.grid.reset(&rs);
    }
}

fn scope_label(rs: &ResultSet, sorted: bool) -> String {
    let mut label = match rs.row_count() {
        1 => "the row".to_string(),
        n if rs.is_truncated() => format!("the {n} loaded rows (LIMIT reached)"),
        n => format!("all {n} rows"),
    };
    if sorted {
        label.push_str(" · sorted order");
    }
    label
}

fn copy_menu(s: &App, tab: TabId, rs: &Arc<ResultSet>, k: &Kit, layer: &mut Vec<El>) -> El {
    let id = format!("copy:{}", tab.as_u64());
    let trigger = Button::new("Copy")
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .icon(&icons::COPY)
        .on_press({
            let id = id.clone();
            move |s: &mut App| s.toggle_menu(&id)
        })
        .build(k);
    let sorted = s.query(tab).is_some_and(|q| q.grid.sort.is_some());
    let rs = rs.clone();
    menus::dropdown(
        s,
        k,
        &id,
        trigger,
        move || {
            let mut entries: Vec<Entry> = vec![
                menus::item("Copy selection", move |s, tx| {
                    grid::copy_selection(s, Host::Query(tab), tx)
                })
                .shortcut(widgets::mod_chord("C"))
                .into(),
                Entry::Separator,
                Entry::Label(format!("Copy {} as", scope_label(&rs, sorted))),
            ];
            for format in ExportFormat::ALL {
                entries.push(
                    menus::item(format.label(), move |s, tx| copy_all(s, tab, format, tx)).into(),
                );
            }
            entries
        },
        220.0,
        layer,
    )
}

fn export_menu(s: &App, tab: TabId, rs: &Arc<ResultSet>, k: &Kit, layer: &mut Vec<El>) -> El {
    let id = format!("export:{}", tab.as_u64());
    let trigger = Button::new("Export")
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .icon(&icons::DOWNLOAD)
        .on_press({
            let id = id.clone();
            move |s: &mut App| s.toggle_menu(&id)
        })
        .build(k);
    let sorted = s.query(tab).is_some_and(|q| q.grid.sort.is_some());
    let rs = rs.clone();
    menus::dropdown(
        s,
        k,
        &id,
        trigger,
        move || {
            let mut entries: Vec<Entry> =
                vec![Entry::Label(format!("Export {}", scope_label(&rs, sorted)))];
            for format in ExportFormat::ALL {
                entries.push(
                    menus::item(format!("{}…", format.label()), move |s, tx| {
                        export(s, tab, Some(format), tx)
                    })
                    .into(),
                );
            }
            entries
        },
        200.0,
        layer,
    )
}

/// Copy the whole result in `format` (rendered off the UI thread).
fn copy_all(s: &mut App, tab: TabId, format: ExportFormat, _tx: &mut Tx) {
    let Some(rs) = grid::shown_result(s, Host::Query(tab)) else {
        return;
    };
    let order = s
        .query(tab)
        .and_then(|q| q.grid.shown_order().map(<[usize]>::to_vec));
    let rows = rs.row_count();
    s.tasks.blocking(
        move || format.render(&rs, order.as_deref()),
        move |s, rendered, tx| {
            tx.copy(rendered);
            s.notices
                .copied(format!("Copied {rows} rows as {}", format.label()));
        },
    );
}

/// ⌥⌘E and the Export menu: write the result to a file the user picks.
pub fn export(s: &mut App, tab: TabId, format: Option<ExportFormat>, tx: &mut Tx) {
    let Some(rs) = grid::shown_result(s, Host::Query(tab)) else {
        s.notices.info(
            "No results to export",
            Some("Run a query that returns rows first.".into()),
        );
        return;
    };
    let format = format.unwrap_or(ExportFormat::Csv);
    let order = s
        .query(tab)
        .and_then(|q| q.grid.shown_order().map(<[usize]>::to_vec));
    let directory = s.prefs.last_export_dir.clone().or_else(dirs_download);
    let options = FileDialogOptions {
        title: format!("Export results as {}", format.label()),
        directory,
        file_name: Some(format!("results.{}", format.extension())),
        ..Default::default()
    }
    .filter(format.label(), &[format.extension()]);
    tx.save_file(options, move |s: &mut App, result, _tx| {
        let path = match result {
            Ok(Some(path)) => path,
            Ok(None) => return,
            Err(e) => {
                s.notices
                    .error("Couldn't open the save dialog", e.to_string());
                return;
            }
        };
        s.prefs.last_export_dir = path.parent().map(|p| p.to_path_buf());
        let rows = rs.row_count();
        let rs = rs.clone();
        let order = order.clone();
        let write = s.writes.file(&path);
        s.tasks.blocking(
            move || write.run(|| format.render(&rs, order.as_deref())),
            move |s, result, _| match result {
                Written::Superseded => {}
                Written::Done(()) => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    s.notices
                        .success(format!("Exported {rows} rows to {name}"), None);
                    let n = s.notices.latest();
                    s.notices.with_action(
                        n,
                        "Show in folder",
                        crate::notices::NoticeAction::RevealPath(path.clone()),
                    );
                }
                Written::Failed { number, error } => {
                    s.writes.told(number);
                    s.notices
                        .error(format!("Couldn't write {}", path.display()), error)
                }
            },
        );
    });
}

fn dirs_download() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
    let downloads = home.join("Downloads");
    Some(if downloads.is_dir() { downloads } else { home })
}

/// Row as TSV / JSON for the cell context menu.
pub fn cell_menu(s: &App, host: Host, k: &Kit, layer: &mut Vec<El>) {
    let id = host.menu_id();
    menus::context(
        s,
        k,
        &id,
        None,
        move || {
            vec![
                menus::icon_item(&icons::COPY, "Copy value", move |s, tx| {
                    grid::copy_selection(s, host, tx)
                })
                .into(),
                menus::item("Copy column name", move |s, tx| {
                    let (Some(rs), Some(g)) = (grid::shown_result(s, host), grid::state(s, host))
                    else {
                        return;
                    };
                    if let Some((_, j)) = g.cursor {
                        if let Some(name) = rs.columns.get(j) {
                            tx.copy(name.clone());
                            s.notices.copied("Copied the column name");
                        }
                    }
                })
                .into(),
                menus::item("Copy column values", move |s, tx| {
                    grid::copy_column(s, host, tx)
                })
                .into(),
                Entry::Separator,
                menus::item("Copy row as TSV", move |s, tx| row_copy(s, host, false, tx)).into(),
                menus::item("Copy row as JSON", move |s, tx| row_copy(s, host, true, tx)).into(),
                Entry::Separator,
                menus::icon_item(&icons::PANEL_RIGHT, "Inspect row…", move |s, _| {
                    let src =
                        grid::state(s, host).and_then(|g| g.cursor.map(|(r, _)| g.source_row(r)));
                    grid::inspect(s, host, src);
                })
                .into(),
            ]
        },
        layer,
    );
}

fn row_copy(s: &mut App, host: Host, json: bool, tx: &mut Tx) {
    let (Some(rs), Some(g)) = (grid::shown_result(s, host), grid::state(s, host)) else {
        return;
    };
    let Some((r, _)) = g.cursor else { return };
    let src = g.source_row(r);
    let copied = if json {
        export::row_to_json(&rs, src)
    } else {
        export::row_to_tsv(&rs, src)
    };
    if let Some(t) = copied {
        tx.copy(t);
        s.notices.copied(if json {
            "Copied the row as JSON"
        } else {
            "Copied the row"
        });
    }
}

/// The status bar's word about the default row limit: its label and its help.
fn limit_badge(rs: &ResultSet) -> Option<(String, String)> {
    let limit = rs.auto_limit?;
    Some(if rs.cut_while_reading {
        (
            format!("First {limit} rows"),
            format!(
                "DBCrust stopped reading after {limit} rows: there are more. Narrow the query, or change the default row limit in Settings → Queries."
            ),
        )
    } else if rs.is_truncated() {
        (
            format!("First {limit} rows — LIMIT {limit} added"),
            format!(
                "DBCrust added LIMIT {limit} to this statement and it was reached: more rows may exist. Add your own LIMIT, or change the default row limit in Settings → Queries."
            ),
        )
    } else {
        (
            format!("LIMIT {limit} added"),
            format!("DBCrust added LIMIT {limit} to this statement (the default row limit)."),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_cut_while_it_was_read_claims_no_added_limit() {
        let mut result = ResultSet {
            columns: vec!["n".into()],
            rows: vec![vec![Some("1".into())]; 3],
            elapsed: std::time::Duration::ZERO,
            auto_limit: Some(3),
            cut_while_reading: true,
            sql: "select n from t".into(),
        };
        let (label, help) = limit_badge(&result).expect("a badge");
        assert_eq!(label, "First 3 rows");
        assert!(!help.contains("LIMIT"), "{help}");
        assert!(result.is_truncated(), "shown as a warning");

        result.cut_while_reading = false;
        let (label, _) = limit_badge(&result).expect("a badge");
        assert_eq!(label, "First 3 rows — LIMIT 3 added");
        result.auto_limit = None;
        assert!(limit_badge(&result).is_none());
    }
}
