//! A sheet beside the results showing one row, a field per column: full
//! values (JSON pretty-printed), NULL and empty told apart, copy per field.

use super::grid::{self, Host};
use crate::app::App;
use crate::icons;
use crate::widgets;
use dbcrust_gui_core::export;
use rune::{El, ScrollSpec, TextStyle, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};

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
    let names = export::unique_column_names(&rs.columns);
    let mut fields = col().w_full().gap(14.0).padding(16.0);
    for (name, value) in names.iter().zip(values.iter()) {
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
            Some(v) => match pretty(v) {
                Some(json) => text(cap(&json))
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
                None => text(cap(v))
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
            .on_press_tx(move |s: &mut App, tx: &mut Tx| {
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
