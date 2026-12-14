//! Settings › Saved queries: every saved query (all scopes) in a searchable
//! list, and an editor for the selected one — name, scope, description, SQL
//! and its `$1`… parameters. Shared with the command line.

use crate::app::App;
use crate::icons;
use crate::widgets;
use dbcrust_gui_core::DatabaseType;
use dbcrust_gui_core::dbcrust_app::config::NamedQueryScope;
use dbcrust_gui_core::store::{SavedQuery, scope_label};
use rune::{Cursor, Cx, El, ScrollSpec, TextEdit, TextStyle, Tx, col, el, row, text, text_input};
use rune_kit::syntax::{Highlighter, SyntaxTheme};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Select, TextInput};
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
}

pub struct Draft {
    pub key: Option<String>,
    pub name: TextEdit,
    pub description: TextEdit,
    pub sql: TextEdit,
    pub scope: NamedQueryScope,
    pub original: (String, String, String, NamedQueryScope),
}

impl Draft {
    fn of(q: &SavedQuery) -> Draft {
        let desc = q.description.clone().unwrap_or_default();
        Draft {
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
        (
            self.name.text.clone(),
            self.description.text.clone(),
            self.sql.text.clone(),
            self.scope.clone(),
        ) != self.original
    }
}

/// "Global", "PostgreSQL", "Session prod".
fn scope_chip(scope: &NamedQueryScope) -> String {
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
    if let Some(q) = m.all.iter().find(|q| q.key == key) {
        m.editing = Some(Draft::of(q));
        m.selected = Some(key);
        m.error = None;
    }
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

fn save(s: &mut App) {
    let Some(d) = &s.settings.saved.editing else {
        return;
    };
    let name = d.name.text.trim().to_string();
    let sql = d.sql.text.clone();
    if name.is_empty() {
        s.settings.saved.error = Some("Enter a name for the saved query.".into());
        return;
    }
    if sql.trim().is_empty() {
        s.settings.saved.error = Some("Write SQL for the saved query.".into());
        return;
    }
    let desc = Some(d.description.text.trim().to_string()).filter(|t| !t.is_empty());
    let (key, scope) = (d.key.clone(), d.scope.clone());
    match s
        .store
        .update_named_query(key.as_deref(), &name, &sql, scope, desc)
    {
        Ok(new_key) => {
            refresh(s);
            select(s, new_key);
            s.notices.success(format!("Saved “{name}”"), None);
        }
        Err(e) => s.settings.saved.error = Some(e.to_string()),
    }
}

pub fn delete(s: &mut App, key: String) {
    match s.store.delete_named_query(&key) {
        Ok(_) => {
            let m = &mut s.settings.saved;
            m.editing = None;
            m.selected = None;
            refresh(s);
        }
        Err(e) => s
            .notices
            .error("Couldn't delete the saved query", e.to_string()),
    }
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
    let q = m.search.text.trim().to_lowercase();
    let shown: Vec<&SavedQuery> = m
        .all
        .iter()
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
        .collect();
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
                    |s: &mut App, _| {
                        s.settings.saved.editing = Some(Draft::blank());
                        s.settings.saved.selected = None;
                    },
                )),
        )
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
                    .on_press(|s: &mut App| s.settings.saved.editing = Some(Draft::blank()))
                    .build(k),
            ),
        ),
        Some(d) => editor(s, d, k, layer),
    };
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
        .disabled(!dirty)
        .on_press(|s: &mut App| save(s))
        .build(k),
    );
    if let Some(key) = key.clone() {
        let (k1, k2) = (key.clone(), key.clone());
        footer = footer
            .child(Button::new("Open in new tab").variant(ButtonVariant::Ghost).control_size(ControlSize::Small).on_press(move |s: &mut App| open_in_tab(s, &k1)).build(k))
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
                .on_press(|s: &mut App| s.settings.saved.editing = None)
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

fn open_in_tab(s: &mut App, key: &str) {
    let Some(q) = s.settings.saved.all.iter().find(|q| q.key == key).cloned() else {
        return;
    };
    let conn = match &q.scope {
        NamedQueryScope::DatabaseType(t) => s
            .active()
            .filter(|l| &l.summary.db_type == t)
            .map(|l| l.id)
            .or_else(|| {
                s.conns
                    .iter()
                    .find(|l| &l.summary.db_type == t)
                    .map(|l| l.id)
            })
            .or(s.active_conn),
        _ => s.active_conn,
    };
    let tab = crate::tabs::open_query(s, conn, Some(q.name.clone()), q.query.clone());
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

    #[test]
    fn parameters_are_listed_in_numeric_order() {
        assert_eq!(
            params("select $2, $1, $10 from t where x = $1"),
            vec!["$1", "$2", "$10"]
        );
        assert_eq!(params("select $* , $@"), vec!["$*", "$@"]);
    }
}
