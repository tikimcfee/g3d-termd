//! The `key` op (PROTOCOL.md, "`key`"): a key event as the client's OS resolved it (W3C
//! `KeyboardEvent` semantics), encoded against the terminal's live keyboard modes: Kitty keyboard
//! flags, modifyOtherKeys, application cursor and keypad keys, DECBKM, and alt-sends-escape.
//!
//! Input key definitions and legacy/Kitty/PC-style function-key encoding are ported from Ghostty
//! (`src/input/key.zig`, `src/input/key_mods.zig`, `src/input/key_encode.zig`,
//! `src/input/function_keys.zig`, `src/input/kitty.zig`; MIT License, Copyright (c) 2024 Mitchell
//! Hashimoto, Ghostty contributors). It runs on the terminal's owner thread, the one that holds
//! its `Terminal`.

use g3d_vt::{Mode as VtMode, Terminal};
use g3d_wire::code;
use g3d_wire::msg::{Key as WireKey, KeyAction, OptionAsAlt as WireOptionAsAlt};
use std::collections::HashMap;
use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Sub, SubAssign};
use std::sync::OnceLock;

/// The most `text` one key event carries (an IME's committed phrase fits; pasted text goes by
/// `paste`).
pub const TEXT_MAX: usize = 4096;

/// Modifier bitmask for key and pointer events (Ghostty `src/input/key_mods.zig`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Mods(u8);

impl Mods {
    pub const SHIFT: Self = Self(1 << 0);
    pub const CTRL: Self = Self(1 << 1);
    pub const ALT: Self = Self(1 << 2);
    pub const SUPER: Self = Self(1 << 3);
    pub const CAPS_LOCK: Self = Self(1 << 4);
    pub const NUM_LOCK: Self = Self(1 << 5);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Standard binding-relevant modifiers (shift, ctrl, alt, super), excluding lock keys.
    const fn binding(self) -> Self {
        Self(self.0 & (Self::SHIFT.0 | Self::CTRL.0 | Self::ALT.0 | Self::SUPER.0))
    }

    /// xterm / PC-style / modifyOtherKeys modifier parameter: `1 + shift + 2*alt + 4*ctrl + 8*super`.
    fn xterm_code(self) -> u8 {
        1 + u8::from(self.contains(Self::SHIFT))
            + (u8::from(self.contains(Self::ALT)) << 1)
            + (u8::from(self.contains(Self::CTRL)) << 2)
            + (u8::from(self.contains(Self::SUPER)) << 3)
    }

    /// Kitty keyboard protocol modifier parameter:
    /// `1 + shift + 2*alt + 4*ctrl + 8*super + 64*caps_lock + 128*num_lock`.
    fn kitty_seq_int(self) -> u16 {
        1 + u16::from(self.contains(Self::SHIFT))
            + (u16::from(self.contains(Self::ALT)) << 1)
            + (u16::from(self.contains(Self::CTRL)) << 2)
            + (u16::from(self.contains(Self::SUPER)) << 3)
            + (u16::from(self.contains(Self::CAPS_LOCK)) << 6)
            + (u16::from(self.contains(Self::NUM_LOCK)) << 7)
    }
}

impl BitOr for Mods {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Mods {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for Mods {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for Mods {
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl Sub for Mods {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self {
        Self(self.0 & !rhs.0)
    }
}

impl SubAssign for Mods {
    fn sub_assign(&mut self, rhs: Self) {
        self.0 &= !rhs.0;
    }
}

/// Key event action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Press,
    Repeat,
    Release,
}

/// Physical key codes based on W3C `KeyboardEvent.code` (Ghostty `src/input/key.zig`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Unidentified,

    // "Writing System Keys" § 3.1.1
    Backquote,
    Backslash,
    BracketLeft,
    BracketRight,
    Comma,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Equal,
    IntlBackslash,
    IntlRo,
    IntlYen,
    A,
    B,
    C,
    D,
    E,
    F,
    G,
    H,
    I,
    J,
    K,
    L,
    M,
    N,
    O,
    P,
    Q,
    R,
    S,
    T,
    U,
    V,
    W,
    X,
    Y,
    Z,
    Minus,
    Period,
    Quote,
    Semicolon,
    Slash,

    // "Functional Keys" § 3.1.2
    AltLeft,
    AltRight,
    Backspace,
    CapsLock,
    ContextMenu,
    ControlLeft,
    ControlRight,
    Enter,
    MetaLeft,
    MetaRight,
    ShiftLeft,
    ShiftRight,
    Space,
    Tab,
    Convert,
    KanaMode,
    NonConvert,

    // "Control Pad Section" § 3.2
    Delete,
    End,
    Help,
    Home,
    Insert,
    PageDown,
    PageUp,

    // "Arrow Pad Section" § 3.3
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ArrowUp,

    // "Numpad Section" § 3.4
    NumLock,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadAdd,
    NumpadBackspace,
    NumpadClear,
    NumpadClearEntry,
    NumpadComma,
    NumpadDecimal,
    NumpadDivide,
    NumpadEnter,
    NumpadEqual,
    NumpadMemoryAdd,
    NumpadMemoryClear,
    NumpadMemoryRecall,
    NumpadMemoryStore,
    NumpadMemorySubtract,
    NumpadMultiply,
    NumpadParenLeft,
    NumpadParenRight,
    NumpadSubtract,
    NumpadSeparator,
    NumpadUp,
    NumpadDown,
    NumpadRight,
    NumpadLeft,
    NumpadBegin,
    NumpadHome,
    NumpadEnd,
    NumpadInsert,
    NumpadDelete,
    NumpadPageUp,
    NumpadPageDown,

    // "Function Section" § 3.5
    Escape,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,
    F25,
    F26,
    F27,
    F28,
    F29,
    F30,
    F31,
    F32,
    F33,
    F34,
    F35,
    Fn,
    FnLock,
    PrintScreen,
    ScrollLock,
    Pause,

    // "Media Keys" § 3.6
    BrowserBack,
    BrowserFavorites,
    BrowserForward,
    BrowserHome,
    BrowserRefresh,
    BrowserSearch,
    BrowserStop,
    Eject,
    LaunchApp1,
    LaunchApp2,
    LaunchMail,
    MediaPlayPause,
    MediaSelect,
    MediaStop,
    MediaTrackNext,
    MediaTrackPrevious,
    Power,
    Sleep,
    AudioVolumeDown,
    AudioVolumeMute,
    AudioVolumeUp,
    WakeUp,

    // "Legacy, Non-standard, and Special Keys" § 3.7
    Copy,
    Cut,
    Paste,
}

/// W3C `KeyboardEvent.code` values for every physical key in [`Key`].
const W3C_KEYS: &[(&str, Key)] = &[
    // Writing System Keys § 3.1.1
    ("Backquote", Key::Backquote),
    ("Backslash", Key::Backslash),
    ("BracketLeft", Key::BracketLeft),
    ("BracketRight", Key::BracketRight),
    ("Comma", Key::Comma),
    ("Digit0", Key::Digit0),
    ("Digit1", Key::Digit1),
    ("Digit2", Key::Digit2),
    ("Digit3", Key::Digit3),
    ("Digit4", Key::Digit4),
    ("Digit5", Key::Digit5),
    ("Digit6", Key::Digit6),
    ("Digit7", Key::Digit7),
    ("Digit8", Key::Digit8),
    ("Digit9", Key::Digit9),
    ("Equal", Key::Equal),
    ("IntlBackslash", Key::IntlBackslash),
    ("IntlRo", Key::IntlRo),
    ("IntlYen", Key::IntlYen),
    ("KeyA", Key::A),
    ("KeyB", Key::B),
    ("KeyC", Key::C),
    ("KeyD", Key::D),
    ("KeyE", Key::E),
    ("KeyF", Key::F),
    ("KeyG", Key::G),
    ("KeyH", Key::H),
    ("KeyI", Key::I),
    ("KeyJ", Key::J),
    ("KeyK", Key::K),
    ("KeyL", Key::L),
    ("KeyM", Key::M),
    ("KeyN", Key::N),
    ("KeyO", Key::O),
    ("KeyP", Key::P),
    ("KeyQ", Key::Q),
    ("KeyR", Key::R),
    ("KeyS", Key::S),
    ("KeyT", Key::T),
    ("KeyU", Key::U),
    ("KeyV", Key::V),
    ("KeyW", Key::W),
    ("KeyX", Key::X),
    ("KeyY", Key::Y),
    ("KeyZ", Key::Z),
    ("Minus", Key::Minus),
    ("Period", Key::Period),
    ("Quote", Key::Quote),
    ("Semicolon", Key::Semicolon),
    ("Slash", Key::Slash),
    // Functional Keys § 3.1.2
    ("AltLeft", Key::AltLeft),
    ("AltRight", Key::AltRight),
    ("Backspace", Key::Backspace),
    ("CapsLock", Key::CapsLock),
    ("ContextMenu", Key::ContextMenu),
    ("ControlLeft", Key::ControlLeft),
    ("ControlRight", Key::ControlRight),
    ("Enter", Key::Enter),
    ("MetaLeft", Key::MetaLeft),
    ("MetaRight", Key::MetaRight),
    ("ShiftLeft", Key::ShiftLeft),
    ("ShiftRight", Key::ShiftRight),
    ("Space", Key::Space),
    ("Tab", Key::Tab),
    ("Convert", Key::Convert),
    ("KanaMode", Key::KanaMode),
    ("NonConvert", Key::NonConvert),
    // Control Pad Section § 3.2
    ("Delete", Key::Delete),
    ("End", Key::End),
    ("Help", Key::Help),
    ("Home", Key::Home),
    ("Insert", Key::Insert),
    ("PageDown", Key::PageDown),
    ("PageUp", Key::PageUp),
    // Arrow Pad Section § 3.3
    ("ArrowDown", Key::ArrowDown),
    ("ArrowLeft", Key::ArrowLeft),
    ("ArrowRight", Key::ArrowRight),
    ("ArrowUp", Key::ArrowUp),
    // Numpad Section § 3.4
    ("NumLock", Key::NumLock),
    ("Numpad0", Key::Numpad0),
    ("Numpad1", Key::Numpad1),
    ("Numpad2", Key::Numpad2),
    ("Numpad3", Key::Numpad3),
    ("Numpad4", Key::Numpad4),
    ("Numpad5", Key::Numpad5),
    ("Numpad6", Key::Numpad6),
    ("Numpad7", Key::Numpad7),
    ("Numpad8", Key::Numpad8),
    ("Numpad9", Key::Numpad9),
    ("NumpadAdd", Key::NumpadAdd),
    ("NumpadBackspace", Key::NumpadBackspace),
    ("NumpadClear", Key::NumpadClear),
    ("NumpadClearEntry", Key::NumpadClearEntry),
    ("NumpadComma", Key::NumpadComma),
    ("NumpadDecimal", Key::NumpadDecimal),
    ("NumpadDivide", Key::NumpadDivide),
    ("NumpadEnter", Key::NumpadEnter),
    ("NumpadEqual", Key::NumpadEqual),
    ("NumpadMemoryAdd", Key::NumpadMemoryAdd),
    ("NumpadMemoryClear", Key::NumpadMemoryClear),
    ("NumpadMemoryRecall", Key::NumpadMemoryRecall),
    ("NumpadMemoryStore", Key::NumpadMemoryStore),
    ("NumpadMemorySubtract", Key::NumpadMemorySubtract),
    ("NumpadMultiply", Key::NumpadMultiply),
    ("NumpadParenLeft", Key::NumpadParenLeft),
    ("NumpadParenRight", Key::NumpadParenRight),
    ("NumpadSubtract", Key::NumpadSubtract),
    ("NumpadSeparator", Key::NumpadSeparator),
    ("NumpadUp", Key::NumpadUp),
    ("NumpadDown", Key::NumpadDown),
    ("NumpadRight", Key::NumpadRight),
    ("NumpadLeft", Key::NumpadLeft),
    ("NumpadBegin", Key::NumpadBegin),
    ("NumpadHome", Key::NumpadHome),
    ("NumpadEnd", Key::NumpadEnd),
    ("NumpadInsert", Key::NumpadInsert),
    ("NumpadDelete", Key::NumpadDelete),
    ("NumpadPageUp", Key::NumpadPageUp),
    ("NumpadPageDown", Key::NumpadPageDown),
    // Function Section § 3.5
    ("Escape", Key::Escape),
    ("F1", Key::F1),
    ("F2", Key::F2),
    ("F3", Key::F3),
    ("F4", Key::F4),
    ("F5", Key::F5),
    ("F6", Key::F6),
    ("F7", Key::F7),
    ("F8", Key::F8),
    ("F9", Key::F9),
    ("F10", Key::F10),
    ("F11", Key::F11),
    ("F12", Key::F12),
    ("F13", Key::F13),
    ("F14", Key::F14),
    ("F15", Key::F15),
    ("F16", Key::F16),
    ("F17", Key::F17),
    ("F18", Key::F18),
    ("F19", Key::F19),
    ("F20", Key::F20),
    ("F21", Key::F21),
    ("F22", Key::F22),
    ("F23", Key::F23),
    ("F24", Key::F24),
    ("F25", Key::F25),
    ("F26", Key::F26),
    ("F27", Key::F27),
    ("F28", Key::F28),
    ("F29", Key::F29),
    ("F30", Key::F30),
    ("F31", Key::F31),
    ("F32", Key::F32),
    ("F33", Key::F33),
    ("F34", Key::F34),
    ("F35", Key::F35),
    ("Fn", Key::Fn),
    ("FnLock", Key::FnLock),
    ("PrintScreen", Key::PrintScreen),
    ("ScrollLock", Key::ScrollLock),
    ("Pause", Key::Pause),
    // Media Keys § 3.6
    ("BrowserBack", Key::BrowserBack),
    ("BrowserFavorites", Key::BrowserFavorites),
    ("BrowserForward", Key::BrowserForward),
    ("BrowserHome", Key::BrowserHome),
    ("BrowserRefresh", Key::BrowserRefresh),
    ("BrowserSearch", Key::BrowserSearch),
    ("BrowserStop", Key::BrowserStop),
    ("Eject", Key::Eject),
    ("LaunchApp1", Key::LaunchApp1),
    ("LaunchApp2", Key::LaunchApp2),
    ("LaunchMail", Key::LaunchMail),
    ("MediaPlayPause", Key::MediaPlayPause),
    ("MediaSelect", Key::MediaSelect),
    ("MediaStop", Key::MediaStop),
    ("MediaTrackNext", Key::MediaTrackNext),
    ("MediaTrackPrevious", Key::MediaTrackPrevious),
    ("Power", Key::Power),
    ("Sleep", Key::Sleep),
    ("AudioVolumeDown", Key::AudioVolumeDown),
    ("AudioVolumeMute", Key::AudioVolumeMute),
    ("AudioVolumeUp", Key::AudioVolumeUp),
    ("WakeUp", Key::WakeUp),
    // Legacy, Non-standard, and Special Keys § 3.7
    ("Copy", Key::Copy),
    ("Cut", Key::Cut),
    ("Paste", Key::Paste),
];

/// A `key` request, checked: what the key encoder gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spec {
    pub key: Key,
    pub mods: Mods,
    /// The modifiers that went into making `text` (Shift for `A`, Option for `å`), which an
    /// encoder must not report again.
    pub consumed: Mods,
    pub text: Option<String>,
    /// The key's character with no modifiers, which the Kitty protocol reports.
    pub unshifted: Option<char>,
    pub action: Action,
    /// Whether Alt is Alt for this event (Ghostty's `macos-option-as-alt`, resolved from the
    /// request's `option_as_alt`); false: Option types characters.
    pub option_as_alt: bool,
}

/// Ghostty's key enum is named by W3C `KeyboardEvent.code` values (src/input/key.zig), the
/// letter keys as `A`..`Z` where the W3C says `KeyA`..`KeyZ`; this is that table by W3C name.
fn by_code() -> &'static HashMap<&'static str, Key> {
    static TABLE: OnceLock<HashMap<&'static str, Key>> = OnceLock::new();
    TABLE.get_or_init(|| W3C_KEYS.iter().copied().collect())
}

/// Ghostty's `Key.codepoint()` (src/input/key.zig `codepoint_map`): the character a key makes on
/// a US layout, the fallback for the unshifted character when the client's `key` can't give it.
const US: &[(char, Key)] = &[
    ('a', Key::A),
    ('b', Key::B),
    ('c', Key::C),
    ('d', Key::D),
    ('e', Key::E),
    ('f', Key::F),
    ('g', Key::G),
    ('h', Key::H),
    ('i', Key::I),
    ('j', Key::J),
    ('k', Key::K),
    ('l', Key::L),
    ('m', Key::M),
    ('n', Key::N),
    ('o', Key::O),
    ('p', Key::P),
    ('q', Key::Q),
    ('r', Key::R),
    ('s', Key::S),
    ('t', Key::T),
    ('u', Key::U),
    ('v', Key::V),
    ('w', Key::W),
    ('x', Key::X),
    ('y', Key::Y),
    ('z', Key::Z),
    ('0', Key::Digit0),
    ('1', Key::Digit1),
    ('2', Key::Digit2),
    ('3', Key::Digit3),
    ('4', Key::Digit4),
    ('5', Key::Digit5),
    ('6', Key::Digit6),
    ('7', Key::Digit7),
    ('8', Key::Digit8),
    ('9', Key::Digit9),
    (';', Key::Semicolon),
    (' ', Key::Space),
    ('\'', Key::Quote),
    (',', Key::Comma),
    ('`', Key::Backquote),
    ('.', Key::Period),
    ('/', Key::Slash),
    ('-', Key::Minus),
    ('=', Key::Equal),
    ('[', Key::BracketLeft),
    (']', Key::BracketRight),
    ('\\', Key::Backslash),
    ('\t', Key::Tab),
    ('0', Key::Numpad0),
    ('1', Key::Numpad1),
    ('2', Key::Numpad2),
    ('3', Key::Numpad3),
    ('4', Key::Numpad4),
    ('5', Key::Numpad5),
    ('6', Key::Numpad6),
    ('7', Key::Numpad7),
    ('8', Key::Numpad8),
    ('9', Key::Numpad9),
    ('.', Key::NumpadDecimal),
    ('/', Key::NumpadDivide),
    ('*', Key::NumpadMultiply),
    ('-', Key::NumpadSubtract),
    ('+', Key::NumpadAdd),
    ('=', Key::NumpadEqual),
];

fn us_char(k: Key) -> Option<char> {
    US.iter().find(|(_, key)| *key == k).map(|(c, _)| *c)
}

fn us_key(c: char) -> Option<Key> {
    US.iter().find(|(ch, _)| *ch == c).map(|(_, k)| *k)
}

/// The one character of `s`, if it is exactly one.
fn one_char(s: &str) -> Option<char> {
    let mut it = s.chars();
    let c = it.next()?;
    it.next().is_none().then_some(c)
}

/// `c` lowercased when that is one character (`A` → `a`, `Ф` → `ф`), else `c`.
fn lower(c: char) -> char {
    let mut it = c.to_lowercase();
    match (it.next(), it.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// A keypad key with NumLock off: the browser names the physical key (`Numpad8`) and the logical
/// one (`ArrowUp`). Ghostty's apprt hands its encoder the keypad's navigation key then
/// (`numpad_up`, from the keysym `KP_Up`), which is the cursor key's bytes (`CSI A`) and Kitty's
/// `KP_UP`; the digit would type `8`.
fn keypad_navigation(physical: Key, logical: &str) -> Option<Key> {
    use Key::*;
    let keypad = matches!(
        physical,
        Numpad0
            | Numpad1
            | Numpad2
            | Numpad3
            | Numpad4
            | Numpad5
            | Numpad6
            | Numpad7
            | Numpad8
            | Numpad9
            | NumpadDecimal
    );
    if !keypad {
        return None;
    }
    Some(match logical {
        "ArrowUp" => NumpadUp,
        "ArrowDown" => NumpadDown,
        "ArrowLeft" => NumpadLeft,
        "ArrowRight" => NumpadRight,
        "Home" => NumpadHome,
        "End" => NumpadEnd,
        "PageUp" => NumpadPageUp,
        "PageDown" => NumpadPageDown,
        "Insert" => NumpadInsert,
        "Delete" => NumpadDelete,
        // Keypad 5 with NumLock off (X11's KP_Begin).
        "Clear" => NumpadBegin,
        _ => return None,
    })
}

/// W3C modifier key names (UI Events KeyboardEvent key values, "Modifier keys") → [`Mods`].
/// The ones a terminal has no bit for (`AltGraph`, `Fn`, the lock keys but Caps and Num) are
/// accepted and dropped: they only ever shaped `text`, which the client resolved.
pub(crate) fn modifier(name: &str) -> Result<Mods, String> {
    Ok(match name {
        "Shift" => Mods::SHIFT,
        "Control" => Mods::CTRL,
        "Alt" => Mods::ALT,
        "Meta" | "Super" => Mods::SUPER,
        "CapsLock" => Mods::CAPS_LOCK,
        "NumLock" => Mods::NUM_LOCK,
        "AltGraph" | "Fn" | "FnLock" | "Hyper" | "ScrollLock" | "Symbol" | "SymbolLock" => Mods::empty(),
        other => {
            return Err(format!(
                "unknown modifier {other:?}: give W3C names (Shift, Control, Alt, Meta, CapsLock, NumLock)"
            ));
        }
    })
}

/// Checks a `key` request and works out what the key encoder needs that the W3C event doesn't
/// carry directly: the physical key when `code` is missing, the unshifted character and the
/// consumed modifiers. Errors are `(code, message)` for the reply.
pub fn spec(k: &WireKey) -> Result<Spec, (&'static str, String)> {
    let bad = |m: String| (code::BAD_REQUEST, m);
    if k.text.len() > TEXT_MAX {
        return Err((
            code::TOO_LARGE,
            format!("{} B of text in one key event (at most {TEXT_MAX}); paste it", k.text.len()),
        ));
    }
    if let Some(c) = k.text.chars().find(|c| c.is_control()) {
        return Err(bad(format!(
            "text holds the control character U+{:04X}: send the key that makes it (code, key, mods) and no text",
            u32::from(c)
        )));
    }
    let mut mods = Mods::empty();
    for m in &k.mods {
        mods |= modifier(m).map_err(bad)?;
    }
    let one = one_char(&k.key);
    // The physical key: `code`; else a named `key` (W3C named key values and codes agree for
    // Enter, Tab, Escape, the arrows, F1..F24, …); else the US key of a one-character `key`.
    let table = by_code();
    let key = table
        .get(k.code.as_str())
        .or_else(|| table.get(k.key.as_str()))
        .copied()
        .or_else(|| one.and_then(|c| us_key(lower(c))))
        .unwrap_or(Key::Unidentified);
    let key = keypad_navigation(key, &k.key).unwrap_or(key);
    if key == Key::Unidentified && k.text.is_empty() {
        return Err(bad(format!("key names no key: code {:?}, key {:?} and no text", k.code, k.key)));
    }
    let shift = mods.contains(Mods::SHIFT);
    let alt = mods.contains(Mods::ALT);
    // The unshifted character: the client's own `key` when no modifier that changes characters
    // is held (its layout, not ours); a shifted letter lowercased; else the US layout's, as
    // Ghostty's `Key.codepoint()` gives it; else the key's own character.
    let unshifted = match one {
        Some(c) if !shift && !alt => Some(lower(c)),
        Some(c) if !alt && lower(c) != c => Some(lower(c)),
        _ => None,
    }
    .or_else(|| us_char(key))
    .or(one)
    .filter(|c| !c.is_control() || *c == '\t');
    let mut text = (!k.text.is_empty()).then(|| k.text.clone());
    let base = unshifted.map(String::from);
    // Option made the text: Alt is held and the text is another character than the key's own
    // (`å` on A), as a Mac's Option types one.
    let option_char = alt && text.as_ref().is_some_and(|t| base.as_deref() != Some(t.to_lowercase().as_str()));
    let option_as_alt = match k.option_as_alt {
        WireOptionAsAlt::Auto => !option_char,
        WireOptionAsAlt::True => true,
        WireOptionAsAlt::False => false,
    };
    // Alt as Alt over Option's character: the key's own character instead, with Shift as a US
    // key has it, as Ghostty's macOS apprt translates the key without Option.
    if option_as_alt
        && option_char
        && let Some(c) = unshifted
    {
        text = Some(if shift { g3d_wire::chord::us_shifted(c).unwrap_or(c) } else { c }.to_string());
    }
    let mut consumed = Mods::empty();
    if let Some(t) = &text {
        if shift && base.as_deref() != Some(t.as_str()) {
            consumed |= Mods::SHIFT;
        }
        if !option_as_alt && option_char {
            consumed |= Mods::ALT;
        }
    }
    let action = match k.action.unwrap_or_default() {
        KeyAction::Press => Action::Press,
        KeyAction::Repeat => Action::Repeat,
        KeyAction::Release => Action::Release,
    };
    Ok(Spec { key, mods, consumed, text, unshifted, action, option_as_alt })
}

/// One terminal's key encoder, on its owner thread.
#[derive(Debug, Default)]
pub struct Keyboard;

impl Keyboard {
    pub fn new() -> Result<Self, String> {
        Ok(Self)
    }

    /// The bytes `s` is in `term`'s current modes (empty: it encodes to nothing, as a bare
    /// modifier or a release does outside Kitty's event reporting).
    ///
    /// Alt as a character modifier (`s.option_as_alt` false) follows Ghostty's
    /// `macos-option-as-alt = false` on every daemon platform: no ESC prefix for Alt,
    /// modifyOtherKeys ignores Alt, and Kitty's associated text (flag 16) is kept with Alt held.
    pub fn encode(&mut self, term: &Terminal, s: &Spec) -> Result<Vec<u8>, String> {
        let opts = KeyEncodeOptions::from_terminal(term, s.option_as_alt);
        if opts.kitty_flags == 0
            && !opts.modify_other_keys_state_2
            && let Some(bytes) = legacy_chord(s, opts.alt_esc_prefix)
        {
            return Ok(bytes);
        }
        let mut out = Vec::new();
        if opts.kitty_flags != 0 {
            encode_kitty(&mut out, s, opts);
        } else {
            encode_legacy(&mut out, s, opts);
        }
        Ok(out)
    }
}

const KITTY_REPORT_EVENTS: u8 = 1 << 1;
const KITTY_REPORT_ALTERNATES: u8 = 1 << 2;
const KITTY_REPORT_ALL: u8 = 1 << 3;
const KITTY_REPORT_ASSOCIATED: u8 = 1 << 4;

#[derive(Clone, Copy, Debug)]
struct KeyEncodeOptions {
    cursor_key_application: bool,
    keypad_key_application: bool,
    backarrow_key_mode: bool,
    ignore_keypad_with_numlock: bool,
    alt_esc_prefix: bool,
    modify_other_keys_state_2: bool,
    kitty_flags: u8,
    option_as_alt: bool,
}

impl KeyEncodeOptions {
    fn from_terminal(term: &Terminal, option_as_alt: bool) -> Self {
        Self {
            cursor_key_application: term.modes.get(VtMode::CursorKeys),
            keypad_key_application: term.modes.get(VtMode::KeypadKeys),
            backarrow_key_mode: term.modes.get(VtMode::BackarrowKey),
            ignore_keypad_with_numlock: term.modes.get(VtMode::IgnoreKeypadWithNumlock),
            alt_esc_prefix: term.modes.get(VtMode::AltEscPrefix),
            modify_other_keys_state_2: term.modify_other_keys >= 2,
            kitty_flags: term.kitty_flags(),
            option_as_alt,
        }
    }
}

/// ASCII control check matching Ghostty `key_encode.zig` (`isControl`).
const fn is_ascii_control(cp: u32) -> bool {
    cp < 0x20 || cp == 0x7f
}

/// True when `s` is a single ASCII control byte (`key_encode.zig`, `isControlUtf8`).
fn is_control_utf8(s: &str) -> bool {
    s.len() == 1 && is_ascii_control(u32::from(s.as_bytes()[0]))
}

#[derive(Clone, Copy)]
struct KittyEntry {
    code: u32,
    final_byte: u8,
    modifier: bool,
}

/// Functional key table for the Kitty keyboard protocol (Ghostty `src/input/kitty.zig`).
const fn kitty_entry(k: Key) -> Option<KittyEntry> {
    use Key::*;
    let (code, final_byte, modifier) = match k {
        Escape => (27, b'u', false),
        Enter => (13, b'u', false),
        Tab => (9, b'u', false),
        Backspace => (127, b'u', false),
        Insert => (2, b'~', false),
        Delete => (3, b'~', false),
        ArrowLeft => (1, b'D', false),
        ArrowRight => (1, b'C', false),
        ArrowUp => (1, b'A', false),
        ArrowDown => (1, b'B', false),
        PageUp => (5, b'~', false),
        PageDown => (6, b'~', false),
        Home => (1, b'H', false),
        End => (1, b'F', false),
        CapsLock => (57358, b'u', true),
        ScrollLock => (57359, b'u', false),
        NumLock => (57360, b'u', true),
        PrintScreen => (57361, b'u', false),
        Pause => (57362, b'u', false),
        F1 => (1, b'P', false),
        F2 => (1, b'Q', false),
        F3 => (13, b'~', false),
        F4 => (1, b'S', false),
        F5 => (15, b'~', false),
        F6 => (17, b'~', false),
        F7 => (18, b'~', false),
        F8 => (19, b'~', false),
        F9 => (20, b'~', false),
        F10 => (21, b'~', false),
        F11 => (23, b'~', false),
        F12 => (24, b'~', false),
        F13 => (57376, b'u', false),
        F14 => (57377, b'u', false),
        F15 => (57378, b'u', false),
        F16 => (57379, b'u', false),
        F17 => (57380, b'u', false),
        F18 => (57381, b'u', false),
        F19 => (57382, b'u', false),
        F20 => (57383, b'u', false),
        F21 => (57384, b'u', false),
        F22 => (57385, b'u', false),
        F23 => (57386, b'u', false),
        F24 => (57387, b'u', false),
        F25 => (57388, b'u', false),
        F26 => (57389, b'u', false),
        F27 => (57390, b'u', false),
        F28 => (57391, b'u', false),
        F29 => (57392, b'u', false),
        F30 => (57393, b'u', false),
        F31 => (57394, b'u', false),
        F32 => (57395, b'u', false),
        F33 => (57396, b'u', false),
        F34 => (57397, b'u', false),
        F35 => (57398, b'u', false),
        Numpad0 => (57399, b'u', false),
        Numpad1 => (57400, b'u', false),
        Numpad2 => (57401, b'u', false),
        Numpad3 => (57402, b'u', false),
        Numpad4 => (57403, b'u', false),
        Numpad5 => (57404, b'u', false),
        Numpad6 => (57405, b'u', false),
        Numpad7 => (57406, b'u', false),
        Numpad8 => (57407, b'u', false),
        Numpad9 => (57408, b'u', false),
        NumpadDecimal => (57409, b'u', false),
        NumpadDivide => (57410, b'u', false),
        NumpadMultiply => (57411, b'u', false),
        NumpadSubtract => (57412, b'u', false),
        NumpadAdd => (57413, b'u', false),
        NumpadEnter => (57414, b'u', false),
        NumpadEqual => (57415, b'u', false),
        NumpadSeparator => (57416, b'u', false),
        NumpadLeft => (57417, b'u', false),
        NumpadRight => (57418, b'u', false),
        NumpadUp => (57419, b'u', false),
        NumpadDown => (57420, b'u', false),
        NumpadPageUp => (57421, b'u', false),
        NumpadPageDown => (57422, b'u', false),
        NumpadHome => (57423, b'u', false),
        NumpadEnd => (57424, b'u', false),
        NumpadInsert => (57425, b'u', false),
        NumpadDelete => (57426, b'u', false),
        NumpadBegin => (57427, b'u', false),
        ShiftLeft => (57441, b'u', true),
        ShiftRight => (57447, b'u', true),
        ControlLeft => (57442, b'u', true),
        ControlRight => (57448, b'u', true),
        MetaLeft => (57444, b'u', true),
        MetaRight => (57450, b'u', true),
        AltLeft => (57443, b'u', true),
        AltRight => (57449, b'u', true),
        _ => return None,
    };
    Some(KittyEntry { code, final_byte, modifier })
}

fn push_decimal(out: &mut Vec<u8>, mut n: u32) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

/// Kitty keyboard protocol encoding (Ghostty `src/input/key_encode.zig`, `kitty`).
fn encode_kitty(out: &mut Vec<u8>, s: &Spec, opts: KeyEncodeOptions) {
    let report_events = (opts.kitty_flags & KITTY_REPORT_EVENTS) != 0;
    let report_alternates = (opts.kitty_flags & KITTY_REPORT_ALTERNATES) != 0;
    let report_all = (opts.kitty_flags & KITTY_REPORT_ALL) != 0;
    let report_associated = (opts.kitty_flags & KITTY_REPORT_ASSOCIATED) != 0;

    if s.action == Action::Release {
        if !report_events {
            return;
        }
        if !report_all && matches!(s.key, Key::Enter | Key::Backspace | Key::Tab) {
            return;
        }
    }

    let utf8 = s.text.as_deref().unwrap_or("");
    let all_mods = s.mods;
    let effective_mods = if utf8.is_empty() { s.mods } else { s.mods - s.consumed };
    let binding_mods = effective_mods.binding();

    let entry = kitty_entry(s.key).or_else(|| {
        s.unshifted.filter(|&c| c != '\0').map(|c| KittyEntry { code: u32::from(c), final_byte: b'u', modifier: false })
    });

    // IME confirmation / dead-key commit text on Enter/Backspace.
    if !utf8.is_empty() && !is_control_utf8(utf8) {
        match s.key {
            Key::Backspace => return,
            Key::Enter => {
                out.extend_from_slice(utf8.as_bytes());
                return;
            }
            _ => {}
        }
    }

    if !report_all {
        if binding_mods.is_empty() {
            match s.key {
                Key::Enter => {
                    out.push(b'\r');
                    return;
                }
                Key::Tab => {
                    out.push(b'\t');
                    return;
                }
                Key::Backspace => {
                    out.push(0x7f);
                    return;
                }
                _ => {}
            }
        }
        if !utf8.is_empty()
            && binding_mods.is_empty()
            && s.action != Action::Release
            && !utf8.chars().any(|c| is_ascii_control(u32::from(c)))
        {
            out.extend_from_slice(utf8.as_bytes());
            return;
        }
    }

    let Some(entry) = entry else {
        if s.action == Action::Release || utf8.is_empty() {
            return;
        }
        out.extend_from_slice(utf8.as_bytes());
        return;
    };

    if entry.modifier && !report_all {
        return;
    }

    let event_type: Option<u8> = if report_events {
        Some(match s.action {
            Action::Press => 1,
            Action::Repeat => 2,
            Action::Release => 3,
        })
    } else {
        None
    };

    let mut alternates: [Option<u32>; 2] = [None, None];
    if report_alternates && !is_ascii_control(entry.code) {
        let mut chars = utf8.chars();
        if let Some(cp1) = chars.next() {
            let cp1 = u32::from(cp1);
            if cp1 != entry.code && all_mods.contains(Mods::SHIFT) {
                alternates[0] = Some(cp1);
            }
            let has_cp2 = chars.next().is_some();
            if let Some(base) = us_char(s.key).map(u32::from)
                && base != entry.code
                && cp1 != base
                && !has_cp2
            {
                alternates[1] = Some(base);
            }
        } else if let Some(base) = us_char(s.key).map(u32::from)
            && base != entry.code
        {
            alternates[1] = Some(base);
        }
    }

    let associated_text = if report_associated && event_type != Some(3) {
        let prevents_text = (all_mods.contains(Mods::ALT) && opts.option_as_alt)
            || all_mods.contains(Mods::CTRL)
            || all_mods.contains(Mods::SUPER);
        if prevents_text { "" } else { utf8 }
    } else {
        ""
    };

    let mods_num = u32::from(all_mods.kitty_seq_int());
    if entry.final_byte == b'u' || entry.final_byte == b'~' {
        out.extend_from_slice(b"\x1b[");
        push_decimal(out, entry.code);
        if let Some(shifted) = alternates[0] {
            out.push(b':');
            push_decimal(out, shifted);
        }
        if let Some(base) = alternates[1] {
            if alternates[0].is_none() {
                out.push(b':');
            }
            out.push(b':');
            push_decimal(out, base);
        }

        let mut emit_prior = false;
        if let Some(ev) = event_type
            && ev != 1
        {
            out.push(b';');
            push_decimal(out, mods_num);
            out.push(b':');
            push_decimal(out, u32::from(ev));
            emit_prior = true;
        } else if mods_num > 1 {
            out.push(b';');
            push_decimal(out, mods_num);
            emit_prior = true;
        }

        if !associated_text.is_empty() {
            let mut count = 0usize;
            for c in associated_text.chars() {
                let cp = u32::from(c);
                if is_ascii_control(cp) {
                    continue;
                }
                if count == 0 {
                    if !emit_prior {
                        out.push(b';');
                    }
                    out.push(b';');
                } else {
                    out.push(b':');
                }
                push_decimal(out, cp);
                count += 1;
            }
        }
        out.push(entry.final_byte);
    } else if let Some(ev) = event_type {
        out.extend_from_slice(b"\x1b[1;");
        push_decimal(out, mods_num);
        out.push(b':');
        push_decimal(out, u32::from(ev));
        out.push(entry.final_byte);
    } else if mods_num > 1 {
        out.extend_from_slice(b"\x1b[1;");
        push_decimal(out, mods_num);
        out.push(entry.final_byte);
    } else {
        out.extend_from_slice(&[0x1b, b'[', entry.final_byte]);
    }
}

/// Legacy encoding: PC-style function keys, xterm `modifyOtherKeys` mode 2, C0 control chords,
/// fixterms CSI u, and Alt ESC prefixing (Ghostty `src/input/key_encode.zig`, `legacy`).
fn encode_legacy(out: &mut Vec<u8>, s: &Spec, opts: KeyEncodeOptions) {
    if !matches!(s.action, Action::Press | Action::Repeat) {
        return;
    }

    let utf8 = s.text.as_deref().unwrap_or("");
    let all_mods = s.mods;
    let effective_mods = if utf8.is_empty() { s.mods } else { s.mods - s.consumed };
    let binding_mods = effective_mods.binding();

    if let Some(seq) = pc_style_function_key(s.key, all_mods, opts) {
        let skip_pc_style = if !utf8.is_empty() && !is_control_utf8(utf8) {
            match s.key {
                Key::Backspace => return,
                Key::Enter | Key::Escape => true,
                _ => false,
            }
        } else {
            false
        };
        if !skip_pc_style {
            out.extend_from_slice(&seq);
            return;
        }
    }

    if opts.modify_other_keys_state_2
        && let Some(cp) = one_char(utf8)
    {
        let mut mods = all_mods.binding();
        if !opts.option_as_alt {
            mods -= Mods::ALT;
        }
        if !mods.is_empty() {
            let cp_u32 = u32::from(cp);
            let should_modify = (0x40..=0x7f).contains(&cp_u32) || !(mods - Mods::SHIFT).is_empty() || cp == ' ';
            if should_modify {
                let code = mods.xterm_code();
                out.extend_from_slice(b"\x1b[27;");
                push_decimal(out, u32::from(code));
                out.push(b';');
                push_decimal(out, cp_u32);
                out.push(b'~');
                return;
            }
        }
    }

    if let Some(ch) = ctrl_seq(s.key, utf8, s.unshifted, all_mods) {
        if binding_mods.contains(Mods::ALT) {
            out.push(0x1b);
        }
        out.push(ch);
        return;
    }

    if utf8.is_empty() {
        legacy_alt_prefix(out, s, binding_mods, opts);
        return;
    }

    if all_mods.contains(Mods::CTRL)
        && let Some(mut ch) = one_char(utf8)
    {
        let mut shift = all_mods.contains(Mods::SHIFT);
        let alt = all_mods.contains(Mods::ALT);
        if ch.is_ascii_uppercase() && shift {
            ch = ch.to_ascii_lowercase();
        }
        if s.unshifted != Some(ch) {
            shift = false;
        }
        let seq_int = 1 + u32::from(shift) + (u32::from(alt) << 1) + 4;
        out.extend_from_slice(b"\x1b[");
        push_decimal(out, u32::from(ch));
        out.push(b';');
        push_decimal(out, seq_int);
        out.push(b'u');
        return;
    }

    if legacy_alt_prefix(out, s, binding_mods, opts) {
        return;
    }

    out.extend_from_slice(utf8.as_bytes());
}

fn legacy_alt_prefix(out: &mut Vec<u8>, s: &Spec, binding_mods: Mods, opts: KeyEncodeOptions) -> bool {
    if !binding_mods.contains(Mods::ALT) || !opts.alt_esc_prefix || !opts.option_as_alt {
        return false;
    }
    let utf8 = s.text.as_deref().unwrap_or("");
    if !utf8.is_empty() {
        out.push(0x1b);
        out.extend_from_slice(utf8.as_bytes());
        return true;
    }
    if let Some(u) = s.unshifted.filter(|&c| c != '\0') {
        let mut buf = [0u8; 4];
        out.push(0x1b);
        out.extend_from_slice(u.encode_utf8(&mut buf).as_bytes());
        return true;
    }
    false
}

/// xterm PC-style function keys (Ghostty `src/input/function_keys.zig` + `key_encode.zig`).
fn pc_style_function_key(key: Key, mods: Mods, opts: KeyEncodeOptions) -> Option<Vec<u8>> {
    use Key::*;

    let m = mods.binding();
    let code = m.xterm_code();
    let cursor_app = opts.cursor_key_application;
    let keypad_app = !opts.ignore_keypad_with_numlock && opts.keypad_key_application;
    let modify_other_keys_2 = opts.modify_other_keys_state_2;
    let decbkm = opts.backarrow_key_mode;

    // Cursor & keypad navigation keys.
    let cursor_final = match key {
        ArrowUp | NumpadUp => Some(b'A'),
        ArrowDown | NumpadDown => Some(b'B'),
        ArrowRight | NumpadRight => Some(b'C'),
        ArrowLeft | NumpadLeft => Some(b'D'),
        NumpadBegin => Some(b'E'),
        Home | NumpadHome => Some(b'H'),
        End | NumpadEnd => Some(b'F'),
        _ => None,
    };
    if let Some(ch) = cursor_final {
        return Some(if !m.is_empty() {
            format!("\x1b[1;{code}{}", ch as char).into_bytes()
        } else if cursor_app {
            vec![0x1b, b'O', ch]
        } else {
            vec![0x1b, b'[', ch]
        });
    }

    // Tilde-terminated function & control-pad keys.
    let tilde_num: Option<u8> = match key {
        Insert | NumpadInsert => Some(2),
        Delete | NumpadDelete => Some(3),
        PageUp | NumpadPageUp => Some(5),
        PageDown | NumpadPageDown => Some(6),
        F5 => Some(15),
        F6 => Some(17),
        F7 => Some(18),
        F8 => Some(19),
        F9 => Some(20),
        F10 => Some(21),
        F11 => Some(23),
        F12 => Some(24),
        F13 => Some(25),
        F14 => Some(26),
        Help | F15 => Some(28),
        ContextMenu | F16 => Some(29),
        F17 => Some(31),
        F18 => Some(32),
        F19 => Some(33),
        F20 => Some(34),
        F21 => Some(42),
        F22 => Some(43),
        F23 => Some(44),
        F24 => Some(45),
        F25 => Some(46),
        _ => None,
    };
    if let Some(num) = tilde_num {
        return Some(if !m.is_empty() {
            format!("\x1b[{num};{code}~").into_bytes()
        } else {
            format!("\x1b[{num}~").into_bytes()
        });
    }

    // F1–F4 (F3 uses CSI 13;<mod>~ when modified to avoid colliding with CPR).
    match key {
        F1 => {
            return Some(if !m.is_empty() { format!("\x1b[1;{code}P").into_bytes() } else { b"\x1bOP".to_vec() });
        }
        F2 => {
            return Some(if !m.is_empty() { format!("\x1b[1;{code}Q").into_bytes() } else { b"\x1bOQ".to_vec() });
        }
        F3 => {
            return Some(if !m.is_empty() { format!("\x1b[13;{code}~").into_bytes() } else { b"\x1bOR".to_vec() });
        }
        F4 => {
            return Some(if !m.is_empty() { format!("\x1b[1;{code}S").into_bytes() } else { b"\x1bOS".to_vec() });
        }
        _ => {}
    }

    // Numeric / operator keypad keys.
    let keypad_pair: Option<(u8, u8)> = match key {
        Numpad0 => Some((b'p', b'0')),
        Numpad1 => Some((b'q', b'1')),
        Numpad2 => Some((b'r', b'2')),
        Numpad3 => Some((b's', b'3')),
        Numpad4 => Some((b't', b'4')),
        Numpad5 => Some((b'u', b'5')),
        Numpad6 => Some((b'v', b'6')),
        Numpad7 => Some((b'w', b'7')),
        Numpad8 => Some((b'x', b'8')),
        Numpad9 => Some((b'y', b'9')),
        NumpadDecimal => Some((b'n', b'.')),
        NumpadDivide => Some((b'o', b'/')),
        NumpadMultiply => Some((b'j', b'*')),
        NumpadSubtract => Some((b'm', b'-')),
        NumpadAdd => Some((b'k', b'+')),
        NumpadEnter => Some((b'M', b'\r')),
        _ => None,
    };
    if let Some((suffix, normal)) = keypad_pair {
        return Some(if keypad_app {
            if m.is_empty() { vec![0x1b, b'O', suffix] } else { format!("\x1bO{code}{}", suffix as char).into_bytes() }
        } else {
            vec![normal]
        });
    }

    match key {
        Backspace => {
            if m.is_empty() {
                Some(vec![if decbkm { 0x08 } else { 0x7f }])
            } else if m == Mods::CTRL {
                Some(vec![if decbkm { 0x7f } else { 0x08 }])
            } else if modify_other_keys_2 {
                Some(format!("\x1b[27;{code};127~").into_bytes())
            } else {
                let base = if m.contains(Mods::CTRL) { 0x08 } else { 0x7f };
                Some(if m.contains(Mods::ALT) { vec![0x1b, base] } else { vec![base] })
            }
        }
        Tab => {
            if m.is_empty() {
                Some(vec![b'\t'])
            } else if m == Mods::SHIFT && !modify_other_keys_2 {
                Some(b"\x1b[Z".to_vec())
            } else if m == Mods::ALT && !modify_other_keys_2 {
                Some(b"\x1b\t".to_vec())
            } else {
                Some(format!("\x1b[27;{code};9~").into_bytes())
            }
        }
        Enter => {
            if m.is_empty() {
                Some(vec![b'\r'])
            } else if m == Mods::ALT && !modify_other_keys_2 {
                Some(b"\x1b\r".to_vec())
            } else {
                Some(format!("\x1b[27;{code};13~").into_bytes())
            }
        }
        Escape => {
            if m.is_empty() {
                Some(vec![0x1b])
            } else if m == Mods::ALT && !modify_other_keys_2 {
                Some(b"\x1b\x1b".to_vec())
            } else {
                Some(format!("\x1b[27;{code};27~").into_bytes())
            }
        }
        _ => None,
    }
}

/// C0 control byte translation (Ghostty `src/input/key_encode.zig`, `ctrlSeq`).
fn ctrl_seq(logical_key: Key, utf8: &str, unshifted_codepoint: Option<char>, mods: Mods) -> Option<u8> {
    if !mods.contains(Mods::CTRL) {
        return None;
    }

    let mut unset_mods = mods.binding() - Mods::ALT;

    let mut ch: u8 = if utf8.len() == 1 {
        utf8.as_bytes()[0]
    } else if let Some(cp) = us_char(logical_key)
        && let Ok(byte) = u8::try_from(u32::from(cp))
    {
        if unset_mods != Mods::CTRL {
            return None;
        }
        byte
    } else {
        return None;
    };

    if unset_mods.contains(Mods::SHIFT) && !ch.is_ascii_uppercase() && ch != b'@' {
        unset_mods -= Mods::SHIFT;
    }

    if ch.is_ascii_uppercase()
        && let Some(u) = unshifted_codepoint
        && let Ok(byte) = u8::try_from(u32::from(u))
    {
        ch = byte;
    }

    if unset_mods != Mods::CTRL {
        return None;
    }

    Some(match ch {
        b' ' | b'2' | b'@' => 0,
        b'/' | b'7' | b'_' => 31,
        b'0' => 48,
        b'1' => 49,
        b'3' => 27,
        b'4' | b'\\' => 28,
        b'5' | b']' => 29,
        b'6' | b'^' | b'~' => 30,
        b'8' | b'?' => 127,
        b'9' => 57,
        b'a' => 1,
        b'b' => 2,
        b'c' => 3,
        b'd' => 4,
        b'e' => 5,
        b'f' => 6,
        b'g' => 7,
        b'h' => 8,
        b'j' => 10,
        b'k' => 11,
        b'l' => 12,
        b'n' => 14,
        b'o' => 15,
        b'p' => 16,
        b'q' => 17,
        b'r' => 18,
        b's' => 19,
        b't' => 20,
        b'u' => 21,
        b'v' => 22,
        b'w' => 23,
        b'x' => 24,
        b'y' => 25,
        b'z' => 26,
        _ => return None,
    })
}

/// What a program that asked for no keyboard mode (no Kitty flags, no modifyOtherKeys) gets for
/// the chords where Ghostty's legacy encoding speaks a protocol the program never asked for:
/// xterm's bytes with modifyOtherKeys off, which a plain readline program reads (and the wall's
/// own encoder sent before termd encoded keys). `None`: Ghostty's encoding stands.
///
/// - Enter with Shift, Ctrl or Super is `\r` (Ghostty: `CSI 27;2;13~`, which bash runs as junk);
///   with Alt too, `ESC \r`.
/// - Ctrl+Shift+letter is the letter's C0 byte, as Ctrl+letter (Ghostty: fixterms' `CSI 97;6u`).
/// - Ctrl+`[`, Ctrl+I and Ctrl+M are ESC, TAB and CR (Ghostty leaves them to fixterms' CSI u
///   on purpose, key_encode.zig `ctrlSeq`); with Alt, ESC first.
/// - Ctrl+Backspace is `^W`, readline's and zsh's word rubout: VS Code's terminal binds it so
///   (`deleteWordLeft`), since a browser keeps Ctrl+W for itself (Ghostty: `^H`, one character).
/// - Super/Meta+<char> (without Control, whenever Alt would not ESC-prefix it: no Alt,
///   `option_as_alt` false, or DEC mode 1036 off) produces nothing on every host OS (Ghostty
///   suppresses Super+<char> text only when compiled for macOS, so a remote Linux termd would
///   otherwise type stray letters for an unbound Cmd+<char> or Cmd+Option+<char> from a macOS
///   client).
fn legacy_chord(s: &Spec, alt_esc_prefix: bool) -> Option<Vec<u8>> {
    if !matches!(s.action, Action::Press | Action::Repeat) {
        return None;
    }
    let (shift, ctrl, alt, sup) = (
        s.mods.contains(Mods::SHIFT),
        s.mods.contains(Mods::CTRL),
        s.mods.contains(Mods::ALT),
        s.mods.contains(Mods::SUPER),
    );
    let with_alt = |b: u8| if alt { vec![0x1b, b] } else { vec![b] };
    match s.key {
        Key::Enter | Key::NumpadEnter if (shift || ctrl || sup) && s.text.is_none() => Some(with_alt(b'\r')),
        Key::Backspace if ctrl && !shift && !alt && !sup => Some(vec![0x17]),
        _ if sup && !ctrl && s.text.is_some() && (!alt || !s.option_as_alt || !alt_esc_prefix) => Some(Vec::new()),
        _ if ctrl && !sup => match s.unshifted {
            Some(c @ 'a'..='z') if shift => Some(with_alt(c as u8 - b'a' + 1)),
            Some('[') if !shift => Some(with_alt(0x1b)),
            Some('i') if !shift => Some(with_alt(b'\t')),
            Some('m') if !shift => Some(with_alt(b'\r')),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use g3d_vt::Stream;

    fn w(code: &str, key: &str, mods: &[&str], text: &str) -> WireKey {
        WireKey {
            handle: 1,
            code: code.into(),
            key: key.into(),
            mods: mods.iter().map(|m| m.to_string()).collect(),
            text: text.into(),
            action: None,
            option_as_alt: WireOptionAsAlt::Auto,
        }
    }

    /// Encodes `k` in a fresh terminal that has read `setup`.
    fn enc(setup: &[u8], k: &WireKey) -> Vec<u8> {
        let mut t = Terminal::new(80, 24);
        let mut s = Stream::new();
        s.process(setup, &mut t);
        Keyboard::new().unwrap().encode(&t, &spec(k).unwrap()).unwrap()
    }

    /// [`w`] with `option_as_alt` set.
    fn wo(code: &str, key: &str, mods: &[&str], text: &str, o: WireOptionAsAlt) -> WireKey {
        WireKey { option_as_alt: o, ..w(code, key, mods, text) }
    }

    /// The program's keyboard modes the Option table is measured in: none, Kitty disambiguate,
    /// Kitty all flags, modifyOtherKeys 2.
    const MODES: [&[u8]; 4] = [b"", b"\x1b[>1u", b"\x1b[>31u", b"\x1b[>4;2m"];

    /// `k` in each of [`MODES`].
    fn in_modes(k: &WireKey) -> Vec<Vec<u8>> {
        MODES.iter().map(|m| enc(m, k)).collect()
    }

    /// What a macOS browser sends for Option+A on a US layout (Chrome and Safari alike: `key` is
    /// the character Option typed, `altKey` set) reaches the program as Ghostty's default
    /// `macos-option-as-alt = false` sends it, in every mode (MACOS.md, "Keys"); an Alt whose text
    /// is the key's own character (`g3d key alt+a`, a Linux browser) is Alt in every mode.
    #[test]
    fn a_macos_option_character_is_its_text_and_alt_as_alt_is_alt() {
        let opt_a = w("KeyA", "å", &["Alt"], "å");
        let ghostty_default: [&[u8]; 4] = ["å".as_bytes(), "å".as_bytes(), b"\x1b[97;3;229u", "å".as_bytes()];
        assert_eq!(in_modes(&opt_a), ghostty_default);
        let alt_a = w("KeyA", "a", &["Alt"], "a");
        let alt: [&[u8]; 4] = [b"\x1ba", b"\x1b[97;3u", b"\x1b[97;3u", b"\x1b[27;3;97~"];
        assert_eq!(in_modes(&alt_a), alt);
        // Shift+Option, Ctrl+Option: Option's character, the other modifiers as they are.
        let opt_shift_a = w("KeyA", "Å", &["Alt", "Shift"], "Å");
        assert_eq!(enc(b"", &opt_shift_a), "Å".as_bytes());
        assert_eq!(enc(b"\x1b[>31u", &opt_shift_a), b"\x1b[97:197;4;197u");
        let ctrl_opt_a = w("KeyA", "å", &["Alt", "Control"], "å");
        assert_eq!(enc(b"\x1b[>4;2m", &ctrl_opt_a), b"\x1b[27;5;229~");
        assert_eq!(enc(b"\x1b[>31u", &ctrl_opt_a), b"\x1b[97;7u", "Control keeps the text out");
        // A held key repeats with its text after the event type.
        let repeat = WireKey { action: Some(KeyAction::Repeat), ..opt_a.clone() };
        assert_eq!(enc(b"\x1b[>31u", &repeat), b"\x1b[97;3:2;229u");
        // A dead key (Option+E) types nothing; the next key's text is the composed character.
        assert_eq!(enc(b"", &w("KeyE", "é", &[], "é")), "é".as_bytes());
    }

    /// `option_as_alt: false` is Ghostty's default for every event: Alt never ESC-prefixes, isn't
    /// counted by modifyOtherKeys and keeps Kitty's text, so even `alt+a` types `a`. Keys without
    /// text keep Alt (an arrow's modifier field).
    #[test]
    fn option_as_alt_false_makes_alt_a_character_modifier() {
        let f = WireOptionAsAlt::False;
        let ghostty_default: [&[u8]; 4] = ["å".as_bytes(), "å".as_bytes(), b"\x1b[97;3;229u", "å".as_bytes()];
        assert_eq!(in_modes(&wo("KeyA", "å", &["Alt"], "å", f)), ghostty_default);
        let alt_a: [&[u8]; 4] = [b"a", b"\x1b[97;3u", b"\x1b[97;3;97u", b"a"];
        assert_eq!(in_modes(&wo("KeyA", "a", &["Alt"], "a", f)), alt_a);
        let left = wo("ArrowLeft", "ArrowLeft", &["Alt"], "", f);
        assert_eq!(in_modes(&left), in_modes(&w("ArrowLeft", "ArrowLeft", &["Alt"], "")));
        assert_eq!(enc(b"", &left), b"\x1b[1;3D");
        // Control still makes its byte, ESC-prefixed for Alt as Ghostty's C0 path does.
        assert_eq!(enc(b"", &wo("KeyC", "c", &["Alt", "Control"], "c", f)), b"\x1b\x03");
    }

    /// `option_as_alt: true` is Alt for every event: Option+A is Alt+A, the key's own character
    /// (with Shift as a US key has it) in place of Option's.
    #[test]
    fn option_as_alt_true_makes_option_alt() {
        let t = WireOptionAsAlt::True;
        let alt_a: [&[u8]; 4] = [b"\x1ba", b"\x1b[97;3u", b"\x1b[97;3u", b"\x1b[27;3;97~"];
        assert_eq!(in_modes(&wo("KeyA", "å", &["Alt"], "å", t)), alt_a);
        assert_eq!(in_modes(&wo("KeyA", "a", &["Alt"], "a", t)), alt_a);
        assert_eq!(enc(b"", &wo("Digit1", "⁄", &["Alt", "Shift"], "⁄", t)), b"\x1b!");
        assert_eq!(enc(b"", &wo("KeyA", "Å", &["Alt", "Shift"], "Å", t)), b"\x1bA");
    }

    #[test]
    fn the_w3c_code_table_covers_the_keys_a_browser_sends() {
        for (code, key) in [
            ("KeyA", Key::A),
            ("KeyZ", Key::Z),
            ("Digit1", Key::Digit1),
            ("Enter", Key::Enter),
            ("ArrowLeft", Key::ArrowLeft),
            ("ShiftLeft", Key::ShiftLeft),
            ("NumpadEnter", Key::NumpadEnter),
            ("F12", Key::F12),
            ("Backquote", Key::Backquote),
        ] {
            assert_eq!(by_code().get(code), Some(&key), "{code}");
        }
        assert_eq!(by_code().len(), W3C_KEYS.len(), "no duplicate W3C code names");
    }

    #[test]
    fn a_key_is_found_by_code_then_by_name_then_by_character() {
        assert_eq!(spec(&w("KeyQ", "a", &[], "a")).unwrap().key, Key::Q, "the physical key wins (AZERTY)");
        assert_eq!(spec(&w("", "Enter", &[], "")).unwrap().key, Key::Enter);
        assert_eq!(spec(&w("", "/", &[], "/")).unwrap().key, Key::Slash);
        assert_eq!(spec(&w("", "é", &[], "é")).unwrap().key, Key::Unidentified);
        assert_eq!(spec(&w("", "", &[], "")).unwrap_err().0, code::BAD_REQUEST);
        assert_eq!(spec(&w("KeyA", "a", &["Hyperdrive"], "a")).unwrap_err().0, code::BAD_REQUEST);
        assert_eq!(spec(&w("KeyC", "c", &["Control"], "\x03")).unwrap_err().0, code::BAD_REQUEST);
        let long = "x".repeat(TEXT_MAX + 1);
        assert_eq!(spec(&w("", "", &[], &long)).unwrap_err().0, code::TOO_LARGE);
    }

    #[test]
    fn the_unshifted_character_and_what_made_the_text() {
        let s = spec(&w("KeyA", "A", &["Shift"], "A")).unwrap();
        assert_eq!((s.unshifted, s.consumed), (Some('a'), Mods::SHIFT));
        let s = spec(&w("Digit1", "!", &["Shift"], "!")).unwrap();
        assert_eq!((s.unshifted, s.consumed), (Some('1'), Mods::SHIFT));
        // A Russian layout's letter: its own character, not the US one.
        let s = spec(&w("KeyA", "Ф", &["Shift"], "Ф")).unwrap();
        assert_eq!(s.unshifted, Some('ф'));
        // Option-as-character on macOS: the text is the client's, and Option made it.
        let s = spec(&w("KeyA", "å", &["Alt"], "å")).unwrap();
        assert_eq!((s.unshifted, s.consumed, s.option_as_alt), (Some('a'), Mods::ALT, false));
        // The same event with Option as Alt: the key's own character, nothing consumed.
        let s = spec(&wo("KeyA", "å", &["Alt"], "å", WireOptionAsAlt::True)).unwrap();
        assert_eq!((s.text.as_deref(), s.consumed, s.option_as_alt), (Some("a"), Mods::empty(), true));
        // Alt as Alt: nothing consumed.
        let s = spec(&w("KeyA", "a", &["Alt"], "a")).unwrap();
        assert_eq!((s.unshifted, s.consumed), (Some('a'), Mods::empty()));
        let s = spec(&w("Enter", "Enter", &["Shift"], "")).unwrap();
        assert_eq!((s.unshifted, s.consumed, s.text), (None, Mods::empty(), None));
    }

    /// Shift+Enter is `CSI 13;2u` to a program that pushed Kitty flags, and `\r` to one that
    /// asked for no keyboard mode (xterm with modifyOtherKeys off), not
    /// Ghostty's legacy `CSI 27;2;13~`, which bash and python run as junk. Enter alone is `\r`
    /// either way; under modifyOtherKeys 2 the program asked for xterm's `CSI 27;2;13~`.
    #[test]
    fn shift_enter_is_csi_u_under_kitty_flags_and_a_carriage_return_without() {
        let k = w("Enter", "Enter", &["Shift"], "");
        let enter = w("Enter", "Enter", &[], "");
        assert_eq!(enc(b"", &k), b"\r");
        assert_eq!(enc(b"", &w("Enter", "Enter", &["Control"], "")), b"\r");
        assert_eq!(enc(b"", &w("Enter", "Enter", &["Control", "Shift"], "")), b"\r");
        assert_eq!(enc(b"", &w("Enter", "Enter", &["Alt", "Shift"], "")), b"\x1b\r");
        assert_eq!(enc(b"", &w("NumpadEnter", "Enter", &["Shift"], "")), b"\r");
        assert_eq!(enc(b"", &enter), b"\r");
        assert_eq!(enc(b"\x1b[>1u", &k), b"\x1b[13;2u");
        assert_eq!(enc(b"\x1b[>1u", &enter), b"\r");
        assert_eq!(enc(b"\x1b[>4;2m", &k), b"\x1b[27;2;13~");
        // The flags are a stack: popping them is legacy again.
        assert_eq!(enc(b"\x1b[>1u\x1b[<u", &k), b"\r");
        // A release encodes nothing outside Kitty's event reporting.
        let mut rel = k.clone();
        rel.action = Some(KeyAction::Release);
        assert_eq!(enc(b"", &rel), b"");
    }

    /// The legacy chords a plain readline program reads as xterm (modifyOtherKeys off) sends
    /// them, where Ghostty's legacy encoding sends fixterms' CSI u; a program that asked for a
    /// keyboard mode still gets Ghostty's.
    #[test]
    fn legacy_control_chords_are_xterms() {
        assert_eq!(enc(b"", &w("KeyA", "A", &["Control", "Shift"], "A")), b"\x01");
        assert_eq!(enc(b"", &w("KeyA", "A", &["Control", "Shift", "Alt"], "A")), b"\x1b\x01");
        assert_eq!(enc(b"", &w("BracketLeft", "[", &["Control"], "[")), b"\x1b");
        assert_eq!(enc(b"", &w("KeyI", "i", &["Control"], "i")), b"\t");
        assert_eq!(enc(b"", &w("KeyM", "m", &["Control"], "m")), b"\r");
        assert_eq!(enc(b"", &w("Backspace", "Backspace", &["Control"], "")), b"\x17");
        assert_eq!(enc(b"", &w("Backspace", "Backspace", &[], "")), b"\x7f");
        assert_eq!(enc(b"", &w("KeyC", "c", &["Control"], "c")), b"\x03");
        // Under Kitty flags, Ghostty's.
        assert_eq!(enc(b"\x1b[>1u", &w("KeyA", "A", &["Control", "Shift"], "A")), b"\x1b[97;6u");
        assert_eq!(enc(b"\x1b[>1u", &w("BracketLeft", "[", &["Control"], "[")), b"\x1b[91;5u");
        assert_eq!(enc(b"\x1b[>4;2m", &w("KeyA", "A", &["Control", "Shift"], "A")), b"\x1b[27;6;65~");
    }

    /// A keypad key with NumLock off is its navigation key, as Ghostty's apprt gives it: the
    /// cursor key's bytes, and Kitty's KP_ codes; with NumLock on, the digit.
    #[test]
    fn keypad_keys_with_numlock_off_navigate() {
        assert_eq!(enc(b"", &w("Numpad8", "ArrowUp", &[], "")), b"\x1b[A");
        assert_eq!(enc(b"", &w("Numpad1", "End", &[], "")), b"\x1b[F");
        assert_eq!(enc(b"", &w("NumpadDecimal", "Delete", &[], "")), b"\x1b[3~");
        assert_eq!(enc(b"", &w("Numpad9", "PageUp", &[], "")), b"\x1b[5~");
        assert_eq!(enc(b"\x1b[?1h", &w("Numpad4", "ArrowLeft", &[], "")), b"\x1bOD");
        assert_eq!(enc(b"\x1b[>1u", &w("Numpad8", "ArrowUp", &[], "")), b"\x1b[57419u");
        assert_eq!(enc(b"", &w("Numpad8", "8", &["NumLock"], "8")), b"8");
    }

    /// The lock modifiers ride in the Kitty modifiers as Ghostty sends them (key_encode.zig's
    /// `KittyMods.fromInput` carries caps_lock and num_lock; the Kitty spec gives them bits 64 and
    /// 128), so a desktop's NumLock reaches a Kitty program from the wall as it does from Ghostty.
    #[test]
    fn lock_modifiers_ride_as_ghostty_sends_them() {
        assert_eq!(enc(b"\x1b[>1u", &w("Enter", "Enter", &["Shift", "NumLock"], "")), b"\x1b[13;130u");
        assert_eq!(enc(b"", &w("Enter", "Enter", &["Shift", "NumLock"], "")), b"\r");
        assert_eq!(enc(b"", &w("KeyC", "c", &["Control", "NumLock"], "c")), b"\x03");
    }

    #[test]
    fn modify_other_keys_and_control_chords() {
        let k = w("KeyP", "p", &["Control"], "p");
        assert_eq!(enc(b"", &k), b"\x10");
        assert_eq!(enc(b"\x1b[>4;2m", &k), b"\x1b[27;5;112~");
        assert_eq!(enc(b"\x1b[>1u", &k), b"\x1b[112;5u");
    }

    #[test]
    fn cursor_keys_follow_application_mode() {
        let left = w("ArrowLeft", "ArrowLeft", &[], "");
        assert_eq!(enc(b"", &left), b"\x1b[D");
        assert_eq!(enc(b"\x1b[?1h", &left), b"\x1bOD");
        assert_eq!(enc(b"\x1b[?1h", &w("ArrowLeft", "ArrowLeft", &["Alt"], "")), b"\x1b[1;3D");
    }

    #[test]
    fn decbkm_deckpam_function_keys_and_kitty_alternates() {
        // DECBKM (?67) swaps Backspace / Ctrl+Backspace in legacy/MOK2, ignored under Kitty.
        assert_eq!(enc(b"\x1b[?67h", &w("Backspace", "Backspace", &[], "")), b"\x08");
        assert_eq!(enc(b"\x1b[?67h\x1b[>4;2m", &w("Backspace", "Backspace", &["Control"], "")), b"\x7f");
        assert_eq!(enc(b"\x1b[?67h\x1b[>1u", &w("Backspace", "Backspace", &[], "")), b"\x7f");

        // DECKPAM (?66) requires ?1035l (ignore_keypad_with_numlock off) to emit ESC O sequences.
        assert_eq!(enc(b"\x1b[?66h", &w("Numpad1", "1", &[], "1")), b"1");
        assert_eq!(enc(b"\x1b[?66h\x1b[?1035l", &w("Numpad1", "1", &[], "1")), b"\x1bOq");
        assert_eq!(enc(b"\x1b[?66h\x1b[?1035l", &w("Numpad1", "1", &["Control"], "1")), b"\x1bO5q");

        // Function keys F1–F4 (including F3 modified as CSI 13;...~) and F5+.
        assert_eq!(enc(b"", &w("F1", "F1", &[], "")), b"\x1bOP");
        assert_eq!(enc(b"", &w("F1", "F1", &["Control"], "")), b"\x1b[1;5P");
        assert_eq!(enc(b"", &w("F3", "F3", &[], "")), b"\x1bOR");
        assert_eq!(enc(b"", &w("F3", "F3", &["Control"], "")), b"\x1b[13;5~");
        assert_eq!(enc(b"", &w("F5", "F5", &["Control"], "")), b"\x1b[15;5~");

        // Kitty alternates (flag 4): shifted + base layout key for non-US layout, and bare modifiers under report_all.
        assert_eq!(enc(b"\x1b[>31u", &w("Semicolon", "Ч", &["Shift"], "Ч")), b"\x1b[1095:1063:59;2;1063u");
        assert_eq!(enc(b"\x1b[>1u", &w("ShiftLeft", "Shift", &["Shift"], "")), b"");
        assert_eq!(enc(b"\x1b[>9u", &w("ShiftLeft", "Shift", &["Shift"], "")), b"\x1b[57441;2u");
    }

    /// PROTOCOL.md's "What some keys become" table, cell for cell: the spec and the encoder can't
    /// drift apart.
    #[test]
    fn protocol_md_key_table_is_what_termd_sends() {
        let spec = include_str!("../../../docs/PROTOCOL.md");
        let start = spec.find("| key | no mode set |").expect("the key table");
        let rows: Vec<&str> = spec[start..].lines().skip(2).take_while(|l| l.starts_with('|')).collect();
        assert_eq!(rows.len(), 9, "{rows:?}");
        let modes: [&[u8]; 4] = [b"", b"\x1b[>1u", b"\x1b[>4;2m", b"\x1b[?1h"];
        for row in rows {
            let cells: Vec<&str> = row.trim_matches('|').split('|').map(str::trim).collect();
            let name = cells[0].split(' ').next().unwrap();
            let k = match name {
                "Enter" => w("Enter", "Enter", &[], ""),
                "Shift+Enter" => w("Enter", "Enter", &["Shift"], ""),
                "Ctrl+C" => w("KeyC", "c", &["Control"], "c"),
                "Ctrl+Shift+A" => w("KeyA", "A", &["Control", "Shift"], "A"),
                "Ctrl+Backspace" => w("Backspace", "Backspace", &["Control"], ""),
                "Numpad8" => w("Numpad8", "ArrowUp", &[], ""),
                "Alt+B" => w("KeyB", "b", &["Alt"], "b"),
                "ArrowUp" => w("ArrowUp", "ArrowUp", &[], ""),
                "Alt+ArrowLeft" => w("ArrowLeft", "ArrowLeft", &["Alt"], ""),
                other => panic!("a key the test doesn't know: {other}"),
            };
            for (cell, mode) in cells[1..].iter().zip(modes) {
                assert_eq!(enc(mode, &k), doc_bytes(cell), "{name} after {mode:?}: the table says {cell}");
            }
        }
    }

    /// A PROTOCOL.md table cell's bytes: `CSI 97 ; 3 u`, `ESC a`, `\r`, `0x03`, `å`.
    fn doc_bytes(cell: &str) -> Vec<u8> {
        cell.trim_matches('`')
            .split(' ')
            .flat_map(|t| match t {
                "CSI" => b"\x1b[".to_vec(),
                "ESC" => b"\x1b".to_vec(),
                "\\r" => b"\r".to_vec(),
                t if t.starts_with("0x") => vec![u8::from_str_radix(&t[2..], 16).unwrap()],
                t => t.as_bytes().to_vec(),
            })
            .collect()
    }

    #[test]
    fn protocol_md_option_table_is_what_termd_sends() {
        let spec = include_str!("../../../docs/PROTOCOL.md");
        let start = spec.find("| event, `option_as_alt` |").expect("the option table");
        let rows: Vec<&str> = spec[start..].lines().skip(2).take_while(|l| l.starts_with('|')).collect();
        assert_eq!(rows.len(), 5, "{rows:?}");
        for row in rows {
            let cells: Vec<&str> = row.trim_matches('|').split('|').map(str::trim).collect();
            let (event, o) = cells[0].split_once(", ").unwrap();
            let o: WireOptionAsAlt = o.trim_matches(['`', '"']).parse().unwrap();
            let k = match event {
                "Option+A" => wo("KeyA", "å", &["Alt"], "å", o),
                "Alt+A" => wo("KeyA", "a", &["Alt"], "a", o),
                other => panic!("an event the test doesn't know: {other}"),
            };
            for (cell, mode) in cells[1..].iter().zip(MODES) {
                assert_eq!(enc(mode, &k), doc_bytes(cell), "{} after {mode:?}: the table says {cell}", cells[0]);
            }
        }
    }

    #[test]
    fn text_alt_and_release() {
        assert_eq!(enc(b"", &w("KeyA", "a", &[], "a")), b"a");
        assert_eq!(enc(b"", &w("KeyA", "A", &["Shift"], "A")), b"A");
        assert_eq!(enc(b"", &w("KeyB", "b", &["Alt"], "b")), b"\x1bb");
        assert_eq!(enc(b"", &w("", "é", &[], "é")), "é".as_bytes());
        let mut rel = w("KeyA", "a", &[], "a");
        rel.action = Some(KeyAction::Release);
        assert_eq!(enc(b"", &rel), b"");
        // Kitty with event reporting (1 | 2): the release is reported.
        assert_eq!(enc(b"\x1b[>3u", &rel), b"\x1b[97;1:3u");
    }

    /// In legacy mode (`kitty_keyboard == 0`, no modifyOtherKeys 2), Meta/Super with printable
    /// text (and no Control/Alt) encodes to nothing on every host OS (Linux and macOS alike), so
    /// a macOS client forwarding an unbound Cmd+<char> to a remote Linux daemon never types stray
    /// characters. Under Kitty keyboard flags and modifyOtherKeys 2, Meta+<char> still encodes
    /// its structured sequence, and non-text function keys (Enter, arrows) keep their sequences.
    #[test]
    fn meta_char_suppressed_in_legacy_mode_and_encoded_in_kitty_and_mok() {
        for meta in ["Meta", "Super"] {
            let cmd_a = w("KeyA", "a", &[meta], "a");
            assert_eq!(enc(b"", &cmd_a), b"", "{meta}+a legacy must suppress stray text");
            let mut cmd_a_rep = cmd_a.clone();
            cmd_a_rep.action = Some(KeyAction::Repeat);
            assert_eq!(enc(b"", &cmd_a_rep), b"", "{meta}+a repeat legacy must suppress");
            let mut cmd_a_rel = cmd_a.clone();
            cmd_a_rel.action = Some(KeyAction::Release);
            assert_eq!(enc(b"", &cmd_a_rel), b"", "{meta}+a release legacy must suppress");

            // Shifted, digit, punctuation, space, non-ASCII, and numpad printable chars:
            assert_eq!(enc(b"", &w("KeyA", "A", &[meta, "Shift"], "A")), b"");
            assert_eq!(enc(b"", &w("Digit1", "1", &[meta], "1")), b"");
            assert_eq!(enc(b"", &w("Space", " ", &[meta], " ")), b"");
            assert_eq!(enc(b"", &w("", "é", &[meta], "é")), b"");
            assert_eq!(enc(b"", &w("Numpad0", "0", &[meta, "NumLock"], "0")), b"");

            // Kitty keyboard protocol (flags 1 and 31) and modifyOtherKeys 2 still encode Meta+a.
            assert_eq!(enc(b"\x1b[>1u", &cmd_a), b"\x1b[97;9u");
            assert_eq!(enc(b"\x1b[>31u", &cmd_a), b"\x1b[97;9u");
            assert_eq!(enc(b"\x1b[>4;2m", &cmd_a), b"\x1b[27;9;97~");

            // With Control or Alt-as-Alt (mode 1036 on), Meta does not suppress the control/ESC encoding.
            assert_eq!(enc(b"", &w("KeyB", "b", &[meta, "Alt"], "b")), b"\x1bb");
            assert_eq!(enc(b"", &w("KeyC", "c", &[meta, "Control"], "c")), b"\x1b[99;5u");

            // Cmd+Option+<char> (Option-as-character, Auto or explicit False) and Meta+Alt with
            // DEC mode 1036 off would fall through to bare text on Linux Ghostty while macOS
            // Ghostty suppresses them; both must produce nothing on every host OS.
            assert_eq!(enc(b"", &w("KeyA", "å", &[meta, "Alt"], "å")), b"");
            assert_eq!(enc(b"", &wo("KeyA", "a", &[meta, "Alt"], "a", WireOptionAsAlt::False)), b"");
            assert_eq!(enc(b"\x1b[?1036l", &w("KeyB", "b", &[meta, "Alt"], "b")), b"");
            // With option_as_alt: true and mode 1036 on, Cmd+Option+a still ESC-prefixes.
            assert_eq!(enc(b"", &wo("KeyA", "å", &[meta, "Alt"], "å", WireOptionAsAlt::True)), b"\x1ba");
            // Under Kitty keyboard mode, Cmd+Option+a still encodes its structured CSI u sequence.
            assert_eq!(enc(b"\x1b[>1u", &w("KeyA", "å", &[meta, "Alt"], "å")), b"\x1b[97;11u");

            // Non-text keys with Meta keep their legacy encodings.
            assert_eq!(enc(b"", &w("Enter", "Enter", &[meta], "")), b"\r");
            assert_eq!(enc(b"", &w("ArrowLeft", "ArrowLeft", &[meta], "")), b"\x1b[1;9D");
        }
    }

    #[test]
    fn xtmodkeys_resets_and_kitty_stack_edges_match_ghostty() {
        for setup in [
            &b"\x1b[>4;2m\x1b[>m"[..],
            b"\x1b[>4;2m\x1b[>0m",
            b"\x1b[>4;2m\x1b[>1m",
            b"\x1b[>4;2m\x1b[>2m",
            b"\x1b[>4;2m\x1b[>4n",
            b"\x1b[>4;2m\x1b[>n",
            b"\x1b[>4;3m",
            b"\x1b[>4;2;1m",
        ] {
            assert_eq!(
                enc(setup, &w("KeyC", "c", &["Control"], "c")),
                b"\x03",
                "XTMODKEYS reset {:?} should leave modifyOtherKeys off",
                String::from_utf8_lossy(setup)
            );
        }
        let up = |s: &[u8]| enc(s, &w("ArrowUp", "ArrowUp", &["Shift"], ""));
        assert_eq!(up(b"\x1b[>3u\x1b[<0u"), b"\x1b[1;2:1A");
        assert_eq!(up(b"\x1b[>32u"), b"\x1b[1;2A");
        assert_eq!(up(b"\x1b[=32u"), b"\x1b[1;2A");
        assert_eq!(up(b"\x1b[>3;2u"), b"\x1b[1;2A");
        assert_eq!(up(b"\x1b[=3;0u"), b"\x1b[1;2A");
    }
}
