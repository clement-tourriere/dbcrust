//! The result grid: virtualised rows (only those on screen are built), a
//! header that follows the horizontal scroll, row numbers that stay put,
//! NULL distinct from empty text, local sorting of the loaded rows, column
//! resizing, cell selection, and copy.

use crate::app::App;
use crate::theme;
use dbcrust_gui_core::TabId;
use dbcrust_gui_core::export;
use dbcrust_gui_core::types::ResultSet;
use rune::{
    Align, Cursor, Drag, El, GrowthSpec, Key, KeyEvent, Live, Phase, PointerPress, ScrollPos, Span,
    TextStyle, Tx, col, el, icon, rich, row, text,
};
use rune_kit::Kit;
use std::borrow::Cow;
use std::sync::Arc;

pub const ROW_H: f32 = 28.0;
pub const HEADER_H: f32 = 32.0;
const PAD: f32 = 10.0;
const MIN_W: f32 = 64.0;
const MAX_W: f32 = 360.0;
const SAMPLE_ROWS: usize = 256;
const CELL_CHARS: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Asc,
    Desc,
}

pub struct GridState {
    /// Which result set this state was made for (its address).
    result: usize,
    pub widths: Vec<f32>,
    pub numeric: Vec<bool>,
    pub mono: Vec<bool>,
    pub sort: Option<(usize, Dir)>,
    /// Shown row → row of the result set, when sorted.
    pub order: Option<Arc<Vec<usize>>>,
    /// The selected cell, as (shown row, column).
    pub cursor: Option<(usize, usize)>,
    /// A whole row (row-number click) or column (header with ⌥) selection.
    pub whole: Option<Whole>,
    /// The header follows the body's horizontal scroll through this.
    pub scroll: Live<[f32; 2]>,
    pub version: u64,
    /// The row sheet's values, as last prepared.
    pub(crate) sheet: std::cell::RefCell<Option<crate::query::row_inspector::Sheet>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whole {
    Row(usize),
    Column(usize),
}

impl Default for GridState {
    fn default() -> Self {
        GridState {
            result: 0,
            widths: Vec::new(),
            numeric: Vec::new(),
            mono: Vec::new(),
            sort: None,
            order: None,
            cursor: None,
            whole: None,
            scroll: Live::new([0.0, 0.0]),
            version: 0,
            sheet: Default::default(),
        }
    }
}

fn addr(rs: &Arc<ResultSet>) -> usize {
    Arc::as_ptr(rs) as usize
}

impl GridState {
    /// Size the columns for `rs` and clear sort and selection.
    pub fn reset(&mut self, rs: &Arc<ResultSet>) {
        let n = rs.columns.len();
        let sample = &rs.rows[..rs.rows.len().min(SAMPLE_ROWS)];
        let mut numeric = vec![true; n];
        let mut mono = vec![false; n];
        let mut any = vec![false; n];
        let mut chars = rs
            .columns
            .iter()
            .map(|c| c.chars().count() as f32 * 7.0 + 18.0)
            .collect::<Vec<_>>();
        for r in sample {
            for (j, cell) in r.iter().enumerate().take(n) {
                let Some(v) = cell else { continue };
                any[j] = true;
                let len = v.chars().take(80).count() as f32;
                let is_num = looks_numeric(v);
                numeric[j] &= is_num;
                if is_num || looks_like_code(v) {
                    mono[j] = true;
                }
                let w = if is_num || mono[j] {
                    len * 7.25
                } else {
                    len * 6.9
                };
                chars[j] = chars[j].max(w);
            }
        }
        for j in 0..n {
            numeric[j] &= any[j];
            mono[j] |= numeric[j];
        }
        self.widths = chars
            .iter()
            .map(|w| (w + PAD * 2.0).clamp(MIN_W, MAX_W).round())
            .collect();
        self.numeric = numeric;
        self.mono = mono;
        self.sort = None;
        self.order = None;
        self.cursor = None;
        self.whole = None;
        self.result = addr(rs);
        self.version += 1;
        self.scroll.set([0.0, 0.0]);
    }

    pub fn is_for(&self, rs: &Arc<ResultSet>) -> bool {
        self.result == addr(rs)
    }

    /// The result-set row shown at `i`.
    pub fn source_row(&self, i: usize) -> usize {
        self.order
            .as_ref()
            .and_then(|o| o.get(i).copied())
            .unwrap_or(i)
    }

    /// Show the rows in another order; the selected cell and row stay on
    /// the same rows of the result.
    fn reorder(&mut self, sort: Option<(usize, Dir)>, order: Option<Vec<usize>>) {
        let cursor = self.cursor.map(|(r, c)| (self.source_row(r), c));
        let whole = match self.whole {
            Some(Whole::Row(r)) => Some(self.source_row(r)),
            _ => None,
        };
        self.sort = sort;
        self.order = order.map(Arc::new);
        self.version += 1;
        self.cursor = cursor.map(|(src, c)| (self.shown_row(src), c));
        if let Some(src) = whole {
            self.whole = Some(Whole::Row(self.shown_row(src)));
        }
    }

    fn shown_row(&self, source: usize) -> usize {
        self.order
            .as_ref()
            .and_then(|o| o.iter().position(|r| *r == source))
            .unwrap_or(source)
    }

    /// Rows in shown order, for copies and exports.
    pub fn shown_order(&self) -> Option<&[usize]> {
        self.order.as_deref().map(Vec::as_slice)
    }
}

fn looks_numeric(v: &str) -> bool {
    let t = v.trim();
    !t.is_empty() && t.len() < 40 && t.parse::<f64>().is_ok()
}

fn looks_like_code(v: &str) -> bool {
    let t = v.trim_start();
    if t.starts_with('{') || t.starts_with('[') {
        return true;
    }
    // UUIDs, timestamps, hashes: no spaces apart from a date-time gap.
    let bytes = t.as_bytes();
    bytes.len() >= 8
        && bytes.len() <= 64
        && bytes.iter().filter(|b| **b == b' ').count() <= 1
        && bytes
            .iter()
            .all(|b| b.is_ascii_hexdigit() || b"-:.+TZ /".contains(b))
}

/// What a cell shows: one line, cut short.
fn display(v: &str) -> String {
    let mut out = String::with_capacity(v.len().min(CELL_CHARS + 4));
    for (n, ch) in v.chars().enumerate() {
        if n == CELL_CHARS {
            out.push('…');
            break;
        }
        match ch {
            '\n' => out.push('↵'),
            '\r' => {}
            '\t' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// What a cell sorts by. Built once per row, not once per comparison.
enum SortKey {
    Number(f64),
    Text(String),
}

impl SortKey {
    fn of(v: &str) -> Self {
        match v.trim().parse::<f64>() {
            Ok(n) => SortKey::Number(n),
            Err(_) => SortKey::Text(v.to_lowercase()),
        }
    }

    /// A total order (`NaN` included): numbers first, then text.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (SortKey::Number(a), SortKey::Number(b)) => a.total_cmp(b),
            (SortKey::Number(_), SortKey::Text(_)) => Ordering::Less,
            (SortKey::Text(_), SortKey::Number(_)) => Ordering::Greater,
            (SortKey::Text(a), SortKey::Text(b)) => a.cmp(b),
        }
    }
}

/// Sort the loaded rows of `rs` by column `j`: numbers numerically and
/// first, text without case, NULLs last; stable.
pub fn sorted_order(rs: &ResultSet, j: usize, dir: Dir) -> Vec<usize> {
    use std::cmp::Ordering;
    let keys: Vec<Option<SortKey>> = rs
        .rows
        .iter()
        .map(|row| row.get(j).and_then(|v| v.as_deref()).map(SortKey::of))
        .collect();
    let mut order: Vec<usize> = (0..rs.rows.len()).collect();
    order.sort_by(|&a, &b| match (&keys[a], &keys[b]) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) if dir == Dir::Desc => x.cmp(y).reverse(),
        (Some(x), Some(y)) => x.cmp(y),
    });
    order
}

/// Where a grid lives: a query tab's results or a table inspector's data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    Query(TabId),
    Table(TabId),
}

impl Host {
    pub fn tab(self) -> TabId {
        match self {
            Host::Query(t) | Host::Table(t) => t,
        }
    }

    pub fn menu_id(self) -> String {
        format!("cell:{}", self.tab().as_u64())
    }
}

pub fn state(s: &App, host: Host) -> Option<&GridState> {
    match host {
        Host::Query(t) => s.query(t).map(|q| &q.grid),
        Host::Table(t) => crate::inspector::tab(s, t).map(|t| &t.grid),
    }
}

fn grid_mut(s: &mut App, host: Host) -> Option<&mut GridState> {
    match host {
        Host::Query(t) => s.query_mut(t).map(|q| &mut q.grid),
        Host::Table(t) => crate::inspector::tab_mut(s, t).map(|t| &mut t.grid),
    }
}

/// Open (or close) the row sheet beside the grid.
pub fn inspect(s: &mut App, host: Host, row: Option<usize>) {
    match host {
        Host::Query(t) => {
            if let Some(q) = s.query_mut(t) {
                q.inspect_row = row;
            }
        }
        Host::Table(t) => {
            if let Some(tt) = crate::inspector::tab_mut(s, t) {
                tt.inspect_row = row;
            }
        }
    }
}

/// The result set the grid of `host` shows.
pub fn shown_result(s: &App, host: Host) -> Option<Arc<ResultSet>> {
    match host {
        Host::Query(tab) => {
            let q = s.query(tab)?;
            match &q.output {
                super::Output::Results {
                    outcomes, shown, ..
                } => match outcomes.get(*shown)? {
                    super::Outcome::Rows(rs) => Some(rs.clone()),
                    _ => None,
                },
                _ => None,
            }
        }
        Host::Table(tab) => match &crate::inspector::tab(s, tab)?.data {
            crate::inspector::Load::Ready(rs) => Some(rs.clone()),
            _ => None,
        },
    }
}

fn header_cell(k: &Kit, g: &GridState, j: usize, title: &str, tab: Host, n_rows: usize) -> El {
    let c = &k.c;
    let w = g.widths.get(j).copied().unwrap_or(120.0);
    let sorted = g.sort.filter(|(col, _)| *col == j).map(|(_, d)| d);
    let numeric = g.numeric.get(j).copied().unwrap_or(false);
    let arrow = match sorted {
        Some(Dir::Asc) => Some(&crate::icons::ARROW_UP),
        Some(Dir::Desc) => Some(&crate::icons::ARROW_DOWN),
        None => None,
    };
    let label = text(title.to_string())
        .font(k.ty.text_small_medium)
        .color(if sorted.is_some() {
            c.text_base
        } else {
            c.text_muted
        })
        .truncate()
        .shrink()
        .min_w(0.0);
    let mut inner = row().gap(4.0).center_y().min_w(0.0).shrink().grow(1.0);
    if numeric {
        inner = inner.justify_end();
    }
    inner = inner.child(label);
    inner = inner.child(match arrow {
        Some(a) => icon(a, 12.0).color(c.icon_base),
        None => icon(&crate::icons::ARROW_DOWN, 12.0)
            .color(c.icon_faint)
            .group_opacity(0.0, 0.7),
    });
    let help = match sorted {
        None => format!("Sort the {n_rows} loaded rows by {title}"),
        Some(Dir::Asc) => format!("Sorted by {title} ascending — click to reverse"),
        Some(Dir::Desc) => {
            format!("Sorted by {title} descending — click to restore the query order")
        }
    };
    let resize = row()
        .key("resize")
        .role("separator")
        .label(format!("Resize {title}"))
        .pin(None, Some(0.0), Some(-4.0), Some(0.0))
        .w(9.0)
        .justify_center()
        .cursor(Cursor::ResizeColumn)
        .child(el().w(1.0).h_full().fill(c.border_weak))
        .on_drag(move |s: &mut App, d: &mut Drag, _tx: &mut Tx| {
            let Some(g) = grid_mut(s, tab) else { return };
            let Some(w) = g.widths.get_mut(j) else { return };
            match d.phase {
                Phase::Down => d.data = *w,
                _ => {
                    *w = if d.cancelled() {
                        d.data
                    } else {
                        (d.data + d.dx).clamp(40.0, 1200.0).round()
                    }
                }
            }
        });
    row()
        .key(format!("h{j}"))
        .role("columnheader")
        .label(title.to_string())
        .w(w)
        .h_full()
        .px(PAD)
        .center_y()
        .hover_group()
        .cursor(Cursor::Pointer)
        .hover(k.c.hover)
        .help(help)
        .child(inner)
        .child(resize)
        .on_press(move |s: &mut App| cycle_sort(s, tab, j))
}

/// Header click: ascending → descending → query order.
fn cycle_sort(s: &mut App, tab: Host, j: usize) {
    let Some(rs) = shown_result(s, tab) else {
        return;
    };
    let Some(g) = grid_mut(s, tab) else { return };
    let next = match g.sort {
        Some((c, Dir::Asc)) if c == j => Some(Dir::Desc),
        Some((c, Dir::Desc)) if c == j => None,
        _ => Some(Dir::Asc),
    };
    g.reorder(next.map(|d| (j, d)), next.map(|d| sorted_order(&rs, j, d)));
}

pub fn clear_sort(s: &mut App, tab: Host) {
    if let Some(g) = grid_mut(s, tab) {
        g.reorder(None, None);
    }
}

fn cell(k: &Kit, g: &GridState, j: usize, value: Option<&str>, null_ink: rune::Color) -> El {
    let w = g.widths.get(j).copied().unwrap_or(120.0);
    let numeric = g.numeric.get(j).copied().unwrap_or(false);
    let mono = g.mono.get(j).copied().unwrap_or(false);
    let font = if mono {
        TextStyle {
            size: 12.0,
            line_height: 16.0,
            ..k.ty.mono
        }
        .features("'tnum' 1")
    } else {
        k.ty.text_small
    };
    let content = match value {
        None => text("NULL")
            .font(TextStyle {
                italic: true,
                ..k.ty.text_small
            })
            .color(null_ink),
        Some("") => text("empty")
            .font(TextStyle {
                italic: true,
                ..k.ty.text_small
            })
            .color(null_ink),
        Some(v) => {
            let shown = display(v);
            text(shown)
                .font(font)
                .color(k.c.text_base)
                .truncate()
                .shrink()
                .min_w(0.0)
                .help_when_truncated(v.chars().take(2000).collect::<String>())
        }
    };
    let mut e = row()
        .role("gridcell")
        .w(w)
        .h_full()
        .px(PAD)
        .center_y()
        .clip_soft(0.0);
    if numeric {
        e = e.justify_end();
    }
    e.child(content)
}

/// The grid of `rs` (shown in `tab`).
pub fn view(s: &App, tab: Host, rs: &Arc<ResultSet>, k: &Kit, _layer: &mut Vec<El>) -> El {
    let Some(g) = state(s, tab) else { return col() };
    let c = &k.c;
    let surf = theme::surfaces(k);
    let n_rows = rs.rows.len();
    let digits = n_rows.max(1).to_string().len() as f32;
    let num_w = (digits * 7.4 + 22.0).max(40.0).round();
    let total_w: f32 = num_w + g.widths.iter().sum::<f32>();

    // Header: a corner that stays, and the column titles following the
    // body's horizontal scroll.
    let titles = row()
        .key("titles")
        .h_full()
        .live_offset(&g.scroll)
        .children(
            rs.columns
                .iter()
                .enumerate()
                .map(|(j, t)| header_cell(k, g, j, t, tab, n_rows)),
        );
    let header = row()
        .key("grid-header")
        .w_full()
        .h(HEADER_H)
        .fill(surf.chrome)
        .clip_soft(0.0)
        .child(
            row()
                .key("corner")
                .w(num_w)
                .h_full()
                .px(PAD)
                .center_y()
                .justify_end()
                .child(text("#").font(k.ty.text_small_medium).color(c.text_faint)),
        )
        .child(
            row()
                .key("titles-clip")
                .grow(1.0)
                .h_full()
                .clip_soft(0.0)
                .child(titles),
        )
        .child(
            el().key("rule")
                .pin(Some(0.0), None, Some(0.0), Some(0.0))
                .h(1.0)
                .fill(c.border_weak),
        );

    let cursor = g.cursor;
    let whole = g.whole;
    let selected_fill = surf.selected;
    let row_tint = k.alpha(c.text_accent, if k.dark { 0.08 } else { 0.05 });
    let hover = k.alpha(c.text_base, if k.dark { 0.04 } else { 0.035 });
    let focus = c.border_focus;
    let panel = surf.panel;
    let null_ink = surf.null_ink;
    let rule = k.alpha(c.border_weak, 0.6);
    let kit = k.clone();
    let order = g.order.clone();
    let rs_rows = rs.clone();
    let build_row = move |s: &App, i: usize| -> El {
        let Some(g) = state(s, tab) else { return row() };
        let src = order.as_ref().and_then(|o| o.get(i).copied()).unwrap_or(i);
        let Some(values) = rs_rows.rows.get(src) else {
            return row();
        };
        let row_selected = matches!(whole, Some(Whole::Row(r)) if r == i);
        let on_cursor_row = cursor.is_some_and(|(r, _)| r == i);
        let num_fill = if row_selected { selected_fill } else { panel };
        let number = row()
            .key("n")
            .w(num_w)
            .h_full()
            .px(PAD)
            .center_y()
            .justify_end()
            .sticky_left(0.0)
            .fill(num_fill)
            .cursor(Cursor::Pointer)
            .child(
                text((src + 1).to_string())
                    .font(
                        TextStyle {
                            size: 11.5,
                            ..kit.ty.mono
                        }
                        .features("'tnum' 1"),
                    )
                    .color(kit.c.text_faint),
            )
            .on_press(move |s: &mut App| {
                if let Some(g) = grid_mut(s, tab) {
                    g.whole = Some(Whole::Row(i));
                    g.cursor = Some((i, 0));
                }
            });
        let mut r = row()
            .key(format!("r{i}"))
            .role("row")
            .h(ROW_H)
            .w_full()
            .min_w(total_w)
            .child(number);
        if row_selected {
            r = r.fill(selected_fill);
        } else if on_cursor_row {
            r = r.fill(row_tint);
        } else {
            r = r.hover(hover);
        }
        for (j, v) in values.iter().enumerate() {
            let mut e = cell(&kit, g, j, v.as_deref(), null_ink).key(format!("c{j}"));
            let col_selected = matches!(whole, Some(Whole::Column(cj)) if cj == j);
            if cursor == Some((i, j)) && whole.is_none() {
                e = e.fill(selected_fill).outline(1.5, -1.5, focus);
            } else if col_selected {
                e = e.fill(selected_fill);
            }
            e = e
                .on_press(move |s: &mut App| {
                    if let Some(g) = grid_mut(s, tab) {
                        g.cursor = Some((i, j));
                        g.whole = None;
                    }
                })
                .on_double_press(move |s: &mut App| {
                    let src = state(s, tab).map(|g| g.source_row(i));
                    inspect(s, tab, src);
                })
                .on_secondary_press(move |s: &mut App, at: PointerPress, _tx: &mut Tx| {
                    if let Some(g) = grid_mut(s, tab) {
                        g.cursor = Some((i, j));
                        g.whole = None;
                    }
                    s.context_menu(tab.menu_id(), at);
                });
            r = r.child(e);
        }
        // As wide as the header: the rest of the panel belongs to the row.
        r.child(el().key("rest").grow(1.0)).child(
            el().key("rule")
                .pin(Some(0.0), None, Some(0.0), Some(0.0))
                .h(1.0)
                .fill(rule),
        )
    };
    let version = (g.version, g.result, n_rows);
    let rows = col()
        .key("rows")
        .w_full()
        .min_w(total_w)
        .growth(GrowthSpec::default())
        .virtual_rows(
            n_rows,
            ROW_H,
            |_: &App, i| Cow::Owned(format!("r{i}")),
            build_row,
        )
        .virtual_rows_version(version);
    // A scrolled column takes its content's width, so the panel's width is asked for here.
    let rows = col().key("fill").min_w_frac(1.0).child(rows);
    let scroll = g.scroll.clone();
    let body = col()
        .key("grid-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll_xy()
        .on_scroll_offset(move |at: ScrollPos| {
            scroll.set([-at.offset[0], 0.0]);
        })
        .child(rows);

    col()
        .key("grid")
        .role("grid")
        .label("Results")
        .focusable(true)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .clip_soft(0.0)
        .on_key(move |s: &mut App, ev: &KeyEvent, tx: &mut Tx| key(s, tab, ev, tx))
        .child(header)
        .child(body)
}

fn key(s: &mut App, tab: Host, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(rs) = shown_result(s, tab) else {
        return false;
    };
    if ev.is_command('c') {
        copy_selection(s, tab, tx);
        return true;
    }
    if ev.mods.cmd || ev.mods.alt {
        return false;
    }
    let (rows, cols) = (rs.rows.len(), rs.columns.len());
    if rows == 0 || cols == 0 {
        return false;
    }
    let Some(g) = grid_mut(s, tab) else {
        return false;
    };
    let (r, c) = g.cursor.unwrap_or((0, 0));
    let page = 12;
    let next = match ev.key {
        Key::Up => (r.saturating_sub(1), c),
        Key::Down => ((r + 1).min(rows - 1), c),
        Key::Left => (r, c.saturating_sub(1)),
        Key::Right => (r, (c + 1).min(cols - 1)),
        Key::Home if ev.mods.ctrl => (0, c),
        Key::End if ev.mods.ctrl => (rows - 1, c),
        Key::Home => (r, 0),
        Key::End => (r, cols - 1),
        Key::PageUp => (r.saturating_sub(page), c),
        Key::PageDown => ((r + page).min(rows - 1), c),
        Key::Enter | Key::Text(_)
            if matches!(&ev.key, Key::Enter) || matches!(&ev.key, Key::Text(t) if t == " ") =>
        {
            let src = g.source_row(r);
            inspect(s, tab, Some(src));
            return true;
        }
        Key::Escape => {
            if g.whole.is_some() {
                g.whole = None;
                return true;
            }
            return false;
        }
        _ => return false,
    };
    g.cursor = Some(next);
    g.whole = None;
    tx.scroll_into_view(format!("r{}", next.0));
    true
}

/// ⌘C: the selected cell's value, row (TSV) or column's values.
pub fn copy_selection(s: &mut App, tab: Host, tx: &mut Tx) {
    let Some(rs) = shown_result(s, tab) else {
        return;
    };
    let Some(g) = state(s, tab) else { return };
    match (g.whole, g.cursor) {
        (Some(Whole::Row(r)), _) => {
            if let Some(t) = export::row_to_tsv(&rs, g.source_row(r)) {
                tx.copy(t);
                s.notices.copied("Copied the row");
            }
        }
        (Some(Whole::Column(j)), _) => {
            let t = export::column_to_text(&rs, j, g.shown_order());
            tx.copy(t);
            s.notices.copied(format!("Copied {} values", rs.rows.len()));
        }
        (None, Some((r, j))) => {
            let value = rs
                .rows
                .get(g.source_row(r))
                .and_then(|row| row.get(j))
                .cloned()
                .flatten();
            let what = if value.is_none() {
                "Copied NULL"
            } else {
                "Copied the value"
            };
            tx.copy(export::value_to_text(value.as_deref()).to_string());
            s.notices.copied(what);
        }
        (None, None) => {
            s.notices.info("Select a cell, row or column to copy", None);
        }
    }
}

/// Copy the values of the cursor's column.
pub fn copy_column(s: &mut App, host: Host, tx: &mut Tx) {
    if let Some(g) = grid_mut(s, host) {
        if let Some((_, j)) = g.cursor {
            g.whole = Some(Whole::Column(j));
        }
    }
    copy_selection(s, host, tx);
}

/// Highlight a few characters of a long text (for `rich`).
#[allow(dead_code)]
fn highlight(text_: &str, range: std::ops::Range<usize>, color: rune::Color) -> El {
    rich(
        text_.to_string(),
        vec![Span::new(range.start, range.end).color(color)],
    )
}

#[allow(dead_code)]
fn align_of(numeric: bool) -> Align {
    if numeric { Align::End } else { Align::Start }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn rs(rows: Vec<Vec<Option<&str>>>) -> ResultSet {
        ResultSet {
            columns: vec!["a".into()],
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(|v| v.map(String::from)).collect())
                .collect(),
            elapsed: Duration::ZERO,
            auto_limit: None,
            cut_while_reading: false,
            sql: String::new(),
        }
    }

    #[test]
    fn sorting_puts_numbers_first_in_numeric_order_and_nulls_last() {
        let r = rs(vec![
            vec![Some("b")],
            vec![None],
            vec![Some("10")],
            vec![Some("9")],
            vec![Some("A")],
        ]);
        let order = sorted_order(&r, 0, Dir::Asc);
        assert_eq!(order, vec![3, 2, 4, 0, 1]);
        let desc = sorted_order(&r, 0, Dir::Desc);
        assert_eq!(desc.last(), Some(&1), "NULL stays last descending too");
    }

    #[rstest::rstest]
    #[case(Dir::Asc)]
    #[case(Dir::Desc)]
    fn nan_keeps_the_order_total(#[case] dir: Dir) {
        let values: Vec<String> = (0..200)
            .map(|i| match i % 3 {
                0 => "NaN".to_string(),
                _ => ((i * 37) % 101).to_string(),
            })
            .collect();
        let r = rs(values.iter().map(|v| vec![Some(v.as_str())]).collect());
        let sorted: Vec<f64> = sorted_order(&r, 0, dir)
            .into_iter()
            .map(|i| values[i].parse().expect("a number"))
            .collect();
        assert!(sorted.windows(2).all(|w| match dir {
            Dir::Asc => w[0].total_cmp(&w[1]).is_le(),
            Dir::Desc => w[0].total_cmp(&w[1]).is_ge(),
        }));
    }

    #[test]
    fn a_selected_row_follows_the_sort() {
        let r = rs(vec![vec![Some("c")], vec![Some("a")], vec![Some("b")]]);
        let mut g = GridState {
            cursor: Some((0, 0)),
            whole: Some(Whole::Row(0)),
            ..GridState::default()
        };
        g.reorder(Some((0, Dir::Asc)), Some(sorted_order(&r, 0, Dir::Asc)));
        assert_eq!((g.cursor, g.whole), (Some((2, 0)), Some(Whole::Row(2))));
        g.reorder(None, None);
        assert_eq!((g.cursor, g.whole), (Some((0, 0)), Some(Whole::Row(0))));
    }

    #[test]
    fn cells_show_one_line() {
        assert_eq!(display("a\nb\tc"), "a↵b c");
        assert!(display(&"x".repeat(400)).ends_with('…'));
    }

    #[test]
    fn numeric_columns_are_detected_from_the_sample() {
        let mut g = GridState::default();
        let r = Arc::new(rs(vec![vec![Some("1")], vec![Some("2.5")], vec![None]]));
        g.reset(&r);
        assert!(g.numeric[0] && g.mono[0]);
        assert!(g.is_for(&r));
    }
}
