//! SQL completion in the editor: keywords, functions, tables, columns and
//! aliases from `dbcrust_gui_core::completion`, in a popup at the caret.
//! Columns come from the connection's description cache; tables a statement
//! references are described on demand and the list refreshes when they land.

use crate::app::App;
use crate::conns::Details;
use dbcrust_gui_core::TabId;
use dbcrust_gui_core::completion::{
    self as engine, Candidate, CandidateKind, ColumnCandidate, CompletionNames, SchemaView,
};
use dbcrust_gui_core::schema;
use dbcrust_gui_core::types::TableEntry;
use rune::{El, Tx, el, row, text};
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
    let index = q.index(config);
    let caret = q.editor.focus.min(q.text().len());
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
    let mut items = engine::suggest_prepared(
        &plan,
        &SchemaView {
            db_type: db.as_ref(),
            tables: &tables,
            columns: &columns,
        },
        names.as_deref(),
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
    }
}

/// The popup under the caret, mounted in the overlay layer.
pub fn popup(s: &App, tab: TabId, k: &Kit, caret: Option<[f32; 4]>, layer: &mut Vec<El>) {
    let Some(q) = s.query(tab) else { return };
    let c = &q.completion;
    let Some([x, y, _, h]) = caret else { return };
    // The popup keeps the focus in the editor, so without it the list is stale.
    if !c.open || c.items.is_empty() || !q.editor.focused {
        return;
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
        let badge = row()
            .size(16.0, 16.0)
            .radius(4.0)
            .fill(tint.fill)
            .center()
            .child(
                text(mark)
                    .font(rune::TextStyle {
                        size: 9.5,
                        line_height: 10.0,
                        ..crate::theme::ty::BADGE
                    })
                    .color(tint.ink),
            );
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
