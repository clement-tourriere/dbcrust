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
use dbcrust_gui_core::dbcrust_core::named_query::{Signature, arg_index_at, is_callable_name};
use dbcrust_gui_core::schema;
use dbcrust_gui_core::store::SavedQuery;
use dbcrust_gui_core::types::TableEntry;
use rune::{El, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Kit, PopupItem, PopupList};
use std::cell::RefCell;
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
    /// What each saved query asks for, by key, with the text it was read
    /// from: lexing a query is far too slow to repeat every frame.
    signatures: RefCell<HashMap<String, (String, Signature)>>,
    names: Option<(Arc<Vec<TableEntry>>, Arc<CompletionNames>)>,
}

impl Completion {
    pub fn close(&mut self) {
        self.open = false;
        self.items.clear();
        self.waiting.clear();
        self.active = 0;
    }

    /// What `saved` asks for, read once per version of its text.
    pub fn signature(&self, saved: &SavedQuery) -> Signature {
        let mut cache = self.signatures.borrow_mut();
        if let Some((text, signature)) = cache.get(&saved.key) {
            if *text == saved.query {
                return *signature;
            }
        }
        let signature = Signature::of(&saved.query);
        cache.insert(saved.key.clone(), (saved.query.clone(), signature));
        signature
    }

    /// How many saved queries have been read for their parameters.
    #[cfg(test)]
    pub fn signatures_read(&self) -> usize {
        self.signatures.borrow().len()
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
    let _ = reset_hidden_hint(s, tab);
    let keep_open = s.query(tab).is_some_and(|q| q.completion.open);
    let triggered = typed.is_some_and(engine::is_trigger);
    if !keep_open && !triggered {
        return;
    }
    refresh(s, tab, true);
}

/// A hint Esc hid stays hidden for that call only: it comes back once the
/// caret is anywhere else (another call, plain SQL, a selection). True when
/// it was shown again.
pub fn reset_hidden_hint(s: &mut App, tab: TabId) -> bool {
    let leaves = s.query(tab).is_some_and(|q| {
        q.completion.hint_hidden_for.is_some()
            && call_written(s, q).map(|c| c.query.name) != q.completion.hint_hidden_for
    });
    if leaves {
        if let Some(q) = s.query_mut(tab) {
            q.completion.hint_hidden_for = None;
        }
    }
    leaves
}

/// From `poll`, after every key and click: the caret may have left the call.
pub fn forget_hidden_hint(s: &mut App) -> bool {
    let tab = s.active_tab;
    reset_hidden_hint(s, tab)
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
    let known = |name: &str| {
        callable
            .iter()
            .any(|c| c.name == name && is_callable_name(name))
    };
    // Past a saved query's name the arguments are written: the hint under
    // the caret says what they are, and SQL words would only be in the way.
    if engine::call_before_caret(&index, caret, &known).is_some() {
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
    let calls = call_candidates(&callable, &q.completion);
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

/// The saved queries completion offers where a statement starts: only the
/// names that typing calls (see `is_callable_name`).
fn call_candidates<'a>(callable: &'a [SavedQuery], c: &Completion) -> Vec<CallCandidate<'a>> {
    callable
        .iter()
        .filter(|q| is_callable_name(&q.name))
        .map(|q| CallCandidate {
            name: &q.name,
            hint: c.signature(q).hint(),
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

/// [`call_at_caret`] whether or not Esc hid its hint. It runs every frame:
/// the name at the caret is found first, and only that query is read.
fn call_written(s: &App, q: &super::QueryTab) -> Option<CallAtCaret> {
    if !q.editor.focused || q.completion.open || !q.selection().is_empty() {
        return None;
    }
    let callable = super::callable(s, q);
    if callable.is_empty() {
        return None;
    }
    let index = super::index_of(s, q);
    let caret = q.editor.focus.min(q.text().len());
    let known = |name: &str| {
        callable
            .iter()
            .any(|c| c.name == name && is_callable_name(name))
    };
    let found = engine::call_before_caret(&index, caret, &known)?;
    let query = callable.iter().find(|c| c.name == found.name)?;
    // A query that takes nothing has nothing to say about arguments.
    if !q.completion.signature(query).has_parameters() {
        return None;
    }
    let text = q.text();
    let at = caret.min(text.len()) - found.line.start;
    let argument = arg_index_at(&text[found.line], at).map_or(0, |i| i + 1);
    Some(CallAtCaret {
        query: query.clone(),
        argument,
    })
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

/// The width of the completion list.
const LIST_WIDTH: f32 = 360.0;
/// The width of the saved query's card.
const CARD_WIDTH: f32 = 340.0;
/// The gap between the list and the card beside it.
const GAP: f32 = 8.0;
/// How many lines of the saved SQL the card previews.
const PREVIEW_LINES: usize = 5;
/// The longest a previewed line is, in characters.
const PREVIEW_COLUMNS: usize = 40;

/// The argument line of the card: `<$1> <$2> [more…]` with the one being
/// written lit. `current` is the argument (1-based) the caret is in; past
/// the numbered ones it is the `[more…]` that takes them.
fn argument_row(k: &Kit, signature: Signature, current: Option<usize>) -> El {
    use dbcrust_gui_core::dbcrust_core::named_query::HINT_PLACEHOLDERS;
    let c = &k.c;
    let tone = |lit: bool| if lit { c.text_accent } else { c.text_muted };
    let mut hint = row().gap(6.0);
    for n in 1..=signature.positional.min(HINT_PLACEHOLDERS) {
        hint = hint.child(
            text(format!("<${n}>"))
                .font(k.ty.mono)
                .color(tone(current == Some(n))),
        );
    }
    if signature.positional > HINT_PLACEHOLDERS {
        hint = hint.child(text("…").font(k.ty.mono).color(c.text_muted));
    }
    if signature.rest {
        let more = current.is_some_and(|n| n > signature.positional);
        hint = hint.child(text("[more…]").font(k.ty.mono).color(tone(more)));
    }
    hint
}

/// The first lines of the saved SQL for the card: at most
/// [`PREVIEW_LINES`] of at most [`PREVIEW_COLUMNS`] characters, `…` where cut.
fn preview(sql: &str) -> String {
    let sql = sql.trim();
    let mut lines: Vec<String> = sql
        .lines()
        .take(PREVIEW_LINES)
        .map(|line| {
            let line = line.trim_end();
            match line.char_indices().nth(PREVIEW_COLUMNS) {
                Some((at, _)) => format!("{}…", &line[..at]),
                None => line.to_string(),
            }
        })
        .collect();
    if sql.lines().count() > PREVIEW_LINES {
        lines.push("…".to_string());
    }
    lines.join("\n")
}

/// What a saved query asks for and runs: shown beside the list while a saved
/// query is the active candidate and under the caret while its arguments are
/// written. `current` is the argument (1-based) the caret is in. It floats
/// (an elevated surface) and never takes a press: the editor under it keeps
/// the click and the focus.
///
/// `signature` is what `q` asks for as [`Completion::signature`] has it: the
/// card is built on every frame and never reads the SQL again.
pub fn saved_card(k: &Kit, q: &SavedQuery, signature: Signature, current: Option<usize>) -> El {
    let c = &k.c;
    let mono = TextStyle {
        size: 12.0,
        line_height: 18.0,
        ..k.ty.mono
    };
    let tint = crate::theme::tint(20.0, k.dark);
    let mut card = col()
        .key("saved-card")
        .w(CARD_WIDTH)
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
                .child(
                    crate::widgets::chip(
                        k,
                        crate::settings::saved_queries::scope_chip(&q.scope),
                        c.text_muted,
                        c.layer_02,
                    )
                    .max_w(110.0),
                ),
        );
    if signature.has_parameters() {
        card = card.child(argument_row(k, signature, current));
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
    let card = card.child(
        text(preview(&q.query))
            .font(mono)
            .color(c.text_muted)
            .wrap()
            .max_lines(PREVIEW_LINES + 1),
    );
    k.elevate(card, &k.elevation.floating).inert()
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
///
/// `content` is where the page of the tab is in the window (`x, y, w, h`):
/// the cards stay inside it, and the one for the highlighted saved query
/// goes beside the list when there is room for it there, under it (above when
/// there is no room under it) when there is not.
pub fn popup(
    s: &App,
    tab: TabId,
    k: &Kit,
    caret: Option<[f32; 4]>,
    content: Option<[f32; 4]>,
    layer: &mut Vec<El>,
) {
    let Some(q) = s.query(tab) else { return };
    let c = &q.completion;
    let Some([x, y, _, h]) = caret else { return };
    // The arguments of a call being written: what they are, under the caret.
    if let Some(call) = call_at_caret(s, q) {
        layer.push(
            el().key("caret-anchor")
                .absolute(x, y)
                .size(1.0, h.max(1.0)),
        );
        layer.push(
            saved_card(
                k,
                &call.query,
                c.signature(&call.query),
                Some(call.argument).filter(|n| *n > 0),
            )
            .key("saved-hint")
            .anchored_fit("caret-anchor", rune::Side::Bottom, rune::Align::Start, 6.0)
            .anchored_in("content"),
        );
    }
    // The popup keeps the focus in the editor, so without it the list is stale.
    if !c.open || c.items.is_empty() || !q.editor.focused {
        return;
    }
    if let Some(saved) = active_saved(s, q) {
        // The list is LIST_WIDTH wide from the caret; the card is CARD_WIDTH
        // wide a gap further. Without that much room before the right edge of
        // the page it goes under the list instead of over the sidebar.
        let room = content.is_none_or(|[left, _, width, _]| {
            x + LIST_WIDTH + GAP + CARD_WIDTH + 8.0 <= left + width
        });
        let (side, gap) = if room {
            (rune::Side::Right, GAP)
        } else {
            (rune::Side::Bottom, 6.0)
        };
        layer.push(
            saved_card(k, &saved, c.signature(&saved), None)
                .key("saved-card-beside")
                .anchored_fit("completion-content", side, rune::Align::Start, gap)
                .anchored_in("content"),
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
        .width(LIST_WIDTH)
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
