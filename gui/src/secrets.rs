//! Unlock / create-passphrase dialog over [`SecretStore`], for encrypted file
//! stores (`secrets.enc`, the default on Linux without an OS keychain).
//!
//! Rules:
//! - Never block the UI thread: status checks and Argon2id key derivation run
//!   through [`crate::bridge::Tasks::blocking`].
//! - Never log or persist the passphrase; inputs are cleared on dismiss/submit.
//! - Cancelling ("Continue without") lets the triggering action proceed without
//!   reading from or writing to the encrypted store.

use crate::app::App;
use crate::dialogs::Dialog;
use crate::home::attempts::{self, AttemptKind};
use crate::icons;
use crate::widgets;
use dbcrust_gui_core::dbcrust_app::config::{connection_binding, tls_mode_from_options};
use dbcrust_gui_core::dbcrust_core::database::ConnectionInfo;
use dbcrust_gui_core::dbcrust_secrets::{
    self, BackendKind, BackendState, BackendStatus, MIN_PASSPHRASE_CHARS, SecretError, SecretStore,
    TargetBinding, Zeroizing,
};
use dbcrust_gui_core::launcher::{EnvTag, TargetIdentity};
use dbcrust_gui_core::{ConnectRequest, ConnectTarget};
use rune::{El, TextEdit, Tx, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog as KitDialog, Kit, Spinner, TextInput};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static DIALOG_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Existing `secrets.enc` is locked (`BackendState::Locked`).
    Unlock,
    /// `secrets.enc` does not exist yet (`BackendState::Empty`).
    Create,
}

/// What was waiting on the secret store when the dialog opened.
pub enum PendingAction {
    /// Opened manually (Settings → Connections): nothing to resume after.
    Manual,
    /// Connecting or testing a connection: resumes whether unlocked or cancelled.
    Connect {
        kind: AttemptKind,
        target: String,
        subject: String,
        request: ConnectRequest,
        identity: Option<TargetIdentity>,
        env: Option<EnvTag>,
    },
    /// Storing a password in the secret store before finishing a form Save or Connect.
    SavePassword {
        password: Zeroizing<String>,
        binding: TargetBinding,
        then: AfterPasswordSave,
    },
}

pub enum AfterPasswordSave {
    SaveForm {
        generation: u64,
        name: String,
        url: String,
        renamed_from: Option<String>,
        env: Option<EnvTag>,
        read_only: bool,
    },
    ConnectForm {
        key: String,
        subject: String,
        request: ConnectRequest,
        identity: Box<TargetIdentity>,
        env: Option<EnvTag>,
    },
}

pub struct SecretsDialog {
    pub mode: Mode,
    pub reason: String,
    pub passphrase: TextEdit,
    pub confirm: TextEdit,
    pub reveal: bool,
    pub error: Option<String>,
    pub busy: bool,
    pub generation: u64,
    pub after: PendingAction,
}

impl SecretsDialog {
    pub fn new(mode: Mode, reason: impl Into<String>, after: PendingAction) -> Self {
        let mut passphrase = TextEdit::new("").secure();
        passphrase.focused = true;
        Self {
            mode,
            reason: reason.into(),
            passphrase,
            confirm: TextEdit::new("").secure(),
            reveal: false,
            error: None,
            busy: false,
            generation: DIALOG_GENERATION.fetch_add(1, Ordering::Relaxed),
            after,
        }
    }

    pub fn clear_inputs(&mut self) {
        self.passphrase.replace_text(String::new());
        self.confirm.replace_text(String::new());
    }

    fn has_continuation(&self) -> bool {
        !matches!(self.after, PendingAction::Manual)
    }
}

impl Drop for SecretsDialog {
    fn drop(&mut self) {
        self.clear_inputs();
    }
}

/// The active secret store (tests may inject a temp file store on `App`).
pub fn active_store(s: &App) -> Arc<SecretStore> {
    s.secret_store
        .clone()
        .unwrap_or_else(dbcrust_secrets::default_store)
}

/// Target binding for a parsed connection URL (`None` for engines without passwords).
pub fn binding_for_url(url: &str) -> Option<TargetBinding> {
    let info = ConnectionInfo::parse_url(url).ok()?;
    binding_for_info(&info)
}

pub fn binding_for_info(info: &ConnectionInfo) -> Option<TargetBinding> {
    let host = info.host.as_deref().unwrap_or("");
    let port = info.port.unwrap_or(0);
    let database = info.database.as_deref().unwrap_or("");
    let user = info.username.as_deref().unwrap_or("");
    let tls = tls_mode_from_options(&info.options);
    connection_binding(
        &info.database_type,
        host,
        port,
        database,
        user,
        tls.as_deref(),
    )
}

/// Resolve the expected `TargetBinding` for `request`, if one can be determined
/// without network I/O and the request does not already carry an inline password.
fn binding_needing_secret(
    request: &ConnectRequest,
    config_store: &dbcrust_gui_core::ConfigStore,
) -> Option<TargetBinding> {
    match &request.target {
        ConnectTarget::Session(name) => config_store.read(|config| {
            let session = config.get_session(name)?;
            let tls = tls_mode_from_options(&session.options);
            connection_binding(
                &session.database_type,
                &session.host,
                session.port,
                &session.dbname,
                &session.user,
                tls.as_deref(),
            )
        }),
        ConnectTarget::Recent(entry) => binding_for_url(&entry.url),
        ConnectTarget::Url(url) => {
            let info = ConnectionInfo::parse_url(url).ok()?;
            if !info.password.as_deref().unwrap_or("").is_empty() {
                return None;
            }
            binding_for_info(&info)
        }
        ConnectTarget::Info(info) => {
            if !info.password.as_deref().unwrap_or("").is_empty() {
                return None;
            }
            binding_for_info(info)
        }
    }
}

/// Check off the UI thread whether a connect/test needs `secrets.enc` unlocked;
/// if so open the unlock dialog, otherwise start the attempt immediately.
pub fn before_connect(
    s: &mut App,
    kind: AttemptKind,
    target: String,
    subject: String,
    request: ConnectRequest,
    identity: Option<TargetIdentity>,
    env: Option<EnvTag>,
) {
    if s.demo {
        attempts::start_unlocked(s, kind, target, subject, request, identity, env);
        return;
    }
    let Some(binding) = binding_needing_secret(&request, &s.store) else {
        attempts::start_unlocked(s, kind, target, subject, request, identity, env);
        return;
    };
    let secret_store = active_store(s);
    s.tasks.blocking(
        move || {
            let status = secret_store.status().backend;
            if status.kind != BackendKind::EncryptedFile || status.state != BackendState::Locked {
                return false;
            }
            let ids = secret_store
                .backend()
                .list_ids()
                .ok()
                .flatten()
                .unwrap_or_default();
            let wanted = binding.record_id();
            ids.iter().any(|id| id == &wanted)
        },
        move |s, needs_unlock, _| {
            if needs_unlock {
                let reason =
                    format!("Enter your passphrase to read the saved password for “{subject}”.");
                s.dialog = Some(Dialog::Secrets(Box::new(SecretsDialog::new(
                    Mode::Unlock,
                    reason,
                    PendingAction::Connect {
                        kind,
                        target,
                        subject,
                        request,
                        identity,
                        env,
                    },
                ))));
            } else {
                attempts::start_unlocked(s, kind, target, subject, request, identity, env);
            }
        },
    );
}

/// Save `password` for `binding` in the secret store, prompting to unlock or
/// create `secrets.enc` when needed, then run `then`.
pub fn save_password_then(
    s: &mut App,
    password: Zeroizing<String>,
    binding: TargetBinding,
    then: AfterPasswordSave,
) {
    if s.demo {
        run_after_password_save(s, then, false);
        return;
    }
    let secret_store = active_store(s);
    s.tasks.blocking(
        move || secret_store.status().backend,
        move |s, backend, _| {
            s.settings.secret_status = Some(backend.clone());
            match (backend.kind, backend.state) {
                (BackendKind::EncryptedFile, BackendState::Locked) => {
                    s.dialog = Some(Dialog::Secrets(Box::new(SecretsDialog::new(
                        Mode::Unlock,
                        "Enter your passphrase to save this password in your encrypted secret store.",
                        PendingAction::SavePassword {
                            password,
                            binding,
                            then,
                        },
                    ))));
                }
                (BackendKind::EncryptedFile, BackendState::Empty) => {
                    s.dialog = Some(Dialog::Secrets(Box::new(SecretsDialog::new(
                        Mode::Create,
                        "Choose a passphrase to encrypt saved passwords on this computer. There is no recovery if you forget it.",
                        PendingAction::SavePassword {
                            password,
                            binding,
                            then,
                        },
                    ))));
                }
                (_, BackendState::Unavailable) => {
                    s.notices.info(
                        "Secret store is unavailable",
                        Some("Continuing without saving the password.".into()),
                    );
                    run_after_password_save(s, then, false);
                }
                _ => write_password_and_continue(s, password, binding, then),
            }
        },
    );
}

fn write_password_and_continue(
    s: &mut App,
    password: Zeroizing<String>,
    binding: TargetBinding,
    then: AfterPasswordSave,
) {
    let secret_store = active_store(s);
    s.tasks.blocking(
        move || {
            let res = secret_store
                .put_connection_secret(&binding, &password, Default::default())
                .map(|_| ());
            let status = secret_store.status().backend;
            (res, status)
        },
        move |s, (result, status), _| {
            s.settings.secret_status = Some(status);
            match result {
                Ok(()) => run_after_password_save(s, then, true),
                Err(e) => {
                    s.notices.error("Couldn't save the password", e.to_string());
                    run_after_password_save(s, then, false);
                }
            }
        },
    );
}

fn run_after_password_save(s: &mut App, then: AfterPasswordSave, password_saved: bool) {
    match then {
        AfterPasswordSave::SaveForm {
            generation,
            name,
            url,
            renamed_from,
            env,
            read_only,
        } => {
            crate::home::form::finish_save(
                s,
                generation,
                name,
                url,
                renamed_from,
                env,
                read_only,
                password_saved,
            );
        }
        AfterPasswordSave::ConnectForm {
            key,
            subject,
            request,
            identity,
            env,
        } => {
            attempts::start_unlocked(
                s,
                AttemptKind::Connect,
                key,
                subject,
                request,
                Some(*identity),
                env,
            );
        }
    }
}

/// Open the unlock or create-passphrase dialog directly (from Settings).
pub fn open_manual(s: &mut App, mode: Mode) {
    let reason = match mode {
        Mode::Unlock => "Enter your passphrase to unlock saved passwords for this session.",
        Mode::Create => {
            "Choose a passphrase to encrypt saved passwords on this computer. There is no recovery if you forget it."
        }
    };
    s.dialog = Some(Dialog::Secrets(Box::new(SecretsDialog::new(
        mode,
        reason,
        PendingAction::Manual,
    ))));
}

/// Forget the in-memory session key (from Settings).
pub fn lock_store(s: &mut App) {
    let secret_store = active_store(s);
    s.tasks.blocking(
        move || {
            let res = secret_store.lock();
            let status = secret_store.status().backend;
            (res, status)
        },
        |s, (result, status), _| {
            s.settings.secret_status = Some(status);
            match result {
                Ok(()) => s.notices.info("Locked secret store", None),
                Err(e) => s
                    .notices
                    .error("Couldn't lock the secret store", e.to_string()),
            }
        },
    );
}

/// Refresh the cached backend status shown in Settings.
pub fn refresh_status(s: &mut App) {
    if s.demo {
        return;
    }
    let secret_store = active_store(s);
    s.tasks.blocking(
        move || secret_store.status().backend,
        |s, status, _| {
            s.settings.secret_status = Some(status);
        },
    );
}

/// Dismiss the dialog and continue without unlocking/saving the secret.
pub fn cancel(s: &mut App) {
    let Some(Dialog::Secrets(mut dialog)) = s.dialog.take() else {
        return;
    };
    dialog.clear_inputs();
    let after = std::mem::replace(&mut dialog.after, PendingAction::Manual);
    match after {
        PendingAction::Manual => {}
        PendingAction::Connect {
            kind,
            target,
            subject,
            request,
            identity,
            env,
        } => {
            attempts::start_unlocked(s, kind, target, subject, request, identity, env);
        }
        PendingAction::SavePassword { then, .. } => {
            run_after_password_save(s, then, false);
        }
    }
}

/// Validate the typed passphrase and run Argon2id off the UI thread.
pub fn submit(s: &mut App) {
    let Some(Dialog::Secrets(d)) = s.dialog.as_mut() else {
        return;
    };
    if d.busy {
        return;
    }
    if d.passphrase.text.is_empty() {
        d.error = Some("Enter a passphrase.".into());
        return;
    }
    if d.mode == Mode::Create {
        if d.passphrase.text.chars().count() < MIN_PASSPHRASE_CHARS {
            d.error = Some(format!("Use at least {MIN_PASSPHRASE_CHARS} characters."));
            return;
        }
        if d.passphrase.text != d.confirm.text {
            d.error = Some("The passphrases do not match.".into());
            return;
        }
    }
    let passphrase = Zeroizing::new(d.passphrase.text.clone());
    let generation = d.generation;
    let mode = d.mode;
    d.error = None;
    d.busy = true;
    let secret_store = active_store(s);
    s.tasks.blocking(
        move || {
            let res = secret_store.unlock_with_passphrase(&passphrase);
            let status = secret_store.status().backend;
            (res, status)
        },
        move |s, (result, status), _| {
            finish_submit(s, generation, mode, result, status);
        },
    );
}

fn finish_submit(
    s: &mut App,
    generation: u64,
    mode: Mode,
    result: Result<(), SecretError>,
    status: BackendStatus,
) {
    s.settings.secret_status = Some(status);
    let matches_dialog = matches!(
        &s.dialog,
        Some(Dialog::Secrets(d)) if d.generation == generation
    );
    if !matches_dialog {
        return;
    }
    match result {
        Ok(()) => {
            let Some(Dialog::Secrets(mut d)) = s.dialog.take() else {
                return;
            };
            d.clear_inputs();
            let after = std::mem::replace(&mut d.after, PendingAction::Manual);
            match after {
                PendingAction::Manual => {
                    let msg = match mode {
                        Mode::Unlock => "Secret store unlocked for this session",
                        Mode::Create => "Secret store created and unlocked",
                    };
                    s.notices.success(msg, None);
                }
                PendingAction::Connect {
                    kind,
                    target,
                    subject,
                    request,
                    identity,
                    env,
                } => {
                    attempts::start_unlocked(s, kind, target, subject, request, identity, env);
                }
                PendingAction::SavePassword {
                    password,
                    binding,
                    then,
                } => {
                    write_password_and_continue(s, password, binding, then);
                }
            }
        }
        Err(err) => {
            if let Some(Dialog::Secrets(d)) = s.dialog.as_mut() {
                d.busy = false;
                d.error = Some(match err {
                    SecretError::Denied(_) if mode == Mode::Unlock => {
                        "Wrong passphrase. Try again.".into()
                    }
                    other => other.to_string(),
                });
                let len = d.passphrase.text.len();
                d.passphrase.set_selection(0, len);
                d.passphrase.focused = true;
            }
        }
    }
}

fn passphrase_edit(s: &mut App) -> &mut TextEdit {
    if let Some(Dialog::Secrets(d)) = s.dialog.as_mut() {
        return &mut d.passphrase;
    }
    &mut s.scratch_edit
}

fn confirm_edit(s: &mut App) -> &mut TextEdit {
    if let Some(Dialog::Secrets(d)) = s.dialog.as_mut() {
        return &mut d.confirm;
    }
    &mut s.scratch_edit
}

pub fn view(d: &SecretsDialog, k: &Kit, layer: &mut Vec<El>) {
    let c = &k.c;
    let reveal = d.reveal;
    let busy = d.busy;
    let title = match d.mode {
        Mode::Unlock => "Unlock secret store",
        Mode::Create => "Create secret store passphrase",
    };
    let submit_label = match (d.mode, busy) {
        (Mode::Unlock, false) => "Unlock",
        (Mode::Unlock, true) => "Unlocking…",
        (Mode::Create, false) => "Create passphrase",
        (Mode::Create, true) => "Creating…",
    };
    let cancel_label = if d.has_continuation() {
        "Continue without"
    } else {
        "Cancel"
    };

    let pass_input = TextInput::new(&d.passphrase)
        .width(None)
        .placeholder(if d.mode == Mode::Create {
            format!("At least {MIN_PASSPHRASE_CHARS} characters")
        } else {
            "Passphrase".into()
        })
        .label("Passphrase")
        .secure()
        .revealed(reveal)
        .invalid(d.error.is_some())
        .trailing(widgets::icon_button(
            k,
            if reveal { &icons::VIEW } else { &icons::LOCK },
            if reveal { "Hide" } else { "Show" },
            |s: &mut App, _| {
                if let Some(Dialog::Secrets(d)) = s.dialog.as_mut() {
                    d.reveal = !d.reveal;
                }
            },
        ))
        .on_edit(|s: &mut App| passphrase_edit(s))
        .on_submit(|s: &mut App, _tx: &mut Tx| {
            let focus_confirm = matches!(
                s.dialog.as_ref(),
                Some(Dialog::Secrets(d)) if d.mode == Mode::Create && d.confirm.text.is_empty()
            );
            if focus_confirm {
                if let Some(Dialog::Secrets(d)) = s.dialog.as_mut() {
                    d.passphrase.focused = false;
                    d.confirm.focused = true;
                }
            } else {
                submit(s);
            }
        })
        .build(k);

    let mut body = col()
        .w_full()
        .px(16.0)
        .gap(10.0)
        .child(
            text(d.reason.clone())
                .font(k.ty.text_small)
                .color(c.text_muted)
                .wrap(),
        )
        .child(
            col()
                .w_full()
                .gap(5.0)
                .child(
                    text("Passphrase")
                        .font(k.ty.text_small_medium)
                        .color(c.text_muted),
                )
                .child(pass_input),
        );

    if d.mode == Mode::Create {
        let confirm_input = TextInput::new(&d.confirm)
            .width(None)
            .placeholder("Repeat passphrase")
            .label("Repeat passphrase")
            .secure()
            .revealed(reveal)
            .invalid(d.error.is_some())
            .on_edit(|s: &mut App| confirm_edit(s))
            .on_submit(|s: &mut App, _tx: &mut Tx| submit(s))
            .build(k);
        body = body.child(
            col()
                .w_full()
                .gap(5.0)
                .child(
                    text("Repeat passphrase")
                        .font(k.ty.text_small_medium)
                        .color(c.text_muted),
                )
                .child(confirm_input),
        );
    }

    body = body.child(
        text("Kept in memory for this session only. Your passphrase is never logged or written to disk.")
            .font(k.ty.text_small)
            .color(c.text_faint)
            .wrap(),
    );

    if busy {
        body = body.child(
            row()
                .gap(8.0)
                .center_y()
                .child(Spinner::new().size(13.0).build(k))
                .child(
                    text("Deriving encryption key…")
                        .font(k.ty.text_small)
                        .color(c.text_muted),
                ),
        );
    }

    if let Some(e) = &d.error {
        body = body.child(
            text(e.clone())
                .font(k.ty.text_small)
                .color(c.danger.fg)
                .wrap(),
        );
    }

    let footer = row()
        .w_full()
        .px(16.0)
        .pb(16.0)
        .pt(6.0)
        .gap(8.0)
        .justify_end()
        .child(
            Button::new(cancel_label)
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Regular)
                .disabled(busy)
                .on_press(|s: &mut App| cancel(s))
                .build(k),
        )
        .child(
            Button::new(submit_label)
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Regular)
                .disabled(busy)
                .on_press(|s: &mut App| submit(s))
                .build(k),
        );

    KitDialog::new("secrets-unlock", title)
        .open(true)
        .fit()
        .width(440.0)
        .child(body)
        .child(footer)
        .on_close(|s: &mut App| cancel(s))
        .build(k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbcrust_gui_core::dbcrust_secrets::{KdfParams, KeySource, PassphraseFileBackend};
    use rune::{Env, Runtime};
    use std::time::{Duration, Instant};

    fn test_runtime(store: Arc<SecretStore>) -> Runtime<App> {
        let mut state = App::demo();
        state.demo = false;
        state.secret_store = Some(store);
        let mut rt = Runtime::new(
            state,
            crate::shell::view,
            (1280.0, 800.0),
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.poll = Some(crate::app::poll);
        rt.state.tasks.set_waker(Arc::new(|| {}));
        rt.frame(0.0);
        rt
    }

    fn pump_until(rt: &mut Runtime<App>, mut done: impl FnMut(&App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut t = 0.016;
        while Instant::now() < deadline {
            rt.frame(t);
            if done(&rt.state) {
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
            t += 0.016;
        }
        panic!("timed out waiting for background task");
    }

    fn temp_file_store() -> (tempfile::TempDir, Arc<SecretStore>) {
        let dir = tempfile::tempdir().unwrap();
        let backend = PassphraseFileBackend::in_dir(dir.path(), KeySource::prompt())
            .with_kdf_params(KdfParams::INSECURE_FOR_TESTS);
        let store = Arc::new(SecretStore::with_backend(Arc::new(backend), None));
        (dir, store)
    }

    #[test]
    fn create_passphrase_validates_length_and_match_then_creates_and_unlocks() {
        let (_dir, store) = temp_file_store();
        let mut rt = test_runtime(store.clone());

        rt.update(|s, _| open_manual(s, Mode::Create));
        rt.frame(0.02);

        // Too short
        rt.update(|s, _| {
            if let Some(Dialog::Secrets(d)) = s.dialog.as_mut() {
                d.passphrase.replace_text("short");
                d.confirm.replace_text("short");
            }
            submit(s);
        });
        assert!(matches!(
            &rt.state.dialog,
            Some(Dialog::Secrets(d)) if !d.busy && d.error.as_deref().is_some_and(|e| e.contains("8 characters"))
        ));

        // Mismatch
        rt.update(|s, _| {
            if let Some(Dialog::Secrets(d)) = s.dialog.as_mut() {
                d.passphrase.replace_text("correct-horse");
                d.confirm.replace_text("different-horse");
            }
            submit(s);
        });
        assert!(matches!(
            &rt.state.dialog,
            Some(Dialog::Secrets(d)) if !d.busy && d.error.as_deref() == Some("The passphrases do not match.")
        ));

        // Valid creation runs on Tasks::blocking and unlocks the store
        rt.update(|s, _| {
            if let Some(Dialog::Secrets(d)) = s.dialog.as_mut() {
                d.confirm.replace_text("correct-horse");
            }
            submit(s);
        });
        pump_until(&mut rt, |s| s.dialog.is_none());
        assert_eq!(store.status().backend.state, BackendState::Ready);
    }

    #[test]
    fn unlock_rejects_wrong_passphrase_and_accepts_right_passphrase() {
        let (_dir, store) = temp_file_store();
        store.unlock_with_passphrase("correct-horse").unwrap();
        let binding = binding_for_url("postgres://alice@localhost:5432/shop").unwrap();
        store
            .put_connection_secret(&binding, "db-secret", Default::default())
            .unwrap();
        store.lock().unwrap();
        assert_eq!(store.status().backend.state, BackendState::Locked);

        let mut rt = test_runtime(store.clone());
        rt.update(|s, _| open_manual(s, Mode::Unlock));

        // Wrong passphrase shows inline error and keeps dialog open
        rt.update(|s, _| {
            if let Some(Dialog::Secrets(d)) = s.dialog.as_mut() {
                assert!(d.passphrase.is_secure());
                d.passphrase.replace_text("wrong-passphrase");
            }
            submit(s);
        });
        pump_until(
            &mut rt,
            |s| matches!(&s.dialog, Some(Dialog::Secrets(d)) if !d.busy && d.error.is_some()),
        );
        assert!(matches!(
            &rt.state.dialog,
            Some(Dialog::Secrets(d)) if d.error.as_deref() == Some("Wrong passphrase. Try again.")
        ));
        assert_eq!(store.status().backend.state, BackendState::Locked);

        // Correct passphrase unlocks for the session and reads the stored secret
        rt.update(|s, _| {
            if let Some(Dialog::Secrets(d)) = s.dialog.as_mut() {
                d.passphrase.replace_text("correct-horse");
            }
            submit(s);
        });
        pump_until(&mut rt, |s| s.dialog.is_none());
        assert_eq!(store.status().backend.state, BackendState::Ready);
        let rec = store.get_connection_secret(&binding).unwrap().unwrap();
        assert_eq!(rec.secret.as_str(), "db-secret");
    }

    #[test]
    fn cancel_continues_without_unlocking_on_save_and_in_memory_store_needs_no_dialog() {
        // 1. Empty file store: saving a password opens the create-passphrase
        //    dialog; cancelling continues the action without storing the password.
        let (dir, store) = temp_file_store();
        let db_url = crate::tests::sqlite_url(&dir);
        let binding = binding_for_url("postgres://alice@localhost:5432/shop").unwrap();
        let mut rt = test_runtime(store.clone());
        rt.update(|s, _| {
            save_password_then(
                s,
                Zeroizing::new("pw-not-saved".into()),
                binding.clone(),
                AfterPasswordSave::ConnectForm {
                    key: "test-cancel".into(),
                    subject: "shop".into(),
                    request: ConnectRequest::url(db_url.clone()),
                    identity: Box::new(TargetIdentity::from_target(
                        &dbcrust_gui_core::url_builder::Target::Database(
                            dbcrust_gui_core::url_builder::ConnectionSpec::new(
                                dbcrust_gui_core::DatabaseType::SQLite,
                            ),
                        ),
                        None,
                    )),
                    env: None,
                },
            );
        });
        pump_until(&mut rt, |s| matches!(s.dialog, Some(Dialog::Secrets(_))));
        assert!(matches!(
            &rt.state.dialog,
            Some(Dialog::Secrets(d)) if d.mode == Mode::Create
        ));

        rt.update(|s, _| cancel(s));
        assert!(rt.state.dialog.is_none());
        // Store was never created and the connection proceeded anyway
        assert_eq!(store.status().backend.state, BackendState::Empty);
        pump_until(&mut rt, |s| !s.conns.is_empty());

        // 2. In-memory store needs no dialog and saves directly
        let mem = Arc::new(SecretStore::in_memory());
        let mut rt_mem = test_runtime(mem.clone());
        rt_mem.update(|s, _| {
            save_password_then(
                s,
                Zeroizing::new("mem-pw".into()),
                binding.clone(),
                AfterPasswordSave::ConnectForm {
                    key: "test-mem".into(),
                    subject: "mem".into(),
                    request: ConnectRequest::url(db_url),
                    identity: Box::new(TargetIdentity::from_target(
                        &dbcrust_gui_core::url_builder::Target::Database(
                            dbcrust_gui_core::url_builder::ConnectionSpec::new(
                                dbcrust_gui_core::DatabaseType::SQLite,
                            ),
                        ),
                        None,
                    )),
                    env: None,
                },
            );
        });
        pump_until(&mut rt_mem, |s| !s.conns.is_empty());
        assert!(rt_mem.state.dialog.is_none());
        assert_eq!(
            mem.get_connection_secret(&binding)
                .unwrap()
                .unwrap()
                .secret
                .as_str(),
            "mem-pw"
        );
    }
}
