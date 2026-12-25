//! The `mouse` op (PROTOCOL.md, "`mouse`"): a pointer event on the terminal's cells, encoded
//! against the terminal's live mouse modes: the tracking the program asked for (9 X10, 1000
//! normal, 1002 button-event, 1003 any-event) and the report format (default, 1005 UTF-8, 1006
//! SGR, 1015 urxvt, 1016 SGR-pixels). The encoder drops what the mode doesn't report, as Ghostty
//! does: motion without 1002/1003, a release under X10, a press of a button X10 has no code for, a
//! cell past 223 in the default format. A wheel the program doesn't hear is Ghostty's alternate
//! scroll on the alternate screen (mode 1007): cursor keys (Surface.zig, `scrollCallback`). It
//! runs on the terminal's owner thread, the one that holds its `Terminal`, as `key` does.
//!
//! Mouse protocol encoding is ported from Ghostty (`src/input/mouse.zig`,
//! `src/input/mouse_encode.zig`, `src/renderer/size.zig`; MIT License, Copyright (c) 2024 Mitchell
//! Hashimoto, Ghostty contributors).

use crate::keys::{self, Mods};
use g3d_vt::{ActiveScreen, Mode as VtMode, MouseFormat, MouseTracking, Terminal};
use g3d_wire::code;
use g3d_wire::msg::{Mouse as WireMouse, MouseAction, MouseButton};

/// Mouse event action (Ghostty `src/input/mouse.zig`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Press,
    Release,
    Motion,
}

/// Mouse button identity (Ghostty `src/input/mouse.zig`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Button {
    Left,
    Middle,
    Right,
    Four,
    Five,
    Six,
    Seven,
    Eight,
    Nine,
    Ten,
    Eleven,
}

/// A `mouse` request, checked: what the mouse encoder gets.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub action: Action,
    /// None: a move with no button held.
    pub button: Option<Button>,
    pub mods: Mods,
    /// The pointer, in cells from the top-left (fractions kept for SGR-pixels).
    pub col: f64,
    pub row: f64,
}

/// True for scroll wheel buttons (X11 buttons 4–7).
pub fn is_wheel_button(b: Button) -> bool {
    matches!(b, Button::Four | Button::Five | Button::Six | Button::Seven)
}

/// Which way a wheel turns, for alternate scroll.
fn wheel_vertical(b: Button) -> Option<bool> {
    match b {
        Button::Four => Some(true),
        Button::Five => Some(false),
        _ => None,
    }
}

/// Checks a `mouse` request. Errors are `(code, message)` for the reply.
pub fn spec(m: &WireMouse) -> Result<Spec, (&'static str, String)> {
    let bad = |m: String| (code::BAD_REQUEST, m);
    if !m.col.is_finite() || !m.row.is_finite() {
        return Err(bad(format!("col and row are numbers of cells, not {} and {}", m.col, m.row)));
    }
    let mut mods = Mods::empty();
    for name in &m.mods {
        mods |= keys::modifier(name).map_err(bad)?;
    }
    let action = match m.action {
        MouseAction::Press => Action::Press,
        MouseAction::Release => Action::Release,
        MouseAction::Move => Action::Motion,
    };
    if m.button.is_wheel() && m.action != MouseAction::Press {
        return Err(bad(format!("a wheel ({}) is a press, not a {:?}", m.button, m.action)));
    }
    if m.button == MouseButton::None && m.action != MouseAction::Move {
        return Err(bad(format!("a {:?} names its button; `none` is for a move with none held", m.action)));
    }
    let button = match m.button {
        MouseButton::None => None,
        MouseButton::Left => Some(Button::Left),
        MouseButton::Middle => Some(Button::Middle),
        MouseButton::Right => Some(Button::Right),
        MouseButton::WheelUp => Some(Button::Four),
        MouseButton::WheelDown => Some(Button::Five),
        MouseButton::WheelLeft => Some(Button::Six),
        MouseButton::WheelRight => Some(Button::Seven),
        MouseButton::Extra(8) => Some(Button::Eight),
        MouseButton::Extra(9) => Some(Button::Nine),
        MouseButton::Extra(10) => Some(Button::Ten),
        MouseButton::Extra(11) => Some(Button::Eleven),
        MouseButton::Extra(n) => return Err(bad(format!("button {n}: the extra buttons are 8..11"))),
    };
    Ok(Spec { action, button, mods, col: m.col, row: m.row })
}

/// The terminal's geometry as the encoder reads it: cols, rows and the cell's size in pixels
/// (`create`'s `cell_px`, what `CSI 14 t` and `CSI 16 t` report).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub cols: u16,
    pub rows: u16,
    pub cell_w: u32,
    pub cell_h: u32,
}

/// The DEC modes the encoder reads from the terminal: tracking, then format.
const MODES: [VtMode; 8] = [
    VtMode::MouseEventX10,
    VtMode::MouseEventNormal,
    VtMode::MouseEventButton,
    VtMode::MouseEventAny,
    VtMode::MouseFormatUtf8,
    VtMode::MouseFormatSgr,
    VtMode::MouseFormatUrxvt,
    VtMode::MouseFormatSgrPixels,
];

/// One terminal's mouse encoder state, on its owner thread.
#[derive(Debug, Default)]
pub struct Mouse {
    /// What the encoder was last set to: the 8 mode bits of [`MODES`] and the geometry. Matching
    /// base `libghostty-vt` encoder caching, cached `(tracking, format)` and `last_cell` are
    /// refreshed only when the mode bitmask or geometry changes.
    set: Option<(u8, Geometry)>,
    tracking: MouseTracking,
    format: MouseFormat,
    /// Last reported viewport cell for motion deduplication (Ghostty's `last_cell`).
    last_cell: Option<(u32, u32)>,
}

impl Mouse {
    pub fn new() -> Result<Self, String> {
        Ok(Self { set: None, tracking: MouseTracking::Off, format: MouseFormat::X10, last_cell: None })
    }

    /// The bytes `s` is in `term`'s current mouse modes (empty: the program didn't ask for it).
    pub fn encode(&mut self, term: &Terminal, g: Geometry, s: &Spec) -> Result<Vec<u8>, String> {
        if !term.is_mouse_tracking() {
            return Ok(match s.button.and_then(wheel_vertical) {
                Some(up) => alternate_scroll(term, up),
                None => Vec::new(),
            });
        }
        if g.cell_w == 0 || g.cell_h == 0 {
            return Err(format!("mouse geometry {g:?}: cell width and height must be non-zero"));
        }
        let modes = MODES.iter().enumerate().fold(0u8, |m, (i, &v)| m | (u8::from(term.modes.get(v)) << i));
        if self.set != Some((modes, g)) {
            self.tracking = term.mouse_tracking;
            self.format = term.mouse_format;
            self.last_cell = None;
            self.set = Some((modes, g));
        }
        let tracking = self.tracking;
        let format = self.format;
        if !should_report(s.action, s.button, tracking) {
            return Ok(Vec::new());
        }
        let (w, h) = (u32::from(g.cols) * g.cell_w, u32::from(g.rows) * g.cell_h);
        if w == 0 || h == 0 {
            return Ok(Vec::new());
        }
        // Clamped to the screen, as a terminal keeps reporting a drag that left it: the last pixel
        // is the last cell's.
        let px =
            |cells: f64, cell: u32, max: u32| (cells * f64::from(cell)).clamp(0.0, f64::from(max.saturating_sub(1)));
        let pos_x = px(s.col, g.cell_w, w) as f32;
        let pos_y = px(s.row, g.cell_h, h) as f32;

        let any_button_pressed = s.button.is_some() && s.action != Action::Release;
        if s.action != Action::Release
            && (pos_x < 0.0 || pos_y < 0.0 || pos_x > w as f32 || pos_y > h as f32)
            && (!matches!(tracking, MouseTracking::Button | MouseTracking::Any) || !any_button_pressed)
        {
            return Ok(Vec::new());
        }

        let grid_cols = u32::from(g.cols).max(1);
        let grid_rows = u32::from(g.rows).max(1);
        let cell_x = ((f64::from(pos_x).max(0.0) / f64::from(g.cell_w)) as u32).min(grid_cols - 1);
        let cell_y = ((f64::from(pos_y).max(0.0) / f64::from(g.cell_h)) as u32).min(grid_rows - 1);
        let cell = (cell_x, cell_y);

        // Motion is reported once per cell (Ghostty's `last_cell`); SGR-pixels reports every move.
        if s.action == Action::Motion && format != MouseFormat::SgrPixels && self.last_cell == Some(cell) {
            return Ok(Vec::new());
        }
        self.last_cell = Some(cell);

        let Some(code) = button_code(s.action, s.button, s.mods, tracking, format) else {
            return Ok(Vec::new());
        };
        Ok(match format {
            MouseFormat::X10 => {
                if cell_x > 222 || cell_y > 222 {
                    Vec::new()
                } else {
                    vec![0x1b, b'[', b'M', 32 + code, 32 + (cell_x as u8) + 1, 32 + (cell_y as u8) + 1]
                }
            }
            MouseFormat::Utf8 => {
                let mut out = Vec::with_capacity(12);
                out.extend_from_slice(b"\x1b[M");
                let mut buf = [0u8; 4];
                for cp in [32 + u32::from(code), cell_x + 33, cell_y + 33] {
                    let Some(ch) = char::from_u32(cp) else {
                        return Ok(Vec::new());
                    };
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                out
            }
            MouseFormat::Sgr => {
                let suffix = if s.action == Action::Release { 'm' } else { 'M' };
                format!("\x1b[<{code};{};{}{suffix}", cell_x + 1, cell_y + 1).into_bytes()
            }
            MouseFormat::Urxvt => format!("\x1b[{};{};{}M", 32 + u16::from(code), cell_x + 1, cell_y + 1).into_bytes(),
            MouseFormat::SgrPixels => {
                let suffix = if s.action == Action::Release { 'm' } else { 'M' };
                let pixel_x = f64::from(pos_x).round() as i32;
                let pixel_y = f64::from(pos_y).round() as i32;
                format!("\x1b[<{code};{pixel_x};{pixel_y}{suffix}").into_bytes()
            }
        })
    }

    /// Encodes a synthesized release of `button` at `(col, row)` with no modifiers in `term`'s
    /// current mouse modes (used by 1.9 `mouse_grab` on disconnect, takeover, or upgrade cut).
    pub fn encode_release(
        &mut self,
        term: &Terminal,
        g: Geometry,
        button: Button,
        col: f64,
        row: f64,
    ) -> Result<Vec<u8>, String> {
        self.encode(term, g, &Spec { action: Action::Release, button: Some(button), mods: Mods::empty(), col, row })
    }
}

/// Returns true if `action`/`button` should be reported in `tracking` (`mouse_encode.zig`).
fn should_report(action: Action, button: Option<Button>, tracking: MouseTracking) -> bool {
    match tracking {
        MouseTracking::Off => false,
        MouseTracking::X10 => {
            action == Action::Press && matches!(button, Some(Button::Left | Button::Middle | Button::Right))
        }
        MouseTracking::Normal => action != Action::Motion,
        MouseTracking::Button => button.is_some(),
        MouseTracking::Any => true,
    }
}

/// Encodes the X11/SGR button+modifier+motion byte (`mouse_encode.zig`, `buttonCode`).
fn button_code(
    action: Action,
    button: Option<Button>,
    mods: Mods,
    tracking: MouseTracking,
    format: MouseFormat,
) -> Option<u8> {
    let mut acc: u8 = match button {
        None => 3,
        Some(_) if action == Action::Release && !matches!(format, MouseFormat::Sgr | MouseFormat::SgrPixels) => 3,
        Some(Button::Left) => 0,
        Some(Button::Middle) => 1,
        Some(Button::Right) => 2,
        Some(Button::Four) => 64,
        Some(Button::Five) => 65,
        Some(Button::Six) => 66,
        Some(Button::Seven) => 67,
        Some(Button::Eight) => 128,
        Some(Button::Nine) => 129,
        Some(Button::Ten | Button::Eleven) => return None,
    };

    if tracking != MouseTracking::X10 {
        if mods.contains(Mods::SHIFT) {
            acc += 4;
        }
        if mods.contains(Mods::ALT) {
            acc += 8;
        }
        if mods.contains(Mods::CTRL) {
            acc += 16;
        }
    }

    if action == Action::Motion {
        acc += 32;
    }

    Some(acc)
}

/// A wheel notch for a program that hears no mouse: on the alternate screen with alternate
/// scroll on (mode 1007, on by default), a cursor key, ESC O A / ESC O B under DECCKM, else
/// CSI A / CSI B (Ghostty's `scrollCallback`). Anywhere else nothing: the client scrolls its view.
fn alternate_scroll(term: &Terminal, up: bool) -> Vec<u8> {
    if term.active != ActiveScreen::Alternate || !term.modes.get(VtMode::MouseAlternateScroll) {
        return Vec::new();
    }
    let app = term.modes.get(VtMode::CursorKeys);
    let dir = if up { b'A' } else { b'B' };
    if app { vec![0x1b, b'O', dir] } else { vec![0x1b, b'[', dir] }
}

/// Matches Ghostty's `Parser.MAX_PARAMS` (Ghostty `src/terminal/Parser.zig`): a CSI with
/// `params_idx >= 24` (24 or more `;` separators) is dropped without dispatch.
const MAX_CSI_PARAMS: u8 = 24;

const fn mouse_mode_bit(mode: u16) -> u8 {
    match mode {
        9 => 1 << 0,
        1000 => 1 << 1,
        1002 => 1 << 2,
        1003 => 1 << 3,
        _ => 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResetScanState {
    Ground,
    Esc,
    EscInter,
    CsiEntry,
    CsiPriv {
        cur: u16,
        saw_digit: bool,
        params_idx: u8,
        seq_mask: u8,
        saw_sync: bool,
    },
    CsiIgnore,
    DcsEntry,
    DcsParam,
    DcsInter,
    /// Covers both `dcs_passthrough` and `dcs_ignore`, where Ghostty overrides `0x80..=0xFF`
    /// to stay in-state and only `CAN`/`SUB`/`ESC` exit.
    DcsBody,
    /// `osc_string`, where Ghostty overrides `0x20..=0xFF` to stay in-state and only
    /// `BEL`/`CAN`/`SUB`/`ESC` exit.
    OscString,
    /// `sos_pm_apc_string`, where Ghostty keeps the `"anywhere"` C1 transitions (`0x9B` -> CSI,
    /// etc.) active.
    SosPmApc,
}

/// Streaming zero-allocation scanner over raw PTY output that detects candidate mouse-tracking
/// reset edges: `DECRST` (`CSI ? Ps l`) clearing the last active bit of the 4-bit tracking mask
/// (`?9`, `?1000`, `?1002`, `?1003`), `XTRESTORE` (`CSI ? Ps r`) naming a mouse tracking mode,
/// and full terminal reset (`RIS`, `ESC c`).
///
/// Mirrors Ghostty's `parse_table.zig` + `stream.zig`: ground state goes through UTF-8 decoding
/// (only `0x1B` leaves ground; bare `0x9B` stays in ground), while non-ground states honor the
/// VT parse table (`0x9B` enters CSI outside ground/`osc_string`/`dcs_passthrough`/`dcs_ignore`,
/// unlisted `0xA0..=0xFF` bytes are ignored in place without dropping the in-progress sequence,
/// and CSI sequences with `>= 24` `;` separators are dropped). Tracks the 4 mouse tracking modes
/// separately; the owner resyncs the 4-bit mask from `Terminal` after every read and treats any
/// hit while tracking remains on safely by synthesizing the release and recording `cut_released`.
#[derive(Clone, Copy, Debug)]
pub struct MouseResetScanner {
    st: ResetScanState,
    active: u8,
    /// (1.14) Set when a `DECSET 2026` (`CSI ? ... 2026 ... h`) sequence completed in a fed chunk.
    sync_opened: bool,
}

impl Default for MouseResetScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl MouseResetScanner {
    pub fn new() -> Self {
        Self { st: ResetScanState::Ground, active: 0, sync_opened: false }
    }

    /// Returns and clears whether a `DECSET 2026` open sequence was seen since the last call.
    pub fn take_sync_opened(&mut self) -> bool {
        std::mem::replace(&mut self.sync_opened, false)
    }

    /// Synchronizes the 4-bit active mode mask from `Terminal`'s live mode bits after a read.
    pub fn sync_modes(&mut self, x10: bool, normal: bool, button: bool, any: bool) {
        self.active = (u8::from(x10)) | (u8::from(normal) << 1) | (u8::from(button) << 2) | (u8::from(any) << 3);
    }

    /// Scans `bytes` and returns `true` if any mouse-tracking reset (or `XTRESTORE` of a mouse
    /// tracking mode) completed in this chunk. Always advances through the full slice so carry
    /// state stays accurate.
    pub fn feed(&mut self, bytes: &[u8]) -> bool {
        let mut hit = false;
        let mut i = 0;
        while i < bytes.len() {
            if self.st == ResetScanState::Ground {
                // Fast path: Ghostty's ground state goes through UTF-8 decoding, so only 0x1B
                // leaves ground (bare 0x9B and UTF-8-decoded C1 stay in ground).
                let rest = &bytes[i..];
                match rest.iter().position(|&b| b == 0x1b) {
                    None => return hit,
                    Some(p) => i += p,
                }
            }
            let b = bytes[i];
            i += 1;
            match self.st {
                ResetScanState::Ground => {
                    if b == 0x1b {
                        self.st = ResetScanState::Esc;
                    }
                    continue;
                }
                // `dcs_passthrough` and `dcs_ignore` override 0x80..=0xFF to stay in-state.
                ResetScanState::DcsBody => {
                    match b {
                        0x18 | 0x1a => self.st = ResetScanState::Ground,
                        0x1b => self.st = ResetScanState::Esc,
                        _ => {}
                    }
                    continue;
                }
                // `osc_string` overrides 0x20..=0xFF to stay in-state; BEL/CAN/SUB/ESC exit.
                ResetScanState::OscString => {
                    match b {
                        0x07 | 0x18 | 0x1a => self.st = ResetScanState::Ground,
                        0x1b => self.st = ResetScanState::Esc,
                        _ => {}
                    }
                    continue;
                }
                _ => {}
            }
            // All remaining non-ground states honor Ghostty's "anywhere" transitions
            // (`parse_table.zig:56-86`) and ignore unlisted high bytes `0xA0..=0xFF` in place
            // (`parse_table.zig:370`).
            match b {
                0x18 | 0x1a | 0x80..=0x8f | 0x91..=0x97 | 0x99 | 0x9a | 0x9c => {
                    self.st = ResetScanState::Ground;
                    continue;
                }
                0x1b => {
                    self.st = ResetScanState::Esc;
                    continue;
                }
                0x90 => {
                    self.st = ResetScanState::DcsEntry;
                    continue;
                }
                0x98 | 0x9e | 0x9f => {
                    self.st = ResetScanState::SosPmApc;
                    continue;
                }
                0x9b => {
                    self.st = ResetScanState::CsiEntry;
                    continue;
                }
                0x9d => {
                    self.st = ResetScanState::OscString;
                    continue;
                }
                0xa0..=0xff => continue,
                _ => {}
            }
            match self.st {
                ResetScanState::Esc => match b {
                    b'[' => self.st = ResetScanState::CsiEntry,
                    b'P' => self.st = ResetScanState::DcsEntry,
                    b']' => self.st = ResetScanState::OscString,
                    b'X' | b'^' | b'_' => self.st = ResetScanState::SosPmApc,
                    b'c' => {
                        self.active = 0;
                        hit = true;
                        self.st = ResetScanState::Ground;
                    }
                    0x20..=0x2f => self.st = ResetScanState::EscInter,
                    0x30..=0x7e => self.st = ResetScanState::Ground,
                    _ => {}
                },
                ResetScanState::EscInter => {
                    if (0x30..=0x7e).contains(&b) {
                        self.st = ResetScanState::Ground;
                    }
                }
                ResetScanState::CsiEntry => match b {
                    b'?' => {
                        self.st = ResetScanState::CsiPriv {
                            cur: 0,
                            saw_digit: false,
                            params_idx: 0,
                            seq_mask: 0,
                            saw_sync: false,
                        };
                    }
                    0x20..=0x3e => self.st = ResetScanState::CsiIgnore,
                    0x40..=0x7e => self.st = ResetScanState::Ground,
                    _ => {}
                },
                ResetScanState::CsiPriv { mut cur, mut saw_digit, mut params_idx, mut seq_mask, mut saw_sync } => {
                    match b {
                        b'0'..=b'9' => {
                            if params_idx < MAX_CSI_PARAMS {
                                cur = cur.saturating_mul(10).saturating_add(u16::from(b - b'0'));
                                saw_digit = true;
                            }
                            self.st = ResetScanState::CsiPriv { cur, saw_digit, params_idx, seq_mask, saw_sync };
                        }
                        b';' => {
                            if params_idx < MAX_CSI_PARAMS {
                                if saw_digit {
                                    seq_mask |= mouse_mode_bit(cur);
                                    if cur == 2026 {
                                        saw_sync = true;
                                    }
                                }
                                params_idx += 1;
                                cur = 0;
                                saw_digit = false;
                            }
                            self.st = ResetScanState::CsiPriv { cur, saw_digit, params_idx, seq_mask, saw_sync };
                        }
                        b'h' => {
                            if params_idx < MAX_CSI_PARAMS {
                                if saw_digit {
                                    seq_mask |= mouse_mode_bit(cur);
                                    if cur == 2026 {
                                        saw_sync = true;
                                    }
                                }
                                self.active |= seq_mask;
                                if saw_sync {
                                    self.sync_opened = true;
                                }
                            }
                            self.st = ResetScanState::Ground;
                        }
                        b'l' => {
                            if params_idx < MAX_CSI_PARAMS {
                                if saw_digit {
                                    seq_mask |= mouse_mode_bit(cur);
                                }
                                if seq_mask != 0 {
                                    let was_on = self.active != 0;
                                    self.active &= !seq_mask;
                                    if was_on && self.active == 0 {
                                        hit = true;
                                    }
                                }
                            }
                            self.st = ResetScanState::Ground;
                        }
                        b'r' => {
                            if params_idx < MAX_CSI_PARAMS {
                                if saw_digit {
                                    seq_mask |= mouse_mode_bit(cur);
                                }
                                if seq_mask != 0 {
                                    hit = true;
                                }
                            }
                            self.st = ResetScanState::Ground;
                        }
                        0x40..=0x7e => self.st = ResetScanState::Ground,
                        0x20..=0x2f | b':' | 0x3c..=0x3f => self.st = ResetScanState::CsiIgnore,
                        _ => {}
                    }
                }
                ResetScanState::CsiIgnore => {
                    if (0x40..=0x7e).contains(&b) {
                        self.st = ResetScanState::Ground;
                    }
                }
                ResetScanState::DcsEntry => match b {
                    0x20..=0x2f => self.st = ResetScanState::DcsInter,
                    b'0'..=b'9' | b';' | 0x3c..=0x3f => self.st = ResetScanState::DcsParam,
                    b':' | 0x40..=0x7e => self.st = ResetScanState::DcsBody,
                    _ => {}
                },
                ResetScanState::DcsParam => match b {
                    0x20..=0x2f => self.st = ResetScanState::DcsInter,
                    b':' | 0x3c..=0x3f | 0x40..=0x7e => self.st = ResetScanState::DcsBody,
                    _ => {}
                },
                ResetScanState::DcsInter => {
                    if (0x30..=0x7e).contains(&b) {
                        self.st = ResetScanState::DcsBody;
                    }
                }
                ResetScanState::SosPmApc => {}
                ResetScanState::Ground | ResetScanState::DcsBody | ResetScanState::OscString => unreachable!(),
            }
        }
        hit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use g3d_vt::Stream;

    const G: Geometry = Geometry { cols: 80, rows: 24, cell_w: 8, cell_h: 16 };

    fn m(action: MouseAction, button: MouseButton, col: f64, row: f64, mods: &[&str]) -> WireMouse {
        WireMouse { handle: 1, action, button, col, row, mods: mods.iter().map(|s| s.to_string()).collect() }
    }

    fn press(b: MouseButton, col: f64, row: f64) -> WireMouse {
        m(MouseAction::Press, b, col, row, &[])
    }

    fn release(b: MouseButton, col: f64, row: f64) -> WireMouse {
        m(MouseAction::Release, b, col, row, &[])
    }

    fn drag(b: MouseButton, col: f64, row: f64) -> WireMouse {
        m(MouseAction::Move, b, col, row, &[])
    }

    /// Encodes each of `events` in turn, on one encoder, in a fresh terminal that has read `setup`.
    fn run(setup: &[u8], g: Geometry, events: &[WireMouse]) -> Vec<Vec<u8>> {
        let mut t = Terminal::new(usize::from(g.cols), usize::from(g.rows));
        let mut s = Stream::new();
        s.process(setup, &mut t);
        let mut mouse = Mouse::new().unwrap();
        events.iter().map(|e| mouse.encode(&t, g, &spec(e).unwrap()).unwrap()).collect()
    }

    fn one(setup: &[u8], e: WireMouse) -> Vec<u8> {
        run(setup, G, &[e]).remove(0)
    }

    const TRACKING: [(&str, &[u8]); 4] =
        [("x10", b"\x1b[?9h"), ("normal", b"\x1b[?1000h"), ("button", b"\x1b[?1002h"), ("any", b"\x1b[?1003h")];

    /// A press, a drag to the next cell, a release and a move with no button held, column 3 row 5
    /// (cells 4;6 on the wire), in each tracking mode and each format: what each mode reports and
    /// how each format writes it.
    #[test]
    fn tracking_modes_report_what_they_ask_for_in_each_format() {
        let events = [
            press(MouseButton::Left, 3.0, 5.0),
            drag(MouseButton::Left, 4.0, 5.0),
            release(MouseButton::Left, 4.0, 5.0),
            drag(MouseButton::None, 5.0, 5.0),
        ];
        let sgr: [&[u8]; 4] = [b"\x1b[<0;4;6M", b"\x1b[<32;5;6M", b"\x1b[<0;5;6m", b"\x1b[<35;6;6M"];
        // Legacy formats: button + 32, then 32 + the 1-based cell; a release is button 3.
        let x10: [&[u8]; 4] = [b"\x1b[M $&", b"\x1b[M@%&", b"\x1b[M#%&", b"\x1b[MC&&"];
        let urxvt: [&[u8]; 4] = [b"\x1b[32;4;6M", b"\x1b[64;5;6M", b"\x1b[35;5;6M", b"\x1b[67;6;6M"];
        // What each tracking mode reports of the four: X10 the press alone (and no modifiers),
        // normal press and release, button-event the drag too, any-event the bare move too.
        let reports = |mode: &str| match mode {
            "x10" => [true, false, false, false],
            "normal" => [true, false, true, false],
            "button" => [true, true, true, false],
            _ => [true, true, true, true],
        };
        for (format, fsetup, want) in
            [("sgr", &b"\x1b[?1006h"[..], sgr), ("default", b"", x10), ("urxvt", b"\x1b[?1015h", urxvt)]
        {
            for (mode, msetup) in TRACKING {
                let got = run(&[msetup, fsetup].concat(), G, &events);
                for (i, r) in reports(mode).iter().enumerate() {
                    let expect: &[u8] = if *r { want[i] } else { b"" };
                    assert_eq!(got[i], expect, "{mode} {format} event {i}: {:?}", String::from_utf8_lossy(&got[i]));
                }
            }
        }
    }

    #[test]
    fn no_tracking_reports_nothing() {
        for e in
            [press(MouseButton::Left, 1.0, 1.0), drag(MouseButton::None, 2.0, 2.0), press(MouseButton::Right, 0.0, 0.0)]
        {
            assert_eq!(one(b"\x1b[?1006h", e), b"");
        }
    }

    /// Shift, Alt and Control add 4, 8 and 16 (Meta has no bit); X10 tracking carries none.
    #[test]
    fn modifiers_ride_the_button_code() {
        let sgr = b"\x1b[?1000h\x1b[?1006h";
        assert_eq!(one(sgr, m(MouseAction::Press, MouseButton::Left, 0.0, 0.0, &["Shift"])), b"\x1b[<4;1;1M");
        assert_eq!(one(sgr, m(MouseAction::Press, MouseButton::Left, 0.0, 0.0, &["Alt"])), b"\x1b[<8;1;1M");
        assert_eq!(
            one(sgr, m(MouseAction::Press, MouseButton::Right, 0.0, 0.0, &["Control", "Meta"])),
            b"\x1b[<18;1;1M"
        );
        assert_eq!(
            one(sgr, m(MouseAction::Press, MouseButton::Middle, 0.0, 0.0, &["Shift", "Alt", "Control"])),
            b"\x1b[<29;1;1M"
        );
        assert_eq!(
            one(b"\x1b[?9h\x1b[?1006h", m(MouseAction::Press, MouseButton::Left, 0.0, 0.0, &["Control"])),
            b"\x1b[<0;1;1M"
        );
    }

    /// The wheel is buttons 64–67, a press with no release; the extra buttons 128 and 129.
    #[test]
    fn wheel_and_extra_buttons() {
        let sgr = b"\x1b[?1000h\x1b[?1006h";
        assert_eq!(one(sgr, press(MouseButton::WheelUp, 9.0, 2.0)), b"\x1b[<64;10;3M");
        assert_eq!(one(sgr, press(MouseButton::WheelDown, 9.0, 2.0)), b"\x1b[<65;10;3M");
        assert_eq!(one(sgr, press(MouseButton::WheelLeft, 9.0, 2.0)), b"\x1b[<66;10;3M");
        assert_eq!(one(sgr, press(MouseButton::WheelRight, 9.0, 2.0)), b"\x1b[<67;10;3M");
        assert_eq!(one(sgr, m(MouseAction::Press, MouseButton::WheelUp, 0.0, 0.0, &["Control"])), b"\x1b[<80;1;1M");
        assert_eq!(one(sgr, press(MouseButton::Extra(8), 0.0, 0.0)), b"\x1b[<128;1;1M");
        assert_eq!(one(sgr, press(MouseButton::Extra(9), 0.0, 0.0)), b"\x1b[<129;1;1M");
        // Ghostty has no code for 10 and 11: nothing.
        assert_eq!(one(sgr, press(MouseButton::Extra(10), 0.0, 0.0)), b"");
        // X10 tracking reports left, middle and right presses only.
        assert_eq!(one(b"\x1b[?9h\x1b[?1006h", press(MouseButton::WheelUp, 0.0, 0.0)), b"");
        // UTF-8 extended mouse button (8 -> 128 + 32 = U+00A0).
        assert_eq!(one(b"\x1b[?1003h\x1b[?1005h", press(MouseButton::Extra(8), 2.0, 3.0)), "\x1b[M\u{a0}#$".as_bytes());
    }

    /// The default format writes a coordinate as one byte (32 + the 1-based cell), so it stops at
    /// 223 (Ghostty sends nothing past it); UTF-8 (1005) and SGR (1006) go on.
    #[test]
    fn large_coordinates() {
        let wide = Geometry { cols: 300, rows: 300, ..G };
        let at = |setup: &[u8], col| run(setup, wide, &[press(MouseButton::Left, col, 0.0)]).remove(0);
        assert_eq!(at(b"\x1b[?1000h", 222.0), b"\x1b[M \xff!");
        assert_eq!(at(b"\x1b[?1000h", 223.0), b"");
        assert_eq!(at(b"\x1b[?1000h\x1b[?1006h", 222.0), b"\x1b[<0;223;1M");
        assert_eq!(at(b"\x1b[?1000h\x1b[?1006h", 299.0), b"\x1b[<0;300;1M");
        // UTF-8: 32 + 1 + 299 = U+014C.
        assert_eq!(at(b"\x1b[?1000h\x1b[?1005h", 299.0), "\x1b[M \u{14c}!".as_bytes());
        assert_eq!(at(b"\x1b[?1000h\x1b[?1015h", 299.0), b"\x1b[32;300;1M");
    }

    /// SGR-pixels (1016) reports the pointer in the terminal's pixels: the cell size times the
    /// cell position, fractions kept, clamped to the screen's last pixel.
    #[test]
    fn sgr_pixels_reads_the_fraction_in_the_cell_size() {
        let px = b"\x1b[?1003h\x1b[?1016h";
        assert_eq!(one(px, press(MouseButton::Left, 3.5, 5.25)), b"\x1b[<0;28;84M");
        assert_eq!(one(px, release(MouseButton::Left, 3.5, 5.25)), b"\x1b[<0;28;84m");
        let big = Geometry { cell_w: 10, cell_h: 20, ..G };
        assert_eq!(run(px, big, &[press(MouseButton::Left, 2.0, 1.0)]).remove(0), b"\x1b[<0;20;20M");
        // Every pixel moved is a report, even inside one cell.
        let moves = run(px, G, &[drag(MouseButton::None, 1.0, 1.0), drag(MouseButton::None, 1.25, 1.0)]);
        assert_eq!(moves, [b"\x1b[<35;8;16M".to_vec(), b"\x1b[<35;10;16M".to_vec()]);
        assert_eq!(one(px, press(MouseButton::Left, 500.0, -3.0)), b"\x1b[<0;639;0M");
    }

    /// Off the screen a drag is clamped to its edge; cells too.
    #[test]
    fn coordinates_clamp_to_the_screen() {
        let sgr = b"\x1b[?1002h\x1b[?1006h";
        let got = run(
            sgr,
            G,
            &[
                press(MouseButton::Left, 10.0, 10.0),
                drag(MouseButton::Left, 200.0, -5.0),
                release(MouseButton::Left, 200.0, 99.0),
            ],
        );
        assert_eq!(got, [b"\x1b[<0;11;11M".to_vec(), b"\x1b[<32;80;1M".to_vec(), b"\x1b[<0;80;24m".to_vec()]);
    }

    /// Motion is reported once per cell; a press in that cell counts as being there.
    #[test]
    fn motion_reports_once_per_cell() {
        let got = run(
            b"\x1b[?1003h\x1b[?1006h",
            G,
            &[drag(MouseButton::None, 1.1, 1.0), drag(MouseButton::None, 1.9, 1.5), drag(MouseButton::None, 2.0, 1.0)],
        );
        assert_eq!(got, [b"\x1b[<35;2;2M".to_vec(), b"".to_vec(), b"\x1b[<35;3;2M".to_vec()]);
    }

    /// A wheel the program doesn't hear: on the alternate screen, cursor keys (application mode
    /// when DECCKM is on); with alternate scroll off, or on the primary screen, nothing.
    #[test]
    fn a_wheel_without_mouse_reporting_is_alternate_scroll() {
        assert_eq!(one(b"\x1b[?1049h", press(MouseButton::WheelUp, 0.0, 0.0)), b"\x1b[A");
        assert_eq!(one(b"\x1b[?1049h", press(MouseButton::WheelDown, 0.0, 0.0)), b"\x1b[B");
        assert_eq!(one(b"\x1b[?1049h\x1b[?1h", press(MouseButton::WheelUp, 0.0, 0.0)), b"\x1bOA");
        assert_eq!(one(b"\x1b[?1049h\x1b[?1007l", press(MouseButton::WheelUp, 0.0, 0.0)), b"");
        assert_eq!(one(b"\x1b[?1049h", press(MouseButton::WheelLeft, 0.0, 0.0)), b"");
        assert_eq!(one(b"", press(MouseButton::WheelUp, 0.0, 0.0)), b"");
        // A program that hears the mouse gets the wheel as a report, on either screen.
        assert_eq!(one(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h", press(MouseButton::WheelUp, 0.0, 0.0)), b"\x1b[<64;1;1M");
        assert_eq!(one(b"\x1b[?1000h\x1b[?1006h", press(MouseButton::WheelDown, 1.0, 0.0)), b"\x1b[<65;2;1M");
    }

    #[test]
    fn requests_that_name_no_event_are_refused() {
        let refused = |w: WireMouse| spec(&w).unwrap_err();
        assert!(refused(release(MouseButton::WheelUp, 0.0, 0.0)).1.contains("is a press"));
        assert!(refused(drag(MouseButton::WheelDown, 0.0, 0.0)).1.contains("is a press"));
        assert!(refused(press(MouseButton::None, 0.0, 0.0)).1.contains("names its button"));
        assert!(
            refused(m(MouseAction::Press, MouseButton::Left, 0.0, 0.0, &["Hyperdrive"])).1.contains("unknown modifier")
        );
        assert!(refused(press(MouseButton::Extra(12), 0.0, 0.0)).1.contains("8..11"));
        assert!(refused(press(MouseButton::Left, f64::NAN, 0.0)).1.contains("numbers of cells"));
        assert_eq!(refused(press(MouseButton::Left, 0.0, f64::INFINITY)).0, code::BAD_REQUEST);
    }

    /// PROTOCOL.md's table of reports is what termd sends: each row's event in each column's mode.
    #[test]
    fn protocol_md_mouse_table_is_what_termd_sends() {
        let doc = include_str!("../../../docs/PROTOCOL.md");
        let table = doc.split("What a pointer event becomes").nth(1).expect("PROTOCOL.md has the mouse table");
        let modes: [&[u8]; 5] =
            [b"\x1b[?9h", b"\x1b[?1000h", b"\x1b[?1002h", b"\x1b[?1003h\x1b[?1006h", b"\x1b[?1003h\x1b[?1016h"];
        let mut rows = 0;
        for line in table.lines().skip_while(|l| !l.starts_with("| event")).skip(2).take_while(|l| l.starts_with('|')) {
            let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
            let ev: WireMouse =
                serde_json::from_str(&format!(r#"{{"handle":1,{}}}"#, cells[0].trim_matches('`'))).expect(cells[0]);
            for (i, setup) in modes.iter().enumerate() {
                let want = doc_bytes(cells[i + 1]);
                assert_eq!(one(setup, ev.clone()), want, "{} in column {}", cells[0], i + 1);
            }
            rows += 1;
        }
        assert!(rows >= 5, "the table has its rows ({rows})");
    }

    /// Synthesized `mouse_grab` releases (`encode_release`) across every tracking mode and format
    /// termd supports: X10 mode 9 (none), default, UTF-8 (1005), SGR (1006), urxvt (1015), and
    /// SGR-pixels (1016).
    #[test]
    fn encode_release_matches_every_supported_mouse_encoding() {
        let synth = |setup: &[u8], g: Geometry, btn: Button, col: f64, row: f64| -> Vec<u8> {
            let mut t = Terminal::new(usize::from(g.cols), usize::from(g.rows));
            let mut s = Stream::new();
            s.process(setup, &mut t);
            let mut m = Mouse::new().unwrap();
            m.encode_release(&t, g, btn, col, row).unwrap()
        };
        assert_eq!(synth(b"", G, Button::Left, 4.0, 5.0), b"");
        assert_eq!(synth(b"\x1b[?9h", G, Button::Left, 4.0, 5.0), b"");
        assert_eq!(synth(b"\x1b[?1000h", G, Button::Left, 4.0, 5.0), b"\x1b[M#%&");
        assert_eq!(synth(b"\x1b[?1002h", G, Button::Right, 4.0, 5.0), b"\x1b[M#%&");
        let wide = Geometry { cols: 300, rows: 300, ..G };
        assert_eq!(synth(b"\x1b[?1000h", wide, Button::Left, 223.0, 0.0), b"");
        assert_eq!(synth(b"\x1b[?1000h\x1b[?1005h", wide, Button::Left, 299.0, 0.0), "\x1b[M#\u{14c}!".as_bytes());
        assert_eq!(synth(b"\x1b[?1002h\x1b[?1006h", G, Button::Left, 4.0, 5.0), b"\x1b[<0;5;6m");
        assert_eq!(synth(b"\x1b[?1002h\x1b[?1006h", G, Button::Middle, 4.0, 5.0), b"\x1b[<1;5;6m");
        assert_eq!(synth(b"\x1b[?1002h\x1b[?1006h", G, Button::Right, 4.0, 5.0), b"\x1b[<2;5;6m");
        assert_eq!(synth(b"\x1b[?1002h\x1b[?1006h", G, Button::Eight, 4.0, 5.0), b"\x1b[<128;5;6m");
        assert_eq!(synth(b"\x1b[?1002h\x1b[?1006h", G, Button::Nine, 4.0, 5.0), b"\x1b[<129;5;6m");
        assert_eq!(synth(b"\x1b[?1002h\x1b[?1015h", G, Button::Left, 4.0, 5.0), b"\x1b[35;5;6M");
        assert_eq!(synth(b"\x1b[?1003h\x1b[?1016h", G, Button::Left, 3.5, 5.25), b"\x1b[<0;28;84m");
    }

    #[test]
    fn mouse_reset_scanner_matches_ghostty_modes_param_cap_xtrestore_and_c1_csi() {
        // With the corresponding mode active, DECRST, off+on in one chunk, XTRESTORE, RIS,
        // non-ground 0x9B CSI transitions, and high bytes 0xA0..=0xFF inside CSI params all hit.
        for (setup, seq) in [
            (&b"\x1b[?9h"[..], &b"\x1b[?9l"[..]),
            (b"\x1b[?1000h", b"\x1b[?1000l"),
            (b"\x1b[?1002h", b"\x1b[?1002l"),
            (b"\x1b[?1003h", b"\x1b[?1003l"),
            (b"\x1b[?1002h", b"\x1b[?01002l"),
            (b"\x1b[?1002h", b"\x1b[?1002l\x1b[?1002h"),
            (b"\x1b[?1002h", b"\x1b[?1006;1002l"),
            (b"\x1b[?1002h", b"\x1b[?1002;1006l"),
            (b"\x1b[?1003h", b"\x1b[?;1003;l"),
            (b"\x1b[?1002h", b"\x1bc"),
            (b"\x1b[?1002h", b"\x1b[?1002\rl"),
            // XTRESTORE (`CSI ? Ps r`) on a mouse mode is always a candidate hit.
            (b"\x1b[?1002h", b"\x1b[?1002r"),
            (b"\x1b[?1002h", b"\x1b[?25;1002r"),
            // Non-ground 0x9B enters CSI (matching Ghostty `parse_table.zig` anywhere->csi_entry).
            (b"\x1b[?1002h", b"\x1b\x9b?1002l\x1b[?1002h"),
            (b"\x1b[?1002h", b"\x1b[?1002\x9b?1002l\x1b[?1002h"),
            (b"\x1b[?1002h", b"\x1b[?\x9b?1002l\x1b[?1002h"),
            (b"\x1b[?1002h", b"\x1b[\x9b?1002l\x1b[?1002h"),
            (b"\x1b[?1002h", b"\x1bP\x9b?1002l\x1b[?1002h"),
            (b"\x1b[?1002h", b"\x1b_apc\x9b?1002l\x1b[?1002h"),
            // High bytes 0xA0..=0xFF inside CSI params are ignored in place (still dispatches).
            (b"\x1b[?1002h", b"\x1b[?1002\xe2l\x1b[?1002h"),
            (b"\x1b[?1002h", b"\x1b[?1002\xc2r\x1b[?1002h"),
        ] {
            // Confirm g3d-vt itself turns tracking off at some point inside each sequence.
            let mut t = Terminal::new(80, 24);
            let mut stream = Stream::new();
            stream.process(setup, &mut t);
            let mut vt_saw_off = false;
            for &b in seq {
                stream.process(&[b], &mut t);
                if !t.is_mouse_tracking() {
                    vt_saw_off = true;
                }
            }
            assert!(vt_saw_off, "expected terminal to turn tracking off during {seq:?}");

            let mut sc = MouseResetScanner::new();
            assert!(!sc.feed(setup));
            assert!(sc.feed(seq), "expected reset for {seq:?} after {setup:?}");
            // Must also match when split at every single byte boundary.
            for split in 1..seq.len() {
                let mut sc = MouseResetScanner::new();
                sc.feed(setup);
                let a = sc.feed(&seq[..split]);
                let b = sc.feed(&seq[split..]);
                assert!(a || b, "split at {split} missed {seq:?}");
            }
            // And when fed one byte at a time.
            let mut sc = MouseResetScanner::new();
            sc.feed(setup);
            assert!(seq.iter().any(|&b| sc.feed(&[b])), "byte-by-byte missed {seq:?}");
        }

        // 4-bit per-mode tracking: clearing a mode that isn't the last active one does NOT hit.
        {
            let mut sc = MouseResetScanner::new();
            assert!(!sc.feed(b"\x1b[?1002h"));
            assert!(!sc.feed(b"\x1b[?1000l"), "resetting 1000 while 1002 is set must not hit");
            assert!(!sc.feed(b"\x1b[?1000h"));
            assert!(!sc.feed(b"\x1b[?1002l"), "resetting 1002 while 1000 is still set must not hit");
            assert!(sc.feed(b"\x1b[?1000l"), "resetting the last active mode (1000) must hit");
        }

        // Non-resets must NOT trigger (even when 1002 is active), and differential-check against
        // g3d-vt that tracking remains on.
        let non_hits: Vec<Vec<u8>> = vec![
            b"hello world".to_vec(),
            b"\x1b[?1002h".to_vec(),
            b"\x1b[?1000l".to_vec(),
            b"\x1b[?1006l".to_vec(),
            b"\x1b[?25l\x1b[?2026l".to_vec(),
            b"\x1b[?25r".to_vec(),
            b"\x1b[1002l".to_vec(),
            b"\x1b[?1002$l".to_vec(),
            b"\x1b[?1002:1l".to_vec(),
            b"\x1b[?1002\x18l".to_vec(),
            b"\x1b(?1002l".to_vec(),
            b"\x1b([?1002l".to_vec(),
            // Ground-state UTF-8 ignores bare 0x9B and UTF-8 U+259B; OSC/DCS-body override 0x9B.
            b"\x9b?1002l".to_vec(),
            "\u{259b}?1002l".as_bytes().to_vec(),
            "\x1b\u{259b}?1002l".as_bytes().to_vec(),
            b"\x1b]0;\x9b?1002l\x07".to_vec(),
            b"\x1bPq\x9b?1002l\x1b\\".to_vec(),
            b"\x1bP:\x9b?1002l\x1b\\".to_vec(),
            // Over-long parameter list (24 semicolons -> 25 params >= Ghostty MAX_PARAMS=24): ignored.
            format!("\x1b[?1002{}l", ";0".repeat(24)).into_bytes(),
            format!("\x1b[?{}1002l", "0;".repeat(24)).into_bytes(),
        ];
        for seq in &non_hits {
            let mut t = Terminal::new(80, 24);
            let mut stream = Stream::new();
            stream.process(b"\x1b[?1002h", &mut t);
            let mut sc = MouseResetScanner::new();
            sc.feed(b"\x1b[?1002h");
            stream.process(seq, &mut t);
            assert!(t.is_mouse_tracking(), "terminal unexpectedly turned off tracking on {seq:?}");
            assert!(!sc.feed(seq), "unexpected false positive for {seq:?}");
        }

        // Exact parameter-cap boundary: 23 semicolons (24 params == MAX_PARAMS) IS dispatched by
        // g3d-vt and MUST hit in the scanner.
        let at_cap = format!("\x1b[?{}1002l", "0;".repeat(23)).into_bytes();
        let mut t = Terminal::new(80, 24);
        let mut stream = Stream::new();
        stream.process(b"\x1b[?1002h", &mut t);
        let mut sc = MouseResetScanner::new();
        sc.feed(b"\x1b[?1002h");
        stream.process(&at_cap, &mut t);
        assert!(!t.is_mouse_tracking(), "terminal must dispatch 24-param DECRST");
        assert!(sc.feed(&at_cap), "scanner must hit at exact 24-param cap");
    }

    /// (1.14, T-c) `MouseResetScanner::take_sync_opened` detects `DECSET 2026` (`CSI ? ... 2026 ... h`)
    /// across split chunks, multi-parameter lists, and the exact 24-parameter cap, while ignoring
    /// non-private CSI, `DECRST`/`XTRESTORE`, intermediates/subparams, over-cap lists, and OSC/DCS
    /// strings.
    #[test]
    fn sync_open_scanner_matches_decset_2026_and_ignores_non_private_malformed_and_strings() {
        // Basic DECSET 2026 and take-clears-flag semantics.
        let mut sc = MouseResetScanner::new();
        assert!(!sc.take_sync_opened());
        sc.feed(b"\x1b[?2026h");
        assert!(sc.take_sync_opened(), "plain ?2026h must latch sync_opened");
        assert!(!sc.take_sync_opened(), "take_sync_opened must clear the flag");

        // Split across two feeds.
        let mut sc = MouseResetScanner::new();
        sc.feed(b"prefix\x1b[?20");
        assert!(!sc.take_sync_opened());
        sc.feed(b"26hsuffix");
        assert!(sc.take_sync_opened(), "split ?2026h across chunks must latch");

        // Multi-parameter lists with mouse tracking modes (both orders) + exact 24-param cap.
        let at_cap = format!("\x1b[?{}2026h", "0;".repeat(23)).into_bytes();
        let hits: &[&[u8]] = &[b"\x1b[?1000;2026h", b"\x1b[?2026;1000h", b"\x1b[?2026h\x1b[?2026l", &at_cap];
        for seq in hits {
            let mut sc = MouseResetScanner::new();
            sc.feed(seq);
            assert!(sc.take_sync_opened(), "expected sync_opened for {seq:?}");
        }
        // Verify ?1000;2026h still records mouse tracking active so a subsequent ?1000l hits.
        let mut sc = MouseResetScanner::new();
        sc.feed(b"\x1b[?1000;2026h");
        assert!(sc.take_sync_opened());
        assert!(sc.feed(b"\x1b[?1000l"), "mouse tracking bit must still be tracked alongside 2026");

        // Non-hits: non-private CSI, DECRST/XTRESTORE, intermediates/subparams, >24 params, OSC/DCS.
        let over_cap_end = format!("\x1b[?{}2026h", "0;".repeat(24)).into_bytes();
        let over_cap_start = format!("\x1b[?2026{}h", ";0".repeat(24)).into_bytes();
        let non_hits: &[&[u8]] = &[
            b"\x1b[2026h",
            b"\x1b[?2026l",
            b"\x1b[?2026r",
            b"\x1b[?2026$p",
            b"\x1b[?2026:1h",
            b"\x9b?2026h",
            b"\x1b]2;x\x9b?2026h\x07",
            b"\x1bPq\x9b?2026h\x1b\\",
            &over_cap_end,
            &over_cap_start,
        ];
        for seq in non_hits {
            let mut sc = MouseResetScanner::new();
            sc.feed(seq);
            assert!(!sc.take_sync_opened(), "unexpected sync_opened for {seq:?}");
        }

        // Scanner recovers cleanly to Ground after OSC/DCS and catches a following real ?2026h.
        let mut sc = MouseResetScanner::new();
        sc.feed(b"\x1b]2;x\x9b?2026h\x07\x1b[?2026h");
        assert!(sc.take_sync_opened(), "real ?2026h after OSC must still latch");
    }

    /// Deterministic differential fuzz (fixed seed, 50,000 cases) comparing `MouseResetScanner`
    /// against `g3d_vt::Terminal::is_mouse_tracking()`: whenever the terminal turns mouse
    /// tracking from on to off at any byte inside a chunk (even if turned right back on later in
    /// the same chunk, and starting from arbitrary active modes and carry parser states), the
    /// scanner MUST report a hit (both unsplit and split at an arbitrary byte boundary).
    #[test]
    fn mouse_reset_scanner_differential_fuzz_against_ghostty() {
        struct Rng(u64);
        impl Rng {
            fn next_u64(&mut self) -> u64 {
                self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^ (z >> 31)
            }
            fn usize(&mut self, n: usize) -> usize {
                (self.next_u64() as usize) % n
            }
            fn byte(&mut self) -> u8 {
                (self.next_u64() & 0xff) as u8
            }
        }

        const CASES: usize = 50_000;
        const PREFIXES: &[&[u8]] = &[
            b"",
            b"\x1b",
            b"\x1b(",
            b"\x1b[",
            b"\x1b[?",
            b"\x1b[?1002",
            b"\x1b[?1002;",
            b"\x1b[?1002:",
            b"\x1b[1",
            b"\x1bP",
            b"\x1bP1",
            b"\x1bP$",
            b"\x1bPq",
            b"\x1bP:",
            b"\x1b]0;",
            b"\x1b_apc",
            b"\xc3",
        ];
        const TOKENS: &[&[u8]] = &[
            b"\x1b",
            b"\x1b[",
            b"\x1b[?",
            b"\x1b[?9l",
            b"\x1b[?1000l",
            b"\x1b[?1002l",
            b"\x1b[?1003l",
            b"\x1b[?1002h",
            b"\x1b[?1002r",
            b"\x1b[?1002s",
            b"\x1bc",
            b"\x1bP",
            b"\x1b]",
            b"\x1b_",
            b"\x1b\\",
            b"\x9b",
            b"\x9b?",
            b"\x90",
            b"\x98",
            b"\x9c",
            b"\x9d",
            b"\x9e",
            b"\x9f",
            b"?",
            b"9",
            b"1000",
            b"1002",
            b"1003",
            b"1006",
            b"0",
            b";",
            b":",
            b"l",
            b"h",
            b"r",
            b"s",
            b"c",
            b"!",
            b"$",
            b"p",
            b"m",
            b"q",
            b"\x07",
            b"\x18",
            b"\x1a",
            b"\x7f",
            b"\r",
            b"\xc2",
            b"\xc3",
            b"\xe2",
            b"\xff",
        ];
        const MODES: [(u16, &[u8], &[u8]); 4] = [
            (9, b"\x1b[?9h", b"\x1b[?9s"),
            (1000, b"\x1b[?1000h", b"\x1b[?1000s"),
            (1002, b"\x1b[?1002h", b"\x1b[?1002s"),
            (1003, b"\x1b[?1003h", b"\x1b[?1003s"),
        ];

        let mut rng = Rng(0x5eed_c0de_1925_7777);
        let mut t = Terminal::new(16, 4);
        let mut stream = Stream::new();
        let mut chunk = Vec::with_capacity(96);
        let mut off_cases = 0usize;

        for case in 0..CASES {
            // Reset parser (CAN -> ground) + full terminal state (RIS).
            stream.process(b"\x18\x1bc", &mut t);
            let mut sc = MouseResetScanner::new();

            // Optionally save some modes while OFF so XTRESTORE can turn them off mid-chunk.
            if rng.usize(4) == 0 {
                let save_mask = (rng.usize(15) + 1) as u8;
                for (bit, &(_, _, save_seq)) in MODES.iter().enumerate() {
                    if (save_mask & (1 << bit)) != 0 {
                        stream.process(save_seq, &mut t);
                    }
                }
            }

            // Enable a random non-empty subset of the 4 mouse tracking modes.
            let init_mask = (rng.usize(15) + 1) as u8;
            for (bit, &(_, set_seq, _)) in MODES.iter().enumerate() {
                if (init_mask & (1 << bit)) != 0 {
                    stream.process(set_seq, &mut t);
                }
            }
            sc.sync_modes((init_mask & 1) != 0, (init_mask & 2) != 0, (init_mask & 4) != 0, (init_mask & 8) != 0);
            assert!(t.is_mouse_tracking());

            // Optionally start both terminal and the scanner in a non-ground carry state.
            let prefix = if rng.usize(10) < 4 { PREFIXES[rng.usize(PREFIXES.len())] } else { b"" };
            if !prefix.is_empty() {
                stream.process(prefix, &mut t);
                let _ = sc.feed(prefix);
                sc.sync_modes(
                    t.modes.get(VtMode::MouseEventX10),
                    t.modes.get(VtMode::MouseEventNormal),
                    t.modes.get(VtMode::MouseEventButton),
                    t.modes.get(VtMode::MouseEventAny),
                );
            }

            // Build the chunk: mix (a) grammar-generated VT tokens + raw/high bytes + param-cap
            // chains and (b) mutated valid reset sequences with arbitrary bytes spliced mid-sequence
            // (directly stressing every in-sequence byte transition such as 0x9B and 0xA0..=0xFF),
            // often followed by a re-enable to exercise off-then-on within one chunk.
            chunk.clear();
            if rng.usize(3) == 0 {
                // Start from a valid disable/restore/RIS sequence for an active mode, optionally
                // preceded by a non-ground introducer + 0x9B, and splice 1..3 arbitrary bytes inside.
                let mut base = Vec::with_capacity(24);
                let mut use_c1_csi = false;
                if rng.usize(2) == 0 {
                    let intro = PREFIXES[rng.usize(PREFIXES.len())];
                    base.extend_from_slice(intro);
                    if rng.usize(2) == 0 {
                        base.push(0x9b);
                        use_c1_csi = true;
                    }
                }
                let mode_idx = loop {
                    let idx = rng.usize(4);
                    if (init_mask & (1 << idx)) != 0 {
                        break idx;
                    }
                };
                let (mnum, _, _) = MODES[mode_idx];
                let csi: &[u8] = if use_c1_csi { b"?" } else { b"\x1b[?" };
                match rng.usize(4) {
                    0 => {
                        base.extend_from_slice(csi);
                        base.extend_from_slice(format!("{mnum}l").as_bytes());
                    }
                    1 => {
                        base.extend_from_slice(csi);
                        base.extend_from_slice(format!("{mnum}r").as_bytes());
                    }
                    2 => base.extend_from_slice(b"\x1bc"),
                    _ => {
                        // Reset every active mode in one multi-param DECRST.
                        base.extend_from_slice(csi);
                        let mut first = true;
                        for (bit, &(num, _, _)) in MODES.iter().enumerate() {
                            if (init_mask & (1 << bit)) != 0 {
                                if !first {
                                    base.push(b';');
                                }
                                base.extend_from_slice(num.to_string().as_bytes());
                                first = false;
                            }
                        }
                        base.push(b'l');
                    }
                }
                let splices = 1 + rng.usize(3);
                for _ in 0..splices {
                    let pos = rng.usize(base.len() + 1);
                    let b = match rng.usize(3) {
                        0 => rng.byte(),
                        1 => 0x80 | (rng.byte() & 0x7f),
                        _ => [0x9b, 0x90, 0x9c, 0x9d, 0x9e, 0xa0, 0xc2, 0xe2, 0xff, 0x1b, 0x18, 0x7f, b':', b'$']
                            [rng.usize(14)],
                    };
                    base.insert(pos, b);
                }
                chunk.extend_from_slice(&base);
            } else {
                let parts = 1 + rng.usize(8);
                for _ in 0..parts {
                    match rng.usize(12) {
                        0 => chunk.push(rng.byte()),
                        1 => {
                            // High byte 0x80..=0xFF to hammer C1 and 0xA0..=0xFF transitions.
                            chunk.push(0x80 | (rng.byte() & 0x7f));
                        }
                        2 => {
                            // Boundary around Ghostty MAX_PARAMS = 24.
                            let n = 22 + rng.usize(4);
                            for _ in 0..n {
                                chunk.extend_from_slice(b"0;");
                            }
                        }
                        _ => chunk.extend_from_slice(TOKENS[rng.usize(TOKENS.len())]),
                    }
                }
            }
            if rng.usize(2) == 0 {
                let (_, set_seq, _) = MODES[rng.usize(MODES.len())];
                chunk.extend_from_slice(set_seq);
            }

            let mut sc_split = sc;
            let mut prev_on = t.is_mouse_tracking();
            let mut saw_off = false;
            for &b in &chunk {
                stream.process(&[b], &mut t);
                let now_on = t.is_mouse_tracking();
                if prev_on && !now_on {
                    saw_off = true;
                }
                prev_on = now_on;
            }
            let hit = sc.feed(&chunk);
            if saw_off {
                off_cases += 1;
                assert!(
                    hit,
                    "case {case}: scanner missed tracking off (init_mask={init_mask:#x}, prefix={prefix:?}, chunk={chunk:?})"
                );
                if chunk.len() > 1 {
                    let k = 1 + rng.usize(chunk.len() - 1);
                    let split_hit = sc_split.feed(&chunk[..k]) || sc_split.feed(&chunk[k..]);
                    assert!(
                        split_hit,
                        "case {case}: split at {k} missed tracking off (init_mask={init_mask:#x}, prefix={prefix:?}, chunk={chunk:?})"
                    );
                }
            }
        }
        assert!(off_cases >= 2_000, "fuzzer should hit many real tracking-off cases (got {off_cases})");
    }

    /// Ghostty 1.0.1 (`V5`): DECRST of any tracking mode turns reporting off on a fresh encoder;
    /// DECRST of any format mode resets encoding format to X10.
    #[test]
    fn decrst_of_sibling_mouse_mode_resets_tracking_and_format_matching_ghostty() {
        let press = |setup: &[u8]| {
            let g = Geometry { cols: 80, rows: 24, cell_w: 8, cell_h: 16 };
            let mut t = Terminal::new(80, 24);
            g3d_vt::Stream::new().process(setup, &mut t);
            let s = Spec { action: Action::Press, button: Some(Button::Left), mods: Mods::empty(), col: 2.0, row: 3.0 };
            Mouse::new().unwrap().encode(&t, g, &s).unwrap()
        };
        for (setup, want) in [
            (&b"\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?1002l"[..], &b""[..]),
            (b"\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?1000l\x1b[?1006l", b""),
            (b"\x1b[?1002h\x1b[?1003l", b""),
            (b"\x1b[?1003h\x1b[?1006h\x1b[?1015h\x1b[?1015l", b"\x1b[M #$"),
            (b"\x1b[?1003h\x1b[?1006h\x1b[?1005l", b"\x1b[M #$"),
        ] {
            assert_eq!(press(setup), want, "setup {:?}", String::from_utf8_lossy(setup));
        }
    }

    /// A table cell as bytes: `ESC`/`CSI` spelled out, `·` a space, `—` nothing.
    fn doc_bytes(cell: &str) -> Vec<u8> {
        if cell == "—" {
            return Vec::new();
        }
        let s =
            cell.trim_matches('`').replace("CSI ", "\x1b[").replace("ESC ", "\x1b").replace(' ', "").replace('·', " ");
        s.into_bytes()
    }
}
