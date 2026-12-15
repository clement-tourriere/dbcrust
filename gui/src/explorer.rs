//! The sidebar's explorer: every open connection and its schema as a tree —
//! schemas, kinds, tables and their columns (described when first opened).
//! One flat list of rows, virtualised, so a schema with thousands of tables
//! scrolls as fast as one with ten.

use crate::app::App;
use crate::conns::{Details, SchemaState};
use crate::icons;
use crate::menus::{self, Entry};
use crate::widgets;
use dbcrust_gui_core::schema::{self, ColumnFlags};
use dbcrust_gui_core::types::{TableEntry, TableKind};
use dbcrust_gui_core::{ConnectionId, DatabaseType};
use rune::{
    El, GrowthSpec, Icon, Key, KeyEvent, PointerPress, ScrollSpec, Span, TextEdit, Tx, col, el,
    icon, rich, row, text,
};
use rune_kit::{Kit, TextInput};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

pub const ROW_H: f32 = 26.0;
const INDENT: f32 = 14.0;

#[derive(Default)]
pub struct Explorer {
    pub filter: TextEdit,
    /// Rows opened by hand (collapsed by default otherwise).
    pub open: HashSet<String>,
    /// Rows closed by hand (open by default otherwise).
    pub closed: HashSet<String>,
    pub selected: Option<String>,
    /// The tree as last laid out: rebuilt only when what it shows changes.
    cache: RefCell<Option<Tree>>,
}

struct Tree {
    filter: String,
    open: HashSet<String>,
    closed: HashSet<String>,
    conns: Vec<ConnKey>,
    nodes: Rc<Vec<Node>>,
    /// Changes whenever any row's id does.
    version: u64,
}

/// What the tree shows of a connection.
#[derive(PartialEq)]
struct ConnKey {
    id: ConnectionId,
    listing: u64,
    state: std::mem::Discriminant<SchemaState>,
    described: u64,
}

impl ConnKey {
    fn of(live: &crate::conns::Live) -> Self {
        let described = live.details.iter().fold(0, |all, (name, details)| {
            let mut h = DefaultHasher::new();
            name.hash(&mut h);
            std::mem::discriminant(details).hash(&mut h);
            if let Details::Ready(d) = details {
                Arc::as_ptr(d).hash(&mut h);
            }
            all ^ h.finish()
        });
        ConnKey {
            id: live.id,
            listing: live.schema_generation(),
            state: std::mem::discriminant(&live.schema),
            described,
        }
    }
}

/// The rows of the tree and their version.
pub(crate) fn tree(s: &App) -> (Rc<Vec<Node>>, u64) {
    let ex = &s.explorer;
    let conns: Vec<ConnKey> = s.conns.iter().map(ConnKey::of).collect();
    let mut cache = ex.cache.borrow_mut();
    if let Some(t) = cache.as_ref().filter(|t| {
        t.filter == ex.filter.text && t.open == ex.open && t.closed == ex.closed && t.conns == conns
    }) {
        return (t.nodes.clone(), t.version);
    }
    let nodes = Rc::new(flatten(s));
    let mut h = DefaultHasher::new();
    for n in nodes.iter() {
        n.id.hash(&mut h);
    }
    let version = h.finish();
    *cache = Some(Tree {
        filter: ex.filter.text.clone(),
        open: ex.open.clone(),
        closed: ex.closed.clone(),
        conns,
        nodes: nodes.clone(),
        version,
    });
    (nodes, version)
}

impl Explorer {
    pub fn expand_connection(&mut self, id: ConnectionId) {
        self.closed.remove(&conn_id(id));
    }

    pub fn forget(&mut self, id: ConnectionId) {
        let conn = conn_id(id);
        let rows = format!("{conn}|");
        // Not a bare prefix: "c1" is one too of "c10".
        let other = |k: &String| *k != conn && !k.starts_with(&rows);
        self.open.retain(other);
        self.closed.retain(other);
    }

    fn is_open(&self, id: &str, default_open: bool, filtering: bool) -> bool {
        if filtering && !id.contains("|t:") {
            return true;
        }
        if default_open {
            !self.closed.contains(id)
        } else {
            self.open.contains(id)
        }
    }

    fn toggle(&mut self, id: &str, default_open: bool) {
        let now_open = self.is_open(id, default_open, false);
        if default_open {
            if now_open {
                self.closed.insert(id.to_string());
            } else {
                self.closed.remove(id);
            }
        } else if now_open {
            self.open.remove(id);
        } else {
            self.open.insert(id.to_string());
        }
    }
}

fn conn_id(id: ConnectionId) -> String {
    format!("c{}", id.as_u64())
}

#[derive(Clone)]
enum Kind {
    Conn,
    Loading,
    Failed(String),
    Note(String),
    Section {
        title: String,
        count: usize,
        system: bool,
    },
    Group {
        label: String,
        count: usize,
    },
    Table(TableEntry),
    ColumnsLoading,
    ColumnsFailed {
        message: String,
        key: String,
    },
    ColumnsEmpty,
    Column {
        name: String,
        data_type: String,
        flags: ColumnFlags,
    },
}

#[derive(Clone)]
pub(crate) struct Node {
    pub(crate) id: String,
    conn: ConnectionId,
    depth: usize,
    kind: Kind,
    open: Option<bool>,
}

fn flatten(s: &App) -> Vec<Node> {
    let ex = &s.explorer;
    let filter = ex.filter.text.trim().to_string();
    let filtering = !filter.is_empty();
    let mut out = Vec::new();
    for live in &s.conns {
        let cid = conn_id(live.id);
        let open = ex.is_open(&cid, true, false);
        out.push(Node {
            id: cid.clone(),
            conn: live.id,
            depth: 0,
            kind: Kind::Conn,
            open: Some(open),
        });
        if !open {
            continue;
        }
        let db = &live.summary.db_type;
        match &live.schema {
            SchemaState::Loading => out.push(Node {
                id: format!("{cid}|loading"),
                conn: live.id,
                depth: 1,
                kind: Kind::Loading,
                open: None,
            }),
            SchemaState::Failed(e) => out.push(Node {
                id: format!("{cid}|failed"),
                conn: live.id,
                depth: 1,
                kind: Kind::Failed(e.clone()),
                open: None,
            }),
            SchemaState::Ready(tables) => {
                let sections = schema::explorer_sections(db, tables, &filter);
                if sections.iter().all(|s| s.count == 0) {
                    let note = if filtering {
                        format!("No tables match “{filter}”")
                    } else {
                        "No tables".to_string()
                    };
                    out.push(Node {
                        id: format!("{cid}|note"),
                        conn: live.id,
                        depth: 1,
                        kind: Kind::Note(note),
                        open: None,
                    });
                    continue;
                }
                for section in sections {
                    if section.count == 0 {
                        continue;
                    }
                    let mut depth = 1;
                    let sid = format!("{cid}|s:{}", section.title().unwrap_or_default());
                    if let Some(title) = section.title() {
                        let open = ex.is_open(&sid, !section.system, filtering);
                        out.push(Node {
                            id: sid.clone(),
                            conn: live.id,
                            depth,
                            kind: Kind::Section {
                                title,
                                count: section.count,
                                system: section.system,
                            },
                            open: Some(open),
                        });
                        if !open {
                            continue;
                        }
                        depth += 1;
                    }
                    for group in section.groups {
                        let mut d = depth;
                        let gid = format!("{sid}|k:{}", group.label.clone().unwrap_or_default());
                        if let Some(label) = &group.label {
                            let open = ex.is_open(&gid, true, filtering);
                            out.push(Node {
                                id: gid.clone(),
                                conn: live.id,
                                depth: d,
                                kind: Kind::Group {
                                    label: label.clone(),
                                    count: group.entries.len(),
                                },
                                open: Some(open),
                            });
                            if !open {
                                continue;
                            }
                            d += 1;
                        }
                        for i in group.entries {
                            let entry = &tables[i];
                            let tid = format!("{cid}|t:{}", entry.qualified_name());
                            let open = ex.is_open(&tid, false, false);
                            out.push(Node {
                                id: tid.clone(),
                                conn: live.id,
                                depth: d,
                                kind: Kind::Table(entry.clone()),
                                open: Some(open),
                            });
                            if open {
                                columns(live, db, entry, &tid, d + 1, &mut out);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn columns(
    live: &crate::conns::Live,
    db: &DatabaseType,
    entry: &TableEntry,
    tid: &str,
    depth: usize,
    out: &mut Vec<Node>,
) {
    let key = schema::describe_name(db, entry);
    let conn = live.id;
    match live.details.get(&key) {
        None | Some(Details::Loading) => out.push(Node {
            id: format!("{tid}|loading"),
            conn,
            depth,
            kind: Kind::ColumnsLoading,
            open: None,
        }),
        Some(Details::Failed(e)) => out.push(Node {
            id: format!("{tid}|failed"),
            conn,
            depth,
            kind: Kind::ColumnsFailed {
                message: e.clone(),
                key,
            },
            open: None,
        }),
        Some(Details::Ready(d)) if d.columns.is_empty() => out.push(Node {
            id: format!("{tid}|empty"),
            conn,
            depth,
            kind: Kind::ColumnsEmpty,
            open: None,
        }),
        Some(Details::Ready(d)) => {
            let flags = schema::column_flags(d);
            for c in &d.columns {
                out.push(Node {
                    id: format!("{tid}|col:{}", c.name),
                    conn,
                    depth,
                    kind: Kind::Column {
                        name: c.name.clone(),
                        data_type: c.data_type.clone(),
                        flags: flags.get(&c.name).copied().unwrap_or_default(),
                    },
                    open: None,
                });
            }
        }
    }
}

fn kind_icon(kind: &TableKind) -> (&'static Icon, Option<f32>) {
    match kind {
        TableKind::Table => (&icons::TABLE, None),
        TableKind::View => (&icons::VIEW, Some(200.0)),
        TableKind::MaterializedView => (&icons::LAYERS, Some(285.0)),
        TableKind::ForeignTable => (&icons::GLOBE, Some(150.0)),
        TableKind::Collection => (&icons::FILE_TEXT, None),
        TableKind::Index => (&icons::SEARCH, None),
        TableKind::Other(_) => (&icons::TABLE, None),
    }
}

/// Open a table's inspector from the tree.
fn open_table(s: &mut App, conn: ConnectionId, entry: TableEntry) {
    crate::tabs::open_table(s, conn, entry);
}

fn toggle(
    s: &mut App,
    node_id: &str,
    default_open: bool,
    conn: ConnectionId,
    table: Option<TableEntry>,
) {
    s.explorer.toggle(node_id, default_open);
    if let Some(entry) = table {
        if s.explorer.is_open(node_id, false, false) {
            if let Some(db) = s.conn(conn).map(|c| c.summary.db_type.clone()) {
                crate::conns::describe(s, conn, &schema::describe_name(&db, &entry), false);
            }
        }
    }
}

fn row_el(s: &App, node: &Node, k: &Kit) -> El {
    let c = &k.c;
    let selected = s.explorer.selected.as_deref() == Some(node.id.as_str());
    let pad = 8.0 + node.depth as f32 * INDENT;
    let id = node.id.clone();
    let conn = node.conn;
    let chevron = match node.open {
        Some(open) => icon(
            if open {
                &icons::CHEVRON_DOWN
            } else {
                &icons::CHEVRON_RIGHT
            },
            12.0,
        )
        .color(c.icon_faint),
        None => el().size(12.0, 12.0),
    };
    let mut r = row()
        .key(node.id.clone())
        .role("treeitem")
        .h(ROW_H)
        .w_full()
        .pl(pad)
        .pr(6.0)
        .gap(6.0)
        .radius(6.0)
        .center_y()
        .hover_group()
        .child(chevron);
    if selected {
        r = r.fill(crate::theme::surfaces(k).selected);
    } else {
        r = r.hover(c.hover);
    }
    let filter = s.explorer.filter.text.trim().to_string();
    match &node.kind {
        Kind::Conn => {
            let Some(live) = s.conn(conn) else {
                return el();
            };
            let active = s.active_conn == Some(conn);
            let mut label = row()
                .gap(7.0)
                .center_y()
                .grow(1.0)
                .min_w(0.0)
                .child(widgets::accent_dot(k, live.accent, 7.0))
                .child(widgets::engine_badge(k, &live.summary.db_type, 16.0))
                .child(
                    text(live.summary.label.clone())
                        .font(k.ty.ui_medium)
                        .color(if active { c.text_base } else { c.text_muted })
                        .truncate()
                        .shrink()
                        .min_w(0.0)
                        .help_when_truncated(live.summary.label.clone()),
                );
            if live.summary.read_only {
                label = label.child(
                    icon(&icons::LOCK, 11.0)
                        .color(c.warning.icon)
                        .help("Read-only"),
                );
            }
            if matches!(live.schema, SchemaState::Loading) {
                label = label.child(rune_kit::Spinner::new().size(11.0).build(k));
            }
            let actions = row()
                .gap(0.0)
                .group_opacity(0.0, 1.0)
                .child(widgets::icon_button(
                    k,
                    &icons::PLUS,
                    "New query",
                    move |s: &mut App, _| {
                        crate::conns::set_active(s, conn);
                        crate::tabs::open_query(s, Some(conn), None, String::new());
                    },
                ))
                .child(widgets::icon_button(k, &icons::MORE, "More actions", {
                    let id = id.clone();
                    move |s: &mut App, _| s.toggle_menu(&format!("ex:{id}"))
                }));
            let toggle_id = id.clone();
            r = r
                .help(live.summary.display_url.clone())
                .child(label)
                .child(actions)
                .on_press(move |s: &mut App| {
                    crate::conns::set_active(s, conn);
                    s.explorer.selected = Some(toggle_id.clone());
                    s.explorer.toggle(&toggle_id, true);
                });
        }
        Kind::Loading => {
            r = r.child(rune_kit::Spinner::new().size(11.0).build(k)).child(
                text("Loading tables…")
                    .font(k.ty.text_small)
                    .color(c.text_faint),
            );
        }
        Kind::Failed(message) => {
            r = r
                .child(icon(&icons::ALERT, 12.0).color(c.danger.icon))
                .child(
                    text("Couldn't load tables")
                        .font(k.ty.text_small)
                        .color(c.danger.fg)
                        .grow(1.0)
                        .truncate(),
                )
                .help(message.clone())
                .child(
                    rune_kit::Button::new("Retry")
                        .variant(rune_kit::ButtonVariant::GhostMuted)
                        .control_size(rune_kit::ControlSize::Mini)
                        .on_press(move |s: &mut App| crate::conns::refresh_schema(s, conn))
                        .build(k),
                );
        }
        Kind::Note(note) => {
            r = r.child(
                text(note.clone())
                    .font(k.ty.text_small)
                    .color(c.text_faint)
                    .truncate(),
            );
        }
        Kind::Section {
            title,
            count,
            system,
        } => {
            let ink = if *system { c.text_faint } else { c.text_muted };
            // User schemas start open, system ones closed.
            let (sid, default_open) = (id.clone(), !*system);
            r = r
                .child(icon(&icons::FOLDER, 13.0).color(c.icon_faint))
                .child(
                    text(title.clone())
                        .font(k.ty.text_small_medium)
                        .color(ink)
                        .grow(1.0)
                        .truncate()
                        .help_when_truncated(title.clone()),
                )
                .child(
                    text(count.to_string())
                        .font(k.ty.text_xsmall)
                        .color(c.text_faint),
                )
                .on_press(move |s: &mut App| {
                    s.explorer.selected = Some(sid.clone());
                    s.explorer.toggle(&sid, default_open);
                });
        }
        Kind::Group { label, count } => {
            let gid = id.clone();
            r = r
                .child(
                    text(label.clone())
                        .font(k.ty.text_small)
                        .color(c.text_faint)
                        .grow(1.0)
                        .truncate(),
                )
                .child(
                    text(count.to_string())
                        .font(k.ty.text_xsmall)
                        .color(c.text_faint),
                )
                .on_press(move |s: &mut App| {
                    s.explorer.selected = Some(gid.clone());
                    s.explorer.toggle(&gid, true);
                });
        }
        Kind::Table(entry) => {
            let (glyph, hue) = kind_icon(&entry.kind);
            let tint = hue.map_or(c.icon_muted, |h| crate::theme::tint(h, k.dark).solid);
            let system = s
                .conn(conn)
                .is_some_and(|l| schema::is_system_object(&l.summary.db_type, entry));
            let name = entry.name.clone();
            let label = if filter.is_empty() {
                text(name)
                    .font(k.ty.ui)
                    .color(if system { c.text_faint } else { c.text_base })
                    .truncate()
            } else {
                let spans = schema::highlight_ranges(&entry.name, &filter)
                    .into_iter()
                    .map(|r| Span::new(r.start, r.end).color(c.text_accent).weight(600.0))
                    .collect();
                rich(name, spans)
                    .font(k.ty.ui)
                    .color(c.text_base)
                    .truncate()
            };
            let (tid, e1, e2, e3) = (id.clone(), entry.clone(), entry.clone(), entry.clone());
            let actions = row()
                .group_opacity(0.0, 1.0)
                .child(widgets::icon_button(
                    k,
                    &icons::PLAY,
                    "Query data",
                    move |s: &mut App, tx| query_data(s, conn, &e1, tx),
                ))
                .child(widgets::icon_button(k, &icons::MORE, "More actions", {
                    let id = id.clone();
                    move |s: &mut App, _| s.toggle_menu(&format!("ex:{id}"))
                }));
            r = r
                .help(entry.qualified_name())
                .child(icon(glyph, 13.0).color(tint))
                .child(row().grow(1.0).min_w(0.0).child(label.shrink().min_w(0.0)))
                .child(actions)
                .on_press(move |s: &mut App| {
                    crate::conns::set_active(s, conn);
                    s.explorer.selected = Some(tid.clone());
                    toggle(s, &tid, false, conn, Some(e2.clone()));
                })
                .on_double_press(move |s: &mut App| open_table(s, conn, e3.clone()));
        }
        Kind::ColumnsLoading => {
            r = r.child(rune_kit::Spinner::new().size(10.0).build(k)).child(
                text("Reading columns…")
                    .font(k.ty.text_small)
                    .color(c.text_faint),
            );
        }
        Kind::ColumnsFailed { message, key } => {
            let key = key.clone();
            r = r
                .child(
                    text("Couldn't read the columns")
                        .font(k.ty.text_small)
                        .color(c.danger.fg)
                        .grow(1.0)
                        .truncate(),
                )
                .help(message.clone())
                .child(
                    rune_kit::Button::new("Retry")
                        .variant(rune_kit::ButtonVariant::GhostMuted)
                        .control_size(rune_kit::ControlSize::Mini)
                        .on_press(move |s: &mut App| crate::conns::retry_describe(s, conn, &key))
                        .build(k),
                );
        }
        Kind::ColumnsEmpty => {
            r = r.child(
                text("No columns reported")
                    .font(k.ty.text_small)
                    .color(c.text_faint),
            );
        }
        Kind::Column {
            name,
            data_type,
            flags,
        } => {
            let mut label = row().gap(5.0).center_y().grow(1.0).min_w(0.0).child(
                text(name.clone())
                    .font(k.ty.text_small)
                    .color(c.text_base)
                    .truncate()
                    .shrink()
                    .min_w(0.0)
                    .help_when_truncated(name.clone()),
            );
            let flag = |l: &str, hue: f32, help: &str| {
                let t = crate::theme::tint(hue, k.dark);
                row()
                    .h(14.0)
                    .px(3.0)
                    .radius(3.0)
                    .fill(t.fill)
                    .center_y()
                    .help(help.to_string())
                    .child(
                        text(l.to_string())
                            .font(crate::theme::ty::BADGE)
                            .color(t.ink),
                    )
            };
            if flags.primary_key {
                label = label.child(flag("PK", 75.0, "Primary key"));
            }
            if flags.foreign_key {
                label = label.child(flag("FK", 250.0, "Foreign key"));
            }

            let cid = id.clone();
            r = r
                .child(label)
                .child(
                    text(data_type.clone())
                        .font(rune::TextStyle {
                            size: 11.0,
                            ..k.ty.mono
                        })
                        .color(c.text_faint)
                        .truncate()
                        .shrink()
                        .min_w(24.0)
                        .max_w(84.0)
                        .help(data_type.clone()),
                )
                .on_press(move |s: &mut App| {
                    crate::conns::set_active(s, conn);
                    s.explorer.selected = Some(cid.clone());
                });
        }
    }
    let menu_id = node.id.clone();
    r.on_secondary_press(move |s: &mut App, at: PointerPress, _tx: &mut Tx| {
        s.explorer.selected = Some(menu_id.clone());
        s.context_menu(format!("ex:{menu_id}"), at);
    })
}

/// ▶ on a table: a new tab with its first rows, run at once.
pub fn query_data(s: &mut App, conn: ConnectionId, entry: &TableEntry, tx: &mut Tx) {
    let Some(db) = s.conn(conn).map(|c| c.summary.db_type.clone()) else {
        return;
    };
    let sql = schema::select_star_sql(&db, entry, schema::PREVIEW_ROWS);
    crate::tabs::open_and_run(s, conn, entry.name.clone(), sql, tx);
}

/// Fold every connection back to its schemas.
pub fn collapse_all(s: &mut App) {
    s.explorer.open.clear();
    let ids: Vec<String> = s.conns.iter().map(|c| conn_id(c.id)).collect();
    s.explorer.closed.extend(ids);
}

pub fn focus_filter(s: &mut App) {
    s.sidebar.set_open(true);
    s.explorer.filter.focused = true;
}

/// The explorer part of the sidebar.
pub fn view(s: &App, k: &Kit, cx: &mut rune::Cx<App>, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    if s.conns.is_empty() {
        return col()
            .key("explorer-empty")
            .w_full()
            .grow(1.0)
            .px(12.0)
            .py(16.0)
            .gap(6.0)
            .child(
                text("No open connections")
                    .font(k.ty.text_small_medium)
                    .color(c.text_muted),
            )
            .child(
                text("Connect to a database to browse its tables.")
                    .font(k.ty.text_small)
                    .color(c.text_faint)
                    .wrap(),
            );
    }
    let (nodes, version) = tree(s);
    let menu_row = s.menu.as_ref().and_then(|m| m.id.strip_prefix("ex:"));
    if let Some(n) = menu_row.and_then(|id| nodes.iter().find(|n| n.id == id)) {
        // A menu opened from a row's "…" button drops down from the row.
        let fallback = cx
            .window_layout(&n.id)
            .map(|r| (r[0] + r[2] - 200.0, r[1] + r[3]));
        context_menu(s, n, k, fallback, layer);
    }
    let mut filter = TextInput::new(&s.explorer.filter)
        .width(None)
        .placeholder("Filter tables")
        .leading_icon(&icons::SEARCH)
        .label("Filter tables")
        .on_edit(|s: &mut App| &mut s.explorer.filter)
        .on_key(|s: &mut App, ev: &KeyEvent, _tx: &mut Tx| {
            if matches!(ev.key, Key::Escape) && !s.explorer.filter.text.is_empty() {
                s.explorer.filter.replace_text("");
                return true;
            }
            false
        });
    if !s.explorer.filter.text.is_empty() {
        filter = filter.clear_button();
    }
    let filter = filter.build(k);
    let count = nodes.len();
    let key_nodes = nodes.clone();
    let build_nodes = nodes.clone();
    let kit = k.clone();
    let list = col()
        .key("explorer-rows")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            count,
            ROW_H,
            move |_: &App, i| {
                Cow::Owned(key_nodes.get(i).map(|n| n.id.clone()).unwrap_or_default())
            },
            move |s: &App, i| {
                build_nodes
                    .get(i)
                    .map(|n| row_el(s, n, &kit))
                    .unwrap_or_else(el)
            },
        )
        .virtual_rows_version(version);
    let keys_nodes = nodes.clone();
    col()
        .key("explorer")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(6.0)
        .child(row().px(4.0).child(filter))
        .child(
            col()
                .key("explorer-scroll")
                .role("tree")
                .label("Explorer")
                .focusable(true)
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_edge_fade(10.0)
                .on_key(move |s: &mut App, ev: &KeyEvent, tx: &mut Tx| {
                    tree_key(s, &keys_nodes, ev, tx)
                })
                .child(list),
        )
}

fn tree_key(s: &mut App, nodes: &[Node], ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.mods.cmd || ev.mods.alt || ev.mods.ctrl || nodes.is_empty() {
        return false;
    }
    let at = s
        .explorer
        .selected
        .as_ref()
        .and_then(|sel| nodes.iter().position(|n| &n.id == sel));
    let go = |s: &mut App, i: usize, tx: &mut Tx| {
        if let Some(n) = nodes.get(i) {
            s.explorer.selected = Some(n.id.clone());
            tx.scroll_into_view(n.id.clone());
        }
    };
    match ev.key {
        Key::Down => go(s, at.map_or(0, |a| (a + 1).min(nodes.len() - 1)), tx),
        Key::Up => go(s, at.map_or(0, |a| a.saturating_sub(1)), tx),
        Key::Home => go(s, 0, tx),
        Key::End => go(s, nodes.len() - 1, tx),
        Key::Right | Key::Left | Key::Enter => {
            let Some(n) = at.and_then(|a| nodes.get(a)) else {
                return false;
            };
            let right = matches!(ev.key, Key::Right);
            let left = matches!(ev.key, Key::Left);
            match (&n.kind, n.open) {
                (Kind::Table(entry), _) if matches!(ev.key, Key::Enter) => {
                    open_table(s, n.conn, entry.clone())
                }
                (_, Some(open))
                    if (right && !open) || (left && open) || matches!(ev.key, Key::Enter) =>
                {
                    let default_open = match &n.kind {
                        Kind::Table(_) => false,
                        Kind::Section { system, .. } => !*system,
                        _ => true,
                    };
                    let table = match &n.kind {
                        Kind::Table(e) => Some(e.clone()),
                        _ => None,
                    };
                    toggle(s, &n.id, default_open, n.conn, table);
                }
                (_, Some(true)) if right => go(s, at.unwrap_or(0) + 1, tx),
                _ if left => {
                    // To the parent row.
                    if let Some(p) = nodes[..at.unwrap_or(0)]
                        .iter()
                        .rposition(|p| p.depth < n.depth)
                    {
                        go(s, p, tx);
                    }
                }
                _ => return false,
            }
        }
        _ => return false,
    }
    true
}

fn context_menu(s: &App, n: &Node, k: &Kit, fallback: Option<(f32, f32)>, layer: &mut Vec<El>) {
    let id = format!("ex:{}", n.id);
    if !s.menu_open(&id) {
        return;
    }
    let conn = n.conn;
    let Some(live) = s.conn(conn) else { return };
    let db = live.summary.db_type.clone();
    let entries: Vec<Entry> = match &n.kind {
        Kind::Conn => {
            let ro = live.summary.read_only;
            let switch = live.summary.supports_database_switch();
            let label = live.summary.label.clone();
            let mut v: Vec<Entry> = vec![
                menus::icon_item(&icons::FILE_PLUS, "New query", move |s, _| {
                    crate::tabs::open_query(s, Some(conn), None, String::new());
                })
                .into(),
                menus::icon_item(&icons::REFRESH, "Refresh schema", move |s, _| {
                    crate::conns::refresh_schema(s, conn)
                })
                .into(),
            ];
            if switch {
                v.push(
                    menus::icon_item(&icons::DATABASE, "Open database…", move |s, _| {
                        crate::dialogs::open_database(s, conn)
                    })
                    .into(),
                );
            }
            v.push(Entry::Separator);
            v.push(
                menus::icon_item(&icons::SAVE, "Save as session…", move |s, _| {
                    crate::dialogs::open_save_session_for(s, conn, label.clone())
                })
                .into(),
            );
            v.push(
                menus::icon_item(&icons::LOCK, "Read-only guard", move |s, _| {
                    crate::conns::set_read_only(s, conn, !ro)
                })
                .checked(ro)
                .into(),
            );
            v.push(Entry::Separator);
            v.push(
                menus::icon_item(&icons::UNPLUG, "Disconnect", move |s, _| {
                    crate::lifecycle::request_disconnect(s, vec![conn])
                })
                .into(),
            );
            v
        }
        Kind::Table(entry) => {
            let open_label = match entry.kind {
                TableKind::View | TableKind::MaterializedView => "Open view",
                TableKind::Collection => "Open collection",
                TableKind::Index => "Open index",
                _ => "Open table",
            };
            let (e1, e2, e3, e4, e5, e6, e7) = (
                entry.clone(),
                entry.clone(),
                entry.clone(),
                entry.clone(),
                entry.clone(),
                entry.clone(),
                entry.clone(),
            );
            let (d1, d2, d3, d4) = (db.clone(), db.clone(), db.clone(), db.clone());
            let mut v: Vec<Entry> = vec![
                menus::icon_item(&icons::TABLE, open_label, move |s, _| {
                    open_table(s, conn, e1.clone())
                })
                .into(),
                menus::icon_item(
                    &icons::PLAY,
                    format!("Select top {}", schema::PREVIEW_ROWS),
                    move |s, tx| query_data(s, conn, &e2, tx),
                )
                .into(),
                menus::icon_item(&icons::HASH, "Count rows", move |s, tx| {
                    let sql = schema::count_sql(&d1, &e3);
                    crate::tabs::open_and_run(s, conn, format!("count {}", e3.name), sql, tx);
                })
                .into(),
                Entry::Separator,
                menus::icon_item(&icons::COPY, "Copy name", move |s, tx| {
                    tx.copy(e4.name.clone());
                    s.notices.copied("Copied the name");
                })
                .into(),
                menus::item("Copy qualified name", move |s, tx| {
                    tx.copy(schema::table_reference(&d2, &e5));
                    s.notices.copied("Copied the qualified name");
                })
                .into(),
                Entry::Separator,
                menus::icon_item(&icons::FILE_PLUS, "Generate SELECT", move |s, _| {
                    generate(s, conn, e6.clone(), false)
                })
                .into(),
            ];
            if schema::supports_insert(&d3) {
                let e = entry.clone();
                v.push(
                    menus::item("Generate INSERT", move |s, _| {
                        generate(s, conn, e.clone(), true)
                    })
                    .into(),
                );
            }
            if schema::supports_ddl(&d4) {
                v.push(
                    menus::icon_item(&icons::BRACES, "Copy DDL", move |s, tx| {
                        copy_ddl(s, conn, e7.clone(), tx)
                    })
                    .into(),
                );
            }
            v
        }
        Kind::Column { name, .. } => {
            let table =
                n.id.rsplit_once("|col:")
                    .map(|(t, _)| {
                        t.rsplit_once("|t:")
                            .map(|(_, q)| q.to_string())
                            .unwrap_or_default()
                    })
                    .unwrap_or_default();
            let (n1, n2) = (name.clone(), name.clone());
            vec![
                menus::icon_item(&icons::COPY, "Copy column name", move |s, tx| {
                    tx.copy(n1.clone());
                    s.notices.copied("Copied the column name");
                })
                .into(),
                menus::item("Copy table.column", move |s, tx| {
                    tx.copy(format!("{table}.{n2}"));
                    s.notices.copied("Copied the column");
                })
                .into(),
            ]
        }
        Kind::Failed(_) => vec![
            menus::icon_item(&icons::REFRESH, "Retry", move |s, _| {
                crate::conns::refresh_schema(s, conn)
            })
            .into(),
        ],
        _ => return,
    };
    menus::context(s, k, &id, fallback, move || entries, layer);
}

/// Generate SELECT/INSERT from the table's columns into a new tab (not run).
fn generate(s: &mut App, conn: ConnectionId, entry: TableEntry, insert: bool) {
    let Some(live) = s.conn(conn) else { return };
    let db = live.summary.db_type.clone();
    let Some(handle) = live.handle.clone() else {
        return;
    };
    let key = schema::describe_name(&db, &entry);
    s.tasks.spawn(
        handle.describe_table(key),
        move |s, result, _| match result {
            Ok(details) => {
                let sql = if insert {
                    schema::insert_template_sql(&db, &entry, &details.columns)
                } else {
                    let names: Vec<String> =
                        details.columns.iter().map(|c| c.name.clone()).collect();
                    Some(schema::select_columns_sql(
                        &db,
                        &entry,
                        &names,
                        schema::PREVIEW_ROWS,
                    ))
                };
                match sql {
                    Some(sql) => {
                        let title = format!(
                            "{} {}",
                            if insert { "insert" } else { "select" },
                            entry.name
                        );
                        crate::tabs::open_query(s, Some(conn), Some(title), sql);
                    }
                    None => s.notices.warning(
                        "INSERT templates are not available for this engine",
                        "Write the statement by hand.",
                    ),
                }
            }
            Err(e) => s
                .notices
                .error("Could not describe the table", e.to_string()),
        },
    );
}

fn copy_ddl(s: &mut App, conn: ConnectionId, entry: TableEntry, _tx: &mut Tx) {
    let Some(live) = s.conn(conn) else { return };
    let db = live.summary.db_type.clone();
    let Some(handle) = live.handle.clone() else {
        return;
    };
    let key = schema::describe_name(&db, &entry);
    s.tasks.spawn(
        handle.describe_table(key),
        move |s, result, tx| match result {
            Ok(details) => {
                tx.copy(schema::ddl_summary(&db, &details));
                s.notices
                    .copied(format!("Copied the DDL of {}", entry.name));
            }
            Err(e) => s
                .notices
                .error("Could not describe the table", e.to_string()),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgetting_a_connection_keeps_the_rows_of_others() {
        let ids: Vec<_> = (0..20).map(|_| ConnectionId::next()).collect();
        // Some pair where one id's text starts the other's ("c1", "c10").
        let (short, long) = ids
            .iter()
            .flat_map(|a| ids.iter().map(move |b| (*a, *b)))
            .find(|(a, b)| a != b && conn_id(*b).starts_with(&conn_id(*a)))
            .expect("ids like c1 and c10");
        let mut ex = Explorer::default();
        for id in [short, long] {
            ex.open.insert(format!("{}|t:users", conn_id(id)));
            ex.closed.insert(conn_id(id));
        }
        ex.forget(short);
        assert_eq!(ex.open, [format!("{}|t:users", conn_id(long))].into());
        assert_eq!(ex.closed, [conn_id(long)].into());
    }
}
