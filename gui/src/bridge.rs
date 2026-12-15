//! Background work and the UI thread.
//!
//! The backend (`dbcrust-gui-core`) returns `Send + 'static` futures that
//! resolve on any executor. They run here on a small tokio runtime; each one
//! ends by posting a closure into the inbox and waking the window. Rune then
//! calls [`crate::app::poll`], which applies the closures to the state on the
//! UI thread, in the order they arrived. Nothing ever blocks the UI thread.

use crate::app::App;
use rune::{Tx, Waker};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

/// A change to apply to the state on the UI thread.
pub type Job = Box<dyn FnOnce(&mut App, &mut Tx) + Send>;

#[derive(Default)]
struct Inbox {
    jobs: Mutex<Vec<Job>>,
    waker: Mutex<Option<Waker>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Spawns backend futures and lands their results in the state.
#[derive(Clone)]
pub struct Tasks {
    inbox: Arc<Inbox>,
    runtime: Option<Arc<tokio::runtime::Runtime>>,
}

impl Tasks {
    pub fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name(if cfg!(test) {
                "dbcrust-test-gui"
            } else {
                "dbcrust-gui"
            })
            .enable_all()
            .build()
            .map_err(|e| tracing::error!("background runtime: {e}"))
            .ok()
            .map(Arc::new);
        Self {
            inbox: Arc::new(Inbox::default()),
            runtime,
        }
    }

    /// The waker Rune hands the app in `setup`: called after each post.
    pub fn set_waker(&self, waker: Waker) {
        *lock(&self.inbox.waker) = Some(waker);
    }

    /// Queue `job` for the next frame (from any thread).
    pub fn post(&self, job: impl FnOnce(&mut App, &mut Tx) + Send + 'static) {
        post(&self.inbox, Box::new(job));
    }

    /// Run `future` in the background, then `apply` its output to the state.
    pub fn spawn<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
        apply: impl FnOnce(&mut App, T, &mut Tx) + Send + 'static,
    ) {
        let inbox = self.inbox.clone();
        let task = async move {
            let output = future.await;
            post(
                &inbox,
                Box::new(move |s: &mut App, tx: &mut Tx| apply(s, output, tx)),
            );
        };
        match &self.runtime {
            Some(rt) => {
                rt.spawn(task);
            }
            None => tracing::error!("no background runtime: a task was dropped"),
        }
    }

    /// Run blocking work (file I/O, store reloads) on a worker thread, then
    /// `apply` its output.
    pub fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
        apply: impl FnOnce(&mut App, T, &mut Tx) + Send + 'static,
    ) {
        let inbox = self.inbox.clone();
        let job = move || {
            let output = work();
            post(
                &inbox,
                Box::new(move |s: &mut App, tx: &mut Tx| apply(s, output, tx)),
            );
        };
        match &self.runtime {
            Some(rt) => {
                rt.spawn_blocking(job);
            }
            None => {
                let _ = std::thread::Builder::new()
                    .name("dbcrust-gui-io".into())
                    .spawn(job);
            }
        }
    }

    /// A handle a background future keeps to post intermediate results.
    pub fn poster(&self) -> Poster {
        Poster {
            inbox: self.inbox.clone(),
        }
    }

    /// Everything posted since the last call, oldest first.
    pub fn drain(&self) -> Vec<Job> {
        std::mem::take(&mut *lock(&self.inbox.jobs))
    }

    /// Something is waiting to be applied.
    pub fn has_pending(&self) -> bool {
        !lock(&self.inbox.jobs).is_empty()
    }
}

/// Posts jobs to the UI thread from anywhere (see [`Tasks::poster`]).
#[derive(Clone)]
pub struct Poster {
    inbox: Arc<Inbox>,
}

impl Poster {
    pub fn post(&self, job: impl FnOnce(&mut App, &mut Tx) + Send + 'static) {
        post(&self.inbox, Box::new(job));
    }
}

impl Default for Tasks {
    fn default() -> Self {
        Self::new()
    }
}

fn post(inbox: &Inbox, job: Job) {
    lock(&inbox.jobs).push(job);
    if let Some(waker) = lock(&inbox.waker).as_ref() {
        waker();
    }
}
