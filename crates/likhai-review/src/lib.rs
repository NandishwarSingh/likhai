//! Reviewing changes.
//!
//! [`hunks`] splits a change into pieces and puts one piece back.
//! [`tracker`] remembers what a chat changed on disk and writes the undo.

pub mod hunks;
pub mod tracker;

pub use hunks::{Hunk, UndoError, hunks, undo, undo_in_edited};
pub use tracker::{FileChange, Kind, Scope, Tracker, Undone};
