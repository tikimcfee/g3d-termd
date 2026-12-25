//! Byte stream -> terminal with SWAR 8-byte printable-ASCII fast scanning.

use crate::term::parser::{Parser, State};
use crate::term::terminal::Terminal;
use crate::term::utf8::Utf8Decoder;

/// Scan the length of the leading printable ASCII (`0x20..=0x7E`) prefix in
/// `bytes`, processing 8 bytes at a time via SWAR before finishing any tail.
#[inline]
fn scan_printable_ascii(bytes: &[u8]) -> usize {
    const HIGH_BITS: u64 = 0x8080_8080_8080_8080;
    const LO_SUB: u64 = 0x2020_2020_2020_2020;
    const HI_ADD: u64 = 0x0101_0101_0101_0101;

    let mut i = 0;
    let len = bytes.len();
    while i + 8 <= len {
        let w = u64::from_ne_bytes([
            bytes[i],
            bytes[i + 1],
            bytes[i + 2],
            bytes[i + 3],
            bytes[i + 4],
            bytes[i + 5],
            bytes[i + 6],
            bytes[i + 7],
        ]);
        // Every lane is in 0x20..=0x7E iff:
        // - no lane has bit 7 set (`w & HIGH_BITS == 0`),
        // - `w - 0x20` borrows in no lane (`(w - 0x20) & HIGH_BITS == 0`),
        // - `w + 0x01` sets bit 7 in no lane (excludes 0x7F: `0x7F + 1 = 0x80`).
        let bad = (w | w.wrapping_sub(LO_SUB) | w.wrapping_add(HI_ADD)) & HIGH_BITS;
        if bad != 0 {
            break;
        }
        i += 8;
    }
    while i < len {
        let b = bytes[i];
        if (0x20..=0x7e).contains(&b) {
            i += 1;
        } else {
            break;
        }
    }
    i
}

pub struct Stream {
    pub parser: Parser,
    pub utf8: Utf8Decoder,
}

impl Default for Stream {
    fn default() -> Self {
        Self::new()
    }
}

impl Stream {
    pub fn new() -> Self {
        Self { parser: Parser::new(), utf8: Utf8Decoder::new() }
    }

    /// Cumulative UTF-8 and VT escape sequence parse errors observed by this stream.
    #[inline]
    pub fn errors(&self) -> u64 {
        self.utf8.errors.saturating_add(self.parser.errors)
    }

    pub fn process(&mut self, bytes: &[u8], terminal: &mut Terminal) {
        let mut i = 0;
        let len = bytes.len();
        while i < len {
            if self.parser.state == State::Ground && self.utf8.is_ground() {
                let run = scan_printable_ascii(&bytes[i..]);
                if run > 0 {
                    terminal.print_ascii_slice(&bytes[i..i + run]);
                    i += run;
                    if i >= len {
                        break;
                    }
                }
                // Fast ESC / CR / LF handling without routing through Utf8Decoder.
                match bytes[i] {
                    0x1b => {
                        self.parser.state = State::Escape;
                        self.parser.clear();
                        i += 1;
                        continue;
                    }
                    b'\r' => {
                        terminal.execute(b'\r');
                        i += 1;
                        if i < len && bytes[i] == b'\n' {
                            terminal.execute(b'\n');
                            i += 1;
                        }
                        continue;
                    }
                    b'\n' => {
                        terminal.execute(b'\n');
                        i += 1;
                        continue;
                    }
                    _ => {}
                }
                self.next_utf8(bytes[i], terminal);
                i += 1;
            } else if self.parser.state != State::Ground {
                // Stay in tight parser loop until returning to Ground, avoiding per-byte
                // UTF-8 / ASCII-scan checks inside CSI/SGR/OSC sequences.
                while i < len && self.parser.state != State::Ground {
                    self.parser.step(bytes[i], |action| terminal.dispatch(action));
                    i += 1;
                }
            } else {
                self.next_utf8(bytes[i], terminal);
                i += 1;
            }
        }
    }

    #[inline]
    pub fn next(&mut self, byte: u8, terminal: &mut Terminal) {
        if self.parser.state == State::Ground {
            self.next_utf8(byte, terminal);
        } else {
            self.next_non_utf8(byte, terminal);
        }
    }

    #[inline]
    fn next_utf8(&mut self, byte: u8, terminal: &mut Terminal) {
        let (cp, consumed) = self.utf8.next(byte);
        if let Some(cp) = cp {
            self.handle_codepoint(cp, terminal);
        }
        if !consumed {
            let (cp, consumed2) = self.utf8.next(byte);
            debug_assert!(consumed2);
            if let Some(cp) = cp {
                self.handle_codepoint(cp, terminal);
            }
        }
    }

    /// A decoded codepoint in ground state: C0 executes, ESC enters the
    /// parser, UTF-8-decoded C1 is ignored (xterm behavior), the rest prints.
    #[inline]
    fn handle_codepoint(&mut self, cp: u32, terminal: &mut Terminal) {
        if (cp & !0x9f) == 0 {
            if cp == 0x1b {
                self.parser.state = State::Escape;
                self.parser.clear();
                return;
            }
            if cp > 0x1f {
                // C1 via UTF-8: ignore.
                return;
            }
            terminal.execute(cp as u8);
            return;
        }
        terminal.print(cp);
    }

    #[inline]
    fn next_non_utf8(&mut self, byte: u8, terminal: &mut Terminal) {
        debug_assert!(self.parser.state != State::Ground);
        self.parser.step(byte, |action| terminal.dispatch(action));
    }
}
