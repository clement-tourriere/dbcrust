//! A sheet beside the results showing one row, a field per column: full
//! values (JSON pretty-printed), NULL and empty told apart, copy per field.

use super::grid::{self, Host};
use crate::app::App;
use crate::icons;
use crate::widgets;
use dbcrust_gui_core::export;
use dbcrust_gui_core::types::ResultSet;
use rune::{El, ScrollSpec, TextStyle, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Weak};

const VALUE_CAP: usize = 20_000;

fn pretty(v: &str) -> Option<String> {
    let t = v.trim_start();
    if !(t.starts_with('{') || t.starts_with('[')) {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(v).ok()?;
    serde_json::to_string_pretty(&parsed).ok()
}

fn cap(v: &str) -> String {
    if v.chars().count() <= VALUE_CAP {
        return v.to_string();
    }
    let head: String = v.chars().take(VALUE_CAP).collect();
    format!(
        "{head}\n… {} more characters. Copy value copies everything.",
        v.chars().count() - VALUE_CAP
    )
}

/// A field's value as the sheet shows it.
pub(crate) struct Shown {
    text: Rc<str>,
    json: bool,
}

/// One row's values, ready to show: parsing and pretty-printing JSON is too
/// slow to redo every frame.
pub(crate) struct Sheet {
    /// Weak: what was prepared for must not keep a replaced result alive
    /// (and the pointer it holds stays its own).
    rs: Weak<ResultSet>,
    row: usize,
    fields: Rc<Vec<Option<Shown>>>,
}

/// The values of row `row` of `rs` (`None` for NULL), prepared once.
fn sheet(
    cache: &RefCell<Option<Sheet>>,
    rs: &Arc<ResultSet>,
    row: usize,
) -> Option<Rc<Vec<Option<Shown>>>> {
    if let Some(s) = &*cache.borrow() {
        if Weak::as_ptr(&s.rs) == Arc::as_ptr(rs) && s.row == row {
            return Some(s.fields.clone());
        }
    }
    let fields: Rc<Vec<Option<Shown>>> = Rc::new(
        rs.rows
            .get(row)?
            .iter()
            .map(|value| {
                value.as_deref().map(|v| match pretty(v) {
                    Some(json) => Shown {
                        text: cap(&json).into(),
                        json: true,
                    },
                    None => Shown {
                        text: cap(v).into(),
                        json: false,
                    },
                })
            })
            .collect(),
    );
    *cache.borrow_mut() = Some(Sheet {
        rs: Arc::downgrade(rs),
        row,
        fields: fields.clone(),
    });
    Some(fields)
}

/// `body` with the row sheet on its right.
pub fn with_sheet(
    s: &App,
    host: Host,
    row_index: usize,
    body: El,
    k: &Kit,
    _layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let Some(rs) = grid::shown_result(s, host) else {
        return body;
    };
    let Some(values) = rs.rows.get(row_index) else {
        return body;
    };
    let Some(grid) = grid::state(s, host) else {
        return body;
    };
    let Some(prepared) = sheet(&grid.sheet, &rs, row_index) else {
        return body;
    };
    let names = export::unique_column_names(&rs.columns);
    let mut fields = col().w_full().gap(14.0).padding(16.0);
    for ((name, value), ready) in names.iter().zip(values.iter()).zip(prepared.iter()) {
        let shown: El = match value.as_deref() {
            None => text("NULL")
                .font(TextStyle {
                    italic: true,
                    ..k.ty.text_small
                })
                .color(c.text_faint),
            Some("") => text("empty")
                .font(TextStyle {
                    italic: true,
                    ..k.ty.text_small
                })
                .color(c.text_faint),
            Some(_) => match ready {
                Some(Shown {
                    text: t,
                    json: true,
                }) => text(t.clone())
                    .font(TextStyle {
                        size: 12.0,
                        line_height: 18.0,
                        ..k.ty.mono
                    })
                    .color(c.text_base)
                    .selectable(true)
                    .selection_color(k.selection())
                    .padding(10.0)
                    .radius(6.0)
                    .fill(c.layer_01)
                    .w_full(),
                ready => text(
                    ready
                        .as_ref()
                        .map(|r| r.text.clone())
                        .unwrap_or_else(|| "".into()),
                )
                .font(k.ty.ui)
                .color(c.text_base)
                .wrap()
                .wrap_anywhere()
                .selectable(true)
                .selection_color(k.selection()),
            },
        };
        let full = value.clone();
        let copy = widgets::icon_button(
            k,
            &icons::COPY,
            "Copy value",
            move |s: &mut App, tx: &mut Tx| {
                tx.copy(export::value_to_text(full.as_deref()).to_string());
                s.notices.copied("Copied the value");
            },
        );
        fields = fields.child(
            col()
                .w_full()
                .gap(4.0)
                .hover_group()
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(
                            text(name.clone())
                                .font(TextStyle {
                                    size: 12.0,
                                    ..k.ty.mono
                                })
                                .color(c.text_muted)
                                .grow(1.0)
                                .truncate(),
                        )
                        .child(el().group_opacity(0.0, 1.0).child(copy)),
                )
                .child(shown),
        );
    }
    let rs_json = rs.clone();
    let header = row()
        .w_full()
        .h(44.0)
        .px(16.0)
        .gap(8.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .child(
                    text(format!("Row {}", row_index + 1))
                        .font(k.ty.ui_medium)
                        .color(c.text_base),
                )
                .child(
                    text(format!("{} columns", rs.columns.len()))
                        .font(k.ty.text_small)
                        .color(c.text_faint),
                ),
        )
        .child(widgets::icon_button(
            k,
            &icons::X,
            "Close",
            move |s: &mut App, _| grid::inspect(s, host, None),
        ));
    let footer = row().w_full().px(16.0).py(10.0).child(
        Button::new("Copy row as JSON")
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Small)
            .icon(&icons::BRACES)
            .on_press(move |s: &mut App, tx: &mut Tx| {
                if let Some(j) = export::row_to_json(&rs_json, row_index) {
                    tx.copy(j);
                    s.notices.copied("Copied the row as JSON");
                }
            })
            .build(k),
    );
    let sheet = col()
        .key("row-sheet")
        .w(420.0)
        .h_full()
        .fill(c.bg_base)
        .child(header)
        .child(widgets::rule(k))
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(fields),
        )
        .child(widgets::rule(k))
        .child(footer)
        .transition(rune::Transition::move_edge(rune::Edge::Trailing));
    row()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(col().grow(1.0).min_w(0.0).h_full().child(body))
        .child(el().w(1.0).h_full().fill(c.border_weak))
        .child(sheet)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_is_prepared_once() {
        let rs = Arc::new(ResultSet {
            columns: vec!["doc".into(), "gone".into()],
            rows: vec![
                vec![Some("{\"a\":1}".into()), None],
                vec![Some("plain".into()), None],
            ],
            elapsed: Default::default(),
            auto_limit: None,
            sql: String::new(),
        });
        let cache = RefCell::new(None);
        let first = sheet(&cache, &rs, 0).expect("a row");
        let shown = first[0].as_ref().expect("a value");
        assert!(shown.json && shown.text.contains("\n  \"a\": 1"));
        assert!(first[1].is_none());
        assert!(Rc::ptr_eq(&first, &sheet(&cache, &rs, 0).expect("a row")));
        assert!(!Rc::ptr_eq(&first, &sheet(&cache, &rs, 1).expect("a row")));
        assert!(sheet(&cache, &rs, 2).is_none());

        let replaced = Arc::downgrade(&rs);
        drop(rs);
        assert!(replaced.upgrade().is_none(), "the sheet lets go of it");
    }
}
