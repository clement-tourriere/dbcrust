//! Settings › Saved queries: every saved query (all scopes) in a searchable
//! list, and an editor for the selected one — name, scope, description, SQL
//! and its `$1`… parameters. Shared with the command line.
//!
//! Unsaved edits are never replaced without asking; every write runs off the
//! UI thread.

use crate::app::App;
use crate::icons;
use crate::widgets;
use crate::writes::Written;
use dbcrust_gui_core::DatabaseType;
use dbcrust_gui_core::dbcrust_app::config::{NamedQueriesStorage, NamedQueryScope};
use dbcrust_gui_core::store::{SavedQuery, scope_label};
use rune::{Cursor, Cx, El, ScrollSpec, TextEdit, TextStyle, Tx, col, el, row, text, text_input};
use rune_kit::syntax::{Highlighter, SyntaxTheme};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Kit, Select, TextInput};
use std::sync::Arc;

#[derive(Default)]
pub struct Manager {
    pub all: Arc<Vec<SavedQuery>>,
    pub search: TextEdit,
    pub selected: Option<String>,
    /// Editing: `None` key for a new query.
    pub editing: Option<Draft>,
    pub scope_open: bool,
    pub error: Option<String>,
    /// Which scopes the list shows.
    pub filter: ScopeFilter,
    pub filter_open: bool,
    /// Waiting for "Discard changes?".
    pub pending: Option<Pending>,
    /// A save or delete is running.
    pub saving: bool,
    /// ⌘S while one was: that editor saves again once it lands.
    save_again: Option<(u64, Contents)>,
    /// The editor and the contents being written.
    writing: Option<(u64, Contents)>,
}

/// Name, description, SQL and scope.
type Contents = (String, String, String, NamedQueryScope);

/// What leaving the edited query goes to.
#[derive(Clone, Debug, PartialEq)]
pub enum Pending {
    Select(String),
    New,
    Close,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum ScopeFilter {
    #[default]
    All,
    Global,
    Engine(DatabaseType),
    Sessions,
}

impl ScopeFilter {
    fn label(&self) -> String {
        match self {
            Self::All => "All scopes".into(),
            Self::Global => "Global".into(),
            Self::Engine(engine) => {
                dbcrust_gui_core::DatabaseTypeExt::display_name(engine).to_string()
            }
            Self::Sessions => "Sessions".into(),
        }
    }

    fn matches(&self, scope: &NamedQueryScope) -> bool {
        match (self, scope) {
            (Self::All, _) => true,
            (Self::Global, NamedQueryScope::Global) => true,
            (Self::Engine(engine), NamedQueryScope::DatabaseType(scope)) => engine == scope,
            (Self::Sessions, NamedQueryScope::Session(_)) => true,
            _ => false,
        }
    }
}

static DRAFT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub struct Draft {
    /// Tells a finished write whether this editor is still the one it saved.
    id: u64,
    pub key: Option<String>,
    pub name: TextEdit,
    pub description: TextEdit,
    pub sql: TextEdit,
    pub scope: NamedQueryScope,
    pub original: Contents,
}

impl Draft {
    fn of(q: &SavedQuery) -> Draft {
        let desc = q.description.clone().unwrap_or_default();
        Draft {
            id: next_draft_id(),
            key: Some(q.key.clone()),
            name: TextEdit::new(q.name.clone()),
            description: TextEdit::new(desc.clone()),
            sql: TextEdit::new(q.query.clone()),
            scope: q.scope.clone(),
            original: (q.name.clone(), desc, q.query.clone(), q.scope.clone()),
        }
    }

    fn blank() -> Draft {
        Draft {
            id: next_draft_id(),
            key: None,
            name: TextEdit::new(""),
            description: TextEdit::new(""),
            sql: TextEdit::new(""),
            scope: NamedQueryScope::Global,
            original: (
                String::new(),
                String::new(),
                String::new(),
                NamedQueryScope::Global,
            ),
        }
    }

    pub fn dirty(&self) -> bool {
        self.contents() != self.original
    }

    fn contents(&self) -> Contents {
        (
            self.name.text.clone(),
            self.description.text.clone(),
            self.sql.text.clone(),
            self.scope.clone(),
        )
    }
}

/// The name of the edited query when a quit would lose its edits: they are
/// neither saved nor being written.
pub fn unsaved_edits(s: &App) -> Option<String> {
    let m = &s.settings.saved;
    let d = m.editing.as_ref()?;
    // What is being written will be the stored text, not `original`
    let lost = match &m.writing {
        Some((id, written)) if *id == d.id => *written != d.contents(),
        _ => d.dirty(),
    };
    lost.then(|| d.name.text.trim().to_string())
}

/// The write is over: a ⌘S pressed meanwhile is done now, if its editor is
/// still there.
fn write_finished(s: &mut App, landed: bool) {
    let m = &mut s.settings.saved;
    m.saving = false;
    m.writing = None;
    let again = m.save_again.take();
    if landed
        && let Some((id, contents)) = again
        && m.editing.as_ref().is_some_and(|d| d.id == id)
    {
        save_contents(s, contents);
    }
}

fn next_draft_id() -> u64 {
    DRAFT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// "Global", "PostgreSQL", "Session prod".
pub(crate) fn scope_chip(scope: &NamedQueryScope) -> String {
    let label = scope_label(scope);
    let mut c = label.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => label,
    }
}

pub fn ensure(s: &mut App) {
    refresh(s);
}

pub fn refresh(s: &mut App) {
    s.settings.saved.all = s.store.all_named_queries();
    // A clean editor follows the stored query; one with edits is left alone.
    let m = &mut s.settings.saved;
    if let Some(d) = &m.editing {
        if !d.dirty() {
            if let Some(key) = &d.key {
                match m.all.iter().find(|q| &q.key == key) {
                    Some(q) => m.editing = Some(Draft::of(q)),
                    None => m.editing = None,
                }
            }
        }
    }
}

pub fn select(s: &mut App, key: String) {
    let m = &mut s.settings.saved;
    if m.editing
        .as_ref()
        .is_some_and(|d| d.key.as_ref() == Some(&key))
    {
        m.selected = Some(key);
        return;
    }
    leave(s, Pending::Select(key));
}

/// Move on from the edited query, asking first when it has unsaved edits.
pub fn leave(s: &mut App, next: Pending) {
    let m = &mut s.settings.saved;
    if m.editing.as_ref().is_some_and(Draft::dirty) {
        m.pending = Some(next);
    } else {
        go(s, next);
    }
}

/// "Discard changes": go where the user was heading.
pub fn discard(s: &mut App) {
    if let Some(next) = s.settings.saved.pending.take() {
        go(s, next);
    }
}

fn go(s: &mut App, next: Pending) {
    let m = &mut s.settings.saved;
    match next {
        Pending::Select(key) => {
            if let Some(q) = m.all.iter().find(|q| q.key == key) {
                m.editing = Some(Draft::of(q));
                m.selected = Some(key);
            }
        }
        Pending::New => {
            m.editing = Some(Draft::blank());
            m.selected = None;
        }
        Pending::Close => {
            m.editing = None;
            m.selected = None;
        }
    }
    m.error = None;
}

/// A new, unsaved copy of the query being edited, edits included.
pub fn duplicate(s: &mut App) {
    let m = &mut s.settings.saved;
    let Some(d) = &m.editing else { return };
    // A session scope belongs to the command line: the copy is global
    let scope = match &d.scope {
        NamedQueryScope::Session(_) => NamedQueryScope::Global,
        scope => scope.clone(),
    };
    let original = d.name.text.trim().to_string();
    let name = (1..)
        .map(|n| match n {
            1 => format!("{original} copy"),
            n => format!("{original} copy {n}"),
        })
        .find(|name| {
            let key = NamedQueriesStorage::generate_key(name, &scope);
            !m.all.iter().any(|q| q.key == key)
        })
        .unwrap_or_default();
    let mut copy = Draft::blank();
    copy.name.replace_text(name);
    copy.description.replace_text(d.description.text.clone());
    copy.sql.replace_text(d.sql.text.clone());
    copy.scope = scope;
    m.editing = Some(copy);
    m.selected = None;
    m.error = None;
}

fn params(sql: &str) -> Vec<String> {
    let mut numbered: Vec<u32> = Vec::new();
    let mut star = false;
    let mut at = false;
    let bytes: Vec<char> = sql.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == '$' {
            let mut j = i + 1;
            let mut n = String::new();
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                n.push(bytes[j]);
                j += 1;
            }
            if let Ok(v) = n.parse::<u32>() {
                if !numbered.contains(&v) {
                    numbered.push(v);
                }
            } else if j < bytes.len() && bytes[j] == '*' {
                star = true;
            } else if j < bytes.len() && bytes[j] == '@' {
                at = true;
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    numbered.sort();
    let mut out: Vec<String> = numbered.into_iter().map(|n| format!("${n}")).collect();
    if star {
        out.push("$*".into());
    }
    if at {
        out.push("$@".into());
    }
    out
}

/// Save the edited query (the button, ⌘S).
pub fn save(s: &mut App) {
    let m = &mut s.settings.saved;
    if m.saving {
        m.save_again = m.editing.as_ref().map(|d| (d.id, d.contents()));
        return;
    }
    if let Some(d) = &m.editing {
        let contents = d.contents();
        save_contents(s, contents);
    }
}

/// Save `written`, what the editor held when ⌘S was pressed.
fn save_contents(s: &mut App, written: Contents) {
    let Some(d) = &s.settings.saved.editing else {
        return;
    };
    if written == d.original {
        return;
    }
    let (name, description, sql, scope) = written.clone();
    let name = name.trim().to_string();
    if name.is_empty() {
        s.settings.saved.error = Some("Enter a name for the saved query.".into());
        return;
    }
    if sql.trim().is_empty() {
        s.settings.saved.error = Some("Write SQL for the saved query.".into());
        return;
    }
    let desc = Some(description.trim().to_string()).filter(|t| !t.is_empty());
    let (id, key) = (d.id, d.key.clone());
    s.settings.saved.writing = Some((id, written.clone()));
    s.settings.saved.saving = true;
    s.settings.saved.error = None;
    let store = s.store.clone();
    let stored_name = name.clone();
    let write = s.writes.query();
    let failed = format!("Couldn't save “{name}”");
    s.tasks.blocking(
        move || {
            write.run(&failed, |moved| {
                let key = key.map(|key| moved.get(&key).cloned().unwrap_or(key));
                let new_key = store
                    .update_named_query(key.as_deref(), &stored_name, &sql, scope, desc)
                    .map_err(|e| e.to_string())?;
                // Renamed: saves still asked for under an old key follow
                for to in moved
                    .values_mut()
                    .filter(|to| key.as_ref().is_some_and(|key| **to == *key))
                {
                    *to = new_key.clone();
                }
                Ok(new_key)
            })
        },
        move |s, result, _| {
            let landed = matches!(result, Written::Done(_));
            match result {
                Written::Done(new_key) => {
                    let m = &mut s.settings.saved;
                    if let Some(d) = m.editing.as_mut().filter(|d| d.id == id) {
                        d.key = Some(new_key.clone());
                        d.original = written;
                        m.selected = Some(new_key);
                    }
                    crate::settings::storage_changed(s);
                    s.notices.success(format!("Saved “{name}”"), None);
                }
                Written::Failed { number, error } => {
                    s.writes.told(number);
                    match s.settings.saved.editing.as_ref() {
                        Some(d) if d.id == id => s.settings.saved.error = Some(error),
                        _ => s.notices.error(format!("Couldn't save “{name}”"), error),
                    }
                }
                Written::Superseded => {}
            }
            write_finished(s, landed);
        },
    );
}

pub fn delete(s: &mut App, key: String) {
    if s.settings.saved.saving {
        return;
    }
    // The neighbour takes the selection
    let shown: Vec<String> = shown(&s.settings.saved)
        .iter()
        .map(|q| q.key.clone())
        .collect();
    let next = shown.iter().position(|k| *k == key).and_then(|at| {
        shown
            .get(at + 1)
            .or_else(|| at.checked_sub(1).and_then(|at| shown.get(at)))
            .cloned()
    });
    s.settings.saved.saving = true;
    let store = s.store.clone();
    let deleted = key.clone();
    let write = s.writes.query();
    s.tasks.blocking(
        move || {
            write.run("Couldn't delete the saved query", |moved| {
                let key = moved.get(&deleted).unwrap_or(&deleted).clone();
                let deleted = store.delete_named_query(&key).map_err(|e| e.to_string())?;
                // A later query of that name is not the one that moved there
                moved.retain(|_, to| *to != key);
                Ok(deleted)
            })
        },
        move |s, result, _| {
            let landed = matches!(result, Written::Done(_));
            match result {
                Written::Done(_) => {
                    let m = &mut s.settings.saved;
                    // Its edits go with it
                    if m.editing.as_ref().is_some_and(|d| d.key == Some(key)) {
                        m.editing = None;
                        m.selected = None;
                    }
                    crate::settings::storage_changed(s);
                    if s.settings.saved.editing.is_none()
                        && let Some(next) = next
                    {
                        go(s, Pending::Select(next));
                    }
                }
                Written::Failed { number, error } => {
                    s.writes.told(number);
                    s.notices.error("Couldn't delete the saved query", error);
                }
                Written::Superseded => {}
            }
            write_finished(s, landed);
        },
    );
}

/// The list's queries: the scope filter, then the search.
fn shown(m: &Manager) -> Vec<&SavedQuery> {
    let q = m.search.text.trim().to_lowercase();
    m.all
        .iter()
        .filter(|sq| m.filter.matches(&sq.scope))
        .filter(|sq| {
            q.is_empty()
                || sq.name.to_lowercase().contains(&q)
                || sq.query.to_lowercase().contains(&q)
                || sq
                    .description
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&q)
        })
        .collect()
}

fn draft_edit(s: &mut App, which: u8) -> &mut TextEdit {
    match s.settings.saved.editing.as_mut() {
        Some(d) => match which {
            0 => &mut d.name,
            1 => &mut d.description,
            _ => &mut d.sql,
        },
        None => &mut s.scratch_edit,
    }
}

pub fn view(s: &App, k: &Kit, _cx: &mut Cx<App>, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let m = &s.settings.saved;
    let shown = shown(m);
    let mut filters = vec![ScopeFilter::All, ScopeFilter::Global];
    for sq in m.all.iter() {
        if let NamedQueryScope::DatabaseType(engine) = &sq.scope {
            let engine = ScopeFilter::Engine(engine.clone());
            if !filters.contains(&engine) {
                filters.push(engine);
            }
        }
    }
    filters.push(ScopeFilter::Sessions);
    let labels: Vec<String> = filters.iter().map(ScopeFilter::label).collect();
    let current_filter = m.filter.label();
    let scope_filter = Select::new("scope-filter", &labels)
        .label("Show")
        .appearance(rune_kit::SelectAppearance::Field)
        .current(Some(&current_filter))
        .width(300.0)
        .open(m.filter_open)
        .on_toggle(|s: &mut App| s.settings.saved.filter_open = !s.settings.saved.filter_open)
        .on_close(|s: &mut App| s.settings.saved.filter_open = false)
        .on_choose(move |s: &mut App, v: &str, _tx: &mut Tx| {
            if let Some(filter) = filters.iter().find(|f| f.label() == v) {
                s.settings.saved.filter = filter.clone();
            }
            s.settings.saved.filter_open = false;
        })
        .build(k, layer);
    let mut list = col().w_full().gap(2.0);
    for sq in &shown {
        let key = sq.key.clone();
        let active = m.selected.as_deref() == Some(sq.key.as_str());
        let preview = sq
            .query
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("--"))
            .unwrap_or("")
            .chars()
            .take(120)
            .collect::<String>();
        let mut r = col()
            .w_full()
            .px(10.0)
            .py(8.0)
            .gap(3.0)
            .radius(8.0)
            .cursor(Cursor::Pointer)
            .child(
                row()
                    .gap(6.0)
                    .center_y()
                    .child(
                        text(sq.name.clone())
                            .font(k.ty.ui_medium)
                            .color(c.text_base)
                            .grow(1.0)
                            .truncate(),
                    )
                    .child(widgets::chip(
                        k,
                        scope_chip(&sq.scope),
                        c.text_muted,
                        c.layer_02,
                    )),
            )
            .child(
                text(preview)
                    .font(TextStyle {
                        size: 11.5,
                        ..k.ty.mono
                    })
                    .color(c.text_faint)
                    .truncate(),
            )
            .on_press(move |s: &mut App| select(s, key.clone()));
        r = if active {
            r.fill(c.layer_02)
        } else {
            r.hover(c.hover)
        };
        list = list.child(r);
    }
    if shown.is_empty() {
        list = list.child(
            text(if m.all.is_empty() {
                "No saved queries yet. Create one here, or use Save in a query tab."
            } else {
                "No saved query matches."
            })
            .font(k.ty.text_small)
            .color(c.text_faint)
            .wrap()
            .padding(10.0),
        );
    }
    let left = col()
        .w(300.0)
        .h_full()
        .gap(10.0)
        .child(
            row()
                .w_full()
                .gap(6.0)
                .child(
                    row().grow(1.0).min_w(0.0).child(
                        TextInput::new(&m.search)
                            .width(None)
                            .placeholder("Search saved queries")
                            .leading_icon(&icons::SEARCH)
                            .on_edit(|s: &mut App| &mut s.settings.saved.search)
                            .build(k),
                    ),
                )
                .child(widgets::icon_button(
                    k,
                    &icons::PLUS,
                    "New saved query",
                    |s: &mut App, _| leave(s, Pending::New),
                )),
        )
        .child(scope_filter)
        .child(
            text(format!("{} queries", shown.len()))
                .font(k.ty.text_small)
                .color(c.text_faint)
                .px(4.0),
        )
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(list),
        );

    let right: El = match &m.editing {
        None => widgets::empty_state(
            k,
            &icons::BOOKMARK,
            if m.all.is_empty() {
                "Saved queries keep SQL you run often"
            } else {
                "Select a saved query to edit it"
            },
            "Use $1, $2 for parameters; $* takes them all. The command line runs them with \\n name.",
            Some(
                Button::new("New saved query")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .icon(&icons::PLUS)
                    .on_press(|s: &mut App| leave(s, Pending::New))
                    .build(k),
            ),
        ),
        Some(d) => editor(s, d, k, layer),
    };
    if m.pending.is_some() {
        confirm_discard(m, k, layer);
    }
    row()
        .key("saved-queries")
        .w_full()
        .h(560.0)
        .gap(16.0)
        .child(left)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .radius(10.0)
                .fill(c.layer_01)
                .border(1.0, c.border_weak)
                .child(right),
        )
}

/// "Discard changes?" before the editor is replaced.
fn confirm_discard(m: &Manager, k: &Kit, layer: &mut Vec<El>) {
    let title = match &m.editing {
        Some(d) if d.key.is_some() => format!("Discard changes to “{}”?", d.original.0),
        _ => "Discard the new saved query?".to_string(),
    };
    let actions = row()
        .w_full()
        .gap(8.0)
        .justify_end()
        .child(
            Button::new("Keep editing")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut App| s.settings.saved.pending = None)
                .build(k),
        )
        .child(
            Button::new("Discard changes")
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut App| discard(s))
                .build(k),
        );
    Dialog::new("discard-saved-query", title)
        .open(true)
        .width(420.0)
        .child(
            col()
                .w_full()
                .gap(16.0)
                .child(
                    text("Your edits to this saved query are not saved.")
                        .font(k.ty.ui)
                        .color(k.c.text_muted)
                        .wrap(),
                )
                .child(actions),
        )
        .on_close(|s: &mut App| s.settings.saved.pending = None)
        .build(k, layer);
}

fn editor(s: &App, d: &Draft, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let m = &s.settings.saved;
    let mut scopes: Vec<String> = vec!["Global · every connection".into()];
    scopes.extend(
        DatabaseType::supported_types()
            .iter()
            .map(|t| dbcrust_gui_core::DatabaseTypeExt::display_name(t).to_string()),
    );
    let current = match &d.scope {
        NamedQueryScope::Global => "Global · every connection".to_string(),
        NamedQueryScope::DatabaseType(t) => {
            dbcrust_gui_core::DatabaseTypeExt::display_name(t).to_string()
        }
        NamedQueryScope::Session(name) => format!("Session {name}"),
    };
    let session_scope = matches!(d.scope, NamedQueryScope::Session(_));
    let scope: El = if session_scope {
        text(current.clone()).font(k.ty.ui).color(c.text_muted)
    } else {
        Select::new("scope", &scopes)
            .label("Scope")
            .appearance(rune_kit::SelectAppearance::Field)
            .current(Some(&current))
            .width(240.0)
            .open(m.scope_open)
            .on_toggle(|s: &mut App| s.settings.saved.scope_open = !s.settings.saved.scope_open)
            .on_close(|s: &mut App| s.settings.saved.scope_open = false)
            .on_choose(|s: &mut App, v: &str, _tx: &mut Tx| {
                let scope = DatabaseType::supported_types()
                    .into_iter()
                    .find(|t| dbcrust_gui_core::DatabaseTypeExt::display_name(t) == v)
                    .map(NamedQueryScope::DatabaseType)
                    .unwrap_or(NamedQueryScope::Global);
                if let Some(d) = s.settings.saved.editing.as_mut() {
                    d.scope = scope;
                }
                s.settings.saved.scope_open = false;
            })
            .build(k, layer)
    };
    let label = |t: &str| {
        text(t.to_string())
            .font(k.ty.text_small_medium)
            .color(c.text_muted)
    };
    let editor_style = TextStyle {
        size: 13.0,
        line_height: 20.0,
        ..k.ty.mono
    };
    let sql = text_input(&d.sql, editor_style)
        .key("saved-sql")
        .label("SQL")
        .w_full()
        .min_h(160.0)
        .padding(10.0)
        .color(c.text_base)
        .caret(c.text_base, k.selection())
        .placeholder("SELECT … — use $1, $2 for parameters", c.text_faint)
        .decorations(SyntaxTheme::from_kit(k).spans(
            &Highlighter::builtin().highlight(Some("sql"), &d.sql.text),
            0,
        ))
        .on_edit(|s: &mut App| draft_edit(s, 2))
        .on_submit(|s: &mut App, _tx: &mut Tx| draft_edit(s, 2).insert("\n"));
    let p = params(&d.sql.text);
    let mut chips = row().gap(6.0).flex_wrap();
    for param in &p {
        chips = chips.child(widgets::chip(k, param.clone(), c.text_accent, c.layer_02));
    }
    let key = d.key.clone();
    let dirty = d.dirty();
    let mut footer = row().w_full().gap(8.0).center_y().child(
        Button::new(if d.key.is_none() {
            "Save query"
        } else {
            "Save changes"
        })
        .variant(ButtonVariant::Submit)
        .control_size(ControlSize::Small)
        .disabled(!dirty || m.saving)
        .on_press(|s: &mut App| save(s))
        .build(k),
    );
    if let Some(key) = key.clone() {
        let (k1, k2) = (key.clone(), key.clone());
        footer = footer
            .child(Button::new("Open in new tab").variant(ButtonVariant::Ghost).control_size(ControlSize::Small).on_press(move |s: &mut App| open_in_tab(s, &k1)).build(k))
            .child(
                Button::new("Duplicate")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .icon(&icons::COPY)
                    .on_press(|s: &mut App| duplicate(s))
                    .build(k),
            )
            .child(el().grow(1.0))
            .child(
                Button::new("Delete…").variant(ButtonVariant::Ghost).control_size(ControlSize::Small).icon(&icons::TRASH).on_press(move |s: &mut App| {
                    let name = s.settings.saved.all.iter().find(|q| q.key == k2).map(|q| q.name.clone()).unwrap_or_default();
                    s.dialog = Some(crate::dialogs::Dialog::Confirm(crate::dialogs::Confirm {
                        title: format!("Delete saved query “{name}”?"),
                        body: "It is removed for every connection, in the app and the command line.".into(),
                        confirm: "Delete saved query".into(),
                        danger: true,
                        action: crate::dialogs::ConfirmAction::DeleteSavedQuery(k2.clone()),
                    }));
                }).build(k),
            );
    } else {
        footer = footer.child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut App| leave(s, Pending::Close))
                .build(k),
        );
    }
    let mut body = col()
        .w_full()
        .gap(14.0)
        .padding(18.0)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    text(if d.key.is_none() {
                        "New saved query".to_string()
                    } else {
                        d.name.text.clone()
                    })
                    .font(crate::theme::ty::HEADING)
                    .color(c.text_base)
                    .truncate(),
                )
                .child(if dirty {
                    text("· Edited").font(k.ty.text_small).color(c.text_faint)
                } else {
                    el()
                }),
        )
        .child(
            row()
                .w_full()
                .gap(12.0)
                .items_start()
                .child(
                    col().grow(1.0).gap(6.0).child(label("Name")).child(
                        TextInput::new(&d.name)
                            .width(None)
                            .placeholder("monthly_revenue")
                            .on_edit(|s: &mut App| draft_edit(s, 0))
                            .build(k),
                    ),
                )
                .child(col().gap(6.0).child(label("Scope")).child(scope)),
        )
        .child(
            col().w_full().gap(6.0).child(label("Description")).child(
                TextInput::new(&d.description)
                    .width(None)
                    .placeholder("Optional")
                    .on_edit(|s: &mut App| draft_edit(s, 1))
                    .build(k),
            ),
        )
        .child(
            col().w_full().gap(6.0).child(label("SQL")).child(
                col()
                    .w_full()
                    .radius(8.0)
                    .fill(c.bg_base)
                    .border(1.0, c.border_weak)
                    .child(sql),
            ),
        );
    if !p.is_empty() {
        body = body.child(
            row()
                .gap(8.0)
                .center_y()
                .child(label("Parameters"))
                .child(chips),
        );
    }
    if let Some(e) = &m.error {
        body = body.child(
            text(e.clone())
                .font(k.ty.text_small)
                .color(c.danger.fg)
                .wrap(),
        );
    }
    col()
        .w_full()
        .h_full()
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(body),
        )
        .child(row().w_full().px(18.0).py(12.0).child(footer))
}

/// Open what the editor shows; the stored query is what the tab compares
/// with. The tab is bound only to a connection the edited scope covers.
pub fn open_in_tab(s: &mut App, key: &str) {
    let Some(q) = s.settings.saved.all.iter().find(|q| q.key == key).cloned() else {
        return;
    };
    let edited = s
        .settings
        .saved
        .editing
        .as_ref()
        .filter(|d| d.key.as_deref() == Some(key));
    let sql = edited.map_or_else(|| q.query.clone(), |d| d.sql.text.clone());
    let scope = edited.map_or_else(|| q.scope.clone(), |d| d.scope.clone());
    open_bound(s, &q, sql, scope);
}

/// Edit a saved query: a new tab holding its SQL as written, marked as
/// editing it (⌘S updates it). The way to change one from the editor, the
/// palette or the bookmark menu; using a saved query never binds a tab.
pub fn edit_saved_query(s: &mut App, key: &str) {
    let Some(q) = s.store.saved_query(key) else {
        s.notices.warning(
            "That saved query is gone",
            "It was deleted or renamed since the list was drawn.",
        );
        return;
    };
    let (sql, scope) = (q.query.clone(), q.scope.clone());
    open_bound(s, &q, sql, scope);
}

fn open_bound(s: &mut App, q: &SavedQuery, sql: String, scope: NamedQueryScope) {
    let matching = |covers: &dyn Fn(&crate::conns::Live) -> bool| {
        s.active()
            .filter(|l| covers(l))
            .or_else(|| s.conns.iter().find(|l| covers(l)))
            .map(|l| l.id)
    };
    let conn = match &scope {
        NamedQueryScope::Global => s.active_conn,
        NamedQueryScope::DatabaseType(t) => matching(&|l| &l.summary.db_type == t),
        // The scope is the connection's identifier (see `ConnectionInfo::session_identifier`).
        NamedQueryScope::Session(id) => matching(&|l| l.summary.query_scope.as_ref() == Some(id)),
    };
    let tab = crate::tabs::open_query(s, conn, Some(q.name.clone()), sql);
    if let Some(t) = s.query_mut(tab) {
        t.target = Some(crate::query::SaveTarget::Saved {
            key: q.key.clone(),
            name: q.name.clone(),
        });
        t.saved_text = Some(q.query.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case(ScopeFilter::All, &["a", "p", "s"])]
    #[case(ScopeFilter::Global, &["a"])]
    #[case(ScopeFilter::Engine(DatabaseType::PostgreSQL), &["p"])]
    #[case(ScopeFilter::Sessions, &["s"])]
    fn the_scope_filter_narrows_the_list(#[case] filter: ScopeFilter, #[case] names: &[&str]) {
        let query = |name: &str, scope| SavedQuery {
            key: NamedQueriesStorage::generate_key(name, &scope),
            name: name.into(),
            query: "select 1".into(),
            scope,
            description: None,
            created_at: None,
        };
        let manager = Manager {
            all: Arc::new(vec![
                query("a", NamedQueryScope::Global),
                query("p", NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL)),
                query("s", NamedQueryScope::Session("prod".into())),
            ]),
            filter,
            ..Default::default()
        };
        let listed: Vec<&str> = shown(&manager).iter().map(|q| q.name.as_str()).collect();
        assert_eq!(listed, names);
    }

    #[test]
    fn parameters_are_listed_in_numeric_order() {
        assert_eq!(
            params("select $2, $1, $10 from t where x = $1"),
            vec!["$1", "$2", "$10"]
        );
        assert_eq!(params("select $* , $@"), vec!["$*", "$@"]);
    }
}
