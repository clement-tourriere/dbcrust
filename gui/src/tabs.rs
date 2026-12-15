//! The tabs of the main panel: Connections (always first), query tabs,
//! table inspectors and Settings. Opening, closing, switching, renaming,
//! drafts that survive a restart, and closed tabs that can come back.

use crate::app::App;
use crate::conns::Live;
use crate::dialogs::{Confirm, ConfirmAction, Dialog};
use crate::inspector::TableTab;
use crate::query::QueryTab;
use dbcrust_gui_core::gui_state::Draft;
use dbcrust_gui_core::types::TableEntry;
use dbcrust_gui_core::{ConnectionId, TabId};
use rune::{TextEdit, Tx};
use std::time::Duration;

pub enum TabKind {
    Home,
    Query(Box<QueryTab>),
    Table(Box<TableTab>),
    Settings,
}

pub struct Tab {
    pub id: TabId,
    pub kind: TabKind,
}

/// A query tab that was closed, kept in memory so ⇧⌘T can bring it back.
pub struct ClosedTab {
    pub title: String,
    pub sql: String,
    pub conn: Option<ConnectionId>,
    pub conn_key: Option<String>,
    pub conn_print: Option<String>,
    pub index: usize,
}

const CLOSED_TABS_KEPT: usize = 20;
pub const MAX_TITLE_CHARS: usize = 80;
const AUTOSAVE_EVERY: f64 = 3.0;

impl Tab {
    pub fn title(&self) -> String {
        match &self.kind {
            TabKind::Home => "Connections".into(),
            TabKind::Query(q) => q.title.clone(),
            TabKind::Table(t) => t.table.name.clone(),
            TabKind::Settings => "Settings".into(),
        }
    }

    pub fn conn(&self) -> Option<ConnectionId> {
        match &self.kind {
            TabKind::Query(q) => q.conn,
            TabKind::Table(t) => Some(t.conn),
            _ => None,
        }
    }

    pub fn closable(&self) -> bool {
        !matches!(self.kind, TabKind::Home)
    }

    /// The connection of each statement running for this tab.
    pub fn running_on(&self) -> impl Iterator<Item = ConnectionId> {
        let running = match &self.kind {
            TabKind::Query(q) => [q.running.as_ref().map(|r| r.conn), None],
            TabKind::Table(t) => [t.data_request, t.count_request].map(|r| r.map(|_| t.conn)),
            _ => [None, None],
        };
        running.into_iter().flatten()
    }
}

pub fn activate(s: &mut App, id: TabId) {
    if s.tab(id).is_none() {
        return;
    }
    s.active_tab = id;
    s.tab_mru.retain(|t| *t != id);
    s.tab_mru.insert(0, id);
    if let Some(conn) = s.tab(id).and_then(Tab::conn) {
        crate::conns::set_active(s, conn);
    }
    s.menu = None;
    if let Some(q) = s.query_mut(id) {
        q.editor.focused = true;
    }
}

fn push(s: &mut App, kind: TabKind) -> TabId {
    let id = TabId::next();
    // New tabs open after the one in front.
    let at = s
        .tabs
        .iter()
        .position(|t| t.id == s.active_tab)
        .map_or(s.tabs.len(), |i| i + 1);
    s.tabs.insert(at, Tab { id, kind });
    activate(s, id);
    id
}

fn next_title(s: &mut App) -> String {
    let n = s.next_query_number;
    s.next_query_number += 1;
    format!("Query {n}")
}

/// ⌘T: a blank query tab on the active connection (or the Connections page
/// when nothing is open).
pub fn new_query(s: &mut App, _tx: &mut Tx) {
    let Some(conn) = s.active_conn else {
        show_home(s);
        s.notices.info("Connect to a database first", None);
        return;
    };
    let title = next_title(s);
    open_query(s, Some(conn), Some(title), String::new());
}

/// A query tab with `sql`, on `conn`.
pub fn open_query(
    s: &mut App,
    conn: Option<ConnectionId>,
    title: Option<String>,
    sql: String,
) -> TabId {
    let title = title.unwrap_or_else(|| next_title(s));
    let live = conn.and_then(|c| s.conn(c));
    let key = live.map(|c| c.summary.display_url.clone());
    let print = live.map(fingerprint);
    let mut q = QueryTab::new(title, conn, key, sql, &s.prefs);
    q.conn_print = print;
    push(s, TabKind::Query(Box::new(q)))
}

/// A query tab that runs `sql` right away.
pub fn open_and_run(s: &mut App, conn: ConnectionId, title: String, sql: String, tx: &mut Tx) {
    let id = open_query(s, Some(conn), Some(title), sql);
    crate::query::run::run_all(s, id, tx);
}

/// The table inspector of `table` (reusing an open one).
pub fn open_table(s: &mut App, conn: ConnectionId, table: TableEntry) {
    let existing = s.tabs.iter().find_map(|t| match &t.kind {
        TabKind::Table(tt) if tt.conn == conn && tt.table == table => Some(t.id),
        _ => None,
    });
    if let Some(id) = existing {
        activate(s, id);
        return;
    }
    let tab = TableTab::new(conn, table);
    let id = push(s, TabKind::Table(Box::new(tab)));
    crate::inspector::load(s, id);
}

/// The Settings tab (one), on `page`.
pub fn open_settings(s: &mut App, page: Option<crate::settings::Page>) {
    if let Some(page) = page {
        crate::settings::select(s, page);
    }
    crate::settings::ensure_loaded(s);
    if let Some(id) = s
        .tabs
        .iter()
        .find(|t| matches!(t.kind, TabKind::Settings))
        .map(|t| t.id)
    {
        activate(s, id);
        return;
    }
    s.tabs.push(Tab {
        id: TabId::next(),
        kind: TabKind::Settings,
    });
    let id = s.tabs.last().map(|t| t.id).unwrap_or(s.active_tab);
    activate(s, id);
}

pub fn show_home(s: &mut App) {
    if let Some(id) = s
        .tabs
        .iter()
        .find(|t| matches!(t.kind, TabKind::Home))
        .map(|t| t.id)
    {
        activate(s, id);
    }
    crate::home::refresh(s);
}

/// The query tab of `conn` used last, or a new one.
pub fn open_workspace(s: &mut App, conn: ConnectionId) {
    crate::conns::set_active(s, conn);
    let recent = s
        .tab_mru
        .iter()
        .copied()
        .find(|id| s.query(*id).is_some_and(|q| q.conn == Some(conn)));
    match recent {
        Some(id) => activate(s, id),
        None => {
            open_query(s, Some(conn), None, String::new());
        }
    }
}

/// A digest of what `live` is connected to, without any secret: the URL,
/// the engine, the Docker daemon and the read-only mode. Two containers of
/// one name on two daemons share a URL, not a digest.
pub fn fingerprint(live: &Live) -> String {
    let summary = &live.summary;
    let daemon = live
        .identity
        .as_ref()
        .and_then(|identity| identity.docker_daemon());
    // A Vault URL does not say which server: the Vault address and the
    // database it led to do
    let vault = live.identity.as_ref().and_then(|i| i.vault_server());
    let server = summary.display_url.starts_with("vault://").then(|| {
        let database = format!("{}:{}", summary.host, summary.port);
        match vault {
            Some(vault) => format!("{database} {vault}"),
            None => database,
        }
    });
    let parts = [
        summary.display_url.split(" # ").next().unwrap_or_default(),
        summary.type_name(),
        daemon.unwrap_or_default(),
        server.as_deref().unwrap_or_default(),
        if summary.read_only { "ro" } else { "rw" },
    ];
    // FNV-1a: stable across builds, unlike the standard hasher
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in parts.join("\n").bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Whether a tab that was on the connection `key` / `print` belongs to
/// `live`. A draft from before the digest existed binds by URL, except where
/// a URL does not say which server it means.
fn belongs(key: Option<&str>, print: Option<&str>, live: &Live) -> bool {
    match (print, key) {
        (Some(print), _) => print == fingerprint(live),
        (None, Some(key)) => {
            !key.starts_with("docker://")
                && !key.starts_with("vault://")
                && key == live.summary.display_url
        }
        (None, None) => false,
    }
}

/// Note on every bound query tab which connection it is on, for when that
/// one is gone.
pub fn sync_bindings(s: &mut App) {
    for tab in &mut s.tabs {
        if let TabKind::Query(q) = &mut tab.kind
            && let Some(live) = s.conns.iter().find(|c| Some(c.id) == q.conn)
        {
            q.conn_key = Some(live.summary.display_url.clone());
            q.conn_print = Some(fingerprint(live));
        }
    }
}

pub fn close(s: &mut App, id: TabId, _tx: &mut Tx) {
    sync_bindings(s);
    let Some(pos) = s.tabs.iter().position(|t| t.id == id) else {
        return;
    };
    if !s.tabs[pos].closable() {
        return;
    }
    let tab = s.tabs.remove(pos);
    match tab.kind {
        TabKind::Query(q) => {
            crate::query::run::cancel_quietly(s, &q);
            if !q.text().trim().is_empty() {
                let title = q.title.clone();
                s.closed_tabs.push(ClosedTab {
                    title: q.title.clone(),
                    sql: q.text().to_string(),
                    conn: q.conn,
                    conn_key: q.conn_key.clone(),
                    conn_print: q.conn_print.clone(),
                    index: pos,
                });
                if s.closed_tabs.len() > CLOSED_TABS_KEPT {
                    s.closed_tabs.remove(0);
                }
                let shortcut = crate::commands::Command::ReopenClosedTab
                    .shortcut()
                    .unwrap_or_default();
                s.notices.dismiss_titled("Closed tab");
                s.notices.info(
                    format!("Closed “{title}”"),
                    Some(format!("{shortcut} reopens it")),
                );
                let n = s.notices.latest();
                s.notices
                    .with_action(n, "Reopen", crate::notices::NoticeAction::ReopenClosedTab);
            }
        }
        TabKind::Table(t) => crate::inspector::cancel_all(s, &t),
        _ => {}
    }
    s.tab_mru.retain(|t| *t != id);
    if s.active_tab == id {
        let next = s
            .tab_mru
            .first()
            .copied()
            .or_else(|| s.tabs.first().map(|t| t.id));
        if let Some(next) = next {
            activate(s, next);
        }
    }
}

pub fn close_others(s: &mut App, keep: TabId, tx: &mut Tx) {
    let ids: Vec<_> = s
        .tabs
        .iter()
        .filter(|t| t.id != keep && t.closable())
        .map(|t| t.id)
        .collect();
    close_several(s, ids, Some(keep), tx);
}

/// Close `ids` and show `front`, asking first when that cancels a statement.
fn close_several(s: &mut App, ids: Vec<TabId>, front: Option<TabId>, tx: &mut Tx) {
    let running: usize = ids
        .iter()
        .filter_map(|id| s.tab(*id))
        .map(|t| t.running_on().count())
        .sum();
    if running == 0 {
        close_all(s, ids, front, tx);
        return;
    }
    let body = match running {
        1 => "A query is still running in one of them. Closing cancels it.".to_string(),
        n => format!("{n} queries are still running in them. Closing cancels them."),
    };
    s.dialog = Some(Dialog::Confirm(Confirm {
        title: "Close tabs while a query is running?".into(),
        body,
        confirm: "Close tabs".into(),
        danger: true,
        action: ConfirmAction::CloseTabs(ids, front),
    }));
}

pub(crate) fn close_all(s: &mut App, ids: Vec<TabId>, front: Option<TabId>, tx: &mut Tx) {
    for id in ids {
        close(s, id, tx);
    }
    if let Some(front) = front {
        activate(s, front);
    }
}

pub fn close_to_the_right(s: &mut App, of: TabId, tx: &mut Tx) {
    let Some(pos) = s.tabs.iter().position(|t| t.id == of) else {
        return;
    };
    let ids: Vec<_> = s.tabs[pos + 1..]
        .iter()
        .filter(|t| t.closable())
        .map(|t| t.id)
        .collect();
    close_several(s, ids, None, tx);
}

pub fn reopen_closed(s: &mut App, _tx: &mut Tx) {
    let Some(closed) = s.closed_tabs.pop() else {
        s.notices.info("No closed tab to reopen", None);
        return;
    };
    let conn = closed.conn.filter(|c| s.conn(*c).is_some()).or_else(|| {
        s.conns
            .iter()
            .find(|c| belongs(closed.conn_key.as_deref(), closed.conn_print.as_deref(), c))
            .map(|c| c.id)
    });
    let mut q = QueryTab::new(closed.title, conn, closed.conn_key, closed.sql, &s.prefs);
    q.conn_print = closed.conn_print;
    q.editor.focused = true;
    let id = TabId::next();
    let at = closed.index.clamp(1, s.tabs.len());
    s.tabs.insert(
        at,
        Tab {
            id,
            kind: TabKind::Query(Box::new(q)),
        },
    );
    activate(s, id);
}

/// Next or previous tab, wrapping around.
pub fn cycle(s: &mut App, delta: isize) {
    let n = s.tabs.len() as isize;
    if n == 0 {
        return;
    }
    let pos = s
        .tabs
        .iter()
        .position(|t| t.id == s.active_tab)
        .unwrap_or(0) as isize;
    let next = (pos + delta).rem_euclid(n) as usize;
    let id = s.tabs[next].id;
    activate(s, id);
}

/// ⌘1…⌘8 go to that tab, ⌘9 to the last one.
pub fn go_to(s: &mut App, number: usize) {
    let index = if number == 9 {
        s.tabs.len().saturating_sub(1)
    } else {
        number - 1
    };
    if let Some(id) = s.tabs.get(index).map(|t| t.id) {
        activate(s, id);
    }
}

pub fn start_rename(s: &mut App, id: TabId) {
    if let Some(q) = s.query_mut(id) {
        let mut edit = TextEdit::new(q.title.clone());
        edit.set_selection(0, q.title.len());
        edit.focused = true;
        // One field asks for focus: the rename, not the editor.
        q.editor.focused = false;
        q.renaming = Some(edit);
    }
}

pub fn commit_rename(s: &mut App, id: TabId) {
    if let Some(q) = s.query_mut(id) {
        if let Some(edit) = q.renaming.take() {
            let title: String = edit.text.trim().chars().take(MAX_TITLE_CHARS).collect();
            if !title.is_empty() {
                q.title = title;
            }
            q.editor.focused = true;
        }
    }
}

/// A rename whose field lost focus is done (from `poll`).
pub fn commit_blurred_renames(s: &mut App) -> bool {
    let blurred: Vec<TabId> = s
        .tabs
        .iter()
        .filter(|t| matches!(&t.kind, TabKind::Query(q) if q.renaming.as_ref().is_some_and(|e| !e.focused)))
        .map(|t| t.id)
        .collect();
    for id in &blurred {
        commit_rename(s, *id);
    }
    !blurred.is_empty()
}

pub fn cancel_rename(s: &mut App, id: TabId) {
    if let Some(q) = s.query_mut(id) {
        q.renaming = None;
        q.editor.focused = true;
    }
}

/// A connection opened: drafts that belonged to it bind again; a connection
/// without any query tab gets a blank one.
pub fn on_connected(s: &mut App, id: ConnectionId) {
    let Some(live) = s.conns.iter().find(|c| c.id == id) else {
        return;
    };
    let mut first = None;
    for tab in &mut s.tabs {
        if let TabKind::Query(q) = &mut tab.kind
            && q.conn.is_none()
            && belongs(q.conn_key.as_deref(), q.conn_print.as_deref(), live)
        {
            q.conn = Some(id);
            first.get_or_insert(tab.id);
        }
    }
    if let Some(tab) = first {
        activate(s, tab);
        return;
    }
    let has_tab = s
        .tabs
        .iter()
        .any(|t| matches!(&t.kind, TabKind::Query(q) if q.conn == Some(id)));
    if !has_tab {
        open_query(s, Some(id), None, String::new());
    } else {
        open_workspace(s, id);
    }
}

/// A connection closed: its inspectors close; its query tabs keep their
/// text and wait, unbound, for it to come back.
pub fn on_disconnected(s: &mut App, id: ConnectionId) {
    let inspectors: Vec<_> = s
        .tabs
        .iter()
        .filter(|t| matches!(&t.kind, TabKind::Table(tt) if tt.conn == id))
        .map(|t| t.id)
        .collect();
    for tab in &mut s.tabs {
        if let TabKind::Query(q) = &mut tab.kind {
            if q.conn == Some(id) {
                q.conn = None;
                q.on_disconnected();
            }
        }
    }
    s.tabs.retain(|t| !inspectors.contains(&t.id));
    s.tab_mru.retain(|t| !inspectors.contains(t));
    if s.tab(s.active_tab).is_none() {
        let next = s
            .tab_mru
            .first()
            .copied()
            .or_else(|| s.tabs.first().map(|t| t.id));
        if let Some(next) = next {
            activate(s, next);
        }
    }
}

/// At launch: reopen the drafts of the last session, unbound.
pub fn restore_drafts(s: &mut App) {
    if !s.prefs.state.restore_drafts {
        return;
    }
    let drafts = s.prefs.state.drafts.clone();
    let mut highest = 0;
    for d in drafts {
        if d.sql.trim().is_empty() {
            continue;
        }
        if let Some(n) = d
            .title
            .strip_prefix("Query ")
            .and_then(|n| n.parse::<u32>().ok())
        {
            highest = highest.max(n);
        }
        let mut q = QueryTab::new(
            d.title.clone(),
            None,
            d.connection_key.clone(),
            d.sql.clone(),
            &s.prefs,
        );
        q.conn_print = d.connection_print.clone();
        if let Some(target) = d.target {
            q.restore_target(target, &s.store);
        }
        let id = TabId::next();
        let file = q.pending_file.clone();
        s.tabs.push(Tab {
            id,
            kind: TabKind::Query(Box::new(q)),
        });
        if let Some(path) = file {
            crate::files::check_restored_file(s, id, path);
        }
    }
    s.next_query_number = highest + 1;
}

/// The drafts the file should hold now.
pub fn drafts(s: &App) -> Vec<Draft> {
    if !s.prefs.state.restore_drafts {
        return Vec::new();
    }
    s.tabs
        .iter()
        .filter_map(|t| match &t.kind {
            TabKind::Query(q) if !q.text().trim().is_empty() => Some(Draft {
                title: q.title.clone(),
                sql: q.text().to_string(),
                connection_key: q.conn_key.clone(),
                connection_print: q.conn_print.clone(),
                target: q.draft_target(),
            }),
            _ => None,
        })
        .collect()
}

/// Every few seconds: drafts and the sidebar layout go to `gui_state.toml`.
pub fn autosave_tick(s: &mut App, clock: f64, tx: &mut Tx) -> bool {
    if s.demo {
        return false;
    }
    if clock - s.settings.last_autosave < AUTOSAVE_EVERY {
        tx.wake_after(Duration::from_secs_f64(
            AUTOSAVE_EVERY - (clock - s.settings.last_autosave),
        ));
        return false;
    }
    s.settings.last_autosave = clock;
    snapshot(s);
    tx.wake_after(Duration::from_secs_f64(AUTOSAVE_EVERY));
    false
}

/// Copy drafts and layout into the preferences (written shortly after).
pub fn snapshot(s: &mut App) {
    sync_bindings(s);
    let drafts = drafts(s);
    let width = s.sidebar.width();
    let visible = s.sidebar.is_open();
    s.prefs.change(|g| {
        g.drafts = drafts;
        g.sidebar_width = width;
        g.sidebar_visible = visible;
    });
}
