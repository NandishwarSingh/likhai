//! The # commands.
//!
//! [`parse`] says whether a line is one. [`explain`] and [`fix`] write the
//! question and read the answer, [`models`] says who can be asked, and [`ask`]
//! asks. Nothing here changes a file or knows about the window.

pub mod ask;
pub mod explain;
pub mod fix;
pub mod keys;
pub mod models;
pub mod parse;
mod snippet;

pub use snippet::Snippet;
