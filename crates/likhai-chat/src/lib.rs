//! A chat with agentNet's boss.
//!
//! The boss is Claude Code, run without a terminal: it reads our messages from
//! its stdin and streams what it says and does to its stdout, one JSON object
//! a line. [`Chat`] owns that process, [`protocol`] turns its lines into
//! [`Event`]s, and nothing here knows about the window.

mod history;
mod process;
pub mod protocol;

pub use history::{HistoryEntry, Session, list_sessions, load_session, sessions_folder};
pub use process::{Chat, Options, Tools};
pub use protocol::{Answer, Event, Image, Permission, Question, QuestionChoice, ToolCall, Usage};
