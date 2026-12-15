//! The table inspector tab: a table's columns, indexes, constraints, the
//! tables that point at it, its first rows and its DDL. Foreign keys link to
//! the tables they reference.

use crate::app::App;
use crate::icons;
use crate::query::grid::{self, GridState, Host};
use crate::tabs::TabKind;
use crate::widgets;
use dbcrust_gui_core::schema::{self, ColumnOutline, ForeignKey, IndexOutline};
use dbcrust_gui_core::types::{ResultSet, TableDetails, TableEntry, TableKind};
use dbcrust_gui_core::{ConnectionId, DatabaseType, RequestId, TabId};
use rune::{Cursor, Cx, El, ScrollSpec, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::syntax::{Highlighter, SyntaxTheme};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Spinner};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Columns,
    Indexes,
    Constraints,
    References,
    Data,
    Ddl,
}

impl Section {
    fn label(self, db: &DatabaseType) -> &'static str {
        match self {
            Section::Columns
                if matches!(db, DatabaseType::MongoDB | DatabaseType::Elasticsearch) =>
            {
                "Fields"
            }
            Section::Columns => "Columns",
            Section::Indexes => "Indexes",
            Section::Constraints => "Constraints",
            Section::References => "Referenced by",
            Section::Data => "Data",
            Section::Ddl => "DDL",
        }
    }
}

fn sections(db: &DatabaseType) -> &'static [Section] {
    use DatabaseType as D;
    use Section::*;
    match db {
        D::MongoDB => &[Columns, Indexes, Data],
        D::Elasticsearch | D::Redis | D::InfluxDB | D::S3 | D::DynamoDB | D::CloudWatchLogs => {
            &[Columns, Data]
        }
        D::Parquet | D::CSV | D::JSON | D::DuckDB | D::WhiteDragon => &[Columns, Data, Ddl],
        _ => &[Columns, Indexes, Constraints, References, Data, Ddl],
    }
}

#[derive(Clone, Debug)]
pub enum Load<T> {
    Idle,
    Loading,
    Ready(T),
    Failed(String),
}

pub struct Described {
    pub details: Arc<TableDetails>,
    pub columns: Vec<ColumnOutline>,
    pub indexes: Vec<IndexOutline>,
    pub foreign_keys: Vec<ForeignKey>,
    pub ddl: Option<String>,
}

pub struct TableTab {
    pub conn: ConnectionId,
    pub table: TableEntry,
    pub section: Section,
    pub described: Load<Arc<Described>>,
    pub data: Load<Arc<ResultSet>>,
    pub grid: GridState,
    pub data_request: Option<RequestId>,
    pub count: Load<u64>,
    pub count_request: Option<RequestId>,
    pub inspect_row: Option<usize>,
}

impl TableTab {
    pub fn new(conn: ConnectionId, table: TableEntry) -> TableTab {
        TableTab {
            conn,
            table,
            section: Section::Columns,
            described: Load::Idle,
            data: Load::Idle,
            grid: GridState::default(),
            data_request: None,
            count: Load::Idle,
            count_request: None,
            inspect_row: None,
        }
    }
}

pub fn tab(s: &App, id: TabId) -> Option<&TableTab> {
    match &s.tab(id)?.kind {
        TabKind::Table(t) => Some(t),
        _ => None,
    }
}

pub fn tab_mut(s: &mut App, id: TabId) -> Option<&mut TableTab> {
    match &mut s.tab_mut(id)?.kind {
        TabKind::Table(t) => Some(t),
        _ => None,
    }
}

/// Describe the table (cached per connection; `force` asks again).
pub fn load(s: &mut App, id: TabId) {
    describe(s, id, false);
}

fn describe(s: &mut App, id: TabId, force: bool) {
    let Some(t) = tab(s, id) else { return };
    let (conn, table) = (t.conn, t.table.clone());
    let Some(live) = s.conn(conn) else { return };
    let db = live.summary.db_type.clone();
    let key = schema::describe_name(&db, &table);
    if !force {
        if let Some(d) = live.details(&key).cloned() {
            if let Some(t) = tab_mut(s, id) {
                t.described = Load::Ready(Arc::new(described(&db, d)));
            }
            return;
        }
    }
    let Some(handle) = live.handle.clone() else {
        return;
    };
    if let Some(t) = tab_mut(s, id) {
        t.described = Load::Loading;
    }
    s.tasks
        .spawn(handle.describe_table(key.clone()), move |s, result, _| {
            let value = match result {
                Ok(d) => {
                    let d = Arc::new(d);
                    if let Some(live) = s.conn_mut(conn) {
                        live.details
                            .insert(key.clone(), crate::conns::Details::Ready(d.clone()));
                    }
                    Load::Ready(Arc::new(described(&db, d)))
                }
                Err(e) => Load::Failed(e.to_string()),
            };
            if let Some(t) = tab_mut(s, id) {
                t.described = value;
            }
        });
}

fn described(db: &DatabaseType, d: Arc<TableDetails>) -> Described {
    Described {
        columns: schema::column_outlines(db, &d),
        indexes: schema::index_outlines(&d),
        foreign_keys: schema::foreign_keys(&d),
        ddl: schema::supports_ddl(db).then(|| schema::ddl_summary(db, &d)),
        details: d,
    }
}

/// The connection's tables were listed again: describe again.
pub fn on_schema_refreshed(s: &mut App, conn: ConnectionId) {
    let ids: Vec<TabId> = s
        .tabs
        .iter()
        .filter(|t| matches!(&t.kind, TabKind::Table(tt) if tt.conn == conn))
        .map(|t| t.id)
        .collect();
    for id in ids {
        describe(s, id, true);
    }
}

/// Closing the tab: stop its requests.
pub fn cancel_all(s: &App, t: &TableTab) {
    let Some(handle) = s.conn(t.conn).and_then(|l| l.handle.as_ref()) else {
        return;
    };
    for request in [t.data_request, t.count_request].into_iter().flatten() {
        handle.cancel(request);
    }
}

fn load_data(s: &mut App, id: TabId) {
    let Some(t) = tab(s, id) else { return };
    let (conn, table, previous) = (t.conn, t.table.clone(), t.data_request);
    let Some(live) = s.conn(conn) else { return };
    let Some(handle) = live.handle.clone() else {
        return;
    };
    if let Some(p) = previous {
        handle.cancel(p);
    }
    let sql = schema::select_star_sql(&live.summary.db_type, &table, schema::PREVIEW_ROWS);
    let request = RequestId::next();
    if let Some(t) = tab_mut(s, id) {
        t.data = Load::Loading;
        t.data_request = Some(request);
    }
    s.tasks
        .spawn(handle.execute(request, sql), move |s, result, _| {
            let Some(t) = tab_mut(s, id) else { return };
            if t.data_request != Some(request) {
                return;
            }
            t.data_request = None;
            match result {
                Ok(rs) => {
                    let rs = Arc::new(rs);
                    t.grid.reset(&rs);
                    t.data = Load::Ready(rs);
                }
                Err(e) if e.is_cancelled() => t.data = Load::Idle,
                Err(e) => t.data = Load::Failed(e.to_string()),
            }
        });
}

fn count(s: &mut App, id: TabId) {
    let Some(t) = tab(s, id) else { return };
    let (conn, table) = (t.conn, t.table.clone());
    let Some(live) = s.conn(conn) else { return };
    let Some(handle) = live.handle.clone() else {
        return;
    };
    let sql = schema::count_sql(&live.summary.db_type, &table);
    let request = RequestId::next();
    if let Some(t) = tab_mut(s, id) {
        t.count = Load::Loading;
        t.count_request = Some(request);
    }
    s.tasks
        .spawn(handle.execute(request, sql), move |s, result, _| {
            let Some(t) = tab_mut(s, id) else { return };
            if t.count_request != Some(request) {
                return;
            }
            t.count_request = None;
            t.count = match result {
                Ok(rs) => match schema::parse_count(&rs.rows) {
                    Some(n) => Load::Ready(n),
                    None => Load::Failed("The engine returned no number".into()),
                },
                Err(e) if e.is_cancelled() => Load::Idle,
                Err(e) => Load::Failed(e.to_string()),
            };
        });
}

fn cancel_count(s: &mut App, id: TabId) {
    let Some(t) = tab(s, id) else { return };
    if let (Some(r), Some(h)) = (
        t.count_request,
        s.conn(t.conn).and_then(|l| l.handle.clone()),
    ) {
        h.cancel(r);
    }
}

pub(crate) fn select_section(s: &mut App, id: TabId, section: Section) {
    if let Some(t) = tab_mut(s, id) {
        t.section = section;
        if section == Section::Data && matches!(t.data, Load::Idle) {
            load_data(s, id);
        }
    }
}

/// Follow a foreign key to the table it references.
fn open_reference(s: &mut App, conn: ConnectionId, target: &str) {
    let Some(live) = s.conn(conn) else { return };
    let Some(tables) = live.tables().cloned() else {
        return;
    };
    let db = live.summary.db_type.clone();
    let lookup = schema::TableLookup::new(tables);
    match lookup.find(&db, target, None) {
        Some(entry) => crate::tabs::open_table(s, conn, entry.clone()),
        None => s.notices.info(
            format!("“{target}” isn't in this connection's table list"),
            None,
        ),
    }
}

pub fn view(s: &App, id: TabId, k: &Kit, cx: &mut Cx<App>, layer: &mut Vec<El>) -> El {
    let Some(t) = tab(s, id) else { return col() };
    let c = &k.c;
    let live = s.conn(t.conn);
    let db = live
        .map(|l| l.summary.db_type.clone())
        .unwrap_or(DatabaseType::PostgreSQL);

    // Header
    let mut name = row().gap(0.0).center_y();
    if let Some(schema_name) = t
        .table
        .schema
        .as_ref()
        .filter(|sc| !schema::is_default_schema(&db, sc))
    {
        name = name.child(
            text(format!("{schema_name}."))
                .font(TextStyle {
                    size: 18.0,
                    line_height: 24.0,
                    ..k.ty.mono
                })
                .color(c.text_faint),
        );
    }
    name = name.child(
        text(t.table.name.clone())
            .font(TextStyle {
                size: 18.0,
                line_height: 24.0,
                weight: 600.0,
                ..k.ty.mono
            })
            .color(c.text_base),
    );
    let kind = widgets::chip(
        k,
        t.table.kind.label().to_string(),
        c.text_muted,
        c.layer_02,
    );
    let mut line = row().gap(8.0).center_y().child(name).child(kind);
    if let Some(owner) = &t.table.owner {
        line = line.child(
            text(format!("owner {owner}"))
                .font(k.ty.text_small)
                .color(c.text_faint),
        );
    }
    let summary = match (&t.described, live) {
        (Load::Ready(d), Some(l)) => format!(
            "{} · {} ({})",
            schema::describe_counts(&db, &d.details),
            l.summary.label,
            l.summary.type_name()
        ),
        (_, Some(l)) => format!("{} ({})", l.summary.label, l.summary.type_name()),
        (_, None) => "connection closed".into(),
    };
    let count_el: El = match &t.count {
        Load::Idle => Button::new("Count rows")
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Small)
            .icon(&icons::HASH)
            .on_press(move |s: &mut App| count(s, id))
            .build(k),
        Load::Loading => row()
            .gap(6.0)
            .center_y()
            .child(Spinner::new().size(13.0).build(k))
            .child(
                Button::new("Cancel count")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| cancel_count(s, id))
                    .build(k),
            ),
        Load::Ready(n) => row()
            .gap(8.0)
            .center_y()
            .child(
                text(format!("{} rows", schema::group_digits(*n)))
                    .font(TextStyle {
                        size: 13.0,
                        ..k.ty.mono
                    })
                    .color(c.text_base)
                    .help("Exact count"),
            )
            .child(
                Button::new("Count again")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| count(s, id))
                    .build(k),
            ),
        Load::Failed(e) => row()
            .gap(8.0)
            .center_y()
            .child(
                text("Count failed")
                    .font(k.ty.text_small)
                    .color(c.danger.fg)
                    .help(e.clone()),
            )
            .child(
                Button::new("Retry")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| count(s, id))
                    .build(k),
            ),
    };
    let entry = t.table.clone();
    let conn = t.conn;
    let ddl_copy = match &t.described {
        Load::Ready(d) => d.ddl.clone(),
        _ => None,
    };
    let mut actions = row().gap(6.0).center_y().child(count_el).child(
        Button::new("Query data")
            .variant(ButtonVariant::Submit)
            .control_size(ControlSize::Small)
            .icon(&icons::PLAY)
            .on_press(move |s: &mut App, tx: &mut Tx| {
                crate::explorer::query_data(s, conn, &entry, tx)
            })
            .build(k),
    );
    if let Some(ddl) = ddl_copy {
        actions = actions.child(widgets::icon_button(
            k,
            &icons::BRACES,
            "Copy DDL",
            move |s: &mut App, tx: &mut Tx| {
                tx.copy(ddl.clone());
                s.notices.copied("Copied the DDL");
            },
        ));
    }
    actions = actions.child(widgets::icon_button(
        k,
        &icons::REFRESH,
        "Describe the table again",
        move |s: &mut App, _| describe(s, id, true),
    ));
    let header = row()
        .w_full()
        .px(24.0)
        .pt(18.0)
        .pb(12.0)
        .gap(16.0)
        .items_start()
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .gap(12.0)
                .center_y()
                .child(widgets::engine_badge(k, &db, 36.0))
                .child(
                    col().min_w(0.0).gap(3.0).child(line).child(
                        text(summary)
                            .font(k.ty.text_small)
                            .color(c.text_muted)
                            .truncate(),
                    ),
                ),
        )
        .child(actions);

    // Section tabs
    let mut strip = row().w_full().px(20.0).gap(2.0).center_y();
    for sec in sections(&db) {
        let sec = *sec;
        let active = t.section == sec;
        let count = match (&t.described, sec) {
            (Load::Ready(d), Section::Columns) => Some(d.columns.len()),
            (Load::Ready(d), Section::Indexes) => Some(d.indexes.len()),
            (Load::Ready(d), Section::Constraints) => {
                Some(d.foreign_keys.len() + d.details.check_constraints.len())
            }
            (Load::Ready(d), Section::References) => Some(d.details.referenced_by.len()),
            _ => None,
        };
        let mut tab_el = row()
            .key(format!("sec-{}", sec.label(&db)))
            .role("tab")
            .checked(active)
            .h(34.0)
            .px(10.0)
            .gap(6.0)
            .center_y()
            .cursor(Cursor::Pointer)
            .child(
                text(sec.label(&db))
                    .font(if active { k.ty.ui_medium } else { k.ty.ui })
                    .color(if active { c.text_base } else { c.text_muted }),
            );
        if let Some(n) = count {
            tab_el = tab_el.child(
                text(n.to_string())
                    .font(k.ty.text_xsmall)
                    .color(c.text_faint),
            );
        }
        if active {
            tab_el = tab_el.child(
                el().pin(Some(8.0), None, Some(8.0), Some(0.0))
                    .h(2.0)
                    .radius(1.0)
                    .fill(c.text_base),
            );
        }
        strip = strip.child(
            tab_el
                .hover(c.hover)
                .on_press(move |s: &mut App| select_section(s, id, sec)),
        );
    }
    let body: El = match (&t.described, t.section) {
        (_, Section::Data) => data_view(s, id, t, k, layer),
        (Load::Idle | Load::Loading, _) => col()
            .w_full()
            .grow(1.0)
            .center()
            .gap(10.0)
            .child(Spinner::new().size(18.0).build(k))
            .child(
                text("Describing the table…")
                    .font(k.ty.ui)
                    .color(c.text_muted),
            ),
        (Load::Failed(e), _) => widgets::empty_state(
            k,
            &icons::ALERT,
            &format!("Could not describe {}", t.table.name),
            e,
            Some(
                Button::new("Retry")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| describe(s, id, true))
                    .build(k),
            ),
        ),
        (Load::Ready(d), sec) => scrolled(match sec {
            Section::Columns => columns_view(t, d, &db, k),
            Section::Indexes => indexes_view(d, k),
            Section::Constraints => constraints_view(t, d, k),
            Section::References => references_view(t, d, &db, k),
            Section::Ddl => ddl_view(d, k),
            Section::Data => el(),
        }),
    };
    let _ = cx;
    col()
        .key(format!("inspector-{}", id.as_u64()))
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(header)
        .child(strip)
        .child(widgets::rule(k))
        .child(col().w_full().grow(1.0).min_h(0.0).child(body))
}

fn scrolled(content: El) -> El {
    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(col().w_full().px(24.0).py(16.0).child(content))
}

fn table_rows(k: &Kit, header: &[(&str, f32)], rows: Vec<Vec<El>>) -> El {
    let c = &k.c;
    let mut t = col()
        .w_full()
        .radius(10.0)
        .border(1.0, c.border_weak)
        .clip_rounded(10.0);
    let mut h = row()
        .w_full()
        .h(32.0)
        .px(12.0)
        .gap(12.0)
        .center_y()
        .fill(crate::theme::surfaces(k).chrome);
    for (title, w) in header {
        let cell = text(title.to_string())
            .font(k.ty.text_small_medium)
            .color(c.text_muted);
        h = h.child(if *w > 0.0 {
            cell.w(*w)
        } else {
            row().grow(1.0).min_w(0.0).child(cell)
        });
    }
    t = t.child(h);
    for r in rows {
        let mut line = row()
            .w_full()
            .min_h(36.0)
            .px(12.0)
            .py(6.0)
            .gap(12.0)
            .center_y()
            .child(
                el().pin(Some(0.0), Some(0.0), Some(0.0), None)
                    .h(1.0)
                    .fill(c.border_weak),
            );
        for (i, cell) in r.into_iter().enumerate() {
            let w = header.get(i).map_or(0.0, |(_, w)| *w);
            line = line.child(if w > 0.0 {
                row().w(w).min_w(0.0).child(cell)
            } else {
                row().grow(1.0).min_w(0.0).child(cell)
            });
        }
        t = t.child(line.hover(c.hover));
    }
    t
}

fn mono(k: &Kit) -> TextStyle {
    TextStyle {
        size: 12.5,
        line_height: 18.0,
        ..k.ty.mono
    }
}

fn columns_view(t: &TableTab, d: &Described, _db: &DatabaseType, k: &Kit) -> El {
    let c = &k.c;
    if d.columns.is_empty() {
        return widgets::empty_state(
            k,
            &icons::COLUMNS,
            "No columns reported",
            "The engine returned no description for this object.",
            None,
        );
    }
    let conn = t.conn;
    let rows = d
        .columns
        .iter()
        .map(|col_| {
            let mut keys = row().gap(4.0);
            let flag = |l: &str, hue: f32, help: String| {
                let tint = crate::theme::tint(hue, k.dark);
                row()
                    .h(16.0)
                    .px(4.0)
                    .radius(3.0)
                    .fill(tint.fill)
                    .center_y()
                    .help(help)
                    .child(
                        text(l.to_string())
                            .font(crate::theme::ty::BADGE)
                            .color(tint.ink),
                    )
            };
            if col_.flags.primary_key {
                keys = keys.child(flag("PK", 75.0, "Primary key".into()));
            }
            if col_.flags.foreign_key {
                keys = keys.child(flag(
                    "FK",
                    250.0,
                    col_.references
                        .clone()
                        .map(|r| format!("References {r}"))
                        .unwrap_or_default(),
                ));
            }
            if col_.flags.unique {
                keys = keys.child(flag("UQ", 150.0, "Unique".into()));
            }
            let mut details = row().gap(6.0).flex_wrap().center_y();
            if let (Some(r), Some(target)) = (&col_.references, &col_.reference_table) {
                let target = target.clone();
                details = details.child(
                    row()
                        .gap(4.0)
                        .center_y()
                        .cursor(Cursor::Pointer)
                        .child(icon(&icons::ARROW_RIGHT, 11.0).color(c.text_accent))
                        .child(text(r.clone()).font(k.ty.text_small).color(c.text_accent))
                        .on_press(move |s: &mut App| open_reference(s, conn, &target)),
                );
            }
            for v in col_.enum_values.iter().take(6) {
                details = details.child(widgets::chip(k, v.clone(), c.text_muted, c.layer_02));
            }
            if col_.enum_values.len() > 6 {
                details = details.child(
                    text(format!("+{}", col_.enum_values.len() - 6))
                        .font(k.ty.text_xsmall)
                        .color(c.text_faint)
                        .help(col_.enum_values[6..].join(", ")),
                );
            }
            for cap in &col_.capabilities {
                details = details.child(widgets::chip(k, cap.clone(), c.text_muted, c.layer_02));
            }
            if let Some(coll) = &col_.collation {
                details = details.child(
                    text(format!("collation {coll}"))
                        .font(k.ty.text_xsmall)
                        .color(c.text_faint),
                );
            }
            vec![
                text(col_.position.to_string())
                    .font(TextStyle {
                        size: 11.5,
                        ..k.ty.mono
                    })
                    .color(c.text_faint),
                text(col_.name.clone())
                    .font(mono(k))
                    .color(c.text_base)
                    .truncate()
                    .help_when_truncated(col_.name.clone()),
                text(col_.data_type.clone())
                    .font(mono(k))
                    .color(c.text_accent)
                    .truncate()
                    .help_when_truncated(col_.data_type.clone()),
                text(if col_.nullable { "yes" } else { "no" })
                    .font(k.ty.text_small)
                    .color(if col_.nullable {
                        c.text_faint
                    } else {
                        c.text_base
                    }),
                keys,
                text(col_.default_value.clone().unwrap_or_else(|| "—".into()))
                    .font(mono(k))
                    .color(c.text_muted)
                    .truncate()
                    .help_when_truncated(col_.default_value.clone().unwrap_or_default()),
                details,
            ]
        })
        .collect();
    table_rows(
        k,
        &[
            ("#", 28.0),
            ("Name", 200.0),
            ("Type", 210.0),
            ("Nullable", 64.0),
            ("Keys", 90.0),
            ("Default", 160.0),
            ("Details", 0.0),
        ],
        rows,
    )
}

fn indexes_view(d: &Described, k: &Kit) -> El {
    let c = &k.c;
    if d.indexes.is_empty() {
        return widgets::empty_state(
            k,
            &icons::SEARCH,
            "No indexes",
            "Queries filtering or joining on this table read all of its rows.",
            None,
        );
    }
    let rows = d
        .indexes
        .iter()
        .map(|ix| {
            let kind = if ix.primary {
                "PRIMARY KEY".to_string()
            } else if ix.unique {
                "UNIQUE".into()
            } else {
                ix.method.clone()
            };
            let definition = ix
                .statement
                .clone()
                .or_else(|| ix.predicate.as_ref().map(|p| format!("WHERE {p}")))
                .unwrap_or_default();
            let copy = definition.clone();
            vec![
                text(ix.name.clone())
                    .font(mono(k))
                    .color(c.text_base)
                    .truncate(),
                widgets::chip(k, kind, c.text_muted, c.layer_02),
                text(ix.columns.join(", "))
                    .font(mono(k))
                    .color(c.text_base)
                    .truncate(),
                row()
                    .gap(6.0)
                    .center_y()
                    .child(
                        text(definition.clone())
                            .font(mono(k))
                            .color(c.text_muted)
                            .truncate()
                            .shrink()
                            .min_w(0.0)
                            .help_when_truncated(definition),
                    )
                    .child(widgets::icon_button(
                        k,
                        &icons::COPY,
                        "Copy the definition",
                        move |s: &mut App, tx: &mut Tx| {
                            tx.copy(copy.clone());
                            s.notices.copied("Copied the index definition");
                        },
                    )),
            ]
        })
        .collect();
    table_rows(
        k,
        &[
            ("Name", 220.0),
            ("Type", 120.0),
            ("Columns", 200.0),
            ("Definition", 0.0),
        ],
        rows,
    )
}

fn constraints_view(t: &TableTab, d: &Described, k: &Kit) -> El {
    let c = &k.c;
    let checks = &d.details.check_constraints;
    if d.foreign_keys.is_empty() && checks.is_empty() {
        return widgets::empty_state(
            k,
            &icons::LINK,
            "No foreign keys or check constraints",
            "Primary keys and unique indexes are listed under Indexes.",
            None,
        );
    }
    let conn = t.conn;
    let mut column = col().w_full().gap(18.0);
    if !d.foreign_keys.is_empty() {
        let rows = d
            .foreign_keys
            .iter()
            .map(|fk| {
                let target = fk.target.clone();
                vec![
                    text(fk.name.clone())
                        .font(mono(k))
                        .color(c.text_base)
                        .truncate(),
                    text(fk.columns.join(", "))
                        .font(mono(k))
                        .color(c.text_base)
                        .truncate(),
                    row()
                        .gap(4.0)
                        .center_y()
                        .cursor(Cursor::Pointer)
                        .child(icon(&icons::ARROW_RIGHT, 11.0).color(c.text_accent))
                        .child(
                            text(format!("{}({})", fk.target, fk.target_columns.join(", ")))
                                .font(mono(k))
                                .color(c.text_accent)
                                .truncate(),
                        )
                        .on_press(move |s: &mut App| open_reference(s, conn, &target)),
                    text(fk.actions.clone())
                        .font(k.ty.text_small)
                        .color(c.text_muted)
                        .truncate(),
                ]
            })
            .collect();
        column = column
            .child(widgets::eyebrow(
                k,
                "Foreign keys",
                Some(d.foreign_keys.len()),
            ))
            .child(table_rows(
                k,
                &[
                    ("Name", 220.0),
                    ("Columns", 160.0),
                    ("References", 260.0),
                    ("Actions", 0.0),
                ],
                rows,
            ));
    }
    if !checks.is_empty() {
        let rows = checks
            .iter()
            .map(|ch| {
                vec![
                    text(ch.name.clone())
                        .font(mono(k))
                        .color(c.text_base)
                        .truncate(),
                    text(ch.definition.clone())
                        .font(mono(k))
                        .color(c.text_muted)
                        .wrap(),
                ]
            })
            .collect();
        column = column
            .child(widgets::eyebrow(k, "Check constraints", Some(checks.len())))
            .child(table_rows(k, &[("Name", 220.0), ("Expression", 0.0)], rows));
    }
    column
}

fn references_view(t: &TableTab, d: &Described, db: &DatabaseType, k: &Kit) -> El {
    let c = &k.c;
    let refs = &d.details.referenced_by;
    if refs.is_empty() {
        let body = if schema::reports_references(db) {
            "No other table has a foreign key pointing here."
        } else {
            "DBCrust does not look up incoming foreign keys for this engine."
        };
        return widgets::empty_state(k, &icons::LINK, "No references found", body, None);
    }
    let conn = t.conn;
    let rows = refs
        .iter()
        .map(|r| {
            let table = r.table.clone();
            vec![
                row()
                    .cursor(Cursor::Pointer)
                    .child(
                        text(r.table.clone())
                            .font(mono(k))
                            .color(c.text_accent)
                            .truncate(),
                    )
                    .on_press(move |s: &mut App| open_reference(s, conn, &table)),
                text(r.constraint_name.clone())
                    .font(mono(k))
                    .color(c.text_base)
                    .truncate(),
                text(r.definition.clone())
                    .font(mono(k))
                    .color(c.text_muted)
                    .truncate()
                    .help_when_truncated(r.definition.clone()),
            ]
        })
        .collect();
    table_rows(
        k,
        &[("Table", 220.0), ("Constraint", 220.0), ("Definition", 0.0)],
        rows,
    )
}

fn ddl_view(d: &Described, k: &Kit) -> El {
    let c = &k.c;
    let Some(ddl) = &d.ddl else {
        return widgets::empty_state(
            k,
            &icons::BRACES,
            "No DDL for this object",
            "This engine does not describe its objects with a CREATE statement.",
            None,
        );
    };
    let copy = ddl.clone();
    col()
        .w_full()
        .gap(10.0)
        .child(
            row()
                .w_full()
                .center_y()
                .child(
                    text("Rebuilt from the catalog; storage options are not included.")
                        .font(k.ty.text_small)
                        .color(c.text_faint)
                        .grow(1.0),
                )
                .child(
                    Button::new("Copy")
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Small)
                        .icon(&icons::COPY)
                        .on_press(move |s: &mut App, tx: &mut Tx| {
                            tx.copy(copy.clone());
                            s.notices.copied("Copied the DDL");
                        })
                        .build(k),
                ),
        )
        .child(
            text(ddl.clone())
                .font(TextStyle {
                    size: 12.5,
                    line_height: 20.0,
                    ..k.ty.mono
                })
                .color(c.text_base)
                .selectable(true)
                .selection_color(k.selection())
                .padding(16.0)
                .radius(10.0)
                .fill(c.layer_01)
                .border(1.0, c.border_weak)
                .w_full()
                .spans(
                    SyntaxTheme::from_kit(k)
                        .spans(&Highlighter::builtin().highlight(Some("sql"), ddl), 0),
                ),
        )
}

fn data_view(s: &App, id: TabId, t: &TableTab, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let entry = t.table.clone();
    let conn = t.conn;
    let bar = |status: String| {
        row()
            .w_full()
            .h(40.0)
            .px(16.0)
            .gap(8.0)
            .center_y()
            .child(
                text(status)
                    .font(k.ty.text_small)
                    .color(c.text_muted)
                    .grow(1.0),
            )
            .child(
                Button::new("Reload")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .icon(&icons::REFRESH)
                    .on_press(move |s: &mut App| load_data(s, id))
                    .build(k),
            )
            .child(
                Button::new("Open in query tab")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Small)
                    .icon(&icons::EXTERNAL)
                    .on_press({
                        let entry = entry.clone();
                        move |s: &mut App, tx: &mut Tx| {
                            crate::explorer::query_data(s, conn, &entry, tx)
                        }
                    })
                    .build(k),
            )
    };
    match &t.data {
        Load::Idle | Load::Loading => col()
            .w_full()
            .grow(1.0)
            .center()
            .gap(10.0)
            .child(Spinner::new().size(18.0).build(k))
            .child(
                text(format!("Reading the first {} rows…", schema::PREVIEW_ROWS))
                    .font(k.ty.ui)
                    .color(c.text_muted),
            ),
        Load::Failed(e) => col()
            .w_full()
            .grow(1.0)
            .child(bar("Preview failed".into()))
            .child(widgets::empty_state(
                k,
                &icons::ALERT,
                "Preview failed",
                e,
                None,
            )),
        Load::Ready(rs) => {
            let status = if rs.is_truncated() {
                format!("First {} rows", rs.row_count())
            } else {
                format!("All {} rows", rs.row_count())
            };
            let mut body = col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(bar(status))
                .child(widgets::rule(k))
                .child(grid::view(s, Host::Table(id), rs, k, layer));
            if let Some(row) = t.inspect_row {
                body = crate::query::row_inspector::with_sheet(
                    s,
                    Host::Table(id),
                    row,
                    body,
                    k,
                    layer,
                );
            }
            let _ = TableKind::Table;
            body
        }
    }
}
