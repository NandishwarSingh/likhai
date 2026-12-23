//! Terminal sessions on Ghostty's terminal core.
//!
//! Each [`Session`] runs on its own threads, so a program that floods its
//! terminal can't hold up the window. The window gets finished [`Frame`]s and
//! sends keys, text and the mouse.

mod frame;
mod keys;
mod links;
mod session;

pub use frame::{Cursor, CursorShape, Frame, Line, Place, Rgb, Run, Scroll, Style};
pub use keys::{KeyPress, Mods};
pub use links::Link;
pub use session::{Colors, Event, Mouse, MouseAction, MouseButton, Options, Session, Size};
