//! The Connections page (the first tab): saved sessions, recent
//! connections and Docker containers in one searchable list on the left;
//! the selected one's details — or the New / Edit form — on the right.
//! Connecting shows its phases where it was started, and a failure stays
//! there until it is retried or dismissed.

pub mod attempts;
pub mod details;
pub mod form;
pub mod list;
pub mod vault;

use crate::app::App;
use crate::prefs::Prefs;
use attempts::{Attempt, AttemptKind};
use dbcrust_gui_core::docker::{DockerDaemon, DockerSnapshot};
use dbcrust_gui_core::launcher::{
    self, ConnectionMeta, DockerListState, EnvTag, Filter, LauncherState, Listing, Source, Sources,
    TargetIdentity,
};
use dbcrust_gui_core::store::{RecentEntry, SessionEntry};
use dbcrust_gui_core::{ConfigStore, ConnectRequest};
use rune::{Cx, El, Key, KeyEvent, TextEdit, Tx, col, el, row};
use rune_kit::Kit;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    Details,
    Form,
}

pub struct Home {
    pub sessions: Vec<SessionEntry>,
    pub recents: Vec<RecentEntry>,
    pub docker: DockerListState,
    pub daemon: Option<DockerDaemon>,
    pub discovering: bool,
    pub filter: Filter,
    pub search: TextEdit,
    pub selected: Option<String>,
    /// The selection of the last session, restored once it is listed.
    restore: Option<String>,
    pub pane: Pane,
    pub form: form::Form,
    /// A half-filled new connection, kept while another form is shown.
    draft: Option<form::Form>,
    pub attempts: Vec<Attempt>,
    pub launcher: LauncherState,
    /// Identities of the saved sessions, by session name.
    pub session_identities: Vec<(String, TargetIdentity)>,
    /// What the "Connection details" dialog of a Docker failure shows.
    pub details_of: Option<String>,
    pub vault: Option<vault::Wizard>,
    /// The Vault address last used (also remembered in `gui_state.toml`).
    pub vault_addr: Option<String>,
}

impl Home {
    pub fn new(store: &ConfigStore, prefs: &Prefs) -> Home {
        let launcher = prefs.state.launcher.clone();
        let mut home = Home {
            sessions: Vec::new(),
            recents: Vec::new(),
            docker: DockerListState::Loading,
            daemon: None,
            discovering: false,
            filter: Filter::All,
            search: TextEdit::new(""),
            selected: None,
            restore: launcher.last_selected.clone(),
            pane: Pane::Details,
            form: form::Form::new(),
            draft: None,
            attempts: Vec::new(),
            launcher,
            session_identities: Vec::new(),
            details_of: None,
            vault: None,
            vault_addr: prefs.state.vault_addr.clone(),
        };
        home.load(store);
        if launcher::is_first_run(&home.sessions, &home.recents) {
            home.pane = Pane::Form;
            home.form.name.focused = true;
        }
        home
    }

    fn load(&mut self, store: &ConfigStore) {
        self.sessions = store.sessions();
        self.recents = store.recent_connections();
        self.session_identities = store.read(|config| {
            config
                .list_sessions()
                .into_iter()
                .map(|(name, session)| (name, TargetIdentity::from_session(&session)))
                .collect()
        });
    }

    pub fn listing(&self) -> Listing {
        let now = chrono::Utc::now().timestamp();
        launcher::build_listing(
            self.filter,
            self.search.text.trim(),
            &Sources {
                sessions: &self.sessions,
                recents: &self.recents,
                docker: &self.docker,
            },
            now,
        )
    }

    pub fn meta(&self, key: &str) -> ConnectionMeta {
        self.launcher
            .meta(key)
            .cloned()
            .unwrap_or_else(|| ConnectionMeta::new(key))
    }

    /// The environment a target was labelled with on this page.
    pub fn env_for(&self, identity: &TargetIdentity) -> Option<EnvTag> {
        for (name, id) in &self.session_identities {
            if id == identity {
                if let Some(tag) = self
                    .launcher
                    .meta(&launcher::session_key(name))
                    .and_then(|m| m.env_tag())
                {
                    return Some(tag);
                }
            }
        }
        for r in &self.recents {
            if TargetIdentity::from_url(&r.url).as_ref() == Some(identity) {
                if let Some(tag) = self
                    .launcher
                    .meta(&launcher::recent_key(&r.url))
                    .and_then(|m| m.env_tag())
                {
                    return Some(tag);
                }
            }
        }
        None
    }

    pub fn has_running_attempt(&self) -> bool {
        self.attempts.iter().any(Attempt::is_running)
    }

    pub fn attempt(&self, target: &str) -> Option<&Attempt> {
        self.attempts.iter().find(|a| a.target == target)
    }
}

/// Re-read sessions and recents from the in-memory store (after a connect
/// or a save).
pub fn reload_from_store(s: &mut App) {
    let store = s.store.clone();
    s.home.load(&store);
    settle_selection(s);
}

/// Re-read the files (the CLI may have changed them) and look for Docker
/// containers again.
pub fn refresh(s: &mut App) {
    if s.demo {
        return;
    }
    let store = s.store.clone();
    s.tasks
        .blocking(move || store.reload(), |s, _, _| reload_from_store(s));
    discover(s);
}

pub fn discover(s: &mut App) {
    if s.home.discovering || s.demo {
        return;
    }
    s.home.discovering = true;
    s.tasks.spawn(
        dbcrust_gui_core::docker::discover_snapshot(),
        |s, result, _| {
            s.home.discovering = false;
            apply_discovery(s, result);
        },
    );
}

fn apply_discovery(s: &mut App, result: dbcrust_gui_core::GuiResult<DockerSnapshot>) {
    use dbcrust_gui_core::docker::DockerDiscovery;
    let context = |d: &Option<DockerDaemon>| d.as_ref().and_then(|d| d.label().map(str::to_string));
    s.home.docker = match result {
        Ok(snapshot) => {
            let ctx = context(&snapshot.daemon);
            s.home.daemon = snapshot.daemon;
            match snapshot.discovery {
                DockerDiscovery::Containers(containers) => DockerListState::Ready {
                    containers,
                    context: ctx,
                },
                DockerDiscovery::Unavailable(message) => DockerListState::Problem {
                    kind: launcher::classify_docker_problem(&message),
                    message,
                    context: ctx,
                },
            }
        }
        Err(e) => {
            let message = e.to_string();
            DockerListState::Problem {
                kind: launcher::classify_docker_problem(&message),
                message,
                context: None,
            }
        }
    };
    settle_selection(s);
}

/// Keep the selection on its item; bring back the remembered one when it
/// appears; else the first.
fn settle_selection(s: &mut App) {
    let listing = s.home.listing();
    let next = launcher::resolve_selection(
        &listing,
        s.home.selected.as_deref(),
        s.home.restore.as_deref(),
    );
    if next.is_some() && next == s.home.restore {
        s.home.restore = None;
    }
    if s.home.selected.is_none()
        || listing
            .entry(s.home.selected.as_deref().unwrap_or(""))
            .is_none()
    {
        s.home.selected = next;
    }
}

pub fn select(s: &mut App, key: String) {
    s.home.selected = Some(key.clone());
    s.home.pane = Pane::Details;
    s.home.restore = None;
    s.prefs.change(|g| g.launcher.last_selected = Some(key));
}

/// Put `form` in the pane; a new connection being filled in is kept for ⌘N.
fn replace_form(s: &mut App, form: form::Form) {
    let old = std::mem::replace(&mut s.home.form, form);
    if old.is_draft() {
        s.home.draft = Some(old);
    }
}

/// ⌘N: the New connection form, as it was left.
pub fn open_new_form(s: &mut App) {
    crate::tabs::show_home(s);
    if !s.home.form.is_draft() {
        s.home.form = s.home.draft.take().unwrap_or_default();
    }
    s.home.form.name.focused = false;
    s.home.form.focus_first = true;
    s.home.pane = Pane::Form;
}

/// ⌘E on the page: edit the selected entry.
pub fn edit_selected(s: &mut App) {
    if let Some(key) = s.home.selected.clone() {
        form::edit_entry(s, &key, false);
    }
}

/// ⌘↵ on the page: connect the form, or the selection.
pub fn connect_primary(s: &mut App, tx: &mut Tx) {
    if s.home.pane == Pane::Form {
        form::connect(s, tx);
    } else if let Some(key) = s.home.selected.clone() {
        connect_key(s, &key, None);
    }
}

/// What connecting to a list entry means.
pub struct Plan {
    pub request: ConnectRequest,
    pub identity: Option<TargetIdentity>,
    pub subject: String,
}

pub fn plan_for(s: &App, key: &str, read_only: bool) -> Option<Plan> {
    let listing = s.home.listing();
    let entry = listing.entry(key)?;
    let (request, identity) = match entry.source {
        Source::Session(i) => {
            let session = s.home.sessions.get(i)?;
            let identity = s.store.read(|c| {
                c.get_session(&session.name)
                    .map(TargetIdentity::from_session)
            });
            (ConnectRequest::session(session.name.clone()), identity)
        }
        Source::Recent(i) => {
            let recent = s.home.recents.get(i)?.clone();
            let identity = TargetIdentity::from_url(&recent.url);
            (ConnectRequest::recent(recent), identity)
        }
        Source::Docker(i) => {
            let DockerListState::Ready { containers, .. } = &s.home.docker else {
                return None;
            };
            let container = containers.get(i)?;
            if !container.running {
                return None;
            }
            let pin = s.home.daemon.as_ref().and_then(launcher::daemon_pin);
            let request = match &s.home.daemon {
                Some(d) => d.connect_request(&container.name),
                None => ConnectRequest::url(container.connection_url()),
            };
            (
                request,
                Some(TargetIdentity::container(&container.name, pin.as_deref())),
            )
        }
    };
    let vault_addr = s.home.vault_addr.clone();
    Some(Plan {
        request: request.read_only(read_only).vault_addr(vault_addr),
        identity,
        subject: entry.title.clone(),
    })
}

/// Settings may force every connection read-only.
pub fn forced_read_only(s: &App) -> bool {
    s.store.try_read(|c| c.read_only_default).unwrap_or(false)
}

/// Connect to a list entry (`read_only`: ⇧↵ asks for it; otherwise the
/// entry's own preference). An open connection on the same target and mode
/// is reused.
pub fn connect_key(s: &mut App, key: &str, read_only: Option<bool>) {
    let meta = s.home.meta(key);
    let read_only = read_only.unwrap_or(meta.read_only) || forced_read_only(s);
    let Some(plan) = plan_for(s, key, read_only) else {
        return;
    };
    if let Some(identity) = &plan.identity {
        if let Some(id) = crate::conns::find_open(s, identity, read_only) {
            crate::tabs::open_workspace(s, id);
            return;
        }
    }
    attempts::start(
        s,
        AttemptKind::Connect,
        key.to_string(),
        plan.subject,
        plan.request,
        plan.identity,
        meta.env_tag(),
    );
}

pub fn test_key(s: &mut App, key: &str) {
    let meta = s.home.meta(key);
    let read_only = meta.read_only || forced_read_only(s);
    let Some(plan) = plan_for(s, key, read_only) else {
        return;
    };
    attempts::start(
        s,
        AttemptKind::Test,
        attempts::test_target(key),
        plan.subject,
        plan.request,
        plan.identity,
        None,
    );
}

/// Remove a saved session or a recent entry (asked first).
pub fn confirm_remove(s: &mut App, key: &str) {
    let listing = s.home.listing();
    let Some(entry) = listing.entry(key) else {
        return;
    };
    let dialog = match entry.source {
        Source::Session(i) => {
            let Some(session) = s.home.sessions.get(i) else {
                return;
            };
            crate::dialogs::Confirm {
                title: format!("Delete “{}”?", session.name),
                body: "The saved connection is removed. The database itself is untouched.".into(),
                confirm: "Delete".into(),
                danger: true,
                action: crate::dialogs::ConfirmAction::DeleteSession(
                    session.name.clone(),
                    key.to_string(),
                ),
            }
        }
        Source::Recent(i) => {
            let Some(recent) = s.home.recents.get(i) else {
                return;
            };
            crate::dialogs::Confirm {
                title: format!("Remove “{}” from Recent?", entry.title),
                body: "Only this entry of DBCrust's recent list goes away. The database, file or container is untouched.".into(),
                confirm: "Remove from Recent".into(),
                danger: true,
                action: crate::dialogs::ConfirmAction::RemoveRecent(launcher::recent_key(&recent.url), key.to_string()),
            }
        }
        Source::Docker(_) => return,
    };
    s.dialog = Some(crate::dialogs::Dialog::Confirm(dialog));
}

pub fn delete_session(s: &mut App, name: String, key: String) {
    let store = s.store.clone();
    let n = name.clone();
    s.tasks.blocking(
        move || store.delete_session(&n).map_err(|e| e.to_string()),
        move |s, result, _| match result {
            Ok(_) => {
                s.home.launcher.forget(&key);
                let launcher = s.home.launcher.clone();
                s.prefs.change(|g| g.launcher = launcher);
                if s.home.selected.as_deref() == Some(key.as_str()) {
                    s.home.selected = None;
                }
                reload_from_store(s);
                s.notices.success(format!("Deleted “{name}”"), None);
            }
            Err(e) => s.notices.error("Couldn't remove", e),
        },
    );
}

pub fn remove_recent(s: &mut App, recent_key: String, key: String) {
    let store = s.store.clone();
    let k = recent_key.clone();
    s.tasks.blocking(
        move || store.remove_recent(&k).map_err(|e| e.to_string()),
        move |s, result, _| match result {
            Ok(_) => {
                s.home.launcher.forget(&key);
                let launcher = s.home.launcher.clone();
                s.prefs.change(|g| g.launcher = launcher);
                if s.home.selected.as_deref() == Some(key.as_str()) {
                    s.home.selected = None;
                }
                reload_from_store(s);
            }
            Err(e) => s.notices.error("Couldn't remove", e),
        },
    );
}

/// Remember an entry's environment and read-only preference.
pub fn set_meta(s: &mut App, meta: ConnectionMeta) {
    s.home.launcher.set_meta(meta);
    let launcher = s.home.launcher.clone().sanitized();
    s.prefs.change(|g| g.launcher = launcher);
}

/// Keys on the page (list and search; the form handles its own).
pub fn key(s: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.home.pane == Pane::Form {
        if matches!(ev.key, Key::Escape) {
            if attempts::cancel_running(s, &s.home.form.attempt_key()) {
                return true;
            }
            if s.home.selected.is_some() {
                s.home.pane = Pane::Details;
                return true;
            }
        }
        return false;
    }
    let listing = s.home.listing();
    match ev.key {
        Key::Down | Key::Up if !ev.mods.cmd => {
            let delta = if matches!(ev.key, Key::Down) { 1 } else { -1 };
            if let Some(next) = listing.step(s.home.selected.as_deref(), delta) {
                select(s, next.clone());
                tx.scroll_into_view(format!("entry-{next}"));
            }
            true
        }
        Key::Enter if !ev.mods.cmd => {
            if let Some(k) = s.home.selected.clone() {
                connect_key(s, &k, ev.mods.shift.then_some(true));
            }
            true
        }
        Key::Backspace | Key::Delete
            if ev.mods.cmd || s.home.search.text.is_empty() && !s.home.search.focused =>
        {
            if let Some(k) = s.home.selected.clone() {
                confirm_remove(s, &k);
            }
            true
        }
        Key::Escape => {
            if let Some(k) = s.home.selected.clone() {
                if attempts::cancel_running(s, &k) {
                    return true;
                }
            }
            if !s.home.search.text.is_empty() {
                s.home.search.replace_text("");
                return true;
            }
            false
        }
        _ => false,
    }
}

pub fn view(s: &App, k: &Kit, cx: &mut Cx<App>, layer: &mut Vec<El>) -> El {
    let narrow = cx.layout_size("main").is_some_and(|[w, _]| w < 900.0);
    let left = list::view(s, k, narrow, layer);
    let right = match s.home.pane {
        Pane::Form => form::view(s, k, cx, layer),
        Pane::Details => details::view(s, k, cx, layer),
    };
    if s.home.vault.is_some() {
        vault::view(s, k, layer);
    }
    if s.home.details_of.is_some() {
        attempts::details_dialog(s, k, layer);
    }
    row()
        .key("home")
        .w_full()
        .h_full()
        .min_h(0.0)
        .on_key(|s: &mut App, ev: &KeyEvent, tx: &mut Tx| key(s, ev, tx))
        .child(left)
        .child(el().w(1.0).h_full().fill(k.c.border_weak))
        .child(col().grow(1.0).min_w(0.0).h_full().child(right))
}
