//! Writes that neither a newer write nor a quit may overtake: the state
//! file, `.sql` files, exports and saved queries.

use std::collections::{BTreeSet, HashMap};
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
pub struct FileWrites(Arc<Shared>, Arc<Lane>);

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    finished: Condvar,
}

#[derive(Default)]
struct State {
    paths: HashMap<PathBuf, Arc<Order>>,
    /// By resolved destination: the newest write that landed there.
    landed: HashMap<PathBuf, Arc<Mutex<u64>>>,
    outstanding: usize,
    /// Failures nobody has been told about yet, by write number.
    failed: Vec<(u64, String)>,
    next: u64,
}

/// What orders the writes asked for one path.
#[derive(Default)]
struct Order {
    /// The newest write asked for.
    newest: AtomicU64,
    running: Mutex<()>,
}

/// Saved-query changes, run one at a time in the order they were asked for.
#[derive(Default)]
struct Lane {
    turns: Mutex<Turns>,
    moved_on: Condvar,
}

#[derive(Default)]
struct Turns {
    /// Turns handed out.
    taken: u64,
    /// The turn that may run.
    now: u64,
    /// Turns given up before theirs came.
    skipped: BTreeSet<u64>,
    /// Keys a save moved (a legacy entry becomes a global one), for the
    /// saves asked for while it was still under the old key.
    moved: HashMap<String, String>,
}

/// Something asked for and not done yet; a quit waits until it is dropped.
pub struct PendingWrite {
    writes: FileWrites,
    number: u64,
}

/// A [`PendingWrite`] of a whole file.
pub struct FileWrite {
    pending: PendingWrite,
    order: Arc<Order>,
    path: PathBuf,
}

/// A [`PendingWrite`] with its turn among the saved-query changes.
pub struct QueryWrite {
    pending: PendingWrite,
    turn: Turn,
}

/// A place in the [`Lane`], passed on when dropped.
struct Turn {
    lane: Arc<Lane>,
    number: u64,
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
        let pending = self.pending();
        let order = lock(&self.0.state)
            .paths
            .entry(path.to_path_buf())
            .or_default()
            .clone();
        order.newest.store(pending.number, Ordering::SeqCst);
        FileWrite {
            pending,
            order,
            path: path.to_path_buf(),
        }
    }

    /// Ask for a saved query to be changed, like [`FileWrites::file`]. Every
    /// change runs in the order asked for, whichever query it is about, and
    /// none replaces another.
    pub fn query(&self) -> QueryWrite {
        let pending = self.pending();
        let mut turns = lock(&self.1.turns);
        let number = turns.taken;
        turns.taken += 1;
        let turn = Turn {
            lane: self.1.clone(),
            number,
        };
        QueryWrite { pending, turn }
    }

    /// Something only a quit has to wait for.
    pub fn pending(&self) -> PendingWrite {
        let mut state = lock(&self.0.state);
        state.next += 1;
        state.outstanding += 1;
        PendingWrite {
            writes: self.clone(),
            number: state.next,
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
    /// Do `write`. `failed` says what could not be done, for a quit that
    /// finds nobody was told.
    pub fn run<T>(self, failed: &str, write: impl FnOnce() -> Result<T, String>) -> Written<T> {
        let done = write();
        self.finish(failed, done)
    }

    /// [`PendingWrite::run`] for work already done (it was awaited).
    pub fn finish<T>(self, failed: &str, done: Result<T, String>) -> Written<T> {
        match done {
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

impl QueryWrite {
    /// Wait for this change's turn, then make it. `write` also gets the keys
    /// earlier changes moved.
    pub fn run<T>(
        self,
        failed: &str,
        write: impl FnOnce(&mut HashMap<String, String>) -> Result<T, String>,
    ) -> Written<T> {
        let lane = &self.turn.lane;
        let mut turns = lock(&lane.turns);
        while turns.now != self.turn.number {
            turns = lane
                .moved_on
                .wait(turns)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        // The turn is this one's until it is dropped: nothing else runs
        let mut moved = std::mem::take(&mut turns.moved);
        drop(turns);
        let done = write(&mut moved);
        lock(&lane.turns).moved = moved;
        self.pending.finish(failed, done)
        // `self.turn` is passed on as it is dropped
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let lane = &self.lane;
        let mut turns = lock(&lane.turns);
        turns.skipped.insert(self.number);
        loop {
            let now = turns.now;
            if !turns.skipped.remove(&now) {
                break;
            }
            turns.now += 1;
        }
        lane.moved_on.notify_all();
    }
}

impl FileWrite {
    /// Produce the contents and replace the file with them, unless a newer
    /// write was asked for this path, or already landed on the file it names
    /// (through a symlink, say).
    pub fn run(self, contents: impl FnOnce() -> String) -> Written {
        let failed = format!("Couldn't write {}", self.path.display());
        let _running = lock(&self.order.running);
        let number = self.pending.number;
        if self.order.newest.load(Ordering::SeqCst) != number {
            return Written::Superseded;
        }
        // Before the lock, which the UI thread takes too: the disk may hang
        let destination = destination(&self.path);
        let landed = lock(&self.pending.writes.0.state)
            .landed
            .entry(destination)
            .or_default()
            .clone();
        let mut landed = lock(&landed);
        if *landed > number {
            return Written::Superseded;
        }
        let done = replace(&self.path, contents().as_bytes()).map_err(|e| e.to_string());
        if done.is_ok() {
            *landed = number;
        }
        self.pending.finish(&failed, done)
    }
}

/// The file a write of `path` changes. Off the UI thread: it reads the disk.
fn destination(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .ok()
        .or_else(|| {
            // Not there yet: its directory may still go by another name
            let dir = std::fs::canonicalize(path.parent()?).ok()?;
            Some(dir.join(path.file_name()?))
        })
        .unwrap_or_else(|| path.to_path_buf())
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        lock(&self.writes.0.state).outstanding -= 1;
        self.writes.0.finished.notify_all();
    }
}

/// Numbers the temporary files of [`replace`].
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Write a temporary file beside `path` and rename it over, so a write cut
/// short never leaves a truncated file. An existing file keeps its
/// permissions, and a symlink keeps pointing at what is replaced. Where no
/// file can be created beside a writable one, it is written in place.
fn replace(path: &Path, contents: &[u8]) -> std::io::Result<()> {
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
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if permissions.is_some() {
        // Private until it has the permissions of the file it replaces.
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    let mut tries = 0;
    let (temp, mut file) = loop {
        let temp = target.with_file_name(format!(
            ".{}.{}-{}.tmp",
            name.to_string_lossy(),
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        match options.open(&temp) {
            Ok(file) => break (temp, file),
            // Someone else's file: it stays, another name is tried
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < 100 => tries += 1,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && permissions.is_some() => {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&target)?;
                file.write_all(contents)?;
                return file.sync_all();
            }
            Err(e) => return Err(e),
        }
    };
    let written = (|| {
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

    #[cfg(unix)]
    #[test]
    fn a_late_write_through_a_symlink_does_not_undo_a_newer_one() {
        let dir = tempfile::tempdir().expect("a directory");
        let real = dir.path().join("real.sql");
        let link = dir.path().join("link.sql");
        std::fs::write(&real, "start").expect("write");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        let writes = FileWrites::default();
        let older = writes.file(&link);
        let newer = writes.file(&real);
        assert!(matches!(newer.run(|| "new".into()), Written::Done(())));
        assert!(matches!(older.run(|| "old".into()), Written::Superseded));
        assert_eq!(std::fs::read_to_string(&real).expect("read"), "new");
        // In the order asked for, both land
        let older = writes.file(&real);
        let newer = writes.file(&link);
        assert!(matches!(older.run(|| "third".into()), Written::Done(())));
        assert!(matches!(newer.run(|| "fourth".into()), Written::Done(())));
        assert_eq!(std::fs::read_to_string(&real).expect("read"), "fourth");
    }

    #[test]
    fn a_file_already_named_like_the_temporary_one_is_left_alone() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("q.sql");
        // Whatever numbers the next writes use (tests run beside each other)
        let next = NEXT_TEMP.load(Ordering::Relaxed);
        let theirs: Vec<PathBuf> = (next..next + 50)
            .map(|n| {
                let name = format!(".q.sql.{}-{n}.tmp", std::process::id());
                dir.path().join(name)
            })
            .collect();
        for file in &theirs {
            std::fs::write(file, "theirs").expect("write");
        }
        replace(&path, b"mine").expect("another name is used");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "mine");
        for file in &theirs {
            assert_eq!(
                std::fs::read_to_string(file).expect("still there"),
                "theirs"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_writable_file_in_a_read_only_directory_is_written_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("q.sql");
        std::fs::write(&path, "a longer text than the new one").expect("write");
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(dir.path(), mode(0o555)).expect("protect");
        // Root creates files anywhere: nothing to fall back from
        let protected = std::fs::File::create(dir.path().join("probe")).is_err();
        let written = replace(&path, b"new");
        std::fs::set_permissions(dir.path(), mode(0o755)).expect("unprotect");
        if protected {
            written.expect("written in place");
            assert_eq!(std::fs::read_to_string(&path).expect("read"), "new");
        }
    }

    #[test]
    fn saved_query_changes_run_in_the_order_asked_for() {
        let writes = FileWrites::default();
        let (first, second, third) = (writes.query(), writes.query(), writes.query());
        let order: Arc<Mutex<Vec<u8>>> = Arc::default();
        let run = |write: QueryWrite, n: u8| {
            let order = order.clone();
            std::thread::spawn(move || {
                write.run("", |_| {
                    lock(&order).push(n);
                    Ok(())
                });
            })
        };
        let third = run(third, 3);
        std::thread::sleep(Duration::from_millis(100));
        assert!(lock(&order).is_empty(), "it waits for its turn");
        // One given up does not hold the others back
        drop(second);
        let first = run(first, 1);
        first.join().expect("the first");
        third.join().expect("the third");
        assert_eq!(*lock(&order), [1, 3]);
        assert_eq!(writes.wait(Instant::now()), Ok(()));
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
