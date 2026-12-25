//! Pure-Rust, zero-I/O terminal emulator core (`g3d-vt`).
//!
//! Ghostty-lineage VT parser, packed 8-byte cell page-ring storage, engine-owned
//! row identity and mutation generations, modes, SGR/OSC handlers, pin-based
//! reflow, and UAX #29 grapheme clustering (see `NOTICE` for MIT / Unicode-3.0
//! provenance).

#![forbid(unsafe_code)]

pub mod cell_width;
pub mod term;

pub use term::color::{Palette, Rgb, default_palette};
pub use term::format::{FormatExtras, FormatKind, FormatOptions, format_rows, write_sgr};
pub use term::modes::Mode;
pub use term::page::{
    CLUSTER_BASE, Cell, Page, PageClusterTable, PageStyleTable, RowFlags, RowMeta, RowView, SemanticPrompt, WideTag,
};
pub use term::screen::{CursorStyle, Screen};
pub use term::snapshot::{SnapshotError, decode_snapshot, encode_snapshot};
pub use term::stream::Stream;
pub use term::style::{Style, StyleColor, StyleFlags, Underline};
pub use term::terminal::{ActiveScreen, MouseFormat, MouseTracking, TermEvent, Terminal};
