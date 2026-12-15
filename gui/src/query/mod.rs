//! A query tab: the SQL editor on top, what the last run produced below
//! (result grids, a plan, an error), a toolbar between the two.

pub mod completion;
pub mod editor;
pub mod explain;
pub mod grid;
pub mod results;
pub mod row_inspector;
pub mod run;
pub mod toolbar;

use crate::app::App;
use crate::prefs::Prefs;
use dbcrust_gui_core::gui_state::DraftTarget;
use dbcrust_gui_core::statements::{SplitConfig, StatementIndex};
use dbcrust_gui_core::types::{ExplainRaw, ResultSet};
use dbcrust_gui_core::{ConnectionId, DatabaseType, GuiError, RequestId, TabId};
use rune::{Cx, El, TextEdit, col};
use rune_kit::Kit;
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

/// Where ⌘S writes this tab.
#[derive(Clone, Debug, PartialEq)]
pub enum SaveTarget {
    File(PathBuf),
    /// A saved query, by its storage key.
    Saved {
        key: String,
        name: String,
    },
}

/// What the run in progress is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunKind {
    Statements,
    Explain { analyze: bool },
}

pub struct Running {
    pub kind: RunKind,
    pub started: Instant,
    /// Requests of every statement of the batch (cancel reaches each).
    pub requests: Vec<RequestId>,
    /// Statements done so far, and how many there are.
    pub done: usize,
    pub total: usize,
    pub cancel_requested: bool,
    pub stop: Arc<std::sync::atomic::AtomicBool>,
    /// The connection it was started on.
    pub conn: ConnectionId,
}

/// One statement's outcome in a batch.
#[derive(Clone, Debug)]
pub enum Outcome {
    Rows(Arc<ResultSet>),
    /// A statement without columns (DDL, writes).
    Done {
        sql: String,
        elapsed: std::time::Duration,
    },
}

/// How a failure reads.
#[derive(Clone, Debug)]
pub struct Failure {
    pub error: GuiError,
    pub sql: String,
}

/// What the results panel shows.
#[derive(Clone, Debug, Default)]
pub enum Output {
    #[default]
    Nothing,
    Results {
        outcomes: Vec<Outcome>,
        /// The failure that stopped the batch, shown over the results kept.
        failure: Option<Failure>,
        shown: usize,
        total_elapsed: std::time::Duration,
    },
    Plan(Arc<ExplainRaw>),
    Failed(Failure),
}

pub struct QueryTab {
    pub title: String,
    pub conn: Option<ConnectionId>,
    /// `display_url` of the connection this tab belongs to, kept while it
    /// is closed so the tab binds again when it reopens.
    pub conn_key: Option<String>,
    pub editor: TextEdit,
    pub renaming: Option<TextEdit>,
    pub running: Option<Running>,
    pub output: Output,
    /// The last run failed and produced nothing: `output` (and `ran`) are
    /// still those of the run before.
    pub failed: Option<Failure>,
    /// The text and connection the output came from (stale when they differ).
    pub ran: Option<(String, Option<ConnectionId>)>,
    pub target: Option<SaveTarget>,
    /// The text as last loaded or saved to `target`.
    pub saved_text: Option<String>,
    /// Height of the editor, in points.
    pub editor_height: f32,
    pub grid: grid::GridState,
    pub plan: explain::PlanState,
    pub completion: completion::Completion,
    /// Text length at the last edit (to tell a typed character from a paste).
    pub completion_len: usize,
    /// The row the row inspector shows.
    pub inspect_row: Option<usize>,
    /// Bumped by each run: replies of earlier runs are dropped.
    pub generation: u64,
    /// Bumped on every write to a file, so only the last one rebinds the tab.
    pub saving: u64,
    index: RefCell<Option<Arc<StatementIndex>>>,
    /// The editor's colours and line numbers, for the text of `index`.
    pub(crate) drawing: RefCell<Option<std::rc::Rc<editor::Drawing>>>,
}

impl QueryTab {
    pub fn new(
        title: String,
        conn: Option<ConnectionId>,
        conn_key: Option<String>,
        sql: String,
        _prefs: &Prefs,
    ) -> QueryTab {
        let mut editor = TextEdit::new(sql);
        editor.set_caret(editor.text.len());
        editor.focused = true;
        QueryTab {
            title,
            conn,
            conn_key,
            editor,
            renaming: None,
            running: None,
            output: Output::Nothing,
            failed: None,
            ran: None,
            target: None,
            saved_text: None,
            editor_height: 260.0,
            grid: grid::GridState::default(),
            plan: explain::PlanState::default(),
            completion: completion::Completion::default(),
            completion_len: 0,
            inspect_row: None,
            generation: 0,
            saving: 0,
            index: RefCell::new(None),
            drawing: RefCell::new(None),
        }
    }

    pub fn text(&self) -> &str {
        &self.editor.text
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Run this tab on `conn` from now on; refused while a statement runs.
    pub fn switch_connection(&mut self, conn: ConnectionId, key: Option<String>) -> bool {
        if self.is_running() {
            return false;
        }
        self.conn = Some(conn);
        self.conn_key = key;
        true
    }

    /// Bound to a file or saved query whose text differs from the editor.
    pub fn is_modified(&self) -> bool {
        self.target.is_some() && self.saved_text.as_deref() != Some(self.text())
    }

    /// The selection as an ordered byte range.
    pub fn selection(&self) -> std::ops::Range<usize> {
        let (a, b) = self.editor.range();
        a.min(b)..a.max(b)
    }

    /// Caret line and column (1-based).
    pub fn caret_position(&self) -> (usize, usize) {
        let caret = self.editor.focus.min(self.editor.text.len());
        let before = &self.editor.text[..caret];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        (line, col)
    }

    /// The statement index of the current text (cached per text and split).
    pub fn index(&self, config: SplitConfig) -> Arc<StatementIndex> {
        // Comparing is cheaper than hashing, and cannot collide.
        if let Some(index) = &*self.index.borrow() {
            if index.config() == config && index.text() == self.editor.text {
                return index.clone();
            }
        }
        let index = Arc::new(StatementIndex::new(&self.editor.text, config));
        *self.index.borrow_mut() = Some(index.clone());
        index
    }

    /// The output came from another text or connection.
    pub fn is_stale(&self) -> bool {
        match &self.ran {
            Some((text, conn)) => text != self.text() || *conn != self.conn,
            None => false,
        }
    }

    pub fn on_disconnected(&mut self) {
        self.running = None;
        self.completion.close();
    }

    pub fn draft_target(&self) -> Option<DraftTarget> {
        match &self.target {
            Some(SaveTarget::File(path)) => Some(DraftTarget::File { path: path.clone() }),
            Some(SaveTarget::Saved { key, .. }) => {
                Some(DraftTarget::SavedQueryKey { key: key.clone() })
            }
            None => None,
        }
    }

    pub fn restore_target(&mut self, target: DraftTarget) {
        self.target = match target {
            DraftTarget::File { path } => {
                self.saved_text = std::fs::read_to_string(&path).ok();
                Some(SaveTarget::File(path))
            }
            DraftTarget::SavedQuery { name, .. } => Some(SaveTarget::Saved {
                key: name.clone(),
                name,
            }),
            DraftTarget::SavedQueryKey { key } => Some(SaveTarget::Saved {
                name: key.clone(),
                key,
            }),
        };
    }

    /// Replace the whole text (undoable).
    pub fn set_text(&mut self, text: impl Into<String>) {
        let text = text.into();
        let len = text.len();
        self.editor.set_selection(0, self.editor.text.len());
        self.editor.insert(&text);
        self.editor.set_caret(len);
    }
}

/// How the tab's text splits into statements for its connection.
pub fn split_config(s: &App, q: &QueryTab) -> SplitConfig {
    let summary = q.conn.and_then(|c| s.conn(c)).map(|c| &c.summary);
    SplitConfig::new(
        s.prefs.state.statement_separators,
        summary.map(|s| &s.db_type),
        summary.is_some_and(|s| s.runs_unsplit()),
    )
}

pub fn db_type(s: &App, q: &QueryTab) -> Option<DatabaseType> {
    q.conn
        .and_then(|c| s.conn(c))
        .map(|c| c.summary.db_type.clone())
}

/// Format SQL (the selection, or every statement).
pub fn format_sql(s: &mut App, tab: TabId) {
    let Some(q) = s.query(tab) else { return };
    let config = split_config(s, q);
    let backslash = matches!(db_type(s, q), Some(DatabaseType::MySQL));
    let sel = q.selection();
    let (range, formatted) = if sel.is_empty() {
        (
            0..q.text().len(),
            dbcrust_gui_core::sql_format::format_script(q.text(), backslash, config),
        )
    } else {
        (
            sel.clone(),
            dbcrust_gui_core::sql_format::format_sql(&q.text()[sel], backslash),
        )
    };
    let Some(formatted) = formatted else {
        s.notices.warning(
            "Nothing to format",
            "The SQL couldn't be read as statements DBCrust can format.",
        );
        return;
    };
    if let Some(q) = s.query_mut(tab) {
        q.editor.set_selection(range.start, range.end);
        q.editor.insert(&formatted);
    }
}

/// The query tab in the main panel.
pub fn view(s: &App, tab: TabId, k: &Kit, cx: &mut Cx<App>, layer: &mut Vec<El>) -> El {
    let Some(q) = s.query(tab) else { return col() };
    let editor = editor::view(s, tab, q, k, cx, layer);
    let bar = toolbar::view(s, tab, q, k, cx, layer);
    let mut results = results::view(s, tab, q, k, cx, layer);
    // The row sheet sits beside the results, under the editor.
    if let Some(row) = q.inspect_row {
        results = col()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(row_inspector::with_sheet(
                s,
                grid::Host::Query(tab),
                row,
                results,
                k,
                layer,
            ));
    }
    col()
        .key(format!("query-{}", tab.as_u64()))
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(bar)
        .child(editor)
        .child(editor::splitter(tab, k))
        .child(results)
}
