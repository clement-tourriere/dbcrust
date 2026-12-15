//! Where a query tab's text lives: `.sql` files and saved queries. A tab
//! loaded from or saved to one is bound to it, so ⌘S writes there and a dot
//! marks unsaved changes. Reading and writing happen off the UI thread.

use crate::app::App;
use crate::query::SaveTarget;
use crate::settings::Page;
use crate::tabs::TabKind;
use crate::writes::Written;
use dbcrust_gui_core::dbcrust_app::config::{NamedQueriesStorage, NamedQueryScope};
use dbcrust_gui_core::{ConnectionId, TabId};
use rune::{FileDialogOptions, Tx};
use std::path::{Path, PathBuf};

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
    let to = destination(s);
    tx.open_file(
        sql_dialog("Open SQL file", dir, None),
        |s: &mut App, result, _tx| match result {
            Ok(Some(path)) => load(s, path, to),
            Ok(None) => {}
            Err(e) => s
                .notices
                .error("Couldn't open the file dialog", e.to_string()),
        },
    );
}

/// A `.sql` file's text. Only a regular file (a pipe or device would block
/// or never end) of a reasonable size.
fn read_sql_file(path: &Path) -> Result<String, String> {
    use std::io::Read as _;
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("It is not a regular file.".into());
    }
    let too_big = |bytes: u64| {
        format!(
            "The file is {} MB; DBCrust opens SQL files up to 8 MB.",
            bytes / (1024 * 1024)
        )
    };
    if meta.len() > MAX_SQL_FILE {
        return Err(too_big(meta.len()));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(MAX_SQL_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_SQL_FILE {
        return Err(too_big(bytes.len() as u64));
    }
    String::from_utf8(bytes).map_err(|_| "It is not UTF-8 text.".into())
}

/// A restored draft saves to its file again only once that file is found
/// readable; otherwise ⌘S asks where to save.
pub fn check_restored_file(s: &mut App, tab: TabId, path: PathBuf) {
    let Some(saving) = s.query(tab).map(|q| q.saving) else {
        return;
    };
    let read = path.clone();
    s.tasks.blocking(
        move || read_sql_file(&read),
        move |s, result, _| {
            let Some(q) = s.query_mut(tab) else { return };
            // Opened or saved elsewhere meanwhile: that wins
            if q.pending_file.take().as_ref() != Some(&path)
                || q.target.is_some()
                || q.saving != saving
            {
                return;
            }
            match result {
                Ok(text) => {
                    q.saved_text = Some(text);
                    q.target = Some(SaveTarget::File(path));
                }
                Err(e) => tracing::info!("restored tab left unbound: {e}"),
            }
        },
    );
}

/// Where an opened file goes, as things stood when the open started.
pub(crate) struct Destination {
    /// A blank query tab in front.
    blank: Option<TabId>,
    conn: Option<ConnectionId>,
}

fn is_blank(q: &crate::query::QueryTab) -> bool {
    q.text().trim().is_empty() && q.target.is_none() && q.pending_file.is_none()
}

pub(crate) fn destination(s: &App) -> Destination {
    let front = s.front_query();
    Destination {
        blank: front.filter(|(_, q)| is_blank(q)).map(|(id, _)| id),
        conn: match front {
            Some((_, q)) => q.conn,
            None => s.active_conn,
        },
    }
}

pub(crate) fn load(s: &mut App, path: PathBuf, to: Destination) {
    s.prefs.last_sql_dir = path.parent().map(Path::to_path_buf);
    let read = path.clone();
    s.tasks.blocking(
        move || read_sql_file(&read),
        move |s, result, _| match result {
            Ok(text) => {
                let title = path
                    .file_stem()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "Query".into());
                // The blank tab only if nothing happened to it meanwhile
                let blank = to.blank.filter(|id| {
                    s.query(*id)
                        .is_some_and(|q| is_blank(q) && q.conn == to.conn)
                });
                let tab = match blank {
                    Some(tab) => {
                        crate::tabs::activate(s, tab);
                        tab
                    }
                    None => {
                        let conn = to.conn.filter(|c| s.conn(*c).is_some());
                        crate::tabs::open_query(s, conn, Some(title.clone()), String::new())
                    }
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

fn save_query(s: &mut App, tab: TabId, key: String, name: String, text: String) {
    let Some(q) = s.query_mut(tab) else { return };
    let token = q.start_save(SaveTarget::Saved {
        key: key.clone(),
        name: name.clone(),
    });
    let write = s.writes.query();
    let store = s.store.clone();
    let (stored_key, stored_text) = (key, text.clone());
    let failed = format!("Couldn't save “{name}”");
    s.tasks.blocking(
        move || {
            write.run(&failed, |moved| {
                let key = moved.get(&stored_key).unwrap_or(&stored_key).clone();
                let new_key = store
                    .save_named_query_by_key(&key, &stored_text)
                    .map_err(|e| e.to_string())?;
                if new_key != key {
                    moved.insert(stored_key, new_key.clone());
                }
                Ok(new_key)
            })
        },
        move |s, result, _| {
            let current = s.query_mut(tab).is_some_and(|q| q.finish_save(&token));
            match result {
                Written::Done(new_key) => {
                    if current && let Some(q) = s.query_mut(tab) {
                        q.saved_text = Some(text);
                        q.target = Some(SaveTarget::Saved {
                            key: new_key,
                            name: name.clone(),
                        });
                    }
                    crate::settings::storage_changed(s);
                    s.notices.success(format!("Saved “{name}”"), None);
                }
                Written::Failed { number, error } => {
                    s.writes.told(number);
                    s.notices.error("Couldn't save the query", error);
                }
                Written::Superseded => {}
            }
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
    let token = s.query_mut(tab).filter(|_| whole).map(|q| {
        q.start_save(SaveTarget::Saved {
            key: key.clone(),
            name: name.clone(),
        })
    });
    let write = s.writes.query();
    let failed = format!("Couldn't save “{name}”");
    s.tasks.blocking(
        move || {
            write.run(&failed, |_| {
                store
                    .update_named_query(None, &stored_name, &stored_text, scope, None)
                    .map_err(|e| e.to_string())
            })
        },
        move |s, result, _| {
            let current =
                token.is_some_and(|token| s.query_mut(tab).is_some_and(|q| q.finish_save(&token)));
            match result {
                Written::Done(key) => {
                    if current && let Some(q) = s.query_mut(tab) {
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
                Written::Failed { number, error } => {
                    s.writes.told(number);
                    s.notices.error(format!("Couldn't save “{name}”"), error);
                }
                Written::Superseded => {}
            }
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
    let Some(q) = s.query_mut(tab) else { return };
    let token = q.start_save(SaveTarget::File(path.clone()));
    let text = q.text().to_string();
    let written = text.clone();
    let write = s.writes.file(&path);
    s.tasks.blocking(
        move || write.run(|| written),
        move |s, result, _| {
            // Not a tab that saved again or was bound elsewhere since.
            let current = s.query_mut(tab).is_some_and(|q| q.finish_save(&token));
            match result {
                Written::Superseded => {}
                Written::Done(()) => {
                    if current && let Some(q) = s.query_mut(tab) {
                        q.target = Some(SaveTarget::File(path.clone()));
                        q.saved_text = Some(text);
                        if q.title.starts_with("Query ")
                            && let Some(stem) = path.file_stem()
                        {
                            q.title = stem.to_string_lossy().to_string();
                        }
                    }
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    s.notices.success(format!("Saved {name}"), None);
                }
                Written::Failed { number, error } => {
                    s.writes.told(number);
                    s.notices
                        .error(format!("Couldn't write {}", path.display()), error)
                }
            }
        },
    );
}

/// Put a saved query in the editor to run it: its call when typing its name
/// calls it and it has parameters (`name ` with the caret after it), its SQL
/// otherwise. Never binds the tab, and never goes into a tab that is bound to
/// a file or a saved query (⌘S there would write it over what was saved): a
/// bound tab gets a new tab on its connection for it. A saved query is edited
/// only by [`crate::settings::saved_queries::edit_saved_query`].
pub fn use_saved_query(s: &mut App, tab: TabId, key: &str) {
    use dbcrust_gui_core::dbcrust_core::named_query::is_callable_name;
    use dbcrust_gui_core::statements::SplitMode;
    let Some(saved) = s.store.saved_query(key) else {
        s.notices.warning(
            "That saved query is gone",
            "It was deleted or renamed since the list was drawn.",
        );
        return;
    };
    let Some(q) = s.query(tab) else { return };
    let tab = if q.target.is_some() || q.pending_file.is_some() {
        let conn = q.conn;
        crate::tabs::open_query(s, conn, None, String::new())
    } else {
        tab
    };
    let Some(q) = s.query(tab) else { return };
    // Typing the name calls this query, and no other, only when it is the one
    // the tab's connection resolves the name to and the name reads as a call.
    let callable = crate::query::callable(s, q);
    let by_name = is_callable_name(&saved.name) && callable.iter().any(|c| c.key == saved.key);
    let call = if by_name && q.completion.signature(&saved).has_parameters() {
        format!("{} ", saved.name)
    } else {
        saved.query.clone()
    };
    let semicolons = matches!(crate::query::split_config(s, q).mode, SplitMode::Semicolons);
    let Some(q) = s.query_mut(tab) else { return };
    let text = q.editor.text.clone();
    if text.trim().is_empty() {
        let end = call.len();
        q.set_text(call);
        q.editor.set_caret(end);
    } else {
        // On a line of its own, with a blank line on each side that has
        // text: a call is a statement of its own whichever way the buffer
        // splits.
        let caret = q.editor.focus.min(text.len());
        let line_start = text[..caret].rfind('\n').map_or(0, |i| i + 1);
        let line_end = text[caret..].find('\n').map_or(text.len(), |i| caret + i);
        let at = if text[line_start..line_end].trim().is_empty() {
            line_start
        } else {
            line_end
        };
        let (prefix, suffix) = text.split_at(at);
        let content = prefix.trim_end();
        let leading = suffix.len() - suffix.trim_start_matches('\n').len();
        let mut insert = String::new();
        if !content.is_empty() {
            // Only `;` ends a statement in that mode: close the one before.
            if semicolons && !ends_with_terminator(content) {
                insert.push_str(
                    if dbcrust_gui_core::dbcrust_core::sql_buffer::ends_in_line_comment(content) {
                        "\n;"
                    } else {
                        ";"
                    },
                );
            }
            insert.push_str("\n\n");
        }
        insert.push_str(&call);
        let caret_after = content.len() + insert.len();
        if !suffix.trim().is_empty() {
            if semicolons && !call.trim_end().ends_with(';') {
                // What follows must not run into it.
                insert.push(';');
            }
            insert.push_str(&"\n".repeat(2usize.saturating_sub(leading)));
        }
        q.editor.set_selection(content.len(), at);
        q.editor.insert(&insert);
        q.editor.set_caret(caret_after);
    }
    q.editor.focused = true;
    q.completion.close();
    q.completion.hint_hidden_for = None;
}

/// `text` (non-blank, trimmed) ends a statement with its `;`, rather than
/// leaving one open: a `;` and then nothing but comments.
fn ends_with_terminator(text: &str) -> bool {
    use dbcrust_gui_core::dbcrust_core::sql_buffer::{SplitMode, split_statement_spans_with};
    split_statement_spans_with(text, SplitMode::Semicolons)
        .last()
        .is_none_or(|span| span.terminator.is_some())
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
