//! The New / Edit connection form: an engine and its real defaults, the
//! fields that engine needs, encryption, environment and access, a
//! "paste a URL" shortcut, and Test / Save / Connect. Save keeps it in the
//! list without connecting (never with a password); Connect records it as a
//! recent connection.

use super::{Pane, attempts};
use crate::app::App;
use crate::icons;
use crate::widgets;
use crate::writes::Written;
use dbcrust_gui_core::dbcrust_core::database::ConnectionInfo;
use dbcrust_gui_core::docker::DockerDaemon;
use dbcrust_gui_core::launcher::{self, DockerListState, EnvColor, EnvTag, Source, TargetIdentity};
use dbcrust_gui_core::url_builder::{
    self as urls, ConnectionSpec, DockerSpec, Target, TlsSetting, VaultSpec,
};
use dbcrust_gui_core::{ConnectRequest, ConnectTarget, DatabaseType, DatabaseTypeExt};
use rune::{
    Cursor, Cx, El, FileDialogOptions, Key, KeyEvent, ScrollSpec, TextEdit, Tx, col, el, icon, row,
    text,
};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Kit, Select, SelectAppearance, Switch, TextInput,
};

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Engine(DatabaseType),
    Docker,
    Vault,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    New,
    Edit { session: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Name,
    Host,
    Port,
    Path,
    Container,
    Vault,
}

pub struct Form {
    pub mode: Mode,
    pub kind: Kind,
    /// A scheme to keep that is not the engine's own (`rediss`,
    /// `mongodb+srv`, `redis+unix`…).
    pub scheme: Option<String>,
    /// The user typed or chose something: a new connection is kept when the
    /// form is left.
    pub touched: bool,
    pub name: TextEdit,
    pub host: TextEdit,
    pub port: TextEdit,
    pub user: TextEdit,
    pub password: TextEdit,
    pub database: TextEdit,
    pub path: TextEdit,
    pub delimiter: TextEdit,
    pub header: bool,
    pub reveal: bool,
    /// Store the entered password in the secret store on Save or Connect.
    pub save_password: bool,
    pub container: TextEdit,
    pub docker_daemon: Option<DockerDaemon>,
    pub vault: Option<VaultSpec>,
    /// Every URL option (sslmode, tls, kept ones).
    pub options: Vec<(String, String)>,
    pub tls_open: bool,
    pub env: Option<EnvTag>,
    pub read_only: bool,
    pub url_open: bool,
    pub url: TextEdit,
    /// What the URL box hides behind the password mask.
    url_secrets: urls::Secrets,
    /// What the URL box held after its last edit: tells a paste from typing.
    url_before: String,
    pub url_error: Option<String>,
    pub error: Option<(Field, String)>,
    pub engine_open: bool,
    pub ssl_open: bool,
    pub saving: bool,
    pub generation: u64,
    pub revision: u64,
    /// Put the caret in the first field on the next frame.
    pub focus_first: bool,
}

static FORM_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Form {
    pub fn new() -> Form {
        let mut f = Form {
            mode: Mode::New,
            kind: Kind::Engine(DatabaseType::PostgreSQL),
            scheme: None,
            touched: false,
            name: TextEdit::new(""),
            host: TextEdit::new(""),
            port: TextEdit::new(""),
            user: TextEdit::new(""),
            password: TextEdit::new("").secure(),
            database: TextEdit::new(""),
            path: TextEdit::new(""),
            delimiter: TextEdit::new(""),
            header: true,
            reveal: false,
            save_password: false,
            container: TextEdit::new(""),
            docker_daemon: None,
            vault: None,
            options: Vec::new(),
            tls_open: false,
            env: None,
            read_only: false,
            url_open: false,
            url: TextEdit::new(""),
            url_secrets: Vec::new(),
            url_before: String::new(),
            url_error: None,
            error: None,
            engine_open: false,
            ssl_open: false,
            saving: false,
            generation: FORM_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            revision: 0,
            focus_first: false,
        };
        f.apply_defaults(&DatabaseType::PostgreSQL, None);
        f
    }

    /// A new connection the user started filling in.
    pub(super) fn is_draft(&self) -> bool {
        self.mode == Mode::New && self.touched
    }

    pub fn engine(&self) -> Option<&DatabaseType> {
        match &self.kind {
            Kind::Engine(e) => Some(e),
            _ => None,
        }
    }

    /// Fill host, port and user with `engine`'s defaults where they are empty
    /// or still hold the previous engine's.
    fn apply_defaults(&mut self, engine: &DatabaseType, previous: Option<&DatabaseType>) {
        let new = urls::form_defaults(engine);
        let old = previous.map(urls::form_defaults);
        let replace = |edit: &mut TextEdit, value: String, old: Option<String>| {
            if edit.text.trim().is_empty() || old.is_some_and(|o| o == edit.text) {
                edit.replace_text(value);
            }
        };
        replace(
            &mut self.host,
            new.host.to_string(),
            old.map(|o| o.host.to_string()),
        );
        replace(
            &mut self.port,
            new.port.map(|p| p.to_string()).unwrap_or_default(),
            old.map(|o| o.port.map(|p| p.to_string()).unwrap_or_default()),
        );
        replace(
            &mut self.user,
            new.user.to_string(),
            old.map(|o| o.user.to_string()),
        );
    }

    /// The fields name a unix socket instead of a host and port.
    pub fn is_unix_socket(&self) -> bool {
        matches!(self.scheme.as_deref(), Some("redis+unix" | "unix"))
    }

    /// Engine, scheme and options, as the encryption controls read them.
    fn transport(&self) -> Option<ConnectionSpec> {
        let mut spec = ConnectionSpec::new(self.engine()?.clone());
        spec.scheme = self.scheme.clone();
        spec.options = self.options.clone();
        Some(spec)
    }

    fn set_transport(&mut self, spec: ConnectionSpec) {
        self.scheme = spec.scheme;
        self.options = spec.options;
    }

    pub fn attempt_key(&self) -> String {
        launcher::form_key(self.generation, self.revision)
    }

    /// The target the fields describe (`strict`: refuse what can't connect).
    pub fn target(&self, strict: bool) -> Result<Target, (Field, String)> {
        match &self.kind {
            Kind::Engine(engine) => {
                let mut spec = ConnectionSpec::new(engine.clone());
                spec.scheme = self.scheme.clone();
                spec.options = self.options.clone();
                if spec.is_unix_socket() {
                    spec.path = self.path.text.trim().to_string();
                    spec.user = self.user.text.trim().to_string();
                    spec.password = self.password.text.clone();
                    spec.database = self.database.text.trim().to_string();
                } else if engine.is_file_based() {
                    spec.path = self.path.text.trim().to_string();
                    if *engine == DatabaseType::CSV {
                        // A tab is a delimiter too: trim spaces only
                        let d = match self.delimiter.text.trim_matches(' ') {
                            "\\t" => "\t",
                            d => d,
                        };
                        spec.set_option("delimiter", (!d.is_empty()).then_some(d));
                        spec.set_option("header", (!self.header).then_some("false"));
                    }
                    let home = std::env::var("HOME").ok();
                    let cwd = std::env::current_dir()
                        .ok()
                        .map(|p| p.display().to_string());
                    spec.resolve_path(home.as_deref(), cwd.as_deref());
                } else {
                    spec.host = self.host.text.trim().to_string();
                    spec.port = urls::parse_port(&self.port.text).map_err(|e| (Field::Port, e))?;
                    spec.user = self.user.text.trim().to_string();
                    spec.password = self.password.text.clone();
                    spec.database = self.database.text.trim().to_string();
                    if strict && spec.host.is_empty() && !engine.is_aws() {
                        return Err((Field::Host, "Enter a host name or IP address".into()));
                    }
                }
                if strict {
                    urls::validate(&spec).map_err(|e| {
                        (
                            if engine.is_file_based() || spec.is_unix_socket() {
                                Field::Path
                            } else {
                                Field::Host
                            },
                            e,
                        )
                    })?;
                }
                Ok(Target::Database(spec))
            }
            Kind::Docker => {
                let spec = DockerSpec {
                    user: self.user.text.trim().to_string(),
                    password: self.password.text.clone(),
                    container: self.container.text.trim().to_string(),
                    database: self.database.text.trim().to_string(),
                    options: self
                        .options
                        .iter()
                        .filter(|(k, _)| k != "ssl")
                        .cloned()
                        .collect(),
                    use_tls: self.options.iter().any(|(k, v)| k == "ssl" && v == "true"),
                };
                if strict {
                    if spec.container.is_empty() {
                        return Err((Field::Container, "Enter the container's name".into()));
                    }
                    urls::validate_docker(&spec).map_err(|e| (Field::Container, e))?;
                }
                Ok(Target::Docker(spec))
            }
            Kind::Vault => match &self.vault {
                Some(v) if v.is_complete() || !strict => Ok(Target::Vault(v.clone())),
                _ => Err((
                    Field::Vault,
                    "Choose the Vault role and database first".into(),
                )),
            },
        }
    }

    /// What the form connects to changed.
    fn changed(&mut self) {
        self.revision += 1;
        self.edited();
    }

    /// An edit that changes nothing about the connection itself (its name,
    /// its environment).
    fn edited(&mut self) {
        self.touched = true;
        self.error = None;
    }

    /// Show `target` in the fields.
    fn show(&mut self, target: Target) {
        match target {
            Target::Database(spec) => {
                self.kind = Kind::Engine(spec.engine.clone());
                self.scheme = spec.scheme.clone();
                self.host.replace_text(spec.host.clone());
                self.port
                    .replace_text(spec.port.map(|p| p.to_string()).unwrap_or_default());
                self.user.replace_text(spec.user.clone());
                self.password.replace_text(spec.password.clone());
                self.database.replace_text(spec.database.clone());
                self.path.replace_text(spec.path.clone());
                self.delimiter
                    .replace_text(delimiter_text(spec.option("delimiter").unwrap_or_default()));
                self.header = spec.option("header") != Some("false");
                self.options = spec
                    .options
                    .iter()
                    .filter(|(k, _)| k != "delimiter" && k != "header")
                    .cloned()
                    .collect();
                self.tls_open = !self.options.is_empty();
            }
            Target::Docker(spec) => {
                self.kind = Kind::Docker;
                self.scheme = None;
                self.container.replace_text(spec.container);
                self.user.replace_text(spec.user);
                self.password.replace_text(spec.password);
                self.database.replace_text(spec.database);
                self.options = spec.options;
                if spec.use_tls {
                    self.options.push(("ssl".into(), "true".into()));
                }
            }
            Target::Vault(spec) => {
                self.kind = Kind::Vault;
                self.scheme = None;
                self.vault = Some(spec);
            }
        }
    }
}

impl Default for Form {
    fn default() -> Self {
        Self::new()
    }
}

/// The delimiter field's spelling of a delimiter: a tab shows as `\t`.
fn delimiter_text(delimiter: &str) -> String {
    delimiter.replace('\t', "\\t")
}

/// The form changed what it connects to: attempts started from the previous
/// fields are cancelled, whatever they open afterwards is closed.
pub(crate) fn form_changed(s: &mut App) {
    s.home.form.changed();
    let key = s.home.form.attempt_key();
    let keep = [attempts::test_target(&key), key];
    attempts::retire(s, launcher::FORM_KEY_PREFIX, &keep);
}

/// Edit (or, with `copy`, duplicate) list entry `key` in the form.
pub fn edit_entry(s: &mut App, key: &str, copy: bool) {
    let listing = s.home.listing();
    let Some(entry) = listing.entry(key).cloned() else {
        return;
    };
    let meta = s.home.meta(key);
    let mut f = Form::new();
    f.env = meta.env_tag();
    f.read_only = meta.read_only;
    match entry.source {
        Source::Session(i) => {
            let Some(session) = s.home.sessions.get(i).cloned() else {
                return;
            };
            let Some(saved) = s.store.read(|c| c.get_session(&session.name).cloned()) else {
                return;
            };
            f.mode = if copy {
                Mode::New
            } else {
                Mode::Edit {
                    session: session.name.clone(),
                }
            };
            f.name.replace_text(if copy {
                format!("{} copy", session.name)
            } else {
                session.name.clone()
            });
            let option = |k: &str| saved.options.get(k).cloned();
            if let Some(container) = saved.host.strip_prefix("DOCKER:") {
                f.kind = Kind::Docker;
                f.container.replace_text(container.to_string());
                f.user.replace_text(saved.user.clone());
                f.database.replace_text(saved.dbname.clone());
                let mut options: Vec<(String, String)> = saved
                    .options
                    .iter()
                    .filter(|(k, _)| !k.starts_with("vault_"))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                options.sort();
                f.options = options;
            } else if let (Some(mount), Some(database), Some(role)) = (
                option("vault_mount"),
                option("vault_database"),
                option("vault_role"),
            ) {
                f.kind = Kind::Vault;
                f.vault = Some(VaultSpec {
                    role,
                    mount,
                    database,
                });
            } else {
                let engine = saved.database_type.clone();
                f.kind = Kind::Engine(engine.clone());
                let mut spec = ConnectionSpec::new(engine.clone());
                let socket = saved
                    .file_path
                    .clone()
                    .filter(|_| engine == DatabaseType::Redis);
                if engine.is_file_based() {
                    spec.path = saved.file_path.clone().unwrap_or_default();
                } else if let Some(socket) = socket {
                    spec.scheme = Some("redis+unix".into());
                    spec.path = socket;
                    spec.user = saved.user.clone();
                    spec.database = saved.dbname.clone();
                } else {
                    spec.host = saved.host.clone();
                    spec.port = Some(saved.port).filter(|p| *p != 0);
                    spec.user = saved.user.clone();
                    spec.database = saved.dbname.clone();
                }
                let mut options: Vec<(String, String)> = saved
                    .options
                    .iter()
                    .filter(|(k, _)| !k.starts_with("vault_"))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                options.sort();
                spec.options = options;
                f.show(Target::Database(spec));
            }
        }
        Source::Recent(i) => {
            let Some(recent) = s.home.recents.get(i).cloned() else {
                return;
            };
            let url = recent
                .url
                .split(" # ")
                .next()
                .unwrap_or(&recent.url)
                .to_string();
            if let Some(mut target) = urls::parse_target(&url) {
                if let Target::Database(spec) = &mut target {
                    spec.make_srv_tls_explicit();
                }
                f.show(target);
            }
            f.name.replace_text(String::new());
        }
        Source::Docker(i) => {
            let DockerListState::Ready { containers, .. } = &s.home.docker else {
                return;
            };
            let Some(c) = containers.get(i) else { return };
            f.kind = Kind::Docker;
            // The container's environment supplies what is left empty
            f.user.replace_text("");
            f.password.replace_text("");
            f.database.replace_text("");
            f.container.replace_text(c.name.clone());
            f.docker_daemon = s.home.daemon.clone();
            f.name.replace_text(c.name.clone());
        }
    }
    super::replace_form(s, f);
    s.home.pane = Pane::Form;
    s.home.form.focus_first = true;
}

fn effective_read_only(s: &App) -> bool {
    s.home.form.read_only || super::forced_read_only(s)
}

struct Submission {
    request: ConnectRequest,
    identity: TargetIdentity,
    url: String,
    recent_url: String,
    name: String,
    subject: String,
}

fn submission(s: &mut App, saving: bool) -> Option<Submission> {
    let f = &s.home.form;
    let target = match f.target(true) {
        Ok(t) => t,
        Err(e) => {
            s.home.form.error = Some(e);
            return None;
        }
    };
    let typed = f.name.text.trim().to_string();
    let name = if typed.is_empty() {
        urls::suggest_session_name(&target)
    } else {
        typed.clone()
    };
    if saving {
        let taken = s.store.read(|c| c.get_session(&name).is_some());
        let own = matches!(&f.mode, Mode::Edit { session } if *session == name);
        if taken && !own {
            s.home.form.error = Some((
                Field::Name,
                format!("A saved connection named “{name}” already exists"),
            ));
            return None;
        }
    }
    let pin = f.docker_daemon.as_ref().and_then(launcher::daemon_pin);
    let url = urls::build_target_url(&target);
    let (request, recent_url) = match &target {
        Target::Docker(spec) => (
            docker_request(f.docker_daemon.as_ref(), spec),
            spec.to_target().render(),
        ),
        _ => (
            ConnectRequest::url(url.clone()),
            dbcrust_gui_core::dbcrust_core::password_sanitizer::sanitize_connection_url(&url),
        ),
    };
    let read_only = effective_read_only(s);
    let vault = s.home.vault_addr.clone();
    Some(Submission {
        request: request.read_only(read_only).vault_addr(vault),
        identity: TargetIdentity::from_target(&target, pin.as_deref()),
        url,
        recent_url,
        subject: if typed.is_empty() {
            urls::describe_target(&target)
        } else {
            typed
        },
        name,
    })
}

fn docker_request(daemon: Option<&DockerDaemon>, spec: &DockerSpec) -> ConnectRequest {
    let target = spec.to_target();
    let Some(daemon) = daemon else {
        return ConnectRequest::info(target.to_connection_info());
    };
    let mut request = daemon.connect_request(&target.container);
    if let ConnectTarget::Info(info) = &mut request.target {
        info.username = target.user.clone();
        info.password = target.password.clone();
        info.database = target.database.clone();
        info.options.extend(target.options.clone());
        info.use_tls = target.use_tls;
    }
    request
}

/// ⌘↵ / Connect.
pub fn connect(s: &mut App, _tx: &mut Tx) {
    if matches!(s.home.form.kind, Kind::Vault)
        && !s
            .home
            .form
            .vault
            .as_ref()
            .is_some_and(VaultSpec::is_complete)
    {
        super::vault::open(s);
        return;
    }
    let Some(sub) = submission(s, false) else {
        return;
    };
    let key = s.home.form.attempt_key();
    let env = s.home.form.env.clone();
    if env.is_some() || s.home.form.read_only {
        let mut meta = s.home.meta(&launcher::recent_key(&sub.recent_url));
        meta.set_env(env.clone());
        meta.read_only = s.home.form.read_only;
        super::set_meta(s, meta);
    }
    if s.home.form.save_password && !s.home.form.password.text.is_empty() {
        if let Some(binding) = crate::secrets::binding_for_url(&sub.url) {
            let password = dbcrust_gui_core::dbcrust_secrets::Zeroizing::new(
                s.home.form.password.text.clone(),
            );
            crate::secrets::save_password_then(
                s,
                password,
                binding,
                crate::secrets::AfterPasswordSave::ConnectForm {
                    key,
                    subject: sub.subject,
                    request: sub.request,
                    identity: sub.identity,
                    env,
                },
            );
            return;
        }
    }
    attempts::start(
        s,
        attempts::AttemptKind::Connect,
        key,
        sub.subject,
        sub.request,
        Some(sub.identity),
        env,
    );
}

pub fn test(s: &mut App) {
    let Some(sub) = submission(s, false) else {
        return;
    };
    let key = attempts::test_target(&s.home.form.attempt_key());
    attempts::start(
        s,
        attempts::AttemptKind::Test,
        key,
        sub.subject,
        sub.request,
        Some(sub.identity),
        None,
    );
}

/// Save: write the session (and optionally save the password to the secret store)
/// without connecting.
pub fn save(s: &mut App) {
    if matches!(s.home.form.kind, Kind::Vault) {
        s.notices.info(
            "Connect first, then save the session from the workspace",
            None,
        );
        return;
    }
    let Some(sub) = submission(s, true) else {
        return;
    };
    let renamed_from = match &s.home.form.mode {
        Mode::Edit { session } if *session != sub.name => Some(session.clone()),
        _ => None,
    };
    let generation = s.home.form.generation;
    let env = s.home.form.env.clone();
    let read_only = s.home.form.read_only;
    if s.home.form.save_password && !s.home.form.password.text.is_empty() {
        if let Some(binding) = crate::secrets::binding_for_url(&sub.url) {
            let password = dbcrust_gui_core::dbcrust_secrets::Zeroizing::new(
                s.home.form.password.text.clone(),
            );
            crate::secrets::save_password_then(
                s,
                password,
                binding,
                crate::secrets::AfterPasswordSave::SaveForm {
                    generation,
                    name: sub.name,
                    url: sub.url,
                    renamed_from,
                    env,
                    read_only,
                },
            );
            return;
        }
    }
    finish_save(
        s,
        generation,
        sub.name,
        sub.url,
        renamed_from,
        env,
        read_only,
        false,
    );
}

pub(crate) fn finish_save(
    s: &mut App,
    generation: u64,
    name: String,
    url: String,
    renamed_from: Option<String>,
    env: Option<EnvTag>,
    read_only: bool,
    password_saved: bool,
) {
    let store = s.store.clone();
    let (labels, write_labels) = super::label_session(s, &name, env, read_only);
    let labelled = s.home.labelled.clone();
    let pending = s.writes.pending();
    s.home.form.saving = true;
    let saved_name = name.clone();
    s.tasks.blocking(
        move || {
            pending.run("Couldn't save the session", || {
                let saved = write_labels()
                    .and_then(|()| save_session(&store, &name, &url, renamed_from.clone()));
                labelled.push(labels, saved.is_ok());
                saved.map(|()| renamed_from)
            })
        },
        move |s, written, _| {
            s.home.form.saving = false;
            super::finish_session_labels(s);
            match written {
                Written::Done(renamed_from) => {
                    let key = launcher::session_key(&saved_name);
                    if let Some(old) = renamed_from {
                        s.home.launcher.forget(&launcher::session_key(&old));
                        let launcher = s.home.launcher.clone().sanitized();
                        s.prefs.change(|g| g.launcher = launcher);
                    }
                    super::reload_from_store(s);
                    if s.home.form.generation == generation {
                        s.home.form.touched = false;
                        s.home.filter = launcher::Filter::All;
                        s.home.search.replace_text("");
                        super::select(s, key);
                    }
                    let detail =
                        password_saved.then(|| "Password saved in the secret store.".to_string());
                    s.notices.success(format!("Saved “{saved_name}”"), detail);
                }
                Written::Failed { number, error } => {
                    s.notices.error("Couldn't save", error);
                    s.writes.told(number);
                }
                Written::Superseded => {}
            }
        },
    );
}

fn save_session(
    store: &dbcrust_gui_core::ConfigStore,
    name: &str,
    url: &str,
    renamed_from: Option<String>,
) -> Result<(), String> {
    let info = match dbcrust_gui_core::dbcrust_docker::docker::DockerTarget::parse(url) {
        Some(target) => {
            let mut info = target.to_connection_info();
            if target.use_tls {
                info.options.insert("ssl".to_string(), "true".to_string());
            }
            info
        }
        None => ConnectionInfo::parse_url(url)
            .map_err(|e| format!("Could not read this connection: {e}"))?,
    };
    store
        .update_sessions(|config| -> Result<(), Box<dyn std::error::Error>> {
            config.save_session_from_connection_info(name, &info)?;
            if let Some(old) = renamed_from.as_deref() {
                config.delete_session(old)?;
            }
            Ok(())
        })
        .map_err(|e| format!("Could not save “{name}”: {e}"))
}

/// A text field of the form.
fn field(
    k: &Kit,
    label: &str,
    edit: &TextEdit,
    placeholder: &str,
    access: fn(&mut App) -> &mut TextEdit,
    error: Option<&str>,
    width: Option<f32>,
) -> El {
    let c = &k.c;
    let renames = label == "Name";
    let mut input = TextInput::new(edit)
        .width(None)
        .placeholder(placeholder.to_string())
        .label(label.to_string())
        .invalid(error.is_some())
        .on_edit(access)
        .on_change(move |s: &mut App, _tx: &mut Tx| {
            if renames {
                s.home.form.edited();
            } else {
                form_changed(s);
            }
        });
    if edit.is_secure() {
        input = input.secure();
    }
    let mut column = col()
        .gap(6.0)
        .min_w(0.0)
        .child(
            text(label.to_string())
                .font(k.ty.text_small_medium)
                .color(c.text_muted),
        )
        .child(input.build(k));
    if let Some(e) = error {
        column = column.child(
            text(e.to_string())
                .font(k.ty.text_small)
                .color(c.danger.fg)
                .wrap(),
        );
    }
    match width {
        Some(w) => column.w(w),
        None => column.grow(1.0).shrink().min_w(0.0),
    }
}

fn section(k: &Kit, title: &str, body: El) -> El {
    col()
        .w_full()
        .gap(12.0)
        .child(widgets::eyebrow(k, title, None))
        .child(body)
}

fn engine_label(db: &DatabaseType) -> String {
    db.display_name().to_string()
}

pub fn view(s: &App, k: &Kit, _cx: &mut Cx<App>, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let f = &s.home.form;
    let err = |field: Field| {
        f.error
            .as_ref()
            .filter(|(ff, _)| *ff == field)
            .map(|(_, m)| m.as_str())
    };
    let (title, subtitle) = match &f.mode {
        Mode::New => (
            "New connection".to_string(),
            "Connect once, or save it to keep it in the list.".to_string(),
        ),
        Mode::Edit { session } => (
            format!("Edit “{session}”"),
            "Changes apply the next time you connect.".to_string(),
        ),
    };
    let mut content = col().w_full().max_w(640.0).gap(22.0);
    content = content.child(
        row()
            .w_full()
            .items_start()
            .child(
                col()
                    .grow(1.0)
                    .gap(4.0)
                    .child(
                        text(title)
                            .font(crate::theme::ty::PAGE_TITLE)
                            .color(c.text_base),
                    )
                    .child(text(subtitle).font(k.ty.ui).color(c.text_muted)),
            )
            .child(
                Button::new(if f.url_open {
                    "Hide URL"
                } else {
                    "Paste connection URL…"
                })
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .icon(&icons::LINK)
                .on_press(|s: &mut App, tx: &mut Tx| toggle_url(s, tx))
                .build(k),
            ),
    );
    if f.url_open {
        let mut box_ = col()
            .w_full()
            .gap(8.0)
            .padding(14.0)
            .radius(10.0)
            .fill(c.layer_01)
            .border(1.0, c.border_weak)
            .child(text("Paste a URL (postgres://, mysql://, sqlite://, mongodb://, docker://, vault://…) or the path of a data file. The fields below fill in from it.").font(k.ty.text_small).color(c.text_muted).wrap())
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .child(
                        row().grow(1.0).min_w(0.0).child(
                            TextInput::new(&f.url).width(None)
                                .placeholder("postgres://user@localhost:5432/app")
                                .label("Connection URL")
                                .on_edit(|s: &mut App| &mut s.home.form.url)
                                .on_change(|s: &mut App, _tx: &mut Tx| {
                                    s.home.form.url_edited()
                                })
                                .on_submit(|s: &mut App, _tx: &mut Tx| import_url(s))
                                .build(k),
                        ),
                    )
                    .child(Button::new("Fill form").variant(ButtonVariant::Neutral).control_size(ControlSize::Regular).on_press(|s: &mut App| import_url(s)).build(k)),
            );
        if let Some(e) = &f.url_error {
            box_ = box_.child(
                text(e.clone())
                    .font(k.ty.text_small)
                    .color(c.danger.fg)
                    .wrap(),
            );
        }
        content = content.child(box_);
    }

    // Name + engine
    let suggestion = f
        .target(false)
        .ok()
        .map(|t| urls::suggest_session_name(&t))
        .unwrap_or_default();
    let name_field = col().grow(1.0).shrink().min_w(0.0).child(field(
        k,
        "Name",
        &f.name,
        &suggestion,
        |s| &mut s.home.form.name,
        err(Field::Name),
        None,
    ));
    let engine_field: El = match &f.kind {
        Kind::Engine(engine) => {
            let engines = urls::connectable_engines();
            let servers: Vec<(&str, String)> = engines
                .iter()
                .filter(|e| !e.is_file_based())
                .map(|e| ("Servers", engine_label(e)))
                .collect();
            let files: Vec<(&str, String)> = engines
                .iter()
                .filter(|e| e.is_file_based())
                .map(|e| ("Files", engine_label(e)))
                .collect();
            let grouped: Vec<(&str, &str)> = servers
                .iter()
                .chain(files.iter())
                .map(|(g, n)| (*g, n.as_str()))
                .collect();
            let current = engine_label(engine);
            let select = Select::grouped("engine", &grouped)
                .appearance(SelectAppearance::Field)
                .width(240.0)
                .label("Engine")
                .current(Some(&current))
                .open(f.engine_open)
                .on_toggle(|s: &mut App| s.home.form.engine_open = !s.home.form.engine_open)
                .on_close(|s: &mut App| s.home.form.engine_open = false)
                .on_choose(|s: &mut App, v: &str, _tx: &mut Tx| choose_engine(s, v))
                .build(k, layer);
            col()
                .w(240.0)
                .gap(6.0)
                .child(
                    text("Engine")
                        .font(k.ty.text_small_medium)
                        .color(c.text_muted),
                )
                .child(select)
        }
        Kind::Docker => source_box(k, &icons::CONTAINER, "Docker container"),
        Kind::Vault => source_box(k, &icons::KEY, "Vault dynamic credentials"),
    };
    content = content.child(
        row()
            .w_full()
            .gap(14.0)
            .items_start()
            .child(name_field)
            .child(engine_field),
    );

    // Target fields
    let mut target = col().w_full().gap(14.0);
    match &f.kind {
        Kind::Engine(engine) if engine.is_file_based() => {
            let defaults = urls::form_defaults(engine);
            let browse = Button::new("Browse…")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut App, tx: &mut Tx| browse(s, tx))
                .build(k);
            target = target.child(
                row()
                    .w_full()
                    .gap(8.0)
                    .items_end()
                    .child(field(
                        k,
                        &format!("{} file", engine.display_name()),
                        &f.path,
                        defaults.path_hint,
                        |s| &mut s.home.form.path,
                        err(Field::Path),
                        None,
                    ))
                    .child(browse),
            );
            if *engine == DatabaseType::CSV {
                target = target.child(
                    row()
                        .w_full()
                        .gap(14.0)
                        .items_end()
                        .child(field(
                            k,
                            "Delimiter",
                            &f.delimiter,
                            "Empty means a comma; \\t is a tab",
                            |s| &mut s.home.form.delimiter,
                            None,
                            Some(240.0),
                        ))
                        .child(
                            Switch::new(f.header)
                                .label("First row holds the column names")
                                .on_toggle(|s: &mut App| {
                                    s.home.form.header = !s.home.form.header;
                                    form_changed(s);
                                })
                                .build(k)
                                .mb(6.0),
                        ),
                );
            }
        }
        Kind::Engine(engine) if f.is_unix_socket() => {
            target = target
                .child(field(
                    k,
                    "Socket path",
                    &f.path,
                    "/run/redis/redis.sock",
                    |s| &mut s.home.form.path,
                    err(Field::Path),
                    None,
                ))
                .child(
                    row()
                        .w_full()
                        .gap(12.0)
                        .items_start()
                        .child(field(
                            k,
                            "User",
                            &f.user,
                            "",
                            |s| &mut s.home.form.user,
                            None,
                            None,
                        ))
                        .child(secret_field(k, urls::secret_label(engine), f))
                        .child(field(
                            k,
                            "Database",
                            &f.database,
                            "0",
                            |s| &mut s.home.form.database,
                            None,
                            None,
                        )),
                );
        }
        Kind::Engine(engine) => {
            let defaults = urls::form_defaults(engine);
            target = target.child(
                row()
                    .w_full()
                    .gap(12.0)
                    .items_start()
                    .child(field(
                        k,
                        "Host",
                        &f.host,
                        "localhost",
                        |s| &mut s.home.form.host,
                        err(Field::Host),
                        None,
                    ))
                    .child(field(
                        k,
                        "Port",
                        &f.port,
                        &defaults.port.map(|p| p.to_string()).unwrap_or_default(),
                        |s| &mut s.home.form.port,
                        err(Field::Port),
                        Some(110.0),
                    )),
            );
            target = target.child(
                row()
                    .w_full()
                    .gap(12.0)
                    .items_start()
                    .child(field(
                        k,
                        "User",
                        &f.user,
                        defaults.user,
                        |s| &mut s.home.form.user,
                        None,
                        None,
                    ))
                    .child(secret_field(k, urls::secret_label(engine), f)),
            );
            if let Some(hint) = defaults.database_hint {
                target = target.child(
                    col()
                        .w_full()
                        .gap(6.0)
                        .child(field(
                            k,
                            "Database",
                            &f.database,
                            "",
                            |s| &mut s.home.form.database,
                            None,
                            None,
                        ))
                        .child(text(hint).font(k.ty.text_small).color(c.text_faint).wrap()),
                );
            }
        }
        Kind::Docker => {
            target = target
                .child(field(k, "Container", &f.container, "my-postgres", |s| &mut s.home.form.container, err(Field::Container), None))
                .child(
                    row()
                        .w_full()
                        .gap(12.0)
                        .items_start()
                        .child(field(k, "User", &f.user, "from the container", |s| &mut s.home.form.user, None, None))
                        .child(secret_field(k, "Password", f))
                        .child(field(k, "Database", &f.database, "from the container", |s| &mut s.home.form.database, None, None)),
                )
                .child(text("User, password and database come from the container's environment unless you set them here.").font(k.ty.text_small).color(c.text_faint).wrap());
        }
        Kind::Vault => {
            let role = f
                .vault
                .as_ref()
                .map(urls::build_vault_url)
                .unwrap_or_else(|| "Not chosen yet".into());
            target = target.child(
                row()
                    .w_full()
                    .gap(12.0)
                    .center_y()
                    .padding(12.0)
                    .radius(8.0)
                    .fill(c.layer_01)
                    .child(
                        col()
                            .grow(1.0)
                            .gap(2.0)
                            .child(
                                text("Role")
                                    .font(k.ty.text_small_medium)
                                    .color(c.text_muted),
                            )
                            .child(
                                text(role)
                                    .font(rune::TextStyle {
                                        size: 12.5,
                                        ..k.ty.mono
                                    })
                                    .color(c.text_base),
                            ),
                    )
                    .child(
                        Button::new("Choose…")
                            .variant(ButtonVariant::Outline)
                            .control_size(ControlSize::Small)
                            .on_press(|s: &mut App| super::vault::open(s))
                            .build(k),
                    ),
            );
            if let Some(e) = err(Field::Vault) {
                target = target.child(text(e.to_string()).font(k.ty.text_small).color(c.danger.fg));
            }
        }
    }
    content = content.child(section(k, "Where", target));

    // Encryption
    if let (Kind::Engine(engine), Some(spec)) = (&f.kind, f.transport()) {
        if let Some(summary) = urls::tls_summary(&spec) {
            content = content.child(tls_card(k, f, engine, &spec, summary, layer));
        }
    }

    // Environment and access
    let forced = super::forced_read_only(s);
    let mut pills = row().gap(6.0).flex_wrap();
    pills = pills.child(env_pill(k, "None", None, f.env.is_none(), |s| {
        s.home.form.env = None
    }));
    for (label, color) in launcher::ENVIRONMENT_PRESETS {
        let selected = f.env.as_ref().is_some_and(|t| t.label == label);
        pills = pills.child(env_pill(k, label, Some(color), selected, move |s| {
            s.home.form.env = Some(EnvTag {
                label: label.to_string(),
                color,
            })
        }));
    }
    let access = col()
        .w_full()
        .gap(14.0)
        .child(col().gap(8.0).child(pills).child(text("Shown next to the connection everywhere, so production never looks like local.").font(k.ty.text_small).color(c.text_faint)))
        .child(
            row()
                .gap(12.0)
                .center_y()
                .child(
                    Switch::new(f.read_only || forced)
                        .label("Read-only")
                        .hide_label()
                        .disabled(forced)
                        .on_toggle(|s: &mut App| {
                            s.home.form.read_only = !s.home.form.read_only;
                            form_changed(s);
                        })
                        .build(k),
                )
                .child(
                    col()
                        .gap(1.0)
                        .shrink()
                        .min_w(0.0)
                        .child(text("Read-only").font(k.ty.ui_medium).color(c.text_base))
                        .child(
                            text(if forced { "Settings make every connection read-only." } else { "Blocks writes, and opens the connection read-only where the engine supports it." })
                                .font(k.ty.text_small)
                                .color(c.text_faint)
                                .wrap(),
                        ),
                ),
        );
    content = content.child(section(k, "Environment & access", access));
    content = content.child(attempts::panels(s, &f.attempt_key(), k, None));
    content = content.child(
        row()
            .gap(16.0)
            .child(widgets::hint(k, &[widgets::mod_key(), "↵"], "Connect"))
            .child(widgets::hint(k, &["Esc"], "Close the form")),
    );

    // Footer
    let preview = f
        .target(false)
        .ok()
        .map(|t| urls::build_masked_target_url(&t));
    let busy = s.home.attempts.iter().any(|a| {
        (a.target == f.attempt_key() || a.target == attempts::test_target(&f.attempt_key()))
            && a.is_running()
    });
    let vault_missing =
        matches!(f.kind, Kind::Vault) && !f.vault.as_ref().is_some_and(VaultSpec::is_complete);
    let footer = row()
        .key("form-footer")
        .w_full()
        .h(60.0)
        .px(28.0)
        .gap(10.0)
        .center_y()
        .child(
            el().key("rule")
                .pin(Some(0.0), Some(0.0), Some(0.0), None)
                .h(1.0)
                .fill(c.border_weak),
        )
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .gap(8.0)
                .center_y()
                .child(icon(&icons::LINK, 13.0).color(c.icon_faint))
                .child(match preview {
                    Some(url) if !url.is_empty() => text(url)
                        .font(rune::TextStyle {
                            size: 12.0,
                            ..k.ty.mono
                        })
                        .color(c.text_muted)
                        .truncate(),
                    _ => text("The target shows here once the form is filled in.")
                        .font(k.ty.text_small)
                        .color(c.text_faint)
                        .truncate(),
                }),
        )
        .child(
            Button::new("Test")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .disabled(busy || vault_missing)
                .on_press(|s: &mut App| test(s))
                .build(k),
        )
        .child(
            Button::new(if matches!(f.mode, Mode::Edit { .. }) {
                "Save changes"
            } else {
                "Save"
            })
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .disabled(busy || f.saving || matches!(f.kind, Kind::Vault))
            .help("Keep it in Saved without connecting")
            .on_press(|s: &mut App| save(s))
            .build(k),
        )
        .child(
            Button::new(if vault_missing {
                "Choose Vault role…"
            } else {
                "Connect"
            })
            .variant(ButtonVariant::Submit)
            .control_size(ControlSize::Regular)
            .icon(&icons::PLUG)
            .disabled(busy)
            .shortcut(format!("{}↵", widgets::mod_key()))
            .on_press(|s: &mut App, tx: &mut Tx| connect(s, tx))
            .build(k),
        );
    col()
        .key("form")
        .w_full()
        .h_full()
        .on_key(|s: &mut App, ev: &KeyEvent, tx: &mut Tx| {
            if ev.mods.cmd && matches!(ev.key, Key::Enter) {
                connect(s, tx);
                return true;
            }
            false
        })
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(
                    col()
                        .w_full()
                        .px(28.0)
                        .pt(24.0)
                        .pb(28.0)
                        .items_center()
                        .child(content),
                ),
        )
        .child(footer)
}

fn source_box(k: &Kit, glyph: &'static rune::Icon, label: &str) -> El {
    let c = &k.c;
    col()
        .w(240.0)
        .gap(6.0)
        .child(
            text("Source")
                .font(k.ty.text_small_medium)
                .color(c.text_muted),
        )
        .child(
            row()
                .h(32.0)
                .px(10.0)
                .gap(8.0)
                .radius(8.0)
                .center_y()
                .fill(c.layer_01)
                .child(icon(glyph, 14.0).color(c.icon_muted))
                .child(text(label.to_string()).font(k.ty.ui).color(c.text_base)),
        )
}

fn secret_field(k: &Kit, label: &str, f: &Form) -> El {
    let c = &k.c;
    let reveal = f.reveal;
    let input = TextInput::new(&f.password)
        .width(None)
        .placeholder(String::new())
        .label(label.to_string())
        .secure()
        .revealed(reveal)
        .trailing(widgets::icon_button(
            k,
            if reveal { &icons::VIEW } else { &icons::LOCK },
            if reveal { "Hide" } else { "Show" },
            |s: &mut App, _| s.home.form.reveal = !s.home.form.reveal,
        ))
        .on_edit(|s: &mut App| &mut s.home.form.password)
        .on_change(|s: &mut App, _tx: &mut Tx| form_changed(s))
        .build(k);
    let mut box_col = col()
        .gap(6.0)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .child(
            text(label.to_string())
                .font(k.ty.text_small_medium)
                .color(c.text_muted),
        )
        .child(input);
    if !matches!(f.kind, Kind::Docker) && !f.password.text.is_empty() {
        box_col = box_col.child(
            row()
                .gap(8.0)
                .center_y()
                .child(
                    Switch::new(f.save_password)
                        .label("Save in secret store")
                        .hide_label()
                        .on_toggle(|s: &mut App| {
                            s.home.form.save_password = !s.home.form.save_password;
                        })
                        .build(k),
                )
                .child(
                    text("Save in secret store")
                        .font(k.ty.text_small)
                        .color(c.text_muted),
                ),
        );
    }
    box_col
}

fn tls_card(
    k: &Kit,
    f: &Form,
    engine: &DatabaseType,
    spec: &ConnectionSpec,
    summary: String,
    layer: &mut Vec<El>,
) -> El {
    let c = &k.c;
    let open = f.tls_open;
    let header = row()
        .w_full()
        .gap(10.0)
        .center_y()
        .cursor(Cursor::Pointer)
        .child(icon(&icons::SHIELD, 15.0).color(c.icon_muted))
        .child(text("Encryption").font(k.ty.ui_medium).color(c.text_base))
        .child(
            text(summary)
                .font(k.ty.text_small)
                .color(c.text_muted)
                .grow(1.0)
                .truncate(),
        )
        .child(
            icon(
                if open {
                    &icons::CHEVRON_DOWN
                } else {
                    &icons::CHEVRON_RIGHT
                },
                13.0,
            )
            .color(c.icon_faint),
        )
        .on_press(|s: &mut App| s.home.form.tls_open = !s.home.form.tls_open);
    let mut card = col()
        .w_full()
        .padding(14.0)
        .gap(12.0)
        .radius(10.0)
        .fill(c.layer_01)
        .border(1.0, c.border_weak)
        .child(header);
    if open {
        match urls::tls_setting(engine) {
            TlsSetting::SslMode => {
                let mut options: Vec<&str> = vec!["Default"];
                options.extend(urls::SSL_MODES);
                let current = spec.option("sslmode").unwrap_or("Default").to_string();
                card = card.child(
                    row()
                        .gap(12.0)
                        .center_y()
                        .child(
                            text("SSL mode")
                                .font(k.ty.text_small_medium)
                                .color(c.text_muted)
                                .w(90.0),
                        )
                        .child(
                            Select::new("sslmode", &options)
                                .appearance(SelectAppearance::Field)
                                .current(Some(&current))
                                .open(f.ssl_open)
                                .width(220.0)
                                .on_toggle(|s: &mut App| {
                                    s.home.form.ssl_open = !s.home.form.ssl_open
                                })
                                .on_close(|s: &mut App| s.home.form.ssl_open = false)
                                .on_choose(|s: &mut App, v: &str, _tx: &mut Tx| {
                                    let f = &mut s.home.form;
                                    let Some(mut spec) = f.transport() else {
                                        return;
                                    };
                                    spec.set_sslmode((v != "Default").then_some(v));
                                    f.set_transport(spec);
                                    f.ssl_open = false;
                                    form_changed(s);
                                })
                                .build(k, layer),
                        ),
                );
            }
            TlsSetting::Flag(_) => {
                card = card.child(
                    Switch::new(spec.tls_enabled())
                        .label("Use TLS")
                        .on_toggle(|s: &mut App| {
                            let f = &mut s.home.form;
                            let Some(mut spec) = f.transport() else {
                                return;
                            };
                            let on = spec.tls_enabled();
                            spec.set_tls(!on);
                            f.set_transport(spec);
                            form_changed(s);
                        })
                        .build(k),
                );
            }
            TlsSetting::None => {}
        }
        if let Some(kept) = urls::describe_kept_options(
            &spec
                .options
                .iter()
                .filter(|(k, _)| k != "sslmode" && k != "tls" && k != "ssl" && k != "encrypt")
                .cloned()
                .collect::<Vec<_>>(),
        ) {
            card = card.child(text(kept).font(k.ty.text_small).color(c.text_faint));
        }
    }
    card
}

fn env_pill(
    k: &Kit,
    label: &str,
    color: Option<EnvColor>,
    selected: bool,
    f: impl Fn(&mut App) + 'static,
) -> El {
    let c = &k.c;
    let tint = color.map(|col| crate::theme::env_tint(col, k));
    let mut p = row()
        .h(26.0)
        .px(10.0)
        .gap(6.0)
        .radius(13.0)
        .center_y()
        .cursor(Cursor::Pointer)
        .border(
            1.0,
            if selected {
                tint.map_or(c.border_strong, |t| t.solid)
            } else {
                c.border_weak
            },
        )
        .child(
            text(label.to_string())
                .font(k.ty.text_small_medium)
                .color(if selected { c.text_base } else { c.text_muted }),
        );
    if let Some(t) = tint {
        p = p.child(el().size(7.0, 7.0).radius(3.5).fill(t.solid));
        if selected {
            p = p.fill(t.fill);
        }
    } else if selected {
        p = p.fill(c.layer_02);
    }
    p.hover(c.hover).on_press(move |s: &mut App| {
        f(s);
        s.home.form.edited();
    })
}

fn choose_engine(s: &mut App, label: &str) {
    let Some(engine) = urls::connectable_engines()
        .into_iter()
        .find(|e| engine_label(e) == label)
    else {
        return;
    };
    s.home.form.engine_open = false;
    if s.home.form.engine() != Some(&engine) {
        s.home.form.switch_engine(engine);
        form_changed(s);
    }
}

impl Form {
    /// Another engine: its defaults, and none of what only made sense for the
    /// previous one (scheme, TLS and other URL options, CSV settings).
    fn switch_engine(&mut self, engine: DatabaseType) {
        let previous = self.engine().cloned();
        self.kind = Kind::Engine(engine.clone());
        self.apply_defaults(&engine, previous.as_ref());
        self.scheme = None;
        self.options.clear();
        self.delimiter.replace_text("");
        self.header = true;
        self.tls_open = false;
        self.ssl_open = false;
    }

    /// The URL box changed: a password that was pasted is hidden at once.
    fn url_edited(&mut self) {
        let text = self.url.text.clone();
        // More than one character at a time is a paste, not typing
        if inserted_chars(&self.url_before, &text) > 1 {
            // What was hidden belongs to that server and user: a URL pasted
            // for another one does not get it
            if urls::server_part(&self.url_before) != urls::server_part(&text) {
                self.url_secrets.clear();
            }
            let (masked, secrets) =
                urls::mask_secrets(&urls::restore_secrets(&text, &self.url_secrets));
            self.url_secrets = secrets;
            if masked != text {
                self.url.replace_text(masked);
            }
        }
        if !self.url.text.contains(urls::PASSWORD_MASK) {
            self.url_secrets.clear();
        }
        self.url_before = self.url.text.clone();
        self.url_error = None;
    }

    fn clear_url(&mut self) {
        self.url.replace_text("");
        self.url_secrets.clear();
        self.url_before.clear();
        self.url_error = None;
    }
}

/// How many characters the edit of `before` into `after` put in: what is not
/// part of the start and the end they share.
fn inserted_chars(before: &str, after: &str) -> usize {
    let before: Vec<char> = before.chars().collect();
    let after: Vec<char> = after.chars().collect();
    let start = before
        .iter()
        .zip(&after)
        .take_while(|(a, b)| a == b)
        .count();
    let end = before[start..]
        .iter()
        .rev()
        .zip(after[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    after.len() - start - end
}

fn toggle_url(s: &mut App, tx: &mut Tx) {
    let f = &mut s.home.form;
    f.url_open = !f.url_open;
    f.clear_url();
    if f.url_open {
        f.url.focused = true;
        // Pre-fill from the clipboard when it holds a URL.
        tx.read_clipboard(
            |s: &mut App, content: &rune::ClipboardContent, _tx: &mut Tx| {
                let t = content.text().trim();
                if s.home.form.url_open
                    && t.contains("://")
                    && urls::parse_target(t).is_some()
                    && s.home.form.url.text.is_empty()
                {
                    s.home.form.url.replace_text(t.to_string());
                    s.home.form.url_edited();
                }
            },
        );
    }
}

fn import_url(s: &mut App) {
    let home = std::env::var("HOME").ok();
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string());
    let input = urls::restore_secrets(&s.home.form.url.text, &s.home.form.url_secrets);
    // A mask that nothing was put back into is not a password
    if input.contains(urls::PASSWORD_MASK) {
        s.home.form.url_error = Some(format!(
            "Enter the hidden value again where {} is: it only goes back to where it was pasted.",
            urls::PASSWORD_MASK
        ));
        return;
    }
    match urls::import_target(&input, home.as_deref(), cwd.as_deref()) {
        Ok(target) => {
            let f = &mut s.home.form;
            f.generation = FORM_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            f.docker_daemon = None;
            f.show(target);
            f.url_open = false;
            f.clear_url();
            form_changed(s);
        }
        Err(e) => s.home.form.url_error = Some(e),
    }
}

fn browse(s: &mut App, tx: &mut Tx) {
    let engine = s.home.form.engine().cloned();
    let options = FileDialogOptions {
        title: "Choose a data file".into(),
        ..Default::default()
    };
    let options = match engine {
        Some(DatabaseType::SQLite) => options.filter("SQLite", &["db", "sqlite", "sqlite3"]),
        Some(DatabaseType::Parquet) => options.filter("Parquet", &["parquet"]),
        Some(DatabaseType::CSV) => options.filter("CSV", &["csv", "tsv"]),
        Some(DatabaseType::JSON) => options.filter("JSON", &["json", "jsonl", "ndjson"]),
        Some(DatabaseType::DuckDB) => options.filter("DuckDB", &["duckdb", "ddb"]),
        _ => options,
    };
    tx.open_file(options, |s: &mut App, result, _tx| {
        if let Ok(Some(path)) = result {
            choose_file(s, path.display().to_string());
        }
    });
}

fn choose_file(s: &mut App, path: String) {
    let f = &mut s.home.form;
    if let Some((engine, options)) = urls::detect_file_engine(&path) {
        if f.engine() != Some(&engine) {
            f.switch_engine(engine);
        }
        for (k, v) in options {
            if k == "delimiter" {
                f.delimiter.replace_text(delimiter_text(v));
            }
        }
    }
    f.path.replace_text(path);
    form_changed(s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbcrust_gui_core::docker::DockerContainer;
    use rstest::rstest;

    fn filled(url: &str) -> Form {
        let mut f = Form::new();
        f.show(urls::parse_target(url).expect("parses"));
        f
    }

    fn built(f: &Form) -> String {
        urls::build_target_url(&f.target(true).expect("a complete form"))
    }

    #[rstest]
    #[case("rediss://app:pw@cache.internal:6380/2")]
    #[case("influxdb3s://:token@metrics.internal/telegraf")]
    #[case("mongodb+srv://app:pw@cluster.example.net/shop")]
    #[case("libsql+http://localhost:8080")]
    #[case("redis+unix:///run/redis/redis.sock?db=2&user=app&pass=p%40ss")]
    fn the_form_keeps_the_scheme_of_a_url(#[case] url: &str) {
        assert_eq!(built(&filled(url)), url);
    }

    #[test]
    fn another_engine_starts_without_the_previous_options() {
        let mut app = App::demo();
        app.home.form = filled("rediss://cache.internal:6380?protocol=resp3");
        choose_engine(&mut app, "MySQL");
        let f = &app.home.form;
        assert_eq!(f.scheme, None);
        assert!(f.options.is_empty(), "{:?}", f.options);
        assert!(built(f).starts_with("mysql://"));

        app.home.form = filled("postgres://db.internal/shop?sslmode=verify-full");
        choose_engine(&mut app, "MongoDB");
        assert!(app.home.form.options.is_empty());
    }

    #[test]
    fn a_pasted_url_replaces_the_scheme() {
        let mut app = App::demo();
        app.home.form = filled("rediss://cache.internal");
        app.home
            .form
            .url
            .replace_text("redis://other:6379".to_string());
        import_url(&mut app);
        assert_eq!(app.home.form.scheme, None);
        assert_eq!(built(&app.home.form), "redis://other:6379");
    }

    #[rstest]
    #[case::shown_from_a_url("csv:///tmp/a.tsv?delimiter=%09")]
    #[case::typed_as_an_escape("csv:///tmp/a.tsv?delimiter=%5Ct")]
    fn a_tab_delimiter_survives_the_field(#[case] url: &str) {
        let f = filled(url);
        assert_eq!(f.delimiter.text, "\\t");
        assert_eq!(built(&f), "csv:///tmp/a.tsv?delimiter=%09");
        let mut raw = filled(url);
        raw.delimiter.replace_text("\t".to_string());
        assert_eq!(built(&raw), "csv:///tmp/a.tsv?delimiter=%09");
    }

    #[test]
    fn choosing_a_tsv_file_fills_the_tab_delimiter() {
        let mut app = App::demo();
        choose_file(&mut app, "/tmp/events.tsv".to_string());
        assert_eq!(app.home.form.delimiter.text, "\\t");
        assert_eq!(built(&app.home.form), "csv:///tmp/events.tsv?delimiter=%09");
    }

    #[test]
    fn a_container_leaves_the_credentials_to_its_environment() {
        let mut app = App::demo();
        app.home.docker = DockerListState::Ready {
            containers: vec![DockerContainer {
                id: "1".into(),
                name: "shop-mysql".into(),
                image: "mysql:8".into(),
                status: "Up".into(),
                db_type: Some(DatabaseType::MySQL),
                host_port: Some(3306),
                container_port: Some(3306),
                running: true,
            }],
            context: None,
        };
        edit_entry(&mut app, &launcher::docker_key("shop-mysql"), false);
        let f = &app.home.form;
        assert_eq!(f.kind, Kind::Docker);
        assert_eq!(
            (&*f.user.text, &*f.password.text, &*f.database.text),
            ("", "", "")
        );
    }

    #[test]
    fn a_half_filled_new_connection_survives_new_and_edit() {
        let mut app = App::demo();
        crate::home::open_new_form(&mut app);
        app.home.form.host.replace_text("db.internal".to_string());
        app.home.form.changed();
        crate::home::open_new_form(&mut app);
        assert_eq!(app.home.form.host.text, "db.internal");

        // Editing another entry puts the draft aside, ⌘N brings it back
        app.home.docker = DockerListState::Ready {
            containers: vec![DockerContainer {
                id: "1".into(),
                name: "other".into(),
                image: "postgres:17".into(),
                status: "Up".into(),
                db_type: Some(DatabaseType::PostgreSQL),
                host_port: None,
                container_port: Some(5432),
                running: true,
            }],
            context: None,
        };
        edit_entry(&mut app, &launcher::docker_key("other"), false);
        assert_eq!(app.home.form.kind, Kind::Docker);
        crate::home::open_new_form(&mut app);
        assert_eq!(app.home.form.host.text, "db.internal");
    }

    #[test]
    fn an_untouched_form_is_replaced() {
        let mut app = App::demo();
        app.home.form.host.replace_text("seeded".to_string());
        crate::home::open_new_form(&mut app);
        assert_eq!(app.home.form.host.text, "localhost");
    }

    #[test]
    fn a_pasted_password_is_masked_and_still_imported() {
        let mut app = App::demo();
        let f = &mut app.home.form;
        f.url_open = true;
        f.url
            .replace_text("postgres://app:s3cret@db.internal/shop".to_string());
        f.url_edited();
        assert!(!f.url.text.contains("s3cret"), "{}", f.url.text);
        import_url(&mut app);
        assert_eq!(app.home.form.password.text, "s3cret");
        assert_eq!(app.home.form.url.text, "");
    }

    /// Put `text` in the URL box, as an edit would.
    fn edit_url(app: &mut App, text: String) {
        app.home.form.url.replace_text(text);
        app.home.form.url_edited();
    }

    #[test]
    fn a_paste_over_a_longer_url_is_still_masked() {
        let mut app = App::demo();
        app.home.form.url_open = true;
        edit_url(
            &mut app,
            "postgres://somebody@a-rather-long-host-name.internal/shop".into(),
        );
        // Shorter than what it replaces: no net growth
        edit_url(&mut app, "redis://:Qz9secret@cache".into());
        assert!(
            !app.home.form.url.text.contains("Qz9"),
            "{}",
            app.home.form.url.text
        );
    }

    #[test]
    fn a_mask_that_lost_its_secret_is_asked_for_again() {
        let mut app = App::demo();
        app.home.form.url_open = true;
        edit_url(&mut app, "libsql://h/ns?authToken=Qz9tok".into());
        let renamed = app
            .home
            .form
            .url
            .text
            .replace("authToken", "application_name");
        edit_url(&mut app, renamed);
        import_url(&mut app);
        assert!(app.home.form.url_error.is_some());
        assert!(app.home.form.url_open, "nothing was imported");
        assert!(
            app.home.form.options.iter().all(|(_, v)| v != "Qz9tok"),
            "{:?}",
            app.home.form.options
        );
    }

    #[test]
    fn a_masked_url_for_another_server_does_not_get_the_password() {
        let mut app = App::demo();
        app.home.form.url_open = true;
        edit_url(&mut app, "postgres://app:Qz9tok@prod/shop".into());
        let masked = app.home.form.url.text.clone();
        // Another database of the same server keeps it
        edit_url(&mut app, masked.replace("shop", "reports"));
        let f = &app.home.form;
        assert!(urls::restore_secrets(&f.url.text, &f.url_secrets).contains("Qz9tok"));
        edit_url(&mut app, masked.replace("prod", "elsewhere"));
        let f = &app.home.form;
        assert!(!urls::restore_secrets(&f.url.text, &f.url_secrets).contains("Qz9tok"));
        import_url(&mut app);
        assert!(app.home.form.url_error.is_some(), "it is asked for again");
    }

    #[test]
    fn hiding_the_url_box_forgets_what_was_pasted() {
        let mut rt = rune::Runtime::new(
            App::demo(),
            crate::shell::view,
            (1280.0, 800.0),
            rune::Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.update(|s, tx| {
            toggle_url(s, tx);
            s.home
                .form
                .url
                .replace_text("redis://:s3cret@cache".to_string());
            s.home.form.url_edited();
            toggle_url(s, tx);
        });
        assert_eq!(rt.state.home.form.url.text, "");
        assert!(rt.state.home.form.url_secrets.is_empty());
    }

    #[test]
    fn a_new_form_fills_the_engine_defaults() {
        let f = Form::new();
        assert_eq!(f.host.text, "localhost");
        assert_eq!(f.port.text, "5432");
    }

    #[test]
    fn changing_the_engine_replaces_untouched_defaults_only() {
        let mut f = Form::new();
        f.host.replace_text("db.internal".to_string());
        let prev = f.engine().cloned();
        f.kind = Kind::Engine(DatabaseType::MySQL);
        f.apply_defaults(&DatabaseType::MySQL, prev.as_ref());
        assert_eq!(f.host.text, "db.internal");
        assert_eq!(f.port.text, "3306");
    }

    #[test]
    fn a_missing_host_is_refused() {
        let mut f = Form::new();
        f.host.replace_text(String::new());
        assert!(matches!(f.target(true), Err((Field::Host, _))));
    }
}
