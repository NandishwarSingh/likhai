//! Every file of a project with when it last changed.

use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;

use ignore::WalkState;

use crate::find::is_file;
use crate::rules::{Rules, walk};

/// Lists the same files as [`crate::find::Index`], in no order. Links aren't
/// followed and count as files only when they lead to one.
pub fn list(root: &Path) -> Vec<(PathBuf, Metadata)> {
    let (sender, receiver) = channel();
    walk(root).build_parallel().run(|| {
        let sender = sender.clone();
        Box::new(move |entry| {
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            let path = entry.path();
            if entry.file_type().is_some_and(|kind| is_file(path, kind))
                && let Ok(data) = path.metadata()
            {
                let _ = sender.send((entry.into_path(), data));
            }
            WalkState::Continue
        })
    });
    drop(sender);
    receiver.into_iter().collect()
}

/// Whether [`list`] would have this file.
pub fn is_listed(root: &Path, path: &Path) -> bool {
    let relative = path.strip_prefix(root);
    relative.is_ok_and(|relative| !Rules::new(root).hides(relative, false))
}
