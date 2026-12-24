//! Frames: the 12-byte header every message carries, and the binary prefixes of the data
//! frames. PROTOCOL.md "Frames" and "Data frames".

/// The default (and 1.0's only) largest payload: 16 MiB.
pub const DEFAULT_MAX_FRAME: usize = 16 * 1024 * 1024;
/// Header bytes after `len`: type, flags, reserved, stream.
const HEADER_AFTER_LEN: usize = 8;
/// The whole header: `len` plus the eight bytes it counts.
pub const HEADER_LEN: usize = 4 + HEADER_AFTER_LEN;

/// Frame type numbers. Client → daemon below 0x80, daemon → client above.
pub mod ty {
    pub const HELLO: u8 = 0x01;
    pub const REQUEST: u8 = 0x02;
    pub const INPUT: u8 = 0x03;
    /// (1.14/1.16) Acknowledge screen frames on one cells subscription, freeing room in its
    /// in-flight sliding window.
    pub const FRAME_ACK: u8 = 0x04;
    pub const WELCOME: u8 = 0x81;
    pub const REPLY: u8 = 0x82;
    pub const OUTPUT: u8 = 0x83;
    pub const EVENT: u8 = 0x84;
    pub const REPAINT: u8 = 0x85;
    pub const CELLS: u8 = 0x86;
    pub const ERROR: u8 = 0xFF;
}

/// One decoded frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub ty: u8,
    pub flags: u8,
    pub stream: u32,
    pub payload: Vec<u8>,
}

/// Why a byte stream is not a valid frame sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// `len` below 8: the header doesn't fit.
    BadLen(u32),
    /// A payload larger than the agreed `max_frame`.
    TooLarge { len: usize, max: usize },
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::BadLen(n) => write!(f, "frame len {n} is below the 8-byte header"),
            FrameError::TooLarge { len, max } => write!(f, "frame payload {len} B exceeds max_frame {max} B"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Writes one frame's 12-byte header into `dst` (which must be `HEADER_LEN` bytes)
/// for a payload of `payload_len` bytes.
pub fn write_header(dst: &mut [u8], ty: u8, stream: u32, payload_len: usize) {
    assert_eq!(dst.len(), HEADER_LEN, "header slice must be HEADER_LEN bytes");
    let len =
        HEADER_AFTER_LEN.checked_add(payload_len).and_then(|n| u32::try_from(n).ok()).expect("frame length fits u32");
    dst[0..4].copy_from_slice(&len.to_le_bytes());
    dst[4] = ty;
    dst[5] = 0; // flags
    dst[6..8].copy_from_slice(&0u16.to_le_bytes()); // reserved
    dst[8..12].copy_from_slice(&stream.to_le_bytes());
}

/// Writes one frame's header into `out` for a payload of `payload_len` bytes.
pub fn put_header(out: &mut Vec<u8>, ty: u8, stream: u32, payload_len: usize) {
    let start = out.len();
    out.resize(start + HEADER_LEN, 0);
    write_header(&mut out[start..], ty, stream, payload_len);
}

/// One whole frame as bytes.
pub fn encode(ty: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    put_header(&mut out, ty, stream, payload.len());
    out.extend_from_slice(payload);
    out
}

/// A JSON control frame (`HELLO`, `REQUEST`, `WELCOME`, `REPLY`, `EVENT`, `ERROR`).
pub fn encode_json<T: serde::Serialize>(ty: u8, stream: u32, value: &T) -> Vec<u8> {
    let mut out = vec![0u8; HEADER_LEN];
    serde_json::to_writer(&mut out, value).expect("protocol types serialize");
    let payload_len = out.len() - HEADER_LEN;
    write_header(&mut out[..HEADER_LEN], ty, stream, payload_len);
    out
}

/// Encodes a JSON control frame in a single pass, stopping as soon as the JSON
/// payload would exceed `max` bytes. Returns `Ok(frame)` on fit, or
/// `Err(bytes_seen)` (strictly `> max`) when the limit is exceeded.
pub fn try_encode_json<T: serde::Serialize>(ty: u8, stream: u32, value: &T, max: usize) -> Result<Vec<u8>, usize> {
    struct Bounded<'a> {
        buf: &'a mut Vec<u8>,
        max: usize,
        over: Option<usize>,
    }
    impl std::io::Write for Bounded<'_> {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            let payload_len = self.buf.len() - HEADER_LEN;
            let next = payload_len.saturating_add(b.len());
            if next > self.max {
                self.over = Some(next);
                return Err(std::io::Error::other("frame payload limit exceeded"));
            }
            self.buf.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut out = vec![0u8; HEADER_LEN];
    let mut w = Bounded { buf: &mut out, max, over: None };
    match serde_json::to_writer(&mut w, value) {
        Ok(()) => {
            let payload_len = out.len() - HEADER_LEN;
            write_header(&mut out[..HEADER_LEN], ty, stream, payload_len);
            Ok(out)
        }
        Err(e) => {
            if let Some(over) = w.over {
                Err(over)
            } else {
                panic!("protocol types serialize: {e}");
            }
        }
    }
}

/// The size of `value` as a control frame's payload: its JSON, counted without building it. This
/// is what `max_frame` bounds, and it is not the size of the text inside: JSON writes a control
/// character as six bytes (`\u001b`) and a quote or a backslash as two.
pub fn json_len<T: serde::Serialize>(value: &T) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0 += b.len();
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut n = Count(0);
    serde_json::to_writer(&mut n, value).expect("protocol types serialize");
    n.0
}

/// Accumulates bytes from a stream socket and yields whole frames. Partial reads are normal.
#[derive(Debug)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    start: usize,
    max_frame: usize,
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_FRAME)
    }
}

impl FrameDecoder {
    pub fn new(max_frame: usize) -> Self {
        Self { buf: Vec::new(), start: 0, max_frame }
    }

    pub fn set_max_frame(&mut self, max_frame: usize) {
        self.max_frame = max_frame;
    }

    /// Appends bytes read from the socket.
    pub fn feed(&mut self, bytes: &[u8]) {
        if self.start > 0 && self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        } else if self.start > 64 * 1024 && self.start * 2 > self.buf.len() {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// The next whole frame, `None` until one is complete, or an error that ends the stream.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, FrameError> {
        let avail = &self.buf[self.start..];
        if avail.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_le_bytes(avail[..4].try_into().unwrap());
        if (len as usize) < HEADER_AFTER_LEN {
            return Err(FrameError::BadLen(len));
        }
        let payload_len = len as usize - HEADER_AFTER_LEN;
        if payload_len > self.max_frame {
            return Err(FrameError::TooLarge { len: payload_len, max: self.max_frame });
        }
        if avail.len() < 4 + len as usize {
            return Ok(None);
        }
        let frame = Frame {
            ty: avail[4],
            flags: avail[5],
            stream: u32::from_le_bytes(avail[8..12].try_into().unwrap()),
            payload: avail[HEADER_LEN..HEADER_LEN + payload_len].to_vec(),
        };
        self.start += 4 + len as usize;
        Ok(Some(frame))
    }

    /// Bytes held that are not yet a whole frame.
    pub fn pending(&self) -> usize {
        self.buf.len() - self.start
    }
}

/// `OUTPUT`'s prefix: the `seq` of its first byte.
pub const OUTPUT_PREFIX: usize = 8;
/// `REPAINT`'s prefix: seq, cols, rows, flags.
pub const REPAINT_PREFIX: usize = 16;
/// `REPAINT` flag bit 0: the repaint shows a scrollback view, not the live screen.
pub const REPAINT_FLAG_VIEW: u32 = 1;

/// An `OUTPUT` frame's header and prefix, for `n` raw bytes that follow.
pub fn output_head(stream: u32, seq: u64, n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + OUTPUT_PREFIX);
    put_header(&mut out, ty::OUTPUT, stream, OUTPUT_PREFIX + n);
    out.extend_from_slice(&seq.to_le_bytes());
    out
}

/// A whole `OUTPUT` frame.
pub fn encode_output(stream: u32, seq: u64, bytes: &[u8]) -> Vec<u8> {
    let mut out = output_head(stream, seq, bytes.len());
    out.extend_from_slice(bytes);
    out
}

/// Splits an `OUTPUT` payload into its `seq` and bytes.
pub fn parse_output(payload: &[u8]) -> Option<(u64, &[u8])> {
    if payload.len() < OUTPUT_PREFIX {
        return None;
    }
    Some((u64::from_le_bytes(payload[..8].try_into().unwrap()), &payload[8..]))
}

/// A `REPAINT`'s fixed prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepaintHead {
    pub seq: u64,
    pub cols: u16,
    pub rows: u16,
    pub flags: u32,
}

/// A whole `FRAME_ACK` frame (1.14/1.16): acknowledges `count` live `CELLS` frames on `stream`,
/// freeing that many slots in its in-flight sliding window. PROTOCOL.md "Frame types".
pub fn encode_frame_ack(stream: u32, count: u16) -> Vec<u8> {
    encode(ty::FRAME_ACK, stream, &count.to_le_bytes())
}

/// A `FRAME_ACK` payload's count: `None` unless it is exactly two bytes and not zero.
pub fn parse_frame_ack(payload: &[u8]) -> Option<u16> {
    let count = u16::from_le_bytes(payload.try_into().ok()?);
    (count > 0).then_some(count)
}

/// IO-level sliding window (`0..=CAPACITY`) tracking open slots for live `CELLS` frames on one
/// subscription (PROTOCOL.md "`FRAME_ACK`").
///
/// Every live non-`VIEW` `CELLS` frame sent (paced or forced `FULL`) consumes one slot via
/// [`on_send`](Self::on_send); `VIEW` replies leave the window untouched. Incoming
/// `FRAME_ACK(count)` frames replenish open slots via [`on_ack`](Self::on_ack), capped at
/// [`CAPACITY`](Self::CAPACITY).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InflightWindow {
    available: u16,
}

impl Default for InflightWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl InflightWindow {
    /// Maximum number of unacknowledged live `CELLS` frames allowed in flight (`W = 3`).
    pub const CAPACITY: u16 = crate::msg::CELLS_INFLIGHT_WINDOW;

    /// Creates a full window (`available == CAPACITY`).
    pub const fn new() -> Self {
        Self { available: Self::CAPACITY }
    }

    /// Creates a zero-available window (`available == 0`), as used for non-`cells` subscriptions,
    /// suspended subscriptions, or exhausted test fixtures.
    pub const fn empty() -> Self {
        Self { available: 0 }
    }

    /// Creates a window with `available` open slots, clamped to [`CAPACITY`](Self::CAPACITY).
    pub const fn with_available(available: u16) -> Self {
        let clamped = if available > Self::CAPACITY { Self::CAPACITY } else { available };
        Self { available: clamped }
    }

    /// Open slots remaining (`0..=CAPACITY`).
    pub const fn available(self) -> u16 {
        self.available
    }

    /// Unacknowledged frames currently in flight (`CAPACITY - available`).
    pub const fn in_flight(self) -> u16 {
        Self::CAPACITY - self.available
    }

    /// True when at least one slot is open for a paced live `CELLS` frame.
    pub const fn can_send(self) -> bool {
        self.available > 0
    }

    /// Consumes one window slot (saturating at `0`) when a live non-`VIEW` `CELLS` frame (paced
    /// or forced `FULL`) is sent. `VIEW` replies must not call this.
    pub fn on_send(&mut self) {
        self.available = self.available.saturating_sub(1);
    }

    /// Applies an accumulated `FRAME_ACK` count, saturating and capping at
    /// [`CAPACITY`](Self::CAPACITY).
    pub fn on_ack(&mut self, acked: u32) {
        let count = u16::try_from(acked).unwrap_or(u16::MAX);
        self.available = self.available.saturating_add(count).min(Self::CAPACITY);
    }

    /// Closes the window (`available = 0`) when the subscription enters the suspended state.
    pub fn on_suspend(&mut self) {
        self.available = 0;
    }

    /// Restores a full window (`available = CAPACITY`) when the subscription unsuspends.
    pub fn on_unsuspend(&mut self) {
        self.available = Self::CAPACITY;
    }

    /// Resets the window to full capacity (`available = CAPACITY`), e.g. ahead of a lag-resync
    /// `FULL`.
    pub fn reset(&mut self) {
        self.available = Self::CAPACITY;
    }
}

/// A whole `REPAINT` frame.
pub fn encode_repaint(stream: u32, head: RepaintHead, vt: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + REPAINT_PREFIX + vt.len());
    put_header(&mut out, ty::REPAINT, stream, REPAINT_PREFIX + vt.len());
    out.extend_from_slice(&head.seq.to_le_bytes());
    out.extend_from_slice(&head.cols.to_le_bytes());
    out.extend_from_slice(&head.rows.to_le_bytes());
    out.extend_from_slice(&head.flags.to_le_bytes());
    out.extend_from_slice(vt);
    out
}

/// Splits a `REPAINT` payload into its prefix and VT bytes.
pub fn parse_repaint(payload: &[u8]) -> Option<(RepaintHead, &[u8])> {
    if payload.len() < REPAINT_PREFIX {
        return None;
    }
    let head = RepaintHead {
        seq: u64::from_le_bytes(payload[..8].try_into().unwrap()),
        cols: u16::from_le_bytes(payload[8..10].try_into().unwrap()),
        rows: u16::from_le_bytes(payload[10..12].try_into().unwrap()),
        flags: u32::from_le_bytes(payload[12..16].try_into().unwrap()),
    };
    Some((head, &payload[REPAINT_PREFIX..]))
}

#[cfg(test)]
mod frame_ack_tests {
    use super::*;

    #[test]
    fn a_frame_ack_frame_is_its_header_and_a_two_byte_count() {
        let bytes = encode_frame_ack(7, 3);
        assert_eq!(bytes.len(), HEADER_LEN + 2);
        assert_eq!(&bytes[0..4], &10u32.to_le_bytes(), "len counts the 8 header bytes after it");
        assert_eq!(bytes[4], ty::FRAME_ACK);
        assert_eq!(&bytes[8..12], &7u32.to_le_bytes());
        assert_eq!(parse_frame_ack(&bytes[HEADER_LEN..]), Some(3));
        // Nothing but a count of one or more, in exactly two bytes, is a valid FRAME_ACK.
        assert_eq!(parse_frame_ack(&0u16.to_le_bytes()), None);
        assert_eq!(parse_frame_ack(&[1]), None);
        assert_eq!(parse_frame_ack(&[1, 0, 0]), None);
        assert_eq!(parse_frame_ack(&u16::MAX.to_le_bytes()), Some(u16::MAX));
    }

    #[test]
    fn inflight_window_starts_full_and_saturates_at_zero_and_capacity() {
        let mut w = InflightWindow::new();
        assert_eq!(w, InflightWindow::default());
        assert_eq!(w.available(), InflightWindow::CAPACITY);
        assert_eq!(w.in_flight(), 0);
        assert!(w.can_send());
        assert_eq!(w.in_flight() + w.available(), InflightWindow::CAPACITY);

        for sent in 1..=InflightWindow::CAPACITY {
            w.on_send();
            assert_eq!(w.in_flight(), sent);
            assert_eq!(w.available(), InflightWindow::CAPACITY - sent);
            assert_eq!(w.in_flight() + w.available(), InflightWindow::CAPACITY);
            assert_eq!(w.can_send(), sent < InflightWindow::CAPACITY);
        }

        // Forced sends at zero window saturate at 0 without underflow.
        w.on_send();
        assert_eq!(w.available(), 0);
        assert_eq!(w.in_flight(), InflightWindow::CAPACITY);
        assert!(!w.can_send());

        // Acks reopen slots up to CAPACITY and never exceed it.
        w.on_ack(0);
        assert_eq!(w.available(), 0);
        w.on_ack(2);
        assert_eq!(w.available(), 2);
        assert_eq!(w.in_flight(), InflightWindow::CAPACITY - 2);
        assert!(w.can_send());
        w.on_ack(5);
        assert_eq!(w.available(), InflightWindow::CAPACITY);
        assert_eq!(w.in_flight(), 0);

        // `with_available` clamps to CAPACITY and preserves the in_flight + available invariant.
        for n in [0, 1, 2, InflightWindow::CAPACITY, InflightWindow::CAPACITY + 10, u16::MAX] {
            let cw = InflightWindow::with_available(n);
            assert_eq!(cw.available(), n.min(InflightWindow::CAPACITY));
            assert_eq!(cw.in_flight() + cw.available(), InflightWindow::CAPACITY);
            assert_eq!(cw.can_send(), cw.available() > 0);
        }
    }

    #[test]
    fn inflight_window_on_ack_handles_u32_max_without_overflow() {
        for start in [InflightWindow::empty(), InflightWindow::with_available(1), InflightWindow::new()] {
            for acked in [u32::from(u16::MAX), u32::from(u16::MAX) + 1, u32::MAX] {
                let mut w = start;
                w.on_ack(acked);
                assert_eq!(w.available(), InflightWindow::CAPACITY);
                assert_eq!(w.in_flight(), 0);
                assert!(w.can_send());
                assert_eq!(w.in_flight() + w.available(), InflightWindow::CAPACITY);
            }
        }
    }

    #[test]
    fn inflight_window_suspend_unsuspend_and_reset_transitions() {
        let mut w = InflightWindow::empty();
        assert_eq!(w.available(), 0);
        assert_eq!(w.in_flight(), InflightWindow::CAPACITY);
        assert!(!w.can_send());
        assert_eq!(w.in_flight() + w.available(), InflightWindow::CAPACITY);

        w.on_unsuspend();
        assert_eq!(w.available(), InflightWindow::CAPACITY);
        assert_eq!(w.in_flight(), 0);
        assert!(w.can_send());

        w.on_send();
        assert_eq!(w.available(), InflightWindow::CAPACITY - 1);
        w.on_suspend();
        assert_eq!(w.available(), 0);
        assert_eq!(w.in_flight(), InflightWindow::CAPACITY);
        assert!(!w.can_send());

        w.reset();
        assert_eq!(w.available(), InflightWindow::CAPACITY);
        assert_eq!(w.in_flight(), 0);
        assert!(w.can_send());
        assert_eq!(w.in_flight() + w.available(), InflightWindow::CAPACITY);
    }
}
