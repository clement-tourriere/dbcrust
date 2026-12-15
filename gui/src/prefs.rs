//! Desktop-only preferences and remembered state (`gui_state.toml`): theme,
//! sidebar, editor font size, statement separators, open drafts, the
//! Connections page's labels. Changes apply at once in memory; the file is
//! written off the UI thread, half a second after the last change, one write
//! at a time. A failed write stays pending and is retried. Every write goes
//! through one [`Revisions`], so a queued one never lands after a newer one.

use crate::bridge::Tasks;
use crate::writes::Revisions;
use dbcrust_gui_core::gui_state::GuiState;
use rune::Tx;
use std::time::{Duration, Instant};

const SAVE_DELAY: Duration = Duration::from_millis(500);
const RETRY_DELAY: Duration = Duration::from_secs(3);

pub struct Prefs {
    pub state: GuiState,
    demo: bool,
    revision: u64,
    saved: u64,
    writing: bool,
    changed_at: Instant,
    file: Revisions,
    failed_at: Option<Instant>,
    /// The last write error, until a write succeeds.
    pub error: Option<String>,
    /// Where the last `.sql` file was opened or saved, and the last export
    /// went (this run only).
    pub last_sql_dir: Option<std::path::PathBuf>,
    pub last_export_dir: Option<std::path::PathBuf>,
    /// Tests: make the final write fail with this.
    #[cfg(test)]
    pub fail_with: Option<String>,
}

impl Prefs {
    pub fn new(state: GuiState, demo: bool) -> Prefs {
        Prefs {
            state,
            demo,
            revision: 0,
            saved: 0,
            writing: false,
            changed_at: Instant::now(),
            file: Revisions::default(),
            failed_at: None,
            error: None,
            last_sql_dir: None,
            last_export_dir: None,
            #[cfg(test)]
            fail_with: None,
        }
    }

    /// Change the state; the file follows shortly after.
    pub fn change(&mut self, f: impl FnOnce(&mut GuiState)) {
        let before = self.state.clone();
        f(&mut self.state);
        if self.state != before {
            self.revision += 1;
            self.changed_at = Instant::now();
        }
    }

    pub fn is_saved(&self) -> bool {
        self.demo || self.saved == self.revision
    }

    /// From `poll`: start the pending write when it is due.
    pub fn tick(&mut self, tasks: &Tasks, _clock: f64, tx: &mut Tx) -> bool {
        if self.demo || self.writing || self.saved == self.revision {
            return false;
        }
        let delay = if self.failed_at.is_some() {
            RETRY_DELAY
        } else {
            SAVE_DELAY
        };
        let since = self.failed_at.unwrap_or(self.changed_at);
        let elapsed = since.elapsed();
        if elapsed < delay {
            tx.wake_after(delay - elapsed);
            return false;
        }
        self.writing = true;
        let revision = self.revision;
        tasks.blocking(self.write(), move |s, result, tx| {
            s.prefs.writing = false;
            match result {
                Ok(()) => {
                    s.prefs.wrote(revision);
                    s.prefs.failed_at = None;
                    s.prefs.error = None;
                }
                Err(e) => {
                    if s.prefs.error.is_none() {
                        s.notices.error(
                            "Couldn't save your open queries",
                            format!("{e} DBCrust will keep trying."),
                        );
                    }
                    s.prefs.error = Some(e);
                    s.prefs.failed_at = Some(Instant::now());
                }
            }
            tx.wake_after(Duration::from_millis(10));
        });
        false
    }

    /// Writes the state as it is now, unless a newer one is written already.
    /// Call it directly, off the UI thread, for a change that has to be on
    /// disk before something else happens.
    pub fn write(&self) -> impl FnOnce() -> Result<(), String> + Send + 'static {
        let snapshot = self.state.clone();
        let revision = self.revision;
        let file = self.file.clone();
        move || {
            file.write(revision, || {
                GuiState::update(move |g| *g = snapshot).map_err(|e| e.to_string())
            })
        }
    }

    /// What a hide or a quit still has to write, if anything: its revision
    /// (for [`Self::wrote`]) and the write itself, to run off the UI thread.
    pub fn pending_write(
        &self,
    ) -> Option<(
        u64,
        Box<dyn FnOnce() -> Result<(), String> + Send + 'static>,
    )> {
        #[cfg(test)]
        if let Some(e) = self.fail_with.clone() {
            return Some((self.revision, Box::new(move || Err(e))));
        }
        (!self.is_saved()).then(|| {
            let write: Box<dyn FnOnce() -> Result<(), String> + Send> = Box::new(self.write());
            (self.revision, write)
        })
    }

    /// Revision `revision` is on disk.
    pub fn wrote(&mut self, revision: u64) {
        self.saved = self.saved.max(revision);
    }
}
