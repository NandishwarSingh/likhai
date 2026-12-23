//! Tells what changed in the project, a batch at a time.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

/// A batch goes out when nothing has changed for this long.
const QUIET: Duration = Duration::from_millis(50);
/// Or when it has waited this long. The limit is 500 ms, and handing it over takes time too.
const LONGEST: Duration = Duration::from_millis(400);

/// Watches until it's dropped. A call to `on_change` that has already started still finishes.
pub struct Watcher {
    stopped: Arc<AtomicBool>,
    _notify: RecommendedWatcher,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

/// Calls `on_change` on its own thread with every path that was created, changed or removed.
///
/// The paths are real ones, like those of `Tree` and `Index`, so they start with `root` after
/// following its symlinks. Each is there once per batch. A folder in the list means that anything
/// in it may have changed: macOS names only the folder when a whole one is moved, or when there
/// were too many changes to list. Of `.git`, only `HEAD` and `index` are told.
pub fn watch(
    root: impl AsRef<Path>,
    on_change: impl Fn(Vec<PathBuf>) + Send + 'static,
) -> anyhow::Result<Watcher> {
    let root = root.as_ref();
    let cannot_watch = || format!("can't watch {}", root.display());
    let real_root = root.canonicalize().with_context(cannot_watch)?;

    let (sender, receiver) = channel();
    let mut notify = notify::recommended_watcher(move |event: notify::Result<Event>| {
        let Ok(event) = event else { return };
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        for path in event.paths {
            // This only fails once the watcher is being dropped.
            let _ = sender.send(path);
        }
    })?;
    notify
        .watch(&real_root, RecursiveMode::Recursive)
        .with_context(cannot_watch)?;

    let stopped = Arc::new(AtomicBool::new(false));
    let is_stopped = stopped.clone();
    thread::Builder::new()
        .name("likhai watcher".into())
        .spawn(move || {
            while let Some(changed) = next_batch(&receiver) {
                let paths = tidy(changed, &real_root);
                if is_stopped.load(Ordering::Relaxed) {
                    return;
                }
                if !paths.is_empty() {
                    on_change(paths);
                }
            }
        })?;
    Ok(Watcher {
        stopped,
        _notify: notify,
    })
}

/// Waits for a change and collects what follows it. `None` when the watcher is gone.
fn next_batch(receiver: &Receiver<PathBuf>) -> Option<Vec<PathBuf>> {
    let mut paths = vec![receiver.recv().ok()?];
    let deadline = Instant::now() + LONGEST;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Some(paths);
        }
        match receiver.recv_timeout(left.min(QUIET)) {
            Ok(path) => paths.push(path),
            Err(RecvTimeoutError::Timeout) => return Some(paths),
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn tidy(mut paths: Vec<PathBuf>, root: &Path) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    paths.retain(|path| {
        path.strip_prefix(root)
            .is_ok_and(|path| !is_git_internal(path))
            && seen.insert(path.clone())
    });
    paths
}

fn is_git_internal(path: &Path) -> bool {
    let mut parts = path.iter().skip_while(|part| *part != ".git").skip(1);
    match (parts.next(), parts.next()) {
        (None, _) => false,
        (Some(name), None) => name != "HEAD" && name != "index",
        (Some(_), Some(_)) => true,
    }
}

#[cfg(test)]
mod tests;
