//! Copies of unsaved text, made while it's typed, so that a crash or a forced
//! kill takes a second of work at most.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Result;
use gpui_kit::App;
use gpui_kit::component::input::Rope;
use likhai_files::save::Stamp;
use likhai_files::{Leftover, Recovery};

/// Unsaved text, and what it takes to put it back.
pub struct Unsaved {
    pub path: Option<PathBuf>,
    pub base: Option<Stamp>,
    pub text: Rope,
    pub cursor: usize,
    /// The copy a crash left behind, which this one takes over from.
    pub instead_of: Option<String>,
}

enum Step {
    Keep(String, Unsaved, async_channel::Sender<Result<()>>),
    Forget(String),
}

/// Makes and removes the copies of one window, one after the other and in the
/// order they were asked for. So a copy that was still being made can't come
/// after the end of its file.
#[derive(Clone)]
pub struct Copies {
    shared: Arc<Shared>,
    steps: async_channel::Sender<(u64, Step)>,
}

struct Shared {
    recovery: Recovery,
    next: AtomicU64,
    /// Every copy that may be on disk.
    made: Mutex<HashSet<String>>,
    /// Held while something is done.
    working: Mutex<()>,
    /// Steps from an earlier round are skipped.
    round: AtomicU64,
    complained: AtomicBool,
}

impl Copies {
    pub fn new(recovery: Recovery, cx: &App) -> Self {
        let (steps, queue) = async_channel::unbounded();
        let shared = Arc::new(Shared {
            recovery,
            next: AtomicU64::new(0),
            made: Mutex::default(),
            working: Mutex::default(),
            round: AtomicU64::new(0),
            complained: AtomicBool::new(false),
        });
        let worker = shared.clone();
        // Ends when the last of the documents is gone.
        cx.background_executor()
            .spawn(async move {
                while let Ok((round, step)) = queue.recv().await {
                    worker.take(round, step);
                }
            })
            .detach();
        Self { shared, steps }
    }

    /// A name for the copies of one document.
    pub fn next_id(&self) -> String {
        self.shared.next.fetch_add(1, Ordering::Relaxed).to_string()
    }

    /// What a likhai left behind that ended without closing its files. Reads
    /// the disk.
    pub fn leftovers(&self) -> Vec<Leftover> {
        self.shared.recovery.leftovers()
    }

    /// The answer comes once the copy is on disk.
    pub fn keep(&self, id: &str, unsaved: Unsaved) -> async_channel::Receiver<Result<()>> {
        {
            let mut made = lock(&self.shared.made);
            made.insert(id.to_owned());
            made.extend(unsaved.instead_of.clone());
        }
        let (done, answer) = async_channel::bounded(1);
        self.send(Step::Keep(id.to_owned(), unsaved, done));
        answer
    }

    /// The text was saved, or thrown away on purpose.
    pub fn forget(&self, id: &str) {
        self.send(Step::Forget(id.to_owned()));
    }

    fn send(&self, step: Step) {
        let round = self.shared.round.load(Ordering::Acquire);
        // Only closed when nothing can call this any more.
        let _ = self.steps.try_send((round, step));
    }

    /// Removes every copy right now, for a window that closes with nothing
    /// left to lose. Waits for the disk.
    pub fn forget_all(&self) {
        let _working = lock(&self.shared.working);
        self.shared.round.fetch_add(1, Ordering::AcqRel);
        for id in lock(&self.shared.made).drain() {
            // It would come back at the next start, which loses nothing.
            let _ = self.shared.recovery.forget(&id);
        }
    }

    /// True the first time, so that a full disk is said once and not with
    /// every letter.
    pub fn may_complain(&self) -> bool {
        !self.shared.complained.swap(true, Ordering::Relaxed)
    }
}

impl Shared {
    fn take(&self, round: u64, step: Step) {
        let _working = lock(&self.working);
        if round != self.round.load(Ordering::Acquire) {
            return;
        }
        match step {
            Step::Keep(id, unsaved, done) => {
                let _ = done.try_send(self.keep(&id, &unsaved));
            }
            Step::Forget(id) => self.forget(&id),
        }
    }

    fn keep(&self, id: &str, unsaved: &Unsaved) -> Result<()> {
        self.recovery.keep(
            id,
            unsaved.path.as_deref(),
            unsaved.base.as_ref(),
            unsaved.text.chunks(),
            unsaved.cursor,
        )?;
        // The new copy is there, so the old one can go.
        if let Some(old) = &unsaved.instead_of {
            self.forget(old);
        }
        Ok(())
    }

    fn forget(&self, id: &str) {
        if self.recovery.forget(id).is_ok() {
            lock(&self.made).remove(id);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui_kit::TestAppContext;
    use tempfile::tempdir;

    use super::{Copies, Recovery, Unsaved};

    fn text(text: &str) -> Unsaved {
        Unsaved {
            path: None,
            base: None,
            text: text.into(),
            cursor: 0,
            instead_of: None,
        }
    }

    #[gpui_kit::test]
    fn a_copy_still_on_its_way_doesnt_outlive_its_window(cx: &mut TestAppContext) {
        let folder = tempdir().unwrap();
        let open = || Recovery::new(folder.path(), Path::new("/project"));
        let copies = cx.update(|cx| Copies::new(open(), cx));
        let _first = copies.keep("0", text("first"));
        cx.run_until_parked();
        let _second = copies.keep("0", text("second"));
        copies.forget_all();
        cx.run_until_parked();
        drop(copies);
        cx.run_until_parked();
        assert!(open().leftovers().is_empty());
    }

    #[gpui_kit::test]
    fn a_window_that_stays_open_goes_on_making_copies(cx: &mut TestAppContext) {
        let folder = tempdir().unwrap();
        let open = || Recovery::new(folder.path(), Path::new("/project"));
        let copies = cx.update(|cx| Copies::new(open(), cx));
        copies.forget_all();
        let _copy = copies.keep("0", text("later"));
        cx.run_until_parked();
        drop(copies);
        cx.run_until_parked();
        assert_eq!(open().leftovers()[0].text, "later");
    }
}
