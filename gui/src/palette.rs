//! The command palette (⌘K): commands, open tabs, connections to switch to
//! or open, the active connection's tables and saved queries — one fuzzy
//! search over all of them. ⌘P opens it on the tabs.

use crate::app::App;
use crate::commands::Command;
use crate::icons;
use crate::tabs::TabKind;
use crate::widgets;
use dbcrust_gui_core::dbcrust_core::named_query::Signature;
use dbcrust_gui_core::types::TableEntry;
use dbcrust_gui_core::{ConnectionId, TabId};
use rune::{
    Cursor, El, Icon, Key, KeyEvent, ScrollSpec, Span, TextEdit, Tx, col, el, icon, rich, row, text,
};
use rune_kit::{Kit, TextInput};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    All,
    Tabs,
}

pub struct Palette {
    pub mode: Mode,
    pub query: TextEdit,
    pub active: usize,
}

pub fn open(s: &mut App, mode: Mode) {
    if crate::dialogs::shown(s).is_some() {
        return;
    }
    let mut query = TextEdit::new("");
    query.focused = true;
    s.palette = Some(Palette {
        mode,
        query,
        active: 0,
    });
}

#[derive(Clone)]
enum Action {
    Command(Command),
    Tab(TabId),
    Switch(ConnectionId),
    Session(String),
    Recent(String),
    Table(ConnectionId, TableEntry),
    /// Put the saved query in the editor to run it.
    Saved {
        conn: Option<ConnectionId>,
        key: String,
    },
    /// Open the saved query to change it.
    EditSaved(String),
}

struct Item {
    group: &'static str,
    label: String,
    detail: String,
    keywords: String,
    icon: &'static Icon,
    shortcut: Option<String>,
    enabled: bool,
    action: Action,
}

fn items(s: &App, mode: Mode, typed: bool) -> Vec<Item> {
    let mut out = Vec::new();
    // Open tabs (in the general palette only once something is typed).
    if mode == Mode::Tabs || typed {
        for t in &s.tabs {
            let (glyph, detail) = match &t.kind {
                TabKind::Home => (&icons::PLUG, String::new()),
                TabKind::Settings => (&icons::SETTINGS, String::new()),
                TabKind::Query(q) => (
                    &icons::TERMINAL,
                    q.conn
                        .and_then(|c| s.conn(c))
                        .map(|l| format!("{} · {}", l.summary.label, l.summary.type_name()))
                        .unwrap_or_else(|| "No connection".into()),
                ),
                TabKind::Table(tt) => (
                    &icons::TABLE,
                    s.conn(tt.conn)
                        .map(|l| l.summary.label.clone())
                        .unwrap_or_default(),
                ),
            };
            out.push(Item {
                group: "Open tabs",
                label: t.title(),
                detail,
                keywords: String::new(),
                icon: glyph,
                shortcut: None,
                enabled: true,
                action: Action::Tab(t.id),
            });
        }
    }
    if mode == Mode::Tabs {
        return out;
    }
    let has_conn = s.active_conn.is_some();
    for cmd in Command::all() {
        let enabled = !cmd.needs_connection() || has_conn;
        let detail = if cmd.needs_connection() && !has_conn {
            format!("{} · needs a connection", cmd.category().label())
        } else {
            cmd.category().label().to_string()
        };
        out.push(Item {
            group: "Commands",
            label: cmd.label().to_string(),
            detail,
            keywords: cmd.keywords().to_string(),
            icon: cmd.icon(),
            shortcut: cmd.shortcut(),
            enabled,
            action: Action::Command(cmd),
        });
    }
    for l in &s.conns {
        let active = s.active_conn == Some(l.id);
        out.push(Item {
            group: "Connections",
            label: format!("Switch to {}", l.summary.label),
            detail: if active {
                "active".into()
            } else {
                l.summary.type_name().into()
            },
            keywords: l.summary.target(),
            icon: &icons::DATABASE,
            shortcut: None,
            enabled: !active,
            action: Action::Switch(l.id),
        });
    }
    let live_sessions: Vec<String> = s
        .conns
        .iter()
        .filter_map(|l| l.summary.session_name.clone())
        .collect();
    for sess in &s.home.sessions {
        if live_sessions.contains(&sess.name) {
            continue;
        }
        out.push(Item {
            group: "Connections",
            label: format!("Connect to {}", sess.name),
            detail: sess.target.clone(),
            keywords: String::new(),
            icon: &icons::PLUG,
            shortcut: None,
            enabled: true,
            action: Action::Session(sess.name.clone()),
        });
    }
    for r in s.home.recents.iter().take(5) {
        if s.conns.iter().any(|l| l.summary.display_url == r.url) {
            continue;
        }
        out.push(Item {
            group: "Connections",
            label: format!("Connect to {}", r.display_name),
            detail: "recent".into(),
            keywords: String::new(),
            icon: &icons::HISTORY,
            shortcut: None,
            enabled: true,
            action: Action::Recent(r.url.clone()),
        });
    }
    if let Some(l) = s.active() {
        let callable = s
            .store
            .callable_queries(Some(&l.summary.db_type), l.summary.query_scope.as_deref());
        for nq in callable.iter() {
            let hint = Signature::of(&nq.query).hint();
            let scope = dbcrust_gui_core::store::scope_label(&nq.scope);
            out.push(Item {
                group: "Saved queries",
                label: nq.name.clone(),
                detail: if hint.is_empty() {
                    scope.clone()
                } else {
                    format!("{scope} · {hint}")
                },
                keywords: nq.query.clone(),
                icon: &icons::BOOKMARK,
                shortcut: None,
                enabled: true,
                action: Action::Saved {
                    conn: Some(l.id),
                    key: nq.key.clone(),
                },
            });
            // Changing one is a separate, explicit choice: only offered once
            // something is typed.
            if typed {
                out.push(Item {
                    group: "Saved queries",
                    label: format!("Edit saved query “{}”", nq.name),
                    detail: scope,
                    keywords: nq.query.clone(),
                    icon: &icons::PENCIL,
                    shortcut: None,
                    enabled: true,
                    action: Action::EditSaved(nq.key.clone()),
                });
            }
        }
    }
    out
}

/// Fuzzy score of `query` in `text` (lower case): every character in
/// order; runs, word starts and an early start score higher.
fn fuzzy(text: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let t: Vec<char> = text.chars().collect();
    let mut score = 0;
    let mut ti = 0;
    let mut last: Option<usize> = None;
    let mut first = None;
    for qc in query.chars() {
        let mut found = None;
        while ti < t.len() {
            if t[ti] == qc {
                found = Some(ti);
                break;
            }
            ti += 1;
        }
        let i = found?;
        first.get_or_insert(i);
        score += 10;
        if i == 0 || !t[i - 1].is_alphanumeric() {
            score += 8;
        }
        if let Some(l) = last {
            if i == l + 1 {
                score += 6;
            } else {
                score -= (i - l) as i32 * 2;
            }
        }
        last = Some(i);
        ti = i + 1;
    }
    if text.contains(query) {
        score += 30;
        if text.starts_with(query) {
            score += 20;
        }
    }
    Some(score - first.unwrap_or(0) as i32 / 4 - t.len() as i32 / 8)
}

const LIMITS: [(&str, usize); 5] = [
    ("Open tabs", 50),
    ("Commands", 14),
    ("Connections", 8),
    ("Tables", 25),
    ("Saved queries", 10),
];

/// The first case-insensitive occurrence of `q` (already lowercased) in
/// `label`, as byte offsets into `label` itself. Lowercasing can change a
/// character's width, so offsets into the lowercased text are not usable.
fn match_range(label: &str, q: &str) -> Option<std::ops::Range<usize>> {
    let mut lower = String::with_capacity(label.len());
    // For each lowercased byte, the original character it came from.
    let mut origin = Vec::with_capacity(label.len());
    for (at, ch) in label.char_indices() {
        lower.extend(ch.to_lowercase());
        origin.resize(lower.len(), (at, at + ch.len_utf8()));
    }
    let at = lower.find(q).filter(|_| !q.is_empty())?;
    Some(origin[at].0..origin[at + q.len() - 1].1)
}

/// How well every word of the query matches, `None` when one does not.
fn score(words: &[&str], label: &str, detail: &str, keywords: &str) -> Option<i32> {
    let label = label.to_lowercase();
    let keys = format!("{} {}", keywords.to_lowercase(), detail.to_lowercase());
    let mut total = 0;
    for w in words {
        let n = w.chars().count() as i32;
        // A match that is mostly gaps is noise.
        let strong = |v: i32| (v >= n * 14).then_some(v);
        let a = fuzzy(&label, w).and_then(strong).map(|v| v * 2);
        let b = fuzzy(&keys, w).and_then(strong);
        total += a.or(b)?;
    }
    Some(total)
}

fn limit(group: &str) -> usize {
    LIMITS
        .iter()
        .find(|(g, _)| *g == group)
        .map_or(0, |(_, n)| *n)
}

/// The best matching tables of the active connection. A schema can hold many
/// thousands, so they are ranked by position and only those shown are copied.
fn best_tables(s: &App, words: &[&str]) -> Vec<(i32, Item)> {
    let Some(l) = s.active() else {
        return Vec::new();
    };
    let Some(tables) = l.tables() else {
        return Vec::new();
    };
    let mut found: Vec<(i32, usize)> = tables
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            let score = score(words, &t.qualified_name(), t.kind.label(), "")?;
            Some((score, i))
        })
        .collect();
    if !words.is_empty() {
        found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    }
    found
        .into_iter()
        .take(limit("Tables"))
        .map(|(score, i)| {
            let t = &tables[i];
            let item = Item {
                group: "Tables",
                label: t.qualified_name(),
                detail: t.kind.label().to_string(),
                keywords: String::new(),
                icon: &icons::TABLE,
                shortcut: None,
                enabled: true,
                action: Action::Table(l.id, t.clone()),
            };
            (score, item)
        })
        .collect()
}

fn ranked(s: &App, p: &Palette) -> Vec<Item> {
    let q = p.query.text.trim().to_lowercase();
    let words: Vec<&str> = q.split_whitespace().collect();
    let mut scored: Vec<(i32, Item)> = items(s, p.mode, !q.is_empty())
        .into_iter()
        .filter_map(|it| {
            let score = score(&words, &it.label, &it.detail, &it.keywords)?;
            Some((score, it))
        })
        .collect();
    if p.mode != Mode::Tabs {
        scored.extend(best_tables(s, &words));
    }
    if !q.is_empty() {
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    }
    // Each group's best score: the first one seen, when they are sorted.
    let mut best = [i32::MIN; LIMITS.len()];
    let mut groups: [Vec<Item>; LIMITS.len()] = Default::default();
    for (score, it) in scored {
        if let Some(g) = LIMITS.iter().position(|(g, _)| *g == it.group) {
            best[g] = best[g].max(score);
            if groups[g].len() < LIMITS[g].1 {
                groups[g].push(it);
            }
        }
    }
    let mut order: Vec<usize> = (0..LIMITS.len()).collect();
    if !q.is_empty() {
        // Best group first.
        order.sort_by_key(|g| std::cmp::Reverse(best[*g]));
    }
    order
        .into_iter()
        .flat_map(|g| std::mem::take(&mut groups[g]))
        .collect()
}

fn run(s: &mut App, action: Action, tx: &mut Tx) {
    s.palette = None;
    match action {
        Action::Command(c) => crate::commands::run(s, c, tx),
        Action::Tab(t) => crate::tabs::activate(s, t),
        Action::Switch(id) => crate::tabs::open_workspace(s, id),
        // The planner of the Connections page: the entry's own read-only mode,
        // environment and Vault address
        Action::Session(name) => {
            crate::home::connect_entry(s, &dbcrust_gui_core::launcher::session_key(&name))
        }
        Action::Recent(url) => crate::home::connect_recent(s, &url),
        Action::Table(conn, t) => crate::tabs::open_table(s, conn, t),
        Action::Saved { conn, key } => {
            // In the query tab that is open when it is on the connection the
            // query was chosen for (the saved queries listed are that
            // connection's), else in a new tab on it.
            let tab = match s.query(s.active_tab) {
                Some(q) if q.conn == conn => s.active_tab,
                _ => crate::tabs::open_query(s, conn, None, String::new()),
            };
            crate::files::use_saved_query(s, tab, &key);
        }
        Action::EditSaved(key) => crate::settings::saved_queries::edit_saved_query(s, &key),
    }
}

/// Run the item labelled `label`, as ↩ on it does.
#[cfg(test)]
pub(crate) fn run_label(s: &mut App, label: &str, tx: &mut Tx) {
    let item = items(s, Mode::All, true)
        .into_iter()
        .find(|item| item.label == label)
        .unwrap_or_else(|| panic!("no palette item “{label}”"));
    run(s, item.action, tx);
}

fn key(s: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(p) = s.palette.as_ref() else {
        return false;
    };
    let list = ranked(s, p);
    let n = list.len();
    let Some(p) = s.palette.as_mut() else {
        return false;
    };
    match ev.key {
        Key::Down => {
            if n > 0 {
                p.active = (p.active + 1) % n;
                tx.scroll_into_view(format!("pal-{}", p.active));
            }
            true
        }
        Key::Up => {
            if n > 0 {
                p.active = (p.active + n - 1) % n;
                tx.scroll_into_view(format!("pal-{}", p.active));
            }
            true
        }
        Key::Enter => {
            if let Some(it) = list.get(p.active.min(n.saturating_sub(1))) {
                if it.enabled {
                    let a = it.action.clone();
                    run(s, a, tx);
                }
            }
            true
        }
        Key::Escape => {
            s.palette = None;
            true
        }
        _ => false,
    }
}

pub fn view(s: &App, k: &Kit, layer: &mut Vec<El>) {
    let Some(p) = &s.palette else { return };
    let c = &k.c;
    let list = ranked(s, p);
    let active = p.active.min(list.len().saturating_sub(1));
    let q = p.query.text.trim().to_lowercase();
    let mut rows = col().key("palette-rows").w_full().gap(1.0).padding(6.0);
    let mut last_group = "";
    for (i, it) in list.iter().enumerate() {
        if it.group != last_group {
            rows = rows.child(
                row()
                    .h(26.0)
                    .px(10.0)
                    .mt(if i == 0 { 0.0 } else { 4.0 })
                    .center_y()
                    .child(
                        text(it.group)
                            .font(crate::theme::ty::EYEBROW)
                            .color(c.text_faint),
                    ),
            );
            last_group = it.group;
        }
        let is_active = i == active;
        let label_spans = if q.is_empty() {
            Vec::new()
        } else {
            match_range(&it.label, &q)
                .map(|at| vec![Span::new(at.start, at.end).color(c.text_base).weight(600.0)])
                .unwrap_or_default()
        };
        let action = it.action.clone();
        let enabled = it.enabled;
        let mut r = row()
            .key(format!("pal-{i}"))
            .role("option")
            .checked(is_active)
            .w_full()
            .h(36.0)
            .px(10.0)
            .gap(10.0)
            .radius(7.0)
            .center_y()
            .cursor(Cursor::Pointer)
            .opacity(if enabled { 1.0 } else { 0.45 })
            .child(icon(it.icon, 15.0).color(if is_active { c.icon_base } else { c.icon_muted }))
            .child(
                rich(it.label.clone(), label_spans)
                    .font(k.ty.ui)
                    .color(c.text_base)
                    .truncate()
                    .shrink()
                    .min_w(0.0),
            )
            .child(
                text(it.detail.clone())
                    .font(k.ty.text_small)
                    .color(c.text_faint)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            );
        if let Some(sc) = &it.shortcut {
            r = r.child(text(sc.clone()).font(k.ty.text_small).color(c.text_faint));
        }
        r = if is_active {
            r.fill(c.layer_02)
        } else {
            r.hover(c.hover)
        };
        rows = rows.child(r.on_press(move |s: &mut App, tx: &mut Tx| {
            if enabled {
                run(s, action.clone(), tx);
            }
        }));
    }
    if list.is_empty() {
        rows = rows.child(
            row()
                .h(60.0)
                .w_full()
                .center()
                .child(text("Nothing matches").font(k.ty.ui).color(c.text_faint)),
        );
    }
    let placeholder = match p.mode {
        Mode::All => "Search commands, connections, tables, queries…",
        Mode::Tabs => "Go to tab…",
    };
    let input = TextInput::new(&p.query)
        .width(None)
        .placeholder(placeholder)
        .leading_icon(&icons::SEARCH)
        .plain()
        .large()
        .label("Search")
        .on_edit(|s: &mut App| palette_edit(s))
        .on_change(|s: &mut App, _tx: &mut Tx| {
            if let Some(p) = s.palette.as_mut() {
                p.active = 0;
            }
        })
        .on_key(|s: &mut App, ev: &KeyEvent, tx: &mut Tx| key(s, ev, tx))
        .build(k);
    let footer = row()
        .w_full()
        .h(34.0)
        .px(14.0)
        .gap(14.0)
        .center_y()
        .child(widgets::hint(k, &["↑", "↓"], "navigate"))
        .child(widgets::hint(k, &["↵"], "select"))
        .child(widgets::hint(k, &["esc"], "close"))
        .child(el().grow(1.0))
        .child(
            text(format!("{} results", list.len()))
                .font(k.ty.text_small)
                .color(c.text_faint),
        );
    let panel = col()
        .key("palette")
        .role("dialog")
        .label("Command palette")
        .w(620.0)
        .max_h(520.0)
        .radius(12.0)
        // Not `surface_float`: OpenCode keeps that one dark in light mode too
        // (inverted tooltips), where the palette's text could not be read.
        .fill(c.surface_raised)
        .border(1.0, c.border_weak)
        .clip_rounded(12.0)
        .child(row().w_full().h(52.0).px(8.0).center_y().child(input))
        .child(widgets::rule(k))
        .child(
            col()
                .w_full()
                .shrink()
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(rows),
        )
        .child(widgets::rule(k))
        .child(footer)
        .token_motion(k.motion.overlay);
    let panel = k
        .elevate(panel, &k.elevation.overlay)
        .modal(true, |s: &mut App| s.palette = None)
        .modal_click_outside(true);
    layer.push(
        el().key("palette-scrim")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(k.alpha(c.scrim, 0.6))
            .token_motion(k.motion.overlay)
            .a11y_hidden(),
    );
    layer.push(
        col()
            .key("palette-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .items_center()
            .pt(84.0)
            .child(panel),
    );
}

fn palette_edit(s: &mut App) -> &mut TextEdit {
    match s.palette.as_mut() {
        Some(p) => &mut p.query,
        None => &mut s.scratch_edit,
    }
}

#[cfg(test)]
mod tests {
    use super::{fuzzy, match_range};

    #[test]
    fn contiguous_and_early_matches_score_higher() {
        let a = fuzzy("run statement", "run").unwrap();
        let b = fuzzy("return all", "run").unwrap();
        assert!(a > b);
        assert!(fuzzy("settings", "xyz").is_none());
    }

    #[rstest::rstest]
    #[case::widening("İİİ stan", "stan")]
    #[case::accented("Straße Ünits", "ünits")]
    #[case::inside_one_character("İ", "i")]
    fn highlights_land_on_characters_of_the_label(#[case] label: &str, #[case] q: &str) {
        let range = match_range(label, q).expect("a match");
        let shown = &label[range];
        assert!(shown.to_lowercase().starts_with(q), "{shown:?}");
    }

    /// A schema can hold many thousands of tables: only those shown are built.
    #[test]
    fn only_the_shown_tables_are_built() {
        use super::*;
        let mut s = App::demo();
        let summary = dbcrust_gui_core::types::ConnectionSummary {
            id: dbcrust_gui_core::ConnectionId::next(),
            db_type: dbcrust_gui_core::DatabaseType::PostgreSQL,
            database: "shop".into(),
            host: "localhost".into(),
            port: 5432,
            user: "analyst".into(),
            display_url: "postgres://localhost/shop".into(),
            label: "shop".into(),
            session_name: None,
            read_only: false,
            query_scope: None,
        };
        let id = crate::conns::register(&mut s, None, summary, None, None);
        let tables = (0..5_000)
            .map(|n| dbcrust_gui_core::types::TableEntry {
                schema: None,
                name: format!("orders_{n:04}"),
                kind: dbcrust_gui_core::types::TableKind::Table,
                owner: None,
            })
            .collect();
        s.conn_mut(id).expect("connected").schema =
            crate::conns::SchemaState::Ready(std::sync::Arc::new(tables));
        assert!(
            items(&s, Mode::All, true)
                .iter()
                .all(|i| i.group != "Tables")
        );
        let mut palette = Palette {
            mode: Mode::All,
            query: TextEdit::new("orders_4999"),
            active: 0,
        };
        assert_eq!(ranked(&s, &palette)[0].label, "orders_4999");
        palette.query = TextEdit::new("orders");
        let shown = ranked(&s, &palette);
        assert_eq!(shown.iter().filter(|i| i.group == "Tables").count(), 25);
    }
}
