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
use crate::writes::Written;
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
    /// How many times each session being saved has been labelled.
    labelling: std::collections::HashMap<String, u64>,
    pub labelled: Labelled,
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
            labelling: Default::default(),
            labelled: Default::default(),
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
        self.listing_of(self.filter, self.search.text.trim())
    }

    fn listing_of(&self, filter: Filter, query: &str) -> Listing {
        let now = chrono::Utc::now().timestamp();
        launcher::build_listing(
            filter,
            query,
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
        // A saved Docker target opens on whichever daemon is current: the
        // one `identity` went through
        let daemon = identity.docker_daemon();
        let server = identity.vault_server();
        for (name, id) in &self.session_identities {
            let id = id.clone().with_docker_daemon(daemon);
            if id.with_vault_server(server) == *identity {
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
            if TargetIdentity::from_url(&r.url)
                .map(|id| id.with_docker_daemon(daemon).with_vault_server(server))
                .as_ref()
                == Some(identity)
            {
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

/// How to connect the entry `key`, listed or not (a search or the list's
/// de-duplication may hide it from the page).
pub fn plan_for(s: &App, key: &str, read_only: bool) -> Option<Plan> {
    let session = s
        .home
        .sessions
        .iter()
        .find(|x| launcher::session_key(&x.name) == key);
    let recent = s
        .home
        .recents
        .iter()
        .find(|r| launcher::recent_key(&r.url) == key);
    let (request, identity, subject) = if let Some(session) = session {
        let identity = s.store.read(|c| {
            c.get_session(&session.name)
                .map(TargetIdentity::from_session)
        });
        (
            ConnectRequest::session(session.name.clone()),
            identity,
            session.name.clone(),
        )
    } else if let Some(recent) = recent {
        (
            ConnectRequest::recent(recent.clone()),
            TargetIdentity::from_url(&recent.url),
            recent.display_name.clone(),
        )
    } else {
        let DockerListState::Ready { containers, .. } = &s.home.docker else {
            return None;
        };
        let container = containers
            .iter()
            .find(|c| c.running && launcher::docker_key(&c.name) == key)?;
        let pin = s.home.daemon.as_ref().and_then(launcher::daemon_pin);
        let request = match &s.home.daemon {
            Some(d) => d.connect_request(&container.name),
            None => ConnectRequest::url(container.connection_url()),
        };
        (
            request,
            Some(TargetIdentity::container(&container.name, pin.as_deref())),
            container.name.clone(),
        )
    };
    let subject = s
        .home
        .listing_of(Filter::All, "")
        .entry(key)
        .map_or(subject, |entry| entry.title.clone());
    let server = planned_vault_server(s);
    let identity = identity.map(|i| i.with_vault_server(server.as_deref()));
    let vault_addr = s.home.vault_addr.clone();
    Some(Plan {
        request: request.read_only(read_only).vault_addr(vault_addr),
        identity,
        subject,
    })
}

/// The Vault server a `vault://` entry would be asked from now, when that is
/// known without running anything.
pub(crate) fn planned_vault_server(s: &App) -> Option<String> {
    // A busy store cannot say whether a credential process would be asked
    let process = s
        .store
        .try_read(|c| c.vault_credential_process.clone())
        .unwrap_or_else(|| "unknown".into());
    dbcrust_gui_core::vault::planned_server(s.home.vault_addr.as_deref(), &process)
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
    let key = key.to_string();
    let env = meta.env_tag();
    if plan
        .identity
        .as_ref()
        .is_some_and(TargetIdentity::needs_docker_daemon)
    {
        // Reads the Docker configuration files: not on the UI thread
        s.tasks
            .blocking(launcher::current_docker_pin, move |s, pin, _| {
                let mut plan = plan;
                plan.identity = plan.identity.map(|i| i.with_docker_daemon(pin.as_deref()));
                open_or_connect(s, key, plan, read_only, env);
            });
    } else {
        open_or_connect(s, key, plan, read_only, env);
    }
}

/// Show the open connection on the plan's target and mode, else connect.
fn open_or_connect(s: &mut App, key: String, plan: Plan, read_only: bool, env: Option<EnvTag>) {
    if let Some(identity) = &plan.identity {
        if let Some(id) = crate::conns::find_open(s, identity, read_only) {
            crate::tabs::open_workspace(s, id);
            return;
        }
    }
    attempts::start(
        s,
        AttemptKind::Connect,
        key,
        plan.subject,
        plan.request,
        plan.identity,
        env,
    );
}

/// Connect a list entry from outside the page (palette, tray menu): exactly
/// that entry with its own preferences, shown on the page when it is listed.
pub fn connect_entry(s: &mut App, key: &str) {
    if s.home.listing_of(Filter::All, "").entry(key).is_some() {
        crate::tabs::show_home(s);
        if s.home.listing().entry(key).is_none() {
            s.home.filter = Filter::All;
            s.home.search.replace_text("");
        }
        select(s, key.to_string());
    }
    connect_key(s, key, None);
}

/// [`connect_entry`] for the recent connection stored as `url`.
pub fn connect_recent(s: &mut App, url: &str) {
    connect_entry(s, &launcher::recent_key(url));
}

/// Whether the page has a row for `key`, whatever is filtered or searched.
pub(crate) fn is_listed(s: &App, key: &str) -> bool {
    s.home.listing_of(Filter::All, "").entry(key).is_some()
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
    let pending = s.writes.pending();
    s.tasks.blocking(
        move || {
            pending.run("Couldn't remove the session", || {
                store.delete_session(&n).map_err(|e| e.to_string())
            })
        },
        move |s, written, _| match written {
            Written::Done(_) => {
                s.home.launcher.forget(&key);
                let launcher = s.home.launcher.clone();
                s.prefs.change(|g| g.launcher = launcher);
                if s.home.selected.as_deref() == Some(key.as_str()) {
                    s.home.selected = None;
                }
                reload_from_store(s);
                s.notices.success(format!("Deleted “{name}”"), None);
            }
            Written::Failed { number, error } => {
                s.notices.error("Couldn't remove", error);
                s.writes.told(number);
            }
            Written::Superseded => {}
        },
    );
}

pub fn remove_recent(s: &mut App, recent_key: String, key: String) {
    let store = s.store.clone();
    let k = recent_key.clone();
    let pending = s.writes.pending();
    s.tasks.blocking(
        move || {
            pending.run("Couldn't remove the recent connection", || {
                store.remove_recent(&k).map_err(|e| e.to_string())
            })
        },
        move |s, written, _| match written {
            Written::Done(_) => {
                s.home.launcher.forget(&key);
                let launcher = s.home.launcher.clone();
                s.prefs.change(|g| g.launcher = launcher);
                if s.home.selected.as_deref() == Some(key.as_str()) {
                    s.home.selected = None;
                }
                reload_from_store(s);
            }
            Written::Failed { number, error } => {
                s.notices.error("Couldn't remove", error);
                s.writes.told(number);
            }
            Written::Superseded => {}
        },
    );
}

/// Remember an entry's environment and read-only preference.
pub fn set_meta(s: &mut App, meta: ConnectionMeta) {
    s.home.launcher.set_meta(meta);
    let launcher = s.home.launcher.clone().sanitized();
    s.prefs.change(|g| g.launcher = launcher);
}

/// The labels of a session being saved; see [`label_session`].
pub struct SessionLabels {
    key: String,
    number: u64,
    before: Option<ConnectionMeta>,
    /// What is on disk while the session is written.
    during: ConnectionMeta,
    after: ConnectionMeta,
}

/// Sessions written (or not) whose labels are not settled yet. The worker says
/// so before its write counts as done, so that a quit settles them too.
#[derive(Clone, Default)]
pub struct Labelled(std::sync::Arc<std::sync::Mutex<Vec<(SessionLabels, bool)>>>);

impl Labelled {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(SessionLabels, bool)>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The session was `written`, or could not be.
    pub fn push(&self, labels: SessionLabels, written: bool) {
        self.lock().push((labels, written));
    }
}

/// Label a session about to be saved. Run the returned write before the
/// session is written, [`Labelled::push`] once it is known whether it was, and
/// [`finish_session_labels`] back on the UI thread. Until then the labels are only tightened, so that a quit, a crash
/// or a failed save never leaves a session meant to be read-only writable.
pub fn label_session(
    s: &mut App,
    name: &str,
    env: Option<EnvTag>,
    read_only: bool,
) -> (
    SessionLabels,
    impl FnOnce() -> Result<(), String> + Send + 'static,
) {
    let key = launcher::session_key(name);
    let before = s.home.launcher.meta(&key).cloned();
    let mut after = s.home.meta(&key);
    after.set_env(env);
    after.read_only = read_only;
    let mut during = after.clone();
    if let Some(before) = &before {
        during.read_only |= before.read_only;
        if let Some(tag) = before.env_tag() {
            during.set_env(Some(tag));
        }
    }
    set_meta(s, during.clone());
    let number = s.home.labelling.entry(key.clone()).or_default();
    *number += 1;
    let labels = SessionLabels {
        key,
        number: *number,
        before,
        during,
        after,
    };
    (labels, s.prefs.write())
}

/// Settle the labels of the sessions whose write is over. A later save of the
/// same name, or a change made meanwhile, wins.
pub fn finish_session_labels(s: &mut App) {
    let over = std::mem::take(&mut *s.home.labelled.lock());
    for (labels, written) in over {
        settle_labels(s, labels, written);
    }
}

fn settle_labels(s: &mut App, labels: SessionLabels, written: bool) {
    if s.home.labelling.get(&labels.key) != Some(&labels.number)
        || s.home.meta(&labels.key) != labels.during
    {
        return;
    }
    let meta = if written {
        labels.after
    } else {
        // Without earlier labels the tightened ones stay: a rename that failed
        // halfway has left the new session on disk
        match labels.before {
            Some(before) => before,
            None => return,
        }
    };
    set_meta(s, meta);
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
