//! Writes that neither a newer write nor a quit may overtake: the state
//! file, `.sql` files, exports and saved queries.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Writes of one file's successive revisions: an older revision that runs
/// late is dropped, and a later one waits for the write in progress.
#[derive(Clone, Default)]
pub struct Revisions(Arc<Mutex<u64>>);

impl Revisions {
    pub fn write(
        &self,
        revision: u64,
        write: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let mut written = lock(&self.0);
        if revision <= *written {
            return Ok(());
        }
        write()?;
        *written = revision;
        Ok(())
    }
}

/// What is being written for the user.
#[derive(Clone, Default)]
pub struct FileWrites(Arc<Shared>);

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    finished: Condvar,
}

#[derive(Default)]
struct State {
    paths: HashMap<PathBuf, Arc<Order>>,
    /// By saved-query key.
    queries: HashMap<String, Arc<Order>>,
    outstanding: usize,
    /// Failures nobody has been told about yet, by write number.
    failed: Vec<(u64, String)>,
    next: u64,
}

/// What orders the writes of one path or saved query.
#[derive(Default)]
struct Order {
    /// The newest write asked for.
    newest: AtomicU64,
    running: Mutex<()>,
}

/// A write asked for and not done yet; it counts until it is dropped.
pub struct PendingWrite {
    writes: FileWrites,
    order: Arc<Order>,
    number: u64,
}

/// A [`PendingWrite`] of a whole file.
pub struct FileWrite {
    pending: PendingWrite,
    path: PathBuf,
}

/// What became of a [`PendingWrite`].
pub enum Written<T = ()> {
    Done(T),
    /// A newer write of the same thing was asked for; this one did nothing.
    Superseded,
    /// Call [`FileWrites::told`] with `number` once the user knows.
    Failed {
        number: u64,
        error: String,
    },
}

impl FileWrites {
    /// Ask for `path` to be written. Call on the UI thread, in the order the
    /// writes should land; [`FileWrite::run`] off it.
    pub fn file(&self, path: &Path) -> FileWrite {
        let pending =
            self.pending(|state| state.paths.entry(path.to_path_buf()).or_default().clone());
        FileWrite {
            pending,
            path: path.to_path_buf(),
        }
    }

    /// Ask for the text of the saved query `key` to be written, like
    /// [`FileWrites::file`].
    pub fn query(&self, key: &str) -> PendingWrite {
        self.pending(|state| state.queries.entry(key.to_string()).or_default().clone())
    }

    /// A write no other supersedes: only a quit has to wait for it.
    pub fn single(&self) -> PendingWrite {
        self.pending(|_| Arc::default())
    }

    fn pending(&self, order: impl FnOnce(&mut State) -> Arc<Order>) -> PendingWrite {
        let mut state = lock(&self.0.state);
        state.next += 1;
        state.outstanding += 1;
        let number = state.next;
        let order = order(&mut state);
        order.newest.store(number, Ordering::SeqCst);
        PendingWrite {
            writes: self.clone(),
            order,
            number,
        }
    }

    /// The failure of write `number` has been shown.
    pub fn told(&self, number: u64) {
        lock(&self.0.state).failed.retain(|(n, _)| *n != number);
    }

    /// Wait until every write is done; `Err` when one could not be, or was
    /// not done in time.
    pub fn wait(&self, deadline: Instant) -> Result<(), String> {
        let mut state = lock(&self.0.state);
        while state.outstanding > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("Something is still being written.".into());
            }
            state = self
                .0
                .finished
                .wait_timeout(state, left)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        match std::mem::take(&mut state.failed).pop() {
            Some((_, error)) => Err(error),
            None => Ok(()),
        }
    }
}

impl PendingWrite {
    /// Do `write` unless it was superseded. `failed` says what could not be
    /// done, for a quit that finds nobody was told.
    pub fn run<T>(self, failed: &str, write: impl FnOnce() -> Result<T, String>) -> Written<T> {
        let _running = lock(&self.order.running);
        if self.order.newest.load(Ordering::SeqCst) != self.number {
            return Written::Superseded;
        }
        match write() {
            Ok(done) => Written::Done(done),
            Err(error) => {
                let said = format!("{failed}: {error}.");
                lock(&self.writes.0.state).failed.push((self.number, said));
                Written::Failed {
                    number: self.number,
                    error,
                }
            }
        }
    }
}

impl FileWrite {
    /// Produce the contents and replace the file with them.
    pub fn run(self, contents: impl FnOnce() -> String) -> Written {
        let failed = format!("Couldn't write {}", self.path.display());
        self.pending.run(&failed, || {
            replace(&self.path, contents().as_bytes()).map_err(|e| e.to_string())
        })
    }
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        lock(&self.writes.0.state).outstanding -= 1;
        self.writes.0.finished.notify_all();
    }
}

/// Write a temporary file beside `path` and rename it over, so a write cut
/// short never leaves a truncated file. An existing file keeps its
/// permissions, and a symlink keeps pointing at what is replaced.
fn replace(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let permissions = match std::fs::metadata(&target) {
        Ok(meta) if meta.is_file() => Some(meta.permissions()),
        // A device or a pipe: there is nothing to replace.
        Ok(meta) if !meta.is_dir() => return std::fs::write(&target, contents),
        _ => None,
    };
    // Renaming over a read-only file would get past its protection.
    if permissions.as_ref().is_some_and(|p| p.readonly()) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let name = target.file_name().ok_or(std::io::ErrorKind::InvalidInput)?;
    let temp = target.with_file_name(format!(
        ".{}.{}-{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if permissions.is_some() {
        // Private until it has the permissions of the file it replaces.
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    let written = (|| {
        let mut file = options.open(&temp)?;
        file.write_all(contents)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, &target)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Run `work` on its own thread and wait at most `limit` for it: a hung disk
/// is an error to show, not a hung window.
pub fn bounded(
    limit: Duration,
    work: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    let (done, result) = mpsc::channel();
    std::thread::Builder::new()
        .name("final-save".into())
        .spawn(move || drop(done.send(work())))
        .map_err(|e| e.to_string())?;
    result
        .recv_timeout(limit)
        .unwrap_or_else(|_| Err("Saving is taking too long.".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_write_of_an_older_revision_is_dropped() {
        let revisions = Revisions::default();
        let mut written = Vec::new();
        for revision in [2, 1, 2, 3] {
            revisions
                .write(revision, || {
                    written.push(revision);
                    Ok(())
                })
                .expect("written");
        }
        assert_eq!(written, [2, 3]);
    }

    #[test]
    fn an_older_save_never_lands_after_a_newer_one() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("q.sql");
        let writes = FileWrites::default();
        let older = writes.file(&path);
        let newer = writes.file(&path);
        // The newer one happens to run first.
        assert!(matches!(newer.run(|| "new".into()), Written::Done(())));
        assert!(matches!(older.run(|| "old".into()), Written::Superseded));
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "new");
        assert_eq!(writes.wait(Instant::now()), Ok(()));
        assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_file_keeps_its_permissions_and_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("a directory");
        let real = dir.path().join("real.sql");
        let link = dir.path().join("link.sql");
        std::fs::write(&real, "old").expect("write");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).expect("chmod");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        replace(&link, b"new").expect("replace");
        assert_eq!(std::fs::read_to_string(&real).expect("read"), "new");
        assert!(link.symlink_metadata().expect("stat").is_symlink());
        let mode = real.metadata().expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }

    #[test]
    fn a_read_only_file_stays_as_it_is() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("kept.sql");
        std::fs::write(&path, "old").expect("write");
        let mut permissions = path.metadata().expect("stat").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).expect("protect");
        assert!(replace(&path, b"new").is_err());
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "old");
        assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 1);
    }

    #[test]
    fn waiting_is_bounded_and_reports_failures_nobody_saw() {
        let dir = tempfile::tempdir().expect("a directory");
        let writes = FileWrites::default();
        let stuck = writes.file(&dir.path().join("slow.sql"));
        let soon = Instant::now() + Duration::from_millis(20);
        assert!(writes.wait(soon).is_err(), "still being written");
        drop(stuck);

        let missing = dir.path().join("no/such/dir.sql");
        let failed = writes.file(&missing).run(String::new);
        assert!(writes.wait(Instant::now()).is_err());
        let Written::Failed { number, .. } = failed else {
            panic!("the write fails");
        };
        let again = writes.file(&missing).run(String::new);
        let Written::Failed { number: second, .. } = again else {
            panic!("the write fails");
        };
        assert_ne!(number, second);
        writes.told(second);
        assert_eq!(writes.wait(Instant::now()), Ok(()));
    }

    #[test]
    fn a_hung_save_does_not_hang_the_caller() {
        let started = Instant::now();
        let result = bounded(Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_secs(30));
            Ok(())
        });
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
