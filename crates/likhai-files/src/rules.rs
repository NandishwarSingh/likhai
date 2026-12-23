//! Which files belong to the project: one answer for the tree, quick open and search.

use std::path::Path;

use ignore::{IncrementalIgnore, WalkBuilder};

/// Walks everything that `.gitignore`, `.ignore` and `.git/info/exclude` don't hide, and never
/// `.git` itself.
pub(crate) fn walk(root: &Path) -> WalkBuilder {
    // Inside a repository the rules of the folders above count too, as they do for git. Without
    // one, a stray .gitignore in the home folder must not hide the project.
    let in_repository = root.ancestors().any(|folder| folder.join(".git").exists());
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_global(false)
        .require_git(in_repository)
        .parents(in_repository)
        // Git does the same on a Mac.
        .ignore_case_insensitive(true)
        .filter_entry(|entry| entry.file_name() != ".git");
    builder
}

/// Answers for single paths. It reads each ignore file once, so make a new one after a change.
pub(crate) struct Rules(IncrementalIgnore);

impl Rules {
    pub(crate) fn new(root: &Path) -> Rules {
        // One matcher comes back for each folder the builder walks, so there is always one.
        Rules(walk(root).build_matchers().remove(0))
    }

    /// `path` is relative to the root.
    pub(crate) fn hides(&mut self, path: &Path, is_folder: bool) -> bool {
        self.0.matched(path, is_folder).is_ignore()
            || path.components().any(|part| part.as_os_str() == ".git")
    }
}
