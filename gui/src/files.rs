//! Where a query tab's text lives: `.sql` files and saved queries. A tab
//! loaded from or saved to one is bound to it, so ⌘S writes there and a dot
//! marks unsaved changes. Reading and writing happen off the UI thread.

use crate::app::App;
use crate::query::SaveTarget;
use crate::settings::Page;
use crate::tabs::TabKind;
use dbcrust_gui_core::TabId;
use dbcrust_gui_core::dbcrust_app::config::{NamedQueriesStorage, NamedQueryScope};
use rune::{FileDialogOptions, Tx};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Files bigger than this are refused (a dump is not a query).
const MAX_SQL_FILE: u64 = 8 * 1024 * 1024;

fn sql_dialog(title: &str, dir: Option<PathBuf>, name: Option<String>) -> FileDialogOptions {
    FileDialogOptions {
        title: title.into(),
        directory: dir,
        file_name: name,
        ..Default::default()
    }
    .filter("SQL", &["sql", "txt"])
}

/// ⌘O: read a `.sql` file into a tab (the front one if it is blank).
pub fn open_sql_file(s: &mut App, tx: &mut Tx) {
    let dir = s.prefs.last_sql_dir.clone();
    tx.open_file(
        sql_dialog("Open SQL file", dir, None),
        |s: &mut App, result, _tx| match result {
            Ok(Some(path)) => load(s, path),
            Ok(None) => {}
            Err(e) => s
                .notices
                .error("Couldn't open the file dialog", e.to_string()),
        },
    );
}

fn load(s: &mut App, path: PathBuf) {
    s.prefs.last_sql_dir = path.parent().map(Path::to_path_buf);
    let read = path.clone();
    s.tasks.blocking(
        move || -> Result<String, String> {
            let len = std::fs::metadata(&read).map_err(|e| e.to_string())?.len();
            if len > MAX_SQL_FILE {
                return Err(format!(
                    "The file is {} MB; DBCrust opens SQL files up to 8 MB.",
                    len / (1024 * 1024)
                ));
            }
            std::fs::read_to_string(&read).map_err(|e| e.to_string())
        },
        move |s, result, _| match result {
            Ok(text) => {
                let title = path
                    .file_stem()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "Query".into());
                let blank_front = s
                    .front_query()
                    .is_some_and(|(_, q)| q.text().trim().is_empty() && q.target.is_none());
                let tab = if blank_front {
                    s.active_tab
                } else {
                    let conn = s.active_conn;
                    crate::tabs::open_query(s, conn, Some(title.clone()), String::new())
                };
                if let Some(q) = s.query_mut(tab) {
                    q.title = title;
                    q.set_text(text.clone());
                    q.target = Some(SaveTarget::File(path.clone()));
                    q.saved_text = Some(text);
                }
            }
            Err(e) => s
                .notices
                .error(format!("Couldn't open {}", path.display()), e),
        },
    );
}

/// ⌘S: write to the tab's file or saved query, or ask where.
pub fn save(s: &mut App, tx: &mut Tx) {
    let tab = s.active_tab;
    // ⌘S in the saved queries manager saves the edited query
    if s.tab(tab)
        .is_some_and(|t| matches!(t.kind, TabKind::Settings))
        && s.settings.page == Page::SavedQueries
    {
        crate::settings::saved_queries::save(s);
        return;
    }
    let Some(q) = s.query(tab) else { return };
    match q.target.clone() {
        Some(SaveTarget::File(path)) => write_file(s, tab, path),
        Some(SaveTarget::Saved { key, name }) => {
            let text = q.text().to_string();
            save_query(s, tab, key, name, text);
        }
        None => save_as(s, tx),
    }
}

/// Saved-query writes run on workers: only the newest text of a query may
/// reach the file, whichever worker runs first.
static QUERY_WRITES: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

fn query_writes() -> std::sync::MutexGuard<'static, BTreeMap<String, u64>> {
    QUERY_WRITES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn save_query(s: &mut App, tab: TabId, key: String, name: String, text: String) {
    let write = {
        let mut latest = query_writes();
        let write = latest.entry(key.clone()).or_default();
        *write += 1;
        *write
    };
    let store = s.store.clone();
    let (stored_key, stored_text) = (key.clone(), text.clone());
    s.tasks.blocking(
        move || {
            // Held across the write, so an older one can't finish last
            let latest = query_writes();
            if latest.get(&stored_key) != Some(&write) {
                return None;
            }
            Some(
                store
                    .save_named_query_by_key(&stored_key, &stored_text)
                    .map_err(|e| e.to_string()),
            )
        },
        move |s, result, _| match result {
            Some(Ok(new_key)) => {
                if let Some(q) = s.query_mut(tab)
                    && matches!(&q.target, Some(SaveTarget::Saved { key: k, .. }) if *k == key)
                {
                    q.saved_text = Some(text);
                    q.target = Some(SaveTarget::Saved {
                        key: new_key,
                        name: name.clone(),
                    });
                }
                crate::settings::storage_changed(s);
                s.notices.success(format!("Saved “{name}”"), None);
            }
            Some(Err(e)) => s.notices.error("Couldn't save the query", e),
            None => {}
        },
    );
}

/// ⇧⌘S: save as a saved query (named, scoped to the engine or global).
pub fn save_as(s: &mut App, _tx: &mut Tx) {
    let tab = s.active_tab;
    let Some(q) = s.query(tab) else { return };
    if q.text().trim().is_empty() {
        s.notices
            .info("Nothing to save", Some("Write a query first.".into()));
        return;
    }
    let engine = crate::query::db_type(s, q);
    crate::dialogs::open_save_query(s, tab, q.title.clone(), engine);
}

/// Save the text as a new saved query named `name`. With a selection, only
/// that is saved and the tab keeps what it was bound to. The write runs on a
/// worker; a name already taken is refused at once.
pub fn save_named(
    s: &mut App,
    tab: TabId,
    name: String,
    scope: NamedQueryScope,
) -> Result<(), String> {
    let Some(q) = s.query(tab) else {
        return Err("The tab is gone".into());
    };
    let selected = q
        .text()
        .get(q.selection())
        .filter(|selection| !selection.trim().is_empty());
    let whole = selected.is_none();
    let text = selected.unwrap_or(q.text()).to_string();
    let key = NamedQueriesStorage::generate_key(name.trim(), &scope);
    if s.store.all_named_queries().iter().any(|q| q.key == key) {
        return Err(format!("A saved query named “{name}” already exists."));
    }
    let store = s.store.clone();
    let (stored_name, stored_text) = (name.clone(), text.clone());
    s.tasks.blocking(
        move || {
            store
                .update_named_query(None, &stored_name, &stored_text, scope, None)
                .map_err(|e| e.to_string())
        },
        move |s, result, _| match result {
            Ok(key) => {
                if whole && let Some(q) = s.query_mut(tab) {
                    q.title = name.clone();
                    q.target = Some(SaveTarget::Saved {
                        key,
                        name: name.clone(),
                    });
                    q.saved_text = Some(text);
                }
                crate::settings::storage_changed(s);
                s.notices.success(
                    format!("Saved “{name}”"),
                    Some("It is listed under Saved queries.".into()),
                );
            }
            Err(e) => s.notices.error(format!("Couldn't save “{name}”"), e),
        },
    );
    Ok(())
}

/// "Save to a .sql file…": always asks for a path.
pub fn save_to_file(s: &mut App, tab: TabId, tx: &mut Tx) {
    let Some(q) = s.query(tab) else { return };
    let name = format!("{}.sql", q.title.replace(['/', '\\'], "-"));
    let dir = s.prefs.last_sql_dir.clone();
    tx.save_file(
        sql_dialog("Save SQL file", dir, Some(name)),
        move |s: &mut App, result, _tx| match result {
            Ok(Some(path)) => {
                s.prefs.last_sql_dir = path.parent().map(Path::to_path_buf);
                write_file(s, tab, path)
            }
            Ok(None) => {}
            Err(e) => s
                .notices
                .error("Couldn't open the save dialog", e.to_string()),
        },
    );
}

fn write_file(s: &mut App, tab: TabId, path: PathBuf) {
    let Some(q) = s.query(tab) else { return };
    let text = q.text().to_string();
    let written = text.clone();
    let target = path.clone();
    s.tasks.blocking(
        move || std::fs::write(&target, written.as_bytes()).map_err(|e| e.to_string()),
        move |s, result, _| match result {
            Ok(()) => {
                if let Some(q) = s.query_mut(tab) {
                    q.target = Some(SaveTarget::File(path.clone()));
                    q.saved_text = Some(text);
                    if q.title.starts_with("Query ") {
                        if let Some(stem) = path.file_stem() {
                            q.title = stem.to_string_lossy().to_string();
                        }
                    }
                }
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                s.notices.success(format!("Saved {name}"), None);
            }
            Err(e) => s
                .notices
                .error(format!("Couldn't write {}", path.display()), e),
        },
    );
}

/// A saved query picked from the toolbar: load it into a blank editor (and
/// bind the tab to it), or insert it at the caret.
pub fn apply_named_query(s: &mut App, tab: TabId, name: &str, sql: &str) {
    let key = s
        .store
        .all_named_queries()
        .iter()
        .find(|q| q.name == name && q.query == sql)
        .map(|q| q.key.clone());
    let Some(q) = s.query_mut(tab) else { return };
    if q.text().trim().is_empty() {
        q.set_text(sql.to_string());
        q.title = name.to_string();
        if let Some(key) = key {
            q.target = Some(SaveTarget::Saved {
                key,
                name: name.to_string(),
            });
            q.saved_text = Some(sql.to_string());
        }
    } else {
        q.editor.insert(&format!("{sql}\n"));
    }
}

/// Show a file in the system file manager.
pub fn reveal(s: &mut App, path: &Path) {
    let target = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent().map(Path::to_path_buf).unwrap_or_default()
    };
    let result = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
            .arg("-R")
            .arg(&target)
            .spawn()
    } else if cfg!(target_os = "windows") {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", target.display()))
            .spawn()
    } else {
        let dir = if target.is_dir() {
            target.clone()
        } else {
            target.parent().map(Path::to_path_buf).unwrap_or_default()
        };
        std::process::Command::new("xdg-open").arg(dir).spawn()
    };
    if let Err(e) = result {
        s.notices.error("Couldn't show the file", e.to_string());
    }
}

/// Open a file with the system's default app (an editor for config.toml).
pub fn open_with_system(s: &mut App, path: &Path) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    if let Err(e) = std::process::Command::new(opener).arg(path).spawn() {
        s.notices.error("Couldn't open the file", e.to_string());
    }
}
