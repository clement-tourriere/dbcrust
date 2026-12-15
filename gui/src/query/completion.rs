//! SQL completion in the editor: keywords, functions, tables, columns and
//! aliases from `dbcrust_gui_core::completion`, in a popup at the caret.
//! Columns come from the connection's description cache; tables a statement
//! references are described on demand and the list refreshes when they land.

use crate::app::App;
use crate::conns::Details;
use crate::icons;
use dbcrust_gui_core::TabId;
use dbcrust_gui_core::completion::{
    self as engine, CallCandidate, Candidate, CandidateKind, ColumnCandidate, CompletionNames,
    SchemaView,
};
use dbcrust_gui_core::dbcrust_core::named_query::Signature;
use dbcrust_gui_core::schema;
use dbcrust_gui_core::store::SavedQuery;
use dbcrust_gui_core::types::TableEntry;
use rune::{El, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Kit, PopupItem, PopupList};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

/// Candidates shown at most.
const SHOWN: usize = 60;

#[derive(Default)]
pub struct Completion {
    pub open: bool,
    pub items: Vec<Candidate>,
    pub active: usize,
    pub replace: Range<usize>,
    /// Waiting for table descriptions; the list refreshes when they land.
    pub waiting: Vec<String>,
    /// Esc hid the argument hint under the caret of this saved query's call.
    pub hint_hidden_for: Option<String>,
    names: Option<(Arc<Vec<TableEntry>>, Arc<CompletionNames>)>,
}

impl Completion {
    pub fn close(&mut self) {
        self.open = false;
        self.items.clear();
        self.waiting.clear();
        self.active = 0;
    }

    fn names(&mut self, tables: &Arc<Vec<TableEntry>>) -> Arc<CompletionNames> {
        if let Some((t, n)) = &self.names {
            if Arc::ptr_eq(t, tables) {
                return n.clone();
            }
        }
        let names = Arc::new(CompletionNames::new(tables));
        self.names = Some((tables.clone(), names.clone()));
        names
    }
}

/// From `poll`: a list whose editor lost the focus closes.
pub fn close_unfocused(s: &mut App) -> bool {
    let tab = s.active_tab;
    let Some(q) = s.query_mut(tab) else {
        return false;
    };
    let stale = q.completion.open && !q.editor.focused;
    if stale {
        q.completion.close();
    }
    stale
}

/// After an edit: open or refresh the list when the typed text asks for it.
pub fn on_edit(s: &mut App, tab: TabId, typed: Option<&str>) {
    // A hint Esc hid comes back with the next call.
    if s.query(tab)
        .is_some_and(|q| q.completion.hint_hidden_for.is_some() && call_written(s, q).is_none())
    {
        if let Some(q) = s.query_mut(tab) {
            q.completion.hint_hidden_for = None;
        }
    }
    let keep_open = s.query(tab).is_some_and(|q| q.completion.open);
    let triggered = typed.is_some_and(engine::is_trigger);
    if !keep_open && !triggered {
        return;
    }
    refresh(s, tab, true);
}

/// ⌃Space: open the list wherever the caret is.
pub fn open(s: &mut App, tab: TabId) {
    refresh(s, tab, true);
}

/// Recompute the candidates at the caret.
pub fn refresh(s: &mut App, tab: TabId, describe_missing: bool) {
    let Some(q) = s.query(tab) else { return };
    let conn = q.conn;
    let live = conn.and_then(|c| s.conn(c));
    let db = live.map(|l| l.summary.db_type.clone());
    let tables = live.and_then(|l| l.tables().cloned()).unwrap_or_default();
    let config = engine::completion_split(s.prefs.state.statement_separators, db.as_ref());
    let callable = super::callable(s, q);
    let index = q.index(config, &callable);
    let caret = q.editor.focus.min(q.text().len());
    let calls = call_candidates(&callable);
    // Past a saved query's name the arguments are written: the hint under
    // the caret says what they are, and SQL words would only be in the way.
    if engine::call_before_caret(&index, caret, &calls).is_some() {
        if let Some(q) = s.query_mut(tab) {
            q.completion.close();
        }
        return;
    }
    let Some(plan) = engine::analyze_indexed(&index, caret, db.as_ref()) else {
        if let Some(q) = s.query_mut(tab) {
            q.completion.close();
        }
        return;
    };
    // Columns of the tables the statement uses: cached ones now, the rest
    // described in the background.
    let needed: Vec<TableEntry> = plan
        .needed_tables(&tables, db.as_ref())
        .into_iter()
        .cloned()
        .collect();
    let mut columns: HashMap<String, Vec<ColumnCandidate>> = HashMap::new();
    let mut missing = Vec::new();
    if let (Some(live), Some(db)) = (live, db.as_ref()) {
        for entry in &needed {
            let key = schema::describe_name(db, entry);
            match live.details.get(&key) {
                Some(Details::Ready(d)) => {
                    let cols = d
                        .columns
                        .iter()
                        .map(|c| ColumnCandidate::new(c.name.clone(), c.data_type.clone()))
                        .collect();
                    columns.insert(entry.qualified_name(), cols);
                }
                Some(Details::Loading) => missing.push(key),
                Some(Details::Failed(_)) => {}
                None => missing.push(key),
            }
        }
    }
    let Some(q) = s.query_mut(tab) else { return };
    let names = (!tables.is_empty()).then(|| q.completion.names(&tables));
    let mut items = engine::suggest_with_calls(
        &plan,
        &SchemaView {
            db_type: db.as_ref(),
            tables: &tables,
            columns: &columns,
        },
        names.as_deref(),
        &calls,
    );
    items.truncate(SHOWN);
    let c = &mut q.completion;
    // A single exact match of what is already typed is nothing to offer.
    let only_echo = items.len() == 1 && items[0].insert == plan.prefix;
    if items.is_empty() || only_echo {
        c.close();
    } else {
        c.open = true;
        c.items = items;
        c.active = 0;
        c.replace = plan.replace.clone();
    }
    c.waiting = missing.clone();
    if describe_missing {
        if let Some(conn) = conn {
            for key in missing {
                crate::conns::describe(s, conn, &key, false);
            }
        }
    }
}

/// A description landed: refresh the open lists that waited for it.
pub fn on_described(s: &mut App) {
    let waiting: Vec<TabId> = s
        .tabs
        .iter()
        .filter_map(|t| match &t.kind {
            crate::tabs::TabKind::Query(q)
                if q.completion.open || !q.completion.waiting.is_empty() =>
            {
                Some(t.id)
            }
            _ => None,
        })
        .collect();
    for tab in waiting {
        refresh(s, tab, false);
    }
}

/// Insert the chosen candidate over the word being completed.
pub fn accept(s: &mut App, tab: TabId, index: Option<usize>) {
    let Some(q) = s.query_mut(tab) else { return };
    let i = index.unwrap_or(q.completion.active);
    let Some(item) = q.completion.items.get(i).cloned() else {
        return;
    };
    let range = q.completion.replace.clone();
    let len = q.editor.text.len();
    q.editor
        .set_selection(range.start.min(len), range.end.min(len));
    q.editor.insert(&item.insert);
    q.completion.close();
    q.completion.hint_hidden_for = None;
}

/// The saved queries completion offers where a statement starts.
fn call_candidates(callable: &[SavedQuery]) -> Vec<CallCandidate<'_>> {
    callable
        .iter()
        .map(|q| CallCandidate {
            name: &q.name,
            hint: Signature::of(&q.query).hint(),
        })
        .collect()
}

/// The call being written at the caret: the saved query and the number of
/// the argument the caret is in (0 = none yet).
pub struct CallAtCaret {
    pub query: SavedQuery,
    pub argument: usize,
}

/// The saved query whose arguments the caret is writing, unless Esc hid it.
pub fn call_at_caret(s: &App, q: &super::QueryTab) -> Option<CallAtCaret> {
    let call = call_written(s, q)?;
    (q.completion.hint_hidden_for.as_deref() != Some(call.query.name.as_str())).then_some(call)
}

/// [`call_at_caret`] whether or not Esc hid its hint.
fn call_written(s: &App, q: &super::QueryTab) -> Option<CallAtCaret> {
    if !q.editor.focused || q.completion.open {
        return None;
    }
    let callable = super::callable(s, q);
    let index = super::index_of(s, q);
    let calls = call_candidates(&callable);
    let caret = q.editor.focus.min(q.text().len());
    let found = engine::call_before_caret(&index, caret, &calls)?;
    let query = callable.iter().find(|c| c.name == found.name)?.clone();
    // Arguments already written before the caret, from the call's name on.
    let before = &q.text()[..caret];
    let from = before.rfind(&query.name).unwrap_or(0) + query.name.len();
    let written = dbcrust_gui_core::dbcrust_core::named_query::split_args(&before[from..]);
    let argument = written.len() + usize::from(before.ends_with(char::is_whitespace));
    Some(CallAtCaret { query, argument })
}

/// Esc on the hint under the caret: hide it until the caret leaves the call.
pub fn hide_hint(s: &mut App, tab: TabId) -> bool {
    let Some(q) = s.query(tab) else { return false };
    let Some(call) = call_at_caret(s, q) else {
        return false;
    };
    if let Some(q) = s.query_mut(tab) {
        q.completion.hint_hidden_for = Some(call.query.name);
    }
    true
}

/// Keys while the list is open: arrows move, Tab and Return accept, Esc closes.
pub fn key(s: &mut App, tab: TabId, ev: &rune::KeyEvent) -> bool {
    use rune::Key;
    let Some(q) = s.query_mut(tab) else {
        return false;
    };
    if !q.completion.open || ev.mods.cmd || ev.mods.alt {
        return false;
    }
    let n = q.completion.items.len();
    match ev.key {
        Key::Down => {
            q.completion.active = (q.completion.active + 1) % n.max(1);
            true
        }
        Key::Up => {
            q.completion.active = (q.completion.active + n.max(1) - 1) % n.max(1);
            true
        }
        Key::Tab | Key::Enter if !ev.mods.shift => {
            accept(s, tab, None);
            true
        }
        Key::Escape => {
            q.completion.close();
            true
        }
        Key::Left | Key::Right | Key::Home | Key::End => {
            q.completion.close();
            false
        }
        _ => false,
    }
}

fn kind_label(kind: CandidateKind) -> (&'static str, f32) {
    match kind {
        CandidateKind::Table => ("T", 250.0),
        CandidateKind::View => ("V", 200.0),
        CandidateKind::Cte => ("W", 285.0),
        CandidateKind::Schema => ("S", 55.0),
        CandidateKind::Column => ("C", 150.0),
        CandidateKind::Alias => ("A", 320.0),
        CandidateKind::Function => ("ƒ", 95.0),
        CandidateKind::Keyword => ("K", 0.0),
        CandidateKind::SavedQuery => ("", 20.0),
    }
}

/// What a saved query asks for and runs: shown beside the list while a saved
/// query is the active candidate and under the caret while its arguments are
/// written. `current` is the argument (1-based) the caret is in.
pub fn saved_card(k: &Kit, q: &SavedQuery, current: Option<usize>) -> El {
    let c = &k.c;
    let signature = Signature::of(&q.query);
    let mono = TextStyle {
        size: 12.0,
        line_height: 18.0,
        ..k.ty.mono
    };
    let mut hint = row().gap(6.0);
    for n in 1..=signature.positional {
        let active = current == Some(n);
        hint = hint.child(text(format!("${n}")).font(k.ty.mono).color(if active {
            c.text_accent
        } else {
            c.text_muted
        }));
    }
    if signature.rest {
        hint = hint.child(text("[more…]").font(k.ty.mono).color(c.text_muted));
    }
    let tint = crate::theme::tint(20.0, k.dark);
    let mut card = col()
        .key("saved-card")
        .w(340.0)
        .padding(10.0)
        .gap(6.0)
        .radius(8.0)
        .fill(c.layer_01)
        .border(1.0, c.border_weak)
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(icon(&icons::BOOKMARK, 13.0).color(tint.solid))
                .child(
                    text(q.name.clone())
                        .font(k.ty.mono)
                        .color(c.text_base)
                        .truncate()
                        .shrink()
                        .min_w(0.0),
                )
                .child(el().grow(1.0))
                .child(crate::widgets::chip(
                    k,
                    crate::settings::saved_queries::scope_chip(&q.scope),
                    c.text_muted,
                    c.layer_02,
                )),
        );
    if signature.has_parameters() {
        card = card.child(hint);
    }
    if let Some(description) = q.description.as_deref().filter(|d| !d.trim().is_empty()) {
        card = card.child(
            text(description.to_string())
                .font(k.ty.text_small)
                .color(c.text_muted)
                .wrap()
                .max_lines(2),
        );
    }
    let mut preview: Vec<&str> = q.query.trim().lines().take(6).collect();
    if q.query.trim().lines().count() > 6 {
        preview.push("…");
    }
    card.child(
        text(preview.join("\n"))
            .font(mono)
            .color(c.text_muted)
            .wrap(),
    )
}

/// The saved query the list highlights, if it is one.
fn active_saved(s: &App, q: &super::QueryTab) -> Option<SavedQuery> {
    let item = q.completion.items.get(q.completion.active)?;
    if item.kind != CandidateKind::SavedQuery {
        return None;
    }
    super::callable(s, q)
        .iter()
        .find(|c| c.name == item.label)
        .cloned()
}

/// The popup under the caret, mounted in the overlay layer.
pub fn popup(s: &App, tab: TabId, k: &Kit, caret: Option<[f32; 4]>, layer: &mut Vec<El>) {
    let Some(q) = s.query(tab) else { return };
    let c = &q.completion;
    let Some([x, y, _, h]) = caret else { return };
    // The arguments of a call being written: what they are, under the caret.
    if let Some(call) = call_at_caret(s, q) {
        layer.push(
            saved_card(k, &call.query, Some(call.argument).filter(|n| *n > 0))
                .key("saved-hint")
                .absolute(x, y + h + 4.0),
        );
    }
    // The popup keeps the focus in the editor, so without it the list is stale.
    if !c.open || c.items.is_empty() || !q.editor.focused {
        return;
    }
    if let Some(saved) = active_saved(s, q) {
        layer.push(
            saved_card(k, &saved, None)
                .key("saved-card-beside")
                .absolute(x + 368.0, y + h + 2.0),
        );
    }
    layer.push(
        el().key("completion-anchor")
            .absolute(x, y + h + 2.0)
            .size(1.0, 1.0),
    );
    let items = c.items.iter().enumerate().map(|(i, item)| {
        let (mark, hue) = kind_label(item.kind);
        let tint = if item.kind == CandidateKind::Keyword {
            crate::theme::neutral_tint(k)
        } else {
            crate::theme::tint(hue, k.dark)
        };
        let badge = row().size(16.0, 16.0).radius(4.0).fill(tint.fill).center();
        let badge = if item.kind == CandidateKind::SavedQuery {
            badge.child(icon(&icons::BOOKMARK, 10.0).color(tint.ink))
        } else {
            badge.child(
                text(mark)
                    .font(rune::TextStyle {
                        size: 9.5,
                        line_height: 10.0,
                        ..crate::theme::ty::BADGE
                    })
                    .color(tint.ink),
            )
        };
        PopupItem::new(i.to_string(), item.label.clone())
            .leading(badge)
            .description(item.detail.clone())
    });
    PopupList::new("completion", "completion-anchor")
        .side(rune::Side::Bottom)
        .align(rune::Align::Start)
        .open(true)
        .width(360.0)
        .max_height(280.0)
        .items(items.collect::<Vec<_>>())
        .active(Some(c.active))
        .label("Completions")
        .on_active(move |s: &mut App, i| {
            if let Some(q) = s.query_mut(tab) {
                q.completion.active = i;
            }
        })
        .on_choose(move |s: &mut App, id: &str, _tx: &mut Tx| {
            let i = id.parse().ok();
            accept(s, tab, i);
        })
        .on_close(move |s: &mut App| {
            if let Some(q) = s.query_mut(tab) {
                q.completion.close();
            }
        })
        .build(k, layer);
}
