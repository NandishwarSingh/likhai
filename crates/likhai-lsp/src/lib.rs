//! Language server client.
//!
//! [`Client`] runs one server. [`Manager`] keeps the right ones running for the open files.
//! Neither ever waits for a server, because both are used on the UI thread.

mod client;
mod servers;
pub mod transport;
mod uri;

pub use client::{Client, Event, Level, RequestError, RequestId, ServerSpec};
pub use servers::{
    Language, Manager, ManagerEvent, ServerChoice, find_server, language_id, search_path,
};
pub use uri::{path_to_uri, uri_to_path};
