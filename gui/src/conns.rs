//! Live connections: opening, the schema and table descriptions each one
//! caches, and closing. The backend owns the database on its own thread
//! (`ConnectionHandle`); this module keeps what the views show.

use crate::app::App;
use crate::writes::Written;
use dbcrust_gui_core::launcher::{EnvTag, TargetIdentity};
use dbcrust_gui_core::types::{TableDetails, TableEntry};
use dbcrust_gui_core::{
    ConnectRequest, ConnectionHandle, ConnectionId, ConnectionSummary, GuiError,
};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub enum SchemaState {
    Loading,
    Ready(Arc<Vec<TableEntry>>),
    Failed(String),
}

#[derive(Clone, Debug)]
pub enum Details {
    Loading,
    Ready(Arc<TableDetails>),
    Failed(String),
}

pub struct Live {
    pub id: ConnectionId,
    /// `None` only for headless demo connections, which never run anything.
    pub handle: Option<ConnectionHandle>,
    pub summary: ConnectionSummary,
    pub schema: SchemaState,
    /// Table descriptions by `schema::describe_name`, until the next refresh.
    pub details: HashMap<String, Details>,
    pub accent: usize,
    pub identity: Option<TargetIdentity>,
    pub env: Option<EnvTag>,
    /// Bumped by every schema refresh: late answers of older ones are dropped.
    schema_generation: u64,
}

impl Live {
    /// Counts the schema listings asked for.
    pub(crate) fn schema_generation(&self) -> u64 {
        self.schema_generation
    }

    pub fn tables(&self) -> Option<&Arc<Vec<TableEntry>>> {
        match &self.schema {
            SchemaState::Ready(t) => Some(t),
            _ => None,
        }
    }

    pub fn details(&self, name: &str) -> Option<&Arc<TableDetails>> {
        match self.details.get(name)? {
            Details::Ready(d) => Some(d),
            _ => None,
        }
    }
}

/// A connection the window now shows: register it, make it active, load its
/// schema, and give it a query tab (re-binding drafts that belonged to it).
pub fn register(
    s: &mut App,
    handle: Option<ConnectionHandle>,
    summary: ConnectionSummary,
    identity: Option<TargetIdentity>,
    env: Option<EnvTag>,
) -> ConnectionId {
    let id = summary.id;
    let identity = identity
        .or_else(|| TargetIdentity::from_url(&summary.display_url))
        .map(|i| {
            let daemon = handle.as_ref().and_then(|h| h.docker_daemon_pin());
            let server = handle.as_ref().and_then(|h| h.vault_server());
            i.with_actual_docker_daemon(daemon.as_deref())
                .with_actual_vault_server(server.as_deref())
        });
    let env = env.or_else(|| identity.as_ref().and_then(|i| s.home.env_for(i)));
    let accent = s.next_accent;
    s.next_accent += 1;
    s.conns.push(Live {
        id,
        handle,
        summary,
        schema: SchemaState::Loading,
        details: HashMap::new(),
        accent,
        identity,
        env,
        schema_generation: 0,
    });
    s.active_conn = Some(id);
    s.explorer.expand_connection(id);
    refresh_schema(s, id);
    crate::tabs::on_connected(s, id);
    // A connect records a recent entry: the Connections page lists it.
    crate::home::reload_from_store(s);
    id
}

/// Connect without an attempt panel (palette, Vault, another database):
/// failures surface as a notice.
pub fn connect(s: &mut App, request: ConnectRequest, label: String) {
    let store = s.store.clone();
    s.notices.info(format!("Connecting to {label}…"), None);
    s.tasks.spawn(
        ConnectionHandle::connect(request, store),
        move |s, result, _| match result {
            Ok((handle, summary)) => {
                register(s, Some(handle), summary, None, None);
            }
            Err(GuiError::Cancelled { .. }) => {}
            Err(e) => s.notices.error("Couldn't connect", e.to_string()),
        },
    );
}

pub fn refresh_schema(s: &mut App, id: ConnectionId) {
    let Some(live) = s.conn_mut(id) else { return };
    live.schema_generation += 1;
    let generation = live.schema_generation;
    live.schema = SchemaState::Loading;
    live.details.clear();
    let Some(handle) = live.handle.clone() else {
        live.schema = SchemaState::Ready(Arc::new(Vec::new()));
        return;
    };
    s.tasks.spawn(handle.list_tables(), move |s, result, _| {
        let Some(live) = s.conn_mut(id) else { return };
        if live.schema_generation != generation {
            return;
        }
        live.schema = match result {
            Ok(tables) => SchemaState::Ready(Arc::new(tables)),
            Err(e) => SchemaState::Failed(e.to_string()),
        };
        crate::inspector::on_schema_refreshed(s, id);
    });
}

/// Describe `name` (a `schema::describe_name`) once: the cached answer, or a
/// fetch whose answer lands in the cache. `force` describes again.
pub fn describe(s: &mut App, id: ConnectionId, name: &str, force: bool) {
    let Some(live) = s.conn_mut(id) else { return };
    if !force
        && matches!(
            live.details.get(name),
            Some(Details::Ready(_) | Details::Loading)
        )
    {
        return;
    }
    let Some(handle) = live.handle.clone() else {
        return;
    };
    live.details.insert(name.to_string(), Details::Loading);
    let key = name.to_string();
    s.tasks
        .spawn(handle.describe_table(key.clone()), move |s, result, _| {
            let Some(live) = s.conn_mut(id) else { return };
            let value = match result {
                Ok(details) => Details::Ready(Arc::new(details)),
                Err(e) => Details::Failed(e.to_string()),
            };
            live.details.insert(key, value);
            crate::query::completion::on_described(s);
        });
}

/// Forget a failed description so the next look fetches it again.
pub fn retry_describe(s: &mut App, id: ConnectionId, name: &str) {
    if let Some(live) = s.conn_mut(id) {
        if matches!(live.details.get(name), Some(Details::Failed(_))) {
            live.details.remove(name);
        }
    }
    describe(s, id, name, false);
}

/// Close a connection: its query tabs keep their text (unbound), its table
/// tabs close.
pub fn disconnect(s: &mut App, id: ConnectionId) {
    // While the connection is still known: its tabs remember it
    crate::tabs::sync_bindings(s);
    let Some(pos) = s.conns.iter().position(|c| c.id == id) else {
        return;
    };
    let live = s.conns.remove(pos);
    if let Some(handle) = &live.handle {
        handle.close();
    }
    if s.active_conn == Some(id) {
        s.active_conn = s.conns.last().map(|c| c.id);
    }
    crate::tabs::on_disconnected(s, id);
    s.explorer.forget(id);
}

pub fn disconnect_all(s: &mut App) {
    let ids: Vec<_> = s.conns.iter().map(|c| c.id).collect();
    for id in ids {
        disconnect(s, id);
    }
}

/// Turn the write guard on or off for an open connection.
pub fn set_read_only(s: &mut App, id: ConnectionId, enabled: bool) {
    let Some(live) = s.conn_mut(id) else { return };
    live.summary.read_only = enabled;
    let Some(handle) = live.handle.clone() else {
        return;
    };
    s.tasks
        .spawn(handle.set_read_only(enabled), move |s, result, _| {
            if let Err(e) = result {
                if let Some(live) = s.conn_mut(id) {
                    live.summary.read_only = !enabled;
                }
                s.notices
                    .error("Couldn't change read-only mode", e.to_string());
            }
        });
}

/// Save an open connection as a session (never its password).
pub fn save_session(s: &mut App, id: ConnectionId, name: String) {
    let Some(live) = s.conn(id) else { return };
    let Some(handle) = live.handle.clone() else {
        return;
    };
    // The session keeps the connection's read-only mode and environment
    let (env, read_only) = (live.env.clone(), live.summary.read_only);
    let (labels, write_labels) = crate::home::label_session(s, &name, env, read_only);
    // A quit waits for the labels and the session alike
    let pending = s.writes.pending();
    let labelled = s.home.labelled.clone();
    let session = name.clone();
    s.tasks.spawn(
        async move {
            let saved = async {
                tokio::task::spawn_blocking(write_labels)
                    .await
                    .map_err(|e| e.to_string())??;
                handle
                    .save_session(session)
                    .await
                    .map_err(|e| e.to_string())
            };
            let saved = saved.await;
            labelled.push(labels, saved.is_ok());
            pending.finish("Couldn't save the session", saved)
        },
        move |s, written, _| {
            crate::home::finish_session_labels(s);
            match written {
                Written::Done(()) => {
                    if let Some(live) = s.conn_mut(id) {
                        live.summary.session_name = Some(name.clone());
                        live.summary.label = name.clone();
                    }
                    crate::home::reload_from_store(s);
                    s.notices.success(format!("Saved session “{name}”"), None);
                }
                Written::Failed { number, error } => {
                    s.notices.error("Couldn't save the session", error);
                    s.writes.told(number);
                }
                Written::Superseded => {}
            }
        },
    );
}

/// Open another database of an open connection's server, as a new connection.
pub fn open_database(s: &mut App, from: ConnectionId, database: String) {
    let Some(live) = s.conn(from) else { return };
    let Some(handle) = live.handle.clone() else {
        return;
    };
    let read_only = live.summary.read_only;
    let store = s.store.clone();
    s.tasks.spawn(
        handle.open_database(database.clone(), read_only, store),
        move |s, result, _| match result {
            Ok((handle, summary)) => {
                register(s, Some(handle), summary, None, None);
            }
            Err(e) => s
                .notices
                .error(format!("Couldn't open {database}"), e.to_string()),
        },
    );
}

/// A live connection already open on `identity` in the same read-only mode.
pub fn find_open(s: &App, identity: &TargetIdentity, read_only: bool) -> Option<ConnectionId> {
    if !identity.may_reuse() {
        return None;
    }
    s.conns
        .iter()
        .find(|c| c.identity.as_ref() == Some(identity) && c.summary.read_only == read_only)
        .map(|c| c.id)
}

/// Make `id` the active connection.
pub fn set_active(s: &mut App, id: ConnectionId) {
    if s.conn(id).is_some() {
        s.active_conn = Some(id);
    }
}
