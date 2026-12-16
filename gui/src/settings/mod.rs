//! Settings: one tab, pages on the left. Every field of DBCrust's config
//! schema (`dbcrust_app::config_editor::schema()`) lands on exactly one
//! page with the control its kind calls for; desktop-only preferences live
//! beside them. An edit applies at once in memory (the next connection sees
//! it); `config.toml` is written shortly after, one save at a time.

pub mod saved_queries;
pub mod tunnels;

use crate::app::App;
use crate::icons;
use crate::tabs::TabKind;
use crate::tray::model::Wording;
use crate::widgets;
use crate::writes::Written;
use dbcrust_gui_core::dbcrust_app::config::Config;
use dbcrust_gui_core::dbcrust_app::config_editor::{self, ConfigSection, FieldKind, FieldSpec};
use dbcrust_gui_core::gui_state::{GuiState, StatementSeparators, ThemeModeSetting};
use dbcrust_gui_core::store::VaultCache;
use rune::{Cursor, Cx, El, ScrollSpec, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Kit, SegmentedControl, Select, Switch, TextInput,
};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use strum::{EnumIter, IntoEnumIterator};

const SAVE_DELAY: Duration = Duration::from_millis(400);

const THEME_MODES: [&str; 3] = ["System", "Light", "Dark"];
const SEPARATORS: [&str; 2] = ["; and blank lines", "; only"];

/// A segmented choice as wide as its longest label, so none is ever cut short.
fn segments(labels: &[&str], current: usize) -> SegmentedControl {
    SegmentedControl::new(labels, Some(current)).fit()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, Default)]
pub enum Page {
    #[default]
    General,
    Appearance,
    Queries,
    SavedQueries,
    Connections,
    SshTunnels,
    Vault,
    ResultsDisplay,
    Ai,
    Terminal,
    Logging,
    Files,
}

impl Page {
    pub fn label(self) -> &'static str {
        match self {
            Page::General => "General",
            Page::Appearance => "Appearance",
            Page::Queries => "Queries",
            Page::SavedQueries => "Saved queries",
            Page::Connections => "Connections",
            Page::SshTunnels => "SSH tunnels",
            Page::Vault => "Vault",
            Page::ResultsDisplay => "Results display",
            Page::Ai => "AI assistant",
            Page::Terminal => "Terminal (CLI)",
            Page::Logging => "Logging",
            Page::Files => "Files",
        }
    }

    fn icon(self) -> &'static rune::Icon {
        match self {
            Page::General => &icons::SETTINGS,
            Page::Appearance => &icons::SUN,
            Page::Queries => &icons::TERMINAL,
            Page::SavedQueries => &icons::BOOKMARK,
            Page::Connections => &icons::PLUG,
            Page::SshTunnels => &icons::SERVER,
            Page::Vault => &icons::KEY,
            Page::ResultsDisplay => &icons::TABLE,
            Page::Ai => &icons::SPARKLES,
            Page::Terminal => &icons::KEYBOARD,
            Page::Logging => &icons::FILE_TEXT,
            Page::Files => &icons::FOLDER,
        }
    }

    fn description(self) -> &'static str {
        match self {
            Page::General => "Closing the window and starting up.",
            Page::Appearance => "Light or dark, and the size of the SQL editor.",
            Page::Queries => "How statements run and how the editor splits them.",
            Page::SavedQueries => {
                "SQL you run often, with $1, $2 parameters — shared with the command line."
            }
            Page::Connections => "Safety defaults and the recent list.",
            Page::SshTunnels => {
                "Reach databases through a bastion host: a host pattern and the SSH server to go through."
            }
            Page::Vault => "HashiCorp Vault dynamic credentials.",
            Page::ResultsDisplay => {
                "How the command line shows vectors, JSON and other complex values."
            }
            Page::Ai => "The command line's AI assistant. The desktop app does not use it yet.",
            Page::Terminal => "These settings apply to the dbcrust command line only.",
            Page::Logging => "Where DBCrust writes its log. Changes take effect next session.",
            Page::Files => "Where DBCrust keeps its settings and data.",
        }
    }
}

/// The page a schema field belongs to.
pub fn page_for(spec: &FieldSpec) -> Page {
    match spec.path {
        "default_limit" | "query_timeout_seconds" | "metadata_timeout_seconds" => Page::Queries,
        "read_only_default" | "max_recent_connections" => Page::Connections,
        _ => match spec.section {
            ConfigSection::Vault => Page::Vault,
            ConfigSection::VectorDisplay | ConfigSection::ComplexDisplay => Page::ResultsDisplay,
            ConfigSection::Ai => Page::Ai,
            ConfigSection::Logging => Page::Logging,
            ConfigSection::Display
            | ConfigSection::Pager
            | ConfigSection::Features
            | ConfigSection::Timeouts
            | ConfigSection::History
            | ConfigSection::Secrets
            | ConfigSection::SshTunnelPatterns => Page::Terminal,
        },
    }
}

#[derive(Default)]
pub struct SettingsState {
    pub page: Page,
    /// A copy of the config the controls read (never the store lock).
    pub config: Option<Config>,
    /// Text being typed into text and number fields, by schema path.
    pub edits: HashMap<&'static str, TextEdit>,
    pub errors: HashMap<&'static str, String>,
    pub open_select: Option<&'static str>,
    pub save_due: Option<Instant>,
    pub saving: bool,
    pub vault_cache: Option<VaultCache>,
    pub config_dir: Option<std::path::PathBuf>,
    pub secret_status: Option<dbcrust_gui_core::dbcrust_secrets::BackendStatus>,
    pub saved: saved_queries::Manager,
    pub tunnels: tunnels::Tunnels,
    pub last_autosave: f64,
}

pub fn select(s: &mut App, page: Page) {
    s.settings.page = page;
    if page == Page::SavedQueries {
        saved_queries::ensure(s);
    }
}

/// Copy the store's config for the controls (and the Vault cache, off the
/// UI thread).
pub fn ensure_loaded(s: &mut App) {
    if s.settings.config.is_none() {
        s.settings.config = s.store.try_read(Config::clone);
    }
    if s.settings.vault_cache.is_none() && !s.demo {
        let secret_store = crate::secrets::active_store(s);
        s.tasks.blocking(
            move || {
                (
                    dbcrust_gui_core::ConfigStore::vault_cache(),
                    Config::get_config_directory().ok(),
                    secret_store.status().backend,
                )
            },
            |s, (cache, dir, secret_status), _| {
                s.settings.vault_cache = Some(cache);
                s.settings.config_dir = dir;
                s.settings.secret_status = Some(secret_status);
            },
        );
    }
}

/// Saved queries, sessions or recents changed elsewhere.
pub fn storage_changed(s: &mut App) {
    saved_queries::refresh(s);
    crate::home::reload_from_store(s);
}

fn spec_value(s: &App, spec: &FieldSpec) -> String {
    s.settings
        .config
        .as_ref()
        .map(|c| (spec.get)(c))
        .unwrap_or_default()
}

/// Set `path` to `value`: in memory now, written soon.
pub fn set(s: &mut App, path: &'static str, value: &str) {
    // Reapplied from the store: the controls' copy may not be loaded yet
    let result = s.store.try_update_settings(|c| {
        config_editor::apply_value(c, path, value)
            .map(|_| config_editor::reapply_runtime_setting(c, path))
    });
    match result {
        Ok(()) => {
            s.settings.errors.remove(path);
            if let Some(c) = s.settings.config.as_mut() {
                let _ = config_editor::apply_value(c, path, value);
            }
            s.settings.save_due = Some(Instant::now() + SAVE_DELAY);
        }
        Err(e) => {
            s.settings.errors.insert(path, e);
        }
    }
}

/// From `poll`: write `config.toml` when an edit burst is over.
pub fn tick(s: &mut App, _clock: f64, tx: &mut Tx) -> bool {
    // The store was busy when the page opened: the controls are still empty
    let open = |s: &App| s.tabs.iter().any(|t| matches!(t.kind, TabKind::Settings));
    if s.settings.config.is_none() && open(s) {
        ensure_loaded(s);
        if s.settings.config.is_none() {
            tx.wake_after(Duration::from_millis(50));
        } else {
            return true;
        }
    }
    let Some(due) = s.settings.save_due else {
        return false;
    };
    if s.settings.saving {
        return false;
    }
    let now = Instant::now();
    if now < due {
        tx.wake_after(due - now);
        return false;
    }
    s.settings.save_due = None;
    if s.demo {
        return false;
    }
    s.settings.saving = true;
    let store = s.store.clone();
    s.tasks.blocking(
        move || store.save_unsaved_settings().map_err(|e| e.to_string()),
        |s, result, _| {
            s.settings.saving = false;
            if let Err(e) = result {
                s.notices.error("Couldn't save settings", e);
                s.settings.save_due = Some(Instant::now() + Duration::from_secs(3));
            }
            if s.store.has_unsaved_settings() && s.settings.save_due.is_none() {
                s.settings.save_due = Some(Instant::now() + SAVE_DELAY);
            }
        },
    );
    false
}

fn label_of(spec: &FieldSpec) -> String {
    let curated = match spec.path {
        "default_limit" => Some("Default row limit"),
        "query_timeout_seconds" => Some("Query timeout"),
        "metadata_timeout_seconds" => Some("Schema timeout"),
        "read_only_default" => Some("Open connections read-only"),
        "max_recent_connections" => Some("Recent connections"),
        _ => None,
    };
    curated
        .map(str::to_string)
        .unwrap_or_else(|| spec.label.to_string())
}

fn row_frame(
    k: &Kit,
    label: String,
    help: &str,
    control: El,
    error: Option<&String>,
    next_session: bool,
) -> El {
    let c = &k.c;
    let mut left = col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(3.0)
        .child(text(label).font(k.ty.ui_medium).color(c.text_base));
    let mut help = help.to_string();
    if next_session {
        help.push_str(" Takes effect next session.");
    }
    if !help.trim().is_empty() {
        left = left.child(text(help).font(k.ty.text_small).color(c.text_muted).wrap());
    }
    if let Some(e) = error {
        left = left.child(
            text(e.clone())
                .font(k.ty.text_small)
                .color(c.danger.fg)
                .wrap(),
        );
    }
    row()
        .w_full()
        .min_h(56.0)
        .px(16.0)
        .py(12.0)
        .gap(24.0)
        .center_y()
        .child(left)
        .child(control)
}

fn field_control(s: &App, spec: &'static FieldSpec, k: &Kit, layer: &mut Vec<El>) -> El {
    let path = spec.path;
    let value = spec_value(s, spec);
    match spec.kind {
        FieldKind::Bool => Switch::new(value == "true")
            .label(spec.label)
            .hide_label()
            .on_toggle(move |s: &mut App| {
                let on = s
                    .settings
                    .config
                    .as_ref()
                    .and_then(|c| config_editor::find_spec(path).map(|sp| (sp.get)(c)))
                    == Some("true".into());
                set(s, path, if on { "false" } else { "true" });
            })
            .build(k),
        FieldKind::Enum(options) => {
            let pretty: Vec<String> = options.iter().map(|o| o.replace('_', " ")).collect();
            let current = value.replace('_', " ");
            Select::new(format!("set-{path}"), &pretty)
                .appearance(rune_kit::SelectAppearance::Field)
                .current(Some(&current))
                .width(200.0)
                .open(s.settings.open_select == Some(path))
                .on_toggle(move |s: &mut App| {
                    s.settings.open_select = if s.settings.open_select == Some(path) {
                        None
                    } else {
                        Some(path)
                    }
                })
                .on_close(|s: &mut App| s.settings.open_select = None)
                .on_choose(move |s: &mut App, v: &str, _tx: &mut Tx| {
                    s.settings.open_select = None;
                    set(s, path, &v.replace(' ', "_"));
                })
                .build(k, layer)
        }
        _ => {
            let edit = s
                .settings
                .edits
                .get(path)
                .cloned()
                .unwrap_or_else(|| TextEdit::new(value.clone()));
            let numeric = matches!(spec.kind, FieldKind::UInt { .. } | FieldKind::Float { .. });
            let mut input = TextInput::new(&edit)
                .width(None)
                .label(spec.label)
                .width(Some(if numeric { 120.0 } else { 260.0 }))
                .invalid(s.settings.errors.contains_key(path))
                .on_edit(move |s: &mut App| field_edit(s, path))
                .on_change(move |s: &mut App, _tx: &mut Tx| {
                    let text = s
                        .settings
                        .edits
                        .get(path)
                        .map(|e| e.text.clone())
                        .unwrap_or_default();
                    set(s, path, &text);
                });
            if spec.sensitive {
                input = input.secure();
            }
            input.build(k)
        }
    }
}

fn field_edit<'a>(s: &'a mut App, path: &'static str) -> &'a mut TextEdit {
    let value = s
        .settings
        .config
        .as_ref()
        .and_then(|c| config_editor::find_spec(path).map(|sp| (sp.get)(c)))
        .unwrap_or_default();
    s.settings
        .edits
        .entry(path)
        .or_insert_with(|| TextEdit::new(value))
}

fn card(k: &Kit, title: Option<&str>, rows: Vec<El>) -> El {
    let c = &k.c;
    let mut body = col()
        .w_full()
        .radius(10.0)
        .fill(c.layer_01)
        .border(1.0, c.border_weak)
        .clip_rounded(10.0);
    let n = rows.len();
    for (i, r) in rows.into_iter().enumerate() {
        body = body.child(r);
        if i + 1 < n {
            body = body.child(el().h(1.0).w_full().fill(c.border_weak).ml(16.0));
        }
    }
    let mut column = col().w_full().gap(8.0);
    if let Some(t) = title {
        column = column.child(
            text(t.to_string())
                .font(k.ty.text_small_medium)
                .color(c.text_muted)
                .px(4.0),
        );
    }
    column.child(body)
}

fn schema_rows(s: &App, page: Page, k: &Kit, layer: &mut Vec<El>) -> Vec<(ConfigSection, El)> {
    config_editor::schema()
        .iter()
        .filter(|spec| page_for(spec) == page)
        .map(|spec| {
            let control = field_control(s, spec, k, layer);
            let error = s.settings.errors.get(spec.path);
            (
                spec.section,
                row_frame(
                    k,
                    label_of(spec),
                    spec.help,
                    control,
                    error,
                    config_editor::takes_effect_next_session(spec.path),
                ),
            )
        })
        .collect()
}

fn section_title(page: Page, section: ConfigSection) -> &'static str {
    match section {
        _ if page == Page::Queries => "Execution",
        _ if page == Page::Connections => "Safety",
        ConfigSection::Display => "Display",
        ConfigSection::Vault => "Vault",
        ConfigSection::ComplexDisplay => "JSON, arrays and other complex values",
        ConfigSection::VectorDisplay => "Vectors",
        other => other.label(),
    }
}

/// Schema fields grouped into one card per config section.
fn schema_cards(s: &App, page: Page, k: &Kit, layer: &mut Vec<El>) -> Vec<El> {
    let mut groups: Vec<(&'static str, Vec<El>)> = Vec::new();
    for (section, r) in schema_rows(s, page, k, layer) {
        let section = section_title(page, section);
        match groups.iter_mut().find(|(sec, _)| *sec == section) {
            Some((_, rows)) => rows.push(r),
            None => groups.push((section, vec![r])),
        }
    }
    let single = groups.len() == 1 && !matches!(page, Page::Queries | Page::Connections);
    groups
        .into_iter()
        .map(|(section, rows)| card(k, (!single).then_some(section), rows))
        .collect()
}

fn prefs_change(s: &mut App, f: impl FnOnce(&mut GuiState)) {
    s.prefs.change(f);
}

/// "Keep running" and, on macOS, the Dock icon.
fn window_rows(s: &App, k: &Kit) -> Vec<El> {
    let on = s.prefs.state.keep_running_in_tray;
    let ready = s.tray.ready();
    let wording = Wording::current(s.prefs.state.hide_dock_icon_when_closed);
    let area = wording.area;
    let failed = s.tray.error.as_ref().filter(|_| on);
    let help = if !on {
        "Closing the window quits DBCrust.".to_string()
    } else if let Some(e) = failed {
        format!("DBCrust couldn't create its {area} icon ({e}). Closing the window quits.")
    } else if !ready {
        "No system tray is showing the icon (GNOME needs the AppIndicator extension). Until one does, closing the window quits.".to_string()
    } else {
        format!(
            "Closing the window hides it instead of quitting. Connections and queries stay active. {}; {} quits.",
            wording.reopen, wording.quit_shortcut
        )
    };
    let switch = Switch::new(on)
        .label("Keep running")
        .hide_label()
        .on_toggle(|s: &mut App| {
            prefs_change(s, |g| g.keep_running_in_tray = !g.keep_running_in_tray);
            if s.prefs.state.keep_running_in_tray {
                crate::tray::install(s);
            } else {
                crate::tray::uninstall(s);
            }
        })
        .build(k);
    let control = if failed.is_some() {
        row()
            .gap(12.0)
            .center_y()
            .child(
                Button::new("Try again")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Small)
                    .on_press(|s: &mut App| crate::tray::install(s))
                    .build(k),
            )
            .child(switch)
    } else {
        switch
    };
    let mut rows = vec![row_frame(
        k,
        format!("Keep running in the {area}"),
        &help,
        control,
        None,
        false,
    )];
    if cfg!(target_os = "macos") {
        rows.push(row_frame(
            k,
            "Hide the Dock icon while the window is closed".into(),
            "The menu bar icon stays as the way back.",
            Switch::new(s.prefs.state.hide_dock_icon_when_closed)
                .label("Hide the Dock icon")
                .hide_label()
                .disabled(!(on && ready))
                .on_toggle(|s: &mut App| {
                    prefs_change(s, |g| {
                        g.hide_dock_icon_when_closed = !g.hide_dock_icon_when_closed
                    })
                })
                .build(k),
            None,
            false,
        ));
    }
    rows
}

fn page_body(s: &App, k: &Kit, cx: &mut Cx<App>, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let page = s.settings.page;
    let mut items: Vec<El> = Vec::new();
    match page {
        Page::General => {
            if crate::tray::supported() {
                items.push(card(k, Some("Window"), window_rows(s, k)));
            }
            items.push(card(
                k,
                Some("Startup"),
                vec![row_frame(
                    k,
                    "Reopen unsaved queries at launch".into(),
                    "Query tabs that were open when DBCrust quit come back, with their text. When off, query text is not saved to disk.",
                    Switch::new(s.prefs.state.restore_drafts)
                        .label("Reopen unsaved queries")
                        .hide_label()
                        .on_toggle(|s: &mut App| prefs_change(s, |g| g.restore_drafts = !g.restore_drafts))
                        .build(k),
                    None,
                    false,
                )],
            ));
        }
        Page::Appearance => {
            let current = match s.prefs.state.theme_mode {
                ThemeModeSetting::System => 0,
                ThemeModeSetting::Light => 1,
                ThemeModeSetting::Dark => 2,
            };
            let size = GuiState::clamp_editor_font_size(s.prefs.state.editor_font_size);
            let stepper = row()
                .gap(6.0)
                .center_y()
                .child(widgets::icon_button(
                    k,
                    &icons::ARROW_DOWN,
                    "Smaller",
                    |s: &mut App, _| {
                        prefs_change(s, |g| {
                            g.editor_font_size =
                                GuiState::clamp_editor_font_size(g.editor_font_size - 1.0)
                        })
                    },
                ))
                .child(
                    text(format!("{size:.0} px"))
                        .font(rune::TextStyle {
                            size: 13.0,
                            ..k.ty.mono
                        })
                        .color(c.text_base)
                        .w(48.0)
                        .align(rune::Align::Center),
                )
                .child(widgets::icon_button(
                    k,
                    &icons::ARROW_UP,
                    "Larger",
                    |s: &mut App, _| {
                        prefs_change(s, |g| {
                            g.editor_font_size =
                                GuiState::clamp_editor_font_size(g.editor_font_size + 1.0)
                        })
                    },
                ));
            items.push(card(
                k,
                Some("Theme"),
                vec![
                    row_frame(
                        k,
                        "Mode".into(),
                        "System follows your OS appearance.",
                        segments(&THEME_MODES, current)
                            .label("Theme mode")
                            .on_pick(|s: &mut App, i, tx: &mut Tx| {
                                let mode = [
                                    ThemeModeSetting::System,
                                    ThemeModeSetting::Light,
                                    ThemeModeSetting::Dark,
                                ][i.min(2)];
                                tx.color_motion(rune::Spring::NONE);
                                prefs_change(s, |g| g.theme_mode = mode);
                            })
                            .build(k),
                        None,
                        false,
                    ),
                    row_frame(
                        k,
                        "Editor font size".into(),
                        "The size of SQL in the editor.",
                        stepper,
                        None,
                        false,
                    ),
                ],
            ));
        }
        Page::Queries => {
            let mut cards = schema_cards(s, page, k, layer);
            let current = match s.prefs.state.statement_separators {
                StatementSeparators::SemicolonsAndBlankLines => 0,
                StatementSeparators::SemicolonsOnly => 1,
            };
            cards.push(card(
                k,
                Some("Editor"),
                vec![row_frame(
                    k,
                    "Statement separators".into(),
                    "Run statement executes the statement under the cursor: a blank line between two SELECT queries can end one, or only a semicolon.",
                    segments(&SEPARATORS, current)
                        .label("Statement separators")
                        .on_pick(|s: &mut App, i, _tx: &mut Tx| {
                            let v = if i == 0 { StatementSeparators::SemicolonsAndBlankLines } else { StatementSeparators::SemicolonsOnly };
                            prefs_change(s, |g| g.statement_separators = v);
                        })
                        .build(k),
                    None,
                    false,
                )],
            ));
            items.extend(cards);
        }
        Page::SavedQueries => items.push(saved_queries::view(s, k, cx, layer)),
        Page::SshTunnels => items.push(tunnels::view(s, k, layer)),
        Page::Connections => {
            items.extend(schema_cards(s, page, k, layer));
            items.push(secret_store_card(s, k));
            let n = s.home.recents.len();
            items.push(card(
                k,
                Some("Recent connections"),
                vec![row_frame(
                    k,
                    format!("{n} recent connections stored"),
                    "Saved connections stay on the Connections page.",
                    Button::new("Clear recent connections…")
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Small)
                        .disabled(n == 0)
                        .on_press(|s: &mut App| confirm_clear_recents(s))
                        .build(k),
                    None,
                    false,
                )],
            ));
        }
        Page::Vault => {
            items.extend(schema_cards(s, page, k, layer));
            items.push(vault_cache(s, k));
        }
        Page::ResultsDisplay | Page::Ai | Page::Terminal | Page::Logging => {
            items.extend(schema_cards(s, page, k, layer))
        }
        Page::Files => items.push(files(s, k)),
    }
    let mut column = col().w_full().max_w(780.0).gap(18.0).child(
        col()
            .gap(4.0)
            .child(
                text(page.label())
                    .font(crate::theme::ty::PAGE_TITLE)
                    .color(c.text_base),
            )
            .child(
                text(page.description())
                    .font(k.ty.ui)
                    .color(c.text_muted)
                    .wrap(),
            ),
    );
    for i in items {
        column = column.child(i);
    }
    column
}

fn secret_store_card(s: &App, k: &Kit) -> El {
    use dbcrust_gui_core::dbcrust_secrets::{BackendKind, BackendState};
    let row_el = match &s.settings.secret_status {
        None => row_frame(
            k,
            "Secret store".into(),
            "Checking secret storage…",
            el(),
            None,
            false,
        ),
        Some(status) => {
            let (title, control) = match (status.kind, status.state) {
                (BackendKind::EncryptedFile, BackendState::Locked) => (
                    "Encrypted file · locked".to_string(),
                    Button::new("Unlock…")
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Small)
                        .icon(&icons::KEY)
                        .on_press(|s: &mut App| {
                            crate::secrets::open_manual(s, crate::secrets::Mode::Unlock)
                        })
                        .build(k),
                ),
                (BackendKind::EncryptedFile, BackendState::Empty) => (
                    "Encrypted file · no passphrase set".to_string(),
                    Button::new("Set passphrase…")
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Small)
                        .icon(&icons::KEY)
                        .on_press(|s: &mut App| {
                            crate::secrets::open_manual(s, crate::secrets::Mode::Create)
                        })
                        .build(k),
                ),
                (BackendKind::EncryptedFile, BackendState::Ready) => (
                    "Encrypted file · unlocked for this session".to_string(),
                    Button::new("Lock")
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Small)
                        .icon(&icons::LOCK)
                        .on_press(|s: &mut App| crate::secrets::lock_store(s))
                        .build(k),
                ),
                (BackendKind::Keychain, BackendState::Ready) => {
                    ("OS keychain · ready".to_string(), el())
                }
                (kind, state) => (format!("{} · {state:?}", kind.label()), el()),
            };
            row_frame(k, title, &status.detail, control, None, false)
        }
    };
    card(k, Some("Secret store"), vec![row_el])
}

fn vault_cache(s: &App, k: &Kit) -> El {
    let c = &k.c;
    let rows: Vec<El> = match &s.settings.vault_cache {
        None => vec![row().px(16.0).py(14.0).child(text("Reading the credential cache…").font(k.ty.text_small).color(c.text_muted))],
        Some(VaultCache::Locked) => vec![row().px(16.0).py(14.0).child(
            text("The cache is encrypted and no Vault token is available to read it. Connect with Vault, then come back to see what it holds.").font(k.ty.text_small).color(c.text_muted).wrap(),
        )],
        Some(VaultCache::Entries(e)) if e.is_empty() => vec![row().px(16.0).py(14.0).child(text("No cached credentials. Vault connections cache theirs here until they expire.").font(k.ty.text_small).color(c.text_muted).wrap())],
        Some(VaultCache::Entries(entries)) => {
            let now = chrono::Utc::now();
            let mut v: Vec<El> = entries
                .iter()
                .map(|e| {
                    row()
                        .w_full()
                        .h(48.0)
                        .px(16.0)
                        .gap(10.0)
                        .center_y()
                        .child(icon(&icons::KEY, 14.0).color(c.icon_muted))
                        .child(col().grow(1.0).child(text(format!("{}/{}", e.mount, e.database)).font(k.ty.ui_medium).color(c.text_base)).child(text(format!("role {}", e.role)).font(k.ty.text_small).color(c.text_faint)))
                        .child(text(e.expiry_label(now)).font(k.ty.text_small).color(if e.is_expired(now) { c.warning.fg } else { c.text_muted }))
                })
                .collect();
            v.push(row().px(16.0).py(10.0).child(Button::new("Clear cached credentials…").variant(ButtonVariant::Outline).control_size(ControlSize::Small).on_press(|s: &mut App| confirm_clear_vault(s)).build(k)));
            v
        }
    };
    card(k, Some("Cached credentials"), rows)
}

fn files(s: &App, k: &Kit) -> El {
    let c = &k.c;
    let dir = s.settings.config_dir.clone();
    let mut rows: Vec<El> = Vec::new();
    let file_row = |name: &str, path: Option<std::path::PathBuf>| {
        let shown = path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "—".into());
        let (p1, p2) = (path.clone(), path.clone());
        row()
            .w_full()
            .min_h(48.0)
            .px(16.0)
            .py(8.0)
            .gap(10.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .child(
                        text(name.to_string())
                            .font(k.ty.ui_medium)
                            .color(c.text_base),
                    )
                    .child(
                        text(shown)
                            .font(rune::TextStyle {
                                size: 11.5,
                                ..k.ty.mono
                            })
                            .color(c.text_faint)
                            .truncate(),
                    ),
            )
            .child(widgets::icon_button(
                k,
                &icons::COPY,
                "Copy path",
                move |s: &mut App, tx: &mut Tx| {
                    if let Some(p) = &p1 {
                        tx.copy(p.display().to_string());
                        s.notices.copied("Copied the path");
                    }
                },
            ))
            .child(widgets::icon_button(
                k,
                &icons::FOLDER_OPEN,
                "Show in folder",
                move |s: &mut App, _| {
                    if let Some(p) = &p2 {
                        crate::files::reveal(s, p);
                    }
                },
            ))
    };
    rows.push(file_row("Config directory", dir.clone()));
    for f in [
        "config.toml",
        "sessions.toml",
        "named_queries.toml",
        "recent.toml",
        "gui_state.toml",
    ] {
        rows.push(file_row(f, dir.as_ref().map(|d| d.join(f))));
    }
    let config_path = dir.as_ref().map(|d| d.join("config.toml"));
    let edits = vec![
        row_frame(
            k,
            "Reload from disk".into(),
            "Read the files again, after editing them in another program or with the command line.",
            Button::new("Reload")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .icon(&icons::REFRESH)
                .on_press(|s: &mut App| reload(s))
                .build(k),
            None,
            false,
        ),
        row_frame(
            k,
            "Open config.toml".into(),
            "In the system's editor for .toml files.",
            Button::new("Open")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .icon(&icons::EXTERNAL)
                .on_press(move |s: &mut App| {
                    if let Some(p) = &config_path {
                        crate::files::open_with_system(s, p);
                    }
                })
                .build(k),
            None,
            false,
        ),
    ];
    let about = vec![row_frame(
        k,
        format!("DBCrust {}", env!("CARGO_PKG_VERSION")),
        "MIT license · Built with Rune",
        row()
            .gap(6.0)
            .child(
                Button::new("Documentation")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .icon(&icons::BOOK)
                    .on_press(|_: &mut App, tx: &mut Tx| {
                        let _ = tx.open_url(crate::lifecycle::DOCS_URL);
                    })
                    .build(k),
            )
            .child(
                Button::new("About…")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(|s: &mut App| s.dialog = Some(crate::dialogs::Dialog::About))
                    .build(k),
            ),
        None,
        false,
    )];
    col()
        .w_full()
        .gap(18.0)
        .child(card(k, Some("Storage"), rows))
        .child(card(k, Some("Edits outside the app"), edits))
        .child(card(k, Some("About"), about))
}

fn reload(s: &mut App) {
    if s.store.has_unsaved_settings() {
        s.notices.info("Nothing reloaded", Some("A change made here is not saved yet, so nothing was reloaded. Try again in a moment.".into()));
        return;
    }
    let store = s.store.clone();
    s.tasks.blocking(
        move || {
            let ok = store.reload();
            (ok, store.snapshot())
        },
        |s, (ok, snapshot), _| {
            if ok {
                config_editor::reapply_runtime_settings(&snapshot);
                s.settings.config = Some(snapshot);
                s.settings.edits.clear();
                storage_changed(s);
                s.notices.success("Reloaded from disk", Some("Settings, saved queries and connections were reloaded.".into()));
            } else {
                s.notices.info("Nothing reloaded", Some("A change made here is not saved yet, so nothing was reloaded. Try again in a moment.".into()));
            }
        },
    );
}

fn confirm_clear_recents(s: &mut App) {
    s.dialog = Some(crate::dialogs::Dialog::Confirm(crate::dialogs::Confirm {
        title: "Clear recent connections?".into(),
        body: "Every entry in Recent is removed. Saved connections stay on the Connections page."
            .into(),
        confirm: "Clear recent connections".into(),
        danger: true,
        action: crate::dialogs::ConfirmAction::ClearRecents,
    }));
}

fn confirm_clear_vault(s: &mut App) {
    s.dialog = Some(crate::dialogs::Dialog::Confirm(crate::dialogs::Confirm {
        title: "Clear cached Vault credentials?".into(),
        body: "The encrypted cache is deleted from this computer. The next Vault connection asks Vault for new credentials.".into(),
        confirm: "Clear cached credentials".into(),
        danger: true,
        action: crate::dialogs::ConfirmAction::ClearVaultCache,
    }));
}

pub fn clear_recents(s: &mut App) {
    let store = s.store.clone();
    let pending = s.writes.pending();
    s.tasks.blocking(
        move || {
            pending.run("Couldn't clear recent connections", || {
                store.clear_recent_connections().map_err(|e| e.to_string())
            })
        },
        |s, written, _| match written {
            Written::Done(()) => {
                crate::home::reload_from_store(s);
                s.notices.success("Cleared recent connections", None);
            }
            Written::Failed { number, error } => {
                s.notices.error("Couldn't clear recent connections", error);
                s.writes.told(number);
            }
            Written::Superseded => {}
        },
    );
}

pub fn clear_vault_cache(s: &mut App) {
    let store = s.store.clone();
    s.tasks.blocking(
        move || store.clear_vault_credentials().map_err(|e| e.to_string()),
        |s, r, _| match r {
            Ok(()) => {
                s.settings.vault_cache = Some(VaultCache::Entries(Vec::new()));
                s.notices.success("Cleared cached Vault credentials", None);
            }
            Err(e) => s.notices.error("Couldn't clear the Vault cache", e),
        },
    );
}

pub fn view(s: &App, k: &Kit, cx: &mut Cx<App>, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let mut nav = col()
        .key("settings-nav")
        .w(210.0)
        .h_full()
        .px(10.0)
        .py(14.0)
        .gap(1.0);
    for page in Page::iter() {
        let active = s.settings.page == page;
        let mut r = row()
            .key(format!("page-{}", page.label()))
            .role("tab")
            .checked(active)
            .w_full()
            .h(32.0)
            .px(10.0)
            .gap(9.0)
            .radius(7.0)
            .center_y()
            .cursor(Cursor::Pointer)
            .child(icon(page.icon(), 14.0).color(if active { c.icon_base } else { c.icon_muted }))
            .child(
                text(page.label())
                    .font(if active { k.ty.ui_medium } else { k.ty.ui })
                    .color(if active { c.text_base } else { c.text_muted }),
            )
            .on_press(move |s: &mut App| select(s, page));
        r = if active {
            r.fill(c.layer_02)
        } else {
            r.hover(c.hover)
        };
        nav = nav.child(r);
    }
    let body = page_body(s, k, cx, layer);
    let content: El = if s.settings.page == Page::SavedQueries {
        col()
            .w_full()
            .h_full()
            .px(28.0)
            .pt(24.0)
            .pb(20.0)
            .items_center()
            .child(body.h_full())
    } else {
        col()
            .w_full()
            .h_full()
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(
                col()
                    .w_full()
                    .px(28.0)
                    .pt(24.0)
                    .pb(40.0)
                    .items_center()
                    .child(body),
            )
    };
    row()
        .key("settings")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(nav)
        .child(el().w(1.0).h_full().fill(c.border_weak))
        .child(col().grow(1.0).min_w(0.0).h_full().child(content))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::theme(&super::THEME_MODES)]
    #[case::separators(&super::SEPARATORS)]
    fn segmented_labels_read_whole(#[case] labels: &[&str]) {
        for dark in [false, true] {
            assert!(super::segments(labels, 0).labels_fit(crate::theme::kit(dark)));
        }
    }

    #[test]
    fn every_schema_field_is_on_one_page() {
        for spec in config_editor::schema() {
            let _ = page_for(spec);
        }
    }
}
