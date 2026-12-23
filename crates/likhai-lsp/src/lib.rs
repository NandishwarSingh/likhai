//! Language server client.
//!
//! [`Client`] runs one server. [`Manager`] keeps the right ones running for the open files.
//! Neither ever waits for a server, because both are used on the UI thread.
//!
//! What a server answers is turned into something an editor can use by [`completion`],
//! [`snippet`], [`edits`] and [`show`]. Those only work on text and know no window.

mod client;
pub mod completion;
pub mod edits;
mod servers;
pub mod show;
pub mod snippet;
pub mod transport;
mod uri;

pub use client::{Client, Event, Level, RequestError, RequestId, ServerSpec};
pub use servers::{
    Condition, Language, Manager, ManagerEvent, ServerChoice, find_server, language_id, search_path,
};
pub use uri::{path_to_uri, uri_to_path};
