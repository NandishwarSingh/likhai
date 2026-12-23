//! Everything behind typing `likhai` in a terminal.
//!
//! [`parse`] reads the arguments, [`open`] hands them to the running app over
//! a Unix socket and starts the app when none runs, and [`Server`] is the side
//! of the app that listens. Nothing here knows about the window.

mod arguments;
mod client;
mod connection;
mod message;
mod server;
mod socket;

pub use arguments::{Command, HELP, Request, Target, parse};
pub use client::{OpenError, Outcome, open, start_app};
pub use server::{BindError, Reply, Server, Waiting};
pub use socket::default_path;
