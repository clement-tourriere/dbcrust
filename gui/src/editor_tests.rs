//! The editor is one text field: a press anywhere in its box (blank space
//! below the text, right of a short line, the line numbers) puts the caret
//! where a native text field would, and a drag from there selects.

use crate::app::App;
use crate::test_util::{rect_of, scene_runtime};
use rune::{Cursor, Key, KeyEvent, Runtime};

const DT: f64 = 1.0 / 60.0;

/// Where in the editor a press lands.
#[derive(Clone, Copy, Debug)]
enum At {
    /// Far right of `line` (from 0), inside the scroll viewport.
    RightOf(usize),
    /// Under the last line, at the right edge of the viewport.
    BelowRight,
    /// Under the last line, in the middle of the viewport.
    BelowMiddle,
    /// Above the first line (the top padding), in the middle.
    TopPadding,
    /// On the line numbers' column at `line`.
    Gutter(usize),
    /// On the line numbers' column, under the last line.
    GutterBelow,
}

struct Editor {
    rt: Runtime<App>,
    tab: dbcrust_gui_core::TabId,
}

impl Editor {
    fn new(text: &str, size: (f32, f32), scale: f32) -> Self {
        let mut rt = scene_runtime("query", size, scale, true);
        let tab = rt.state.active_tab;
        let text = text.to_string();
        rt.update(move |s, _| {
            let q = s.query_mut(tab).expect("a query tab");
            q.set_text(text);
            q.editor.focused = false;
        });
        rt.frame(DT);
        rt.frame(DT);
        Editor { rt, tab }
    }

    fn line_height(&self) -> f32 {
        let k = crate::theme::kit(true);
        crate::query::editor::style(&self.rt.state, k).line_height
    }

    /// The window point of `at`.
    fn point(&self, at: At) -> (f32, f32) {
        let scroll = rect_of(&self.rt, "editor-scroll");
        let gutter = rect_of(&self.rt, "gutter");
        let sql = rect_of(&self.rt, "sql");
        let lh = self.line_height();
        let top = sql[1] + 10.0; // PAD_TOP
        let line_y = |line: usize| top + (line as f32 + 0.5) * lh;
        let lines = self
            .rt
            .state
            .query(self.tab)
            .unwrap()
            .text()
            .split('\n')
            .count();
        let right = scroll[0] + scroll[2] - 16.0;
        let below = scroll[1] + scroll[3] - 6.0;
        let gutter_x = gutter[0] + 6.0;
        match at {
            At::RightOf(line) => (right, line_y(line)),
            At::BelowRight => (right, below),
            At::BelowMiddle => (scroll[0] + scroll[2] / 2.0, below),
            At::TopPadding => (scroll[0] + scroll[2] / 2.0, sql[1] + 3.0),
            At::Gutter(line) => (gutter_x, line_y(line)),
            At::GutterBelow => {
                assert!(
                    line_y(lines) < below,
                    "the viewport shows blank space under the text"
                );
                (gutter_x, below)
            }
        }
    }

    /// Press and release at `at`; the caret's `(anchor, focus, focused)`.
    fn click(&mut self, at: At) -> (usize, usize, bool) {
        let tab = self.tab;
        self.rt.update(move |s, _| {
            if let Some(q) = s.query_mut(tab) {
                q.editor.focused = false;
            }
        });
        self.rt.frame(DT);
        let (x, y) = self.point(at);
        self.rt.pointer_move(x, y);
        self.rt.frame(DT);
        self.rt.pointer_down(x, y);
        self.rt.frame(DT);
        self.rt.pointer_up(x, y);
        self.rt.frame(DT);
        let e = &self.rt.state.query(self.tab).unwrap().editor;
        let caret = (e.anchor, e.focus, e.focused);
        // Far enough from the next press not to make a double click.
        self.rt.frame(1.0);
        self.rt.frame(1.0);
        caret
    }

    fn cursor_at(&mut self, at: At) -> Cursor {
        let (x, y) = self.point(at);
        self.rt.pointer_move(x, y);
        self.rt.frame(DT);
        self.rt.cursor()
    }
}

/// Every blank part of the editor, with the byte a native field gives it.
/// The failures are reported together, one line per area.
#[test]
fn a_press_anywhere_in_the_editor_puts_the_caret_like_a_text_field() {
    use At::*;
    // "ab\néx": a0 b1 \n2 é3..5 x5 end6.
    let cases: &[(&str, &str, At, usize)] = &[
        ("empty, bottom right", "", BelowRight, 0),
        ("empty, middle below", "", BelowMiddle, 0),
        ("empty, far right of the line", "", RightOf(0), 0),
        ("empty, gutter below", "", GutterBelow, 0),
        ("far right of line 1", "ab\néx", RightOf(0), 2),
        ("far right of line 2", "ab\néx", RightOf(1), 6),
        ("below the text, right", "ab\néx", BelowRight, 6),
        ("below the text, middle", "ab\néx", BelowMiddle, 6),
        ("line number 2", "ab\néx", Gutter(1), 3),
        ("line number 1", "ab\néx", Gutter(0), 0),
        (
            "blank gutter under the text (last line start)",
            "ab\néx",
            GutterBelow,
            3,
        ),
        ("top padding, far right", "ab\néx", TopPadding, 2),
        ("trailing newline, right of line 1", "ab\n", RightOf(0), 2),
        ("trailing newline, below", "ab\n", BelowRight, 3),
        ("blank middle line, right of it", "a\n\nb", RightOf(1), 2),
        ("blank middle line, its number", "a\n\nb", Gutter(1), 2),
    ];
    let mut failures = Vec::new();
    let mut editor: Option<(&str, Editor)> = None;
    for (name, text, at, want) in cases {
        if editor.as_ref().is_none_or(|(t, _)| t != text) {
            editor = Some((text, Editor::new(text, (1440.0, 900.0), 1.0)));
        }
        let e = &mut editor.as_mut().unwrap().1;
        let (anchor, focus, focused) = e.click(*at);
        if !(focused && anchor == *want && focus == *want) {
            failures.push(format!(
                "{name}: {at:?} in {text:?} gave anchor {anchor} focus {focus} focused {focused}, wanted {want}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "missed presses:\n{}",
        failures.join("\n")
    );
}

#[test]
fn the_pointer_is_an_i_beam_over_the_whole_editor() {
    use At::*;
    let mut failures = Vec::new();
    for at in [
        BelowRight,
        BelowMiddle,
        RightOf(0),
        TopPadding,
        Gutter(0),
        GutterBelow,
    ] {
        let mut e = Editor::new("select 1", (1440.0, 900.0), 1.0);
        let cursor = e.cursor_at(at);
        if cursor != Cursor::Text {
            failures.push(format!("{at:?}: {cursor:?}"));
        }
    }
    assert!(failures.is_empty(), "not an I-beam: {failures:?}");
}

#[test]
fn a_drag_from_blank_space_selects_back_to_the_pointer() {
    use At::*;
    let mut failures = Vec::new();
    for (name, from, anchor_wanted) in [
        ("lower right", BelowRight, 6),
        ("right of line 2", RightOf(1), 6),
        ("gutter, line 2", Gutter(1), 3),
    ] {
        let mut e = Editor::new("ab\néx", (1440.0, 900.0), 1.0);
        let (x0, y0) = e.point(from);
        let sql = rect_of(&e.rt, "sql");
        let (x1, y1) = (sql[0] + 1.0, e.point(Gutter(0)).1);
        e.rt.pointer_move(x0, y0);
        e.rt.frame(DT);
        e.rt.pointer_down(x0, y0);
        e.rt.frame(DT);
        e.rt.pointer_move(x1, y1);
        e.rt.frame(DT);
        e.rt.pointer_up(x1, y1);
        e.rt.frame(DT);
        let ed = &e.rt.state.query(e.tab).unwrap().editor;
        let (anchor, focus) = (ed.anchor, ed.focus);
        if anchor != anchor_wanted || focus >= anchor_wanted {
            failures.push(format!(
                "{name}: anchor {anchor} focus {focus}, wanted anchor {anchor_wanted}"
            ));
            continue;
        }
        // Typing replaces exactly the selected range.
        e.rt.key(KeyEvent {
            key: Key::Text("Z".into()),
            mods: Default::default(),
        });
        e.rt.frame(DT);
        let text = e.rt.state.query(e.tab).unwrap().text().to_string();
        let want = format!("{}Z{}", &"ab\néx"[..focus], &"ab\néx"[anchor_wanted..]);
        if text != want {
            failures.push(format!("{name}: typed text is {text:?}, wanted {want:?}"));
        }
    }
    assert!(failures.is_empty(), "drags:\n{}", failures.join("\n"));
}

#[test]
fn a_press_in_the_blank_editor_focuses_it_at_scale_two_and_after_scrolling() {
    use At::*;
    // Many lines, one long: scrolled sideways the gutter stays put.
    let long = "select ".to_string() + &"column_name, ".repeat(60) + "x";
    let text = format!(
        "{long}\n{}",
        (2..40)
            .map(|n| format!("select {n}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let mut e = Editor::new(&text, (1200.0, 700.0), 2.0);
    let gutter_before = rect_of(&e.rt, "gutter");
    let sql_before = rect_of(&e.rt, "sql");
    e.rt.update(|_, tx| tx.scroll_to_instant("editor-scroll", 300.0, 0.0));
    e.rt.frame(DT);
    e.rt.frame(DT);
    let (gutter, sql) = (rect_of(&e.rt, "gutter"), rect_of(&e.rt, "sql"));
    assert!(
        (gutter[0] - gutter_before[0]).abs() < 0.5,
        "the gutter stays at the left edge"
    );
    assert!(
        sql[0] < sql_before[0] - 100.0,
        "the text moved with the scroll"
    );
    // Right of line 1 is somewhere inside a long line: any valid offset on it.
    let (anchor, focus, focused) = e.click(RightOf(0));
    assert!(
        focused && anchor == focus && focus <= long.len(),
        "{anchor} {focus}"
    );
    // And a blank text still takes the press on the lines below the shown text.
    let (anchor, focus, focused) = e.click(Gutter(3));
    let line3_start = text.split('\n').take(3).map(|l| l.len() + 1).sum::<usize>();
    let line3_end = line3_start + text.split('\n').nth(3).unwrap().len();
    assert!(
        focused && anchor == focus && (line3_start..=line3_end).contains(&focus),
        "{anchor} {focus} not on line 4"
    );
}

#[test]
fn blank_space_under_a_short_text_takes_the_press_on_a_retina_screen() {
    let mut e = Editor::new("select 1", (1200.0, 700.0), 2.0);
    for at in [At::BelowRight, At::BelowMiddle, At::GutterBelow] {
        let (anchor, focus, focused) = e.click(at);
        assert!(focused, "{at:?} did not focus the editor");
        // The text side goes to the end of the buffer; the number column to
        // the start of the last line.
        let want = if matches!(at, At::GutterBelow) { 0 } else { 8 };
        assert_eq!((anchor, focus), (want, want), "{at:?}");
    }
}
