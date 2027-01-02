//! rutty's terminal emulator. `Term` is the state of a terminal, `Parser` feeds it a program's
//! output, `Pty` runs that program, and the window reads lines back out of `Term`.
mod cell;
mod errors;
mod grid;
mod history;
mod parser;
mod pty;
pub mod save;
mod select;
mod term;

#[cfg(test)]
mod long;

pub use cell::{Cell, Color, Style, attr};
pub use errors::{Errors, Number};
pub use history::{in_use, lax};
pub use parser::Parser;
pub use pty::{Child, Command, FairMutex, Input, Sender, Tap, at_shell, run, spawn};
pub use select::{Kind, Point, Selection, Span};
pub use term::{Config, Cursor, Event, Listener, Modes, Scroll, Shape, Size, Term};
