//! The SQL editor: line numbers, syntax colours, the statement Run would
//! execute, completion, and the keys a code editor needs (Return keeps the
//! indent, Tab indents, ⌘↵ runs). Long lines scroll sideways, never wrap.

use super::{QueryTab, completion};
use crate::app::App;
use crate::tabs::TabKind;
use crate::theme;
use dbcrust_gui_core::TabId;
use dbcrust_gui_core::statements::StatementIndex;
use rune::{
    Cursor, Cx, Drag, El, Key, KeyEvent, Phase, Span, TextEdit, TextStyle, Tx, col, el, rich, row,
    text_input,
};
use rune_kit::Kit;
use rune_kit::syntax::{Highlighter, SyntaxTheme};
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;

/// Space above the first line and left of the text.
const PAD_TOP: f32 = 10.0;
pub const MIN_EDITOR: f32 = 96.0;
pub const MIN_RESULTS: f32 = 140.0;

pub fn style(s: &App, k: &Kit) -> TextStyle {
    let size = dbcrust_gui_core::gui_state::GuiState::clamp_editor_font_size(
        s.prefs.state.editor_font_size,
    );
    TextStyle {
        size,
        line_height: (size * 1.6).round(),
        ..k.ty.mono
    }
}

/// The text edit of `tab` (a scratch one if the tab went away), for `on_edit`.
pub fn edit_of(s: &mut App, tab: TabId) -> &mut TextEdit {
    if let Some(i) = s.tabs.iter().position(|t| t.id == tab) {
        if let TabKind::Query(q) = &mut s.tabs[i].kind {
            return &mut q.editor;
        }
    }
    &mut s.scratch_edit
}

/// What the editor draws from its text alone. Highlighting a large buffer
/// and numbering its lines is too slow to redo every frame.
pub struct Drawing {
    /// The text it was made for: a new index means a new text.
    index: Arc<StatementIndex>,
    dark: bool,
    syntax: Vec<Span>,
    /// One text for every line number.
    gutter: Rc<str>,
    lines: usize,
}

pub(crate) fn drawing(q: &QueryTab, index: &Arc<StatementIndex>, k: &Kit) -> Rc<Drawing> {
    if let Some(d) = &*q.drawing.borrow() {
        if Arc::ptr_eq(&d.index, index) && d.dark == k.dark {
            return d.clone();
        }
    }
    let text = index.text();
    let highlights = Highlighter::builtin().highlight(Some("sql"), text);
    let lines = text.bytes().filter(|b| *b == b'\n').count() + 1;
    let d = Rc::new(Drawing {
        index: index.clone(),
        dark: k.dark,
        syntax: SyntaxTheme::from_kit(k).spans(&highlights, 0),
        gutter: line_numbers(lines).into(),
        lines,
    });
    *q.drawing.borrow_mut() = Some(d.clone());
    d
}

fn line_numbers(lines: usize) -> String {
    let mut numbers = String::with_capacity(gutter_offset(lines + 1));
    for n in 1..=lines {
        if n > 1 {
            numbers.push('\n');
        }
        // Writing to a String cannot fail.
        let _ = write!(numbers, "{n}");
    }
    numbers
}

/// Where the number of `line` (from 1) starts in [`line_numbers`].
fn gutter_offset(line: usize) -> usize {
    // A newline per line before it, and a digit for each power of ten a
    // number has reached.
    let before = line - 1;
    let mut offset = before;
    let mut lowest = 1;
    while lowest <= before {
        offset += before - lowest + 1;
        lowest *= 10;
    }
    offset
}

pub fn view(
    s: &App,
    tab: TabId,
    q: &QueryTab,
    k: &Kit,
    cx: &mut Cx<App>,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let st = style(s, k);
    let surfaces = theme::surfaces(k);

    let mut spans: Vec<Span> = Vec::new();
    let index = super::index_of(s, q);
    if index.statements().len() > 1 {
        if let Some(range) = index.highlight(q.selection()) {
            spans.push(Span::new(range.start, range.end).bg(surfaces.statement, 1.0));
        }
    }
    let drawn = drawing(q, &index, k);
    spans.extend_from_slice(&drawn.syntax);

    let lines = drawn.lines;
    let (caret_line, _) = q.caret_position();
    let mut number_spans = Vec::new();
    if q.editor.focused {
        let start = gutter_offset(caret_line);
        let end = start + caret_line.to_string().len();
        number_spans.push(Span::new(start, end).color(c.text_muted));
    }
    let digits = lines.to_string().len().max(2) as f32;
    let gutter_w = 20.0 + digits * st.size * 0.6;
    let gutter = col()
        .key("gutter")
        .w(gutter_w)
        .pt(PAD_TOP)
        .pr(12.0)
        .items_end()
        .sticky_left(0.0)
        .fill(surfaces.panel)
        .child(
            rich(drawn.gutter.clone(), number_spans)
                .font(st)
                .color(c.text_faint)
                .align(rune::Align::End),
        )
        .a11y_hidden();

    let placeholder = match q.conn {
        Some(_) => format!(
            "Write SQL — {} runs the statement under the cursor",
            crate::commands::Command::RunStatement
                .shortcut()
                .unwrap_or_default()
        ),
        None => "Write SQL — choose a connection above to run it".to_string(),
    };
    let height = q.editor_height.max(MIN_EDITOR);
    let input = text_input(&q.editor, st)
        .key("sql")
        .label("SQL editor")
        .nowrap()
        .grow(1.0)
        .min_w(0.0)
        .min_h(height)
        .pt(PAD_TOP)
        .pr(24.0)
        .pb(24.0)
        .color(c.text_base)
        .caret(c.text_base, k.selection())
        .placeholder(placeholder, c.text_faint)
        .decorations(spans)
        .on_edit(move |s: &mut App| edit_of(s, tab))
        .on_submit(move |s: &mut App, _tx: &mut Tx| newline(s, tab))
        .on_input_key(move |s: &mut App, ev: &KeyEvent, tx: &mut Tx| key(s, tab, ev, tx))
        .on_input_change(move |s: &mut App, _tx: &mut Tx| changed(s, tab));

    let content = row()
        .key("editor-content")
        .min_h(height)
        .items_start()
        .child(gutter)
        .child(input);
    // The whole box is the field: a press on blank space (under the text, on
    // the line numbers) goes to the one text input inside, which puts the
    // caret where a native field would and starts a selection from there.
    let viewport = col()
        .key("editor-scroll")
        .role("textbox")
        .cursor(Cursor::Text)
        .w_full()
        .h(height)
        .fill(surfaces.panel)
        .scroll_xy()
        .scroll_edge_fade(12.0)
        .child(content);

    completion::popup(
        s,
        tab,
        k,
        cx.caret("sql"),
        cx.window_layout("content"),
        layer,
    );
    viewport
}

/// The bar between the editor and the results: drag to resize.
pub fn splitter(tab: TabId, k: &Kit) -> El {
    let c = &k.c;
    row()
        .key("splitter")
        .role("separator")
        .label("Resize the editor")
        .w_full()
        .h(7.0)
        .center()
        .cursor(Cursor::ResizeRow)
        .hover_group()
        .child(el().w_full().h(1.0).fill(c.border_weak))
        .child(
            el().key("grip")
                .absolute(0.0, 2.0)
                .w_full()
                .h(3.0)
                .fill(c.border_strong)
                .group_opacity(0.0, 0.6),
        )
        .on_drag(move |s: &mut App, d: &mut Drag, _tx: &mut Tx| {
            let Some(q) = s.query_mut(tab) else { return };
            match d.phase {
                Phase::Down => d.data = q.editor_height,
                Phase::Move | Phase::Up => {
                    if d.cancelled() {
                        q.editor_height = d.data;
                    } else {
                        q.editor_height = (d.data + d.dy).max(MIN_EDITOR);
                    }
                }
            }
        })
        .on_double_press(move |s: &mut App| {
            if let Some(q) = s.query_mut(tab) {
                q.editor_height = 260.0;
            }
        })
}

/// Return: a new line at the indent of the current one.
fn newline(s: &mut App, tab: TabId) {
    let Some(q) = s.query_mut(tab) else { return };
    let caret = q
        .editor
        .range()
        .0
        .min(q.editor.range().1)
        .min(q.editor.text.len());
    let line_start = q.editor.text[..caret].rfind('\n').map_or(0, |i| i + 1);
    let indent: String = q.editor.text[line_start..caret]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    q.editor.insert(&format!("\n{indent}"));
    q.completion.close();
}

fn changed(s: &mut App, tab: TabId) {
    let Some(q) = s.query_mut(tab) else { return };
    let len = q.editor.text.len();
    let before = std::mem::replace(&mut q.completion_len, len);
    let caret = q.editor.focus.min(len);
    // One character typed right before the caret: maybe a completion trigger.
    let typed = if len == before + 1 && caret > 0 {
        q.editor.text[..caret]
            .chars()
            .next_back()
            .map(|c| c.to_string())
    } else {
        None
    };
    if len < before && q.completion.open {
        completion::refresh(s, tab, false);
        return;
    }
    completion::on_edit(s, tab, typed.as_deref());
}

fn key(s: &mut App, tab: TabId, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if completion::key(s, tab, ev) {
        return true;
    }
    // ⌃Space opens completion anywhere.
    if ev.mods.ctrl && matches!(&ev.key, Key::Text(t) if t == " ") {
        completion::open(s, tab);
        return true;
    }
    if let Some(command) = crate::commands::for_key(ev) {
        crate::commands::run(s, command, tx);
        return true;
    }
    match ev.key {
        Key::Tab if !ev.mods.cmd && !ev.mods.alt && !ev.mods.ctrl => {
            indent(s, tab, ev.mods.shift);
            true
        }
        Key::Escape => {
            if let Some(q) = s.query_mut(tab) {
                if q.is_running() {
                    crate::query::run::cancel(s, tab);
                    return true;
                }
            }
            // The argument hint of a saved query hides first.
            completion::hide_hint(s, tab)
        }
        _ => false,
    }
}

/// Tab indents (two spaces at the caret, or every selected line); ⇧Tab
/// takes one level off the selected lines.
fn indent(s: &mut App, tab: TabId, outdent: bool) {
    const UNIT: &str = "  ";
    let Some(q) = s.query_mut(tab) else { return };
    let sel = q.selection();
    let text = q.editor.text.clone();
    let multi_line = text[sel.clone()].contains('\n');
    if !outdent && !multi_line {
        q.editor.insert(UNIT);
        return;
    }
    let first = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
    let last_end = text[sel.end..]
        .find('\n')
        .map_or(text.len(), |i| sel.end + i);
    let block = &text[first..last_end];
    let changed: Vec<String> = block
        .split('\n')
        .map(|line| {
            if outdent {
                line.strip_prefix(UNIT)
                    .or_else(|| line.strip_prefix(' '))
                    .or_else(|| line.strip_prefix('\t'))
                    .unwrap_or(line)
                    .to_string()
            } else {
                format!("{UNIT}{line}")
            }
        })
        .collect();
    let replaced = changed.join("\n");
    q.editor.set_selection(first, last_end);
    q.editor.insert(&replaced);
    q.editor.set_selection(first, first + replaced.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case(1)]
    #[case(9)]
    #[case(10)]
    #[case(100)]
    #[case(12_345)]
    fn gutter_offsets_name_their_line(#[case] lines: usize) {
        let numbers = line_numbers(lines);
        for line in [1, lines / 2 + 1, lines] {
            let at = gutter_offset(line);
            assert!(numbers[at..].starts_with(&line.to_string()), "{line}");
            assert!(at == 0 || numbers[..at].ends_with('\n'), "{line}");
        }
    }
}
