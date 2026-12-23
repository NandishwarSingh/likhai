//! Every file of a project with when it last changed.

use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;

use ignore::WalkState;

use crate::find::is_file;
use crate::rules::{Rules, walk};

/// Lists the same files as [`crate::find::Index`], in no order. Links aren't
/// followed and count as files only when they lead to one. None when there are
/// more than `limit`, which it finds out without reading all of them.
pub fn list(root: &Path, limit: usize) -> Option<Vec<(PathBuf, Metadata)>> {
    let count = AtomicUsize::new(0);
    let (sender, receiver) = channel();
    walk(root).build_parallel().run(|| {
        let sender = sender.clone();
        let count = &count;
        Box::new(move |entry| {
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            let path = entry.path();
            if entry.file_type().is_some_and(|kind| is_file(path, kind))
                && let Ok(data) = path.metadata()
            {
                if count.fetch_add(1, Ordering::Relaxed) >= limit {
                    return WalkState::Quit;
                }
                let _ = sender.send((entry.into_path(), data));
            }
            WalkState::Continue
        })
    });
    drop(sender);
    let files = receiver.into_iter().collect();
    (count.into_inner() <= limit).then_some(files)
}

/// Whether [`list`] would have this file.
pub fn is_listed(root: &Path, path: &Path) -> bool {
    let relative = path.strip_prefix(root);
    relative.is_ok_and(|relative| !Rules::new(root).hides(relative, false))
}
