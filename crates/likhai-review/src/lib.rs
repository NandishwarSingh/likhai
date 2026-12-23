//! Reviewing changes.
//!
//! [`hunks`] splits a change into pieces and puts one piece back.
//! [`tracker`] remembers what a chat changed on disk and writes the undo.
//! [`recorder`] finds out what each tool of a chat changes, with the copies in
//! [`shadow`].
//! [`patch`] reads a git diff an agent sent back, applies it and takes it back.

pub mod hunks;
pub mod patch;
pub mod recorder;
pub mod shadow;
pub mod tracker;

pub use hunks::{Hunk, UndoError, hunks, undo, undo_in_edited};
pub use patch::{
    ApplyError, LineKind, Patch, PatchFile, PatchHunk, PatchKind, PatchLine, apply, check,
    check_back, take_back,
};
pub use recorder::{Reach, Recorder, Touched};
pub use tracker::{FileChange, Kind, Scope, Tracker, Undone};
