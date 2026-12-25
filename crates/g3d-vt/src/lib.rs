//! Pure-Rust, zero-I/O terminal emulator core (`g3d-vt`).
//!
//! Ghostty-lineage VT parser, screen state, modes, SGR/OSC handlers, reflow, and UAX #29
//! grapheme clustering shared between `g3d-termd` and `glyph-vt` (see `NOTICE` for MIT /
//! Unicode-3.0 provenance).

#![forbid(unsafe_code)]

pub mod cell_width;
pub mod term;

pub use term::color::{Palette, Rgb, default_palette};
pub use term::modes::Mode;
pub use term::page::{Cell, CellContent, Row};
pub use term::screen::Screen;
pub use term::stream::Stream;
pub use term::style::{Style, StyleColor, StyleFlags, Underline};
pub use term::terminal::{ActiveScreen, MouseFormat, MouseTracking, TermEvent, Terminal};
