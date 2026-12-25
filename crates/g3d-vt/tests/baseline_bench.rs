//! Stage 1 baseline micro-benchmark & allocation tracker for `g3d-vt`.
//!
//! Uses a thread-local counting allocator (safe under multi-threaded `cargo test`) to measure
//! steady-state parse throughput, allocation count/bytes per MiB, struct sizes, and reflow speed
//! + heap bytes/row for Stage 2 before/after comparisons.
//!
//! Run with `cargo test -p g3d-vt --release --test baseline_bench -- --nocapture` for release
//! numbers.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell as StdCell;
use std::fmt::Write as _;
use std::hint::black_box;
use std::time::{Duration, Instant};

use g3d_vt::{Cell, CellContent, Row, Stream, Style, Terminal};

// ---------------------------------------------------------------------------
// Thread-local counting allocator (safe under multi-threaded `cargo test`)
// ---------------------------------------------------------------------------

struct CountingAlloc;

thread_local! {
    static TRACKING: StdCell<bool> = const { StdCell::new(false) };
    static ALLOCS: StdCell<u64> = const { StdCell::new(0) };
    static BYTES: StdCell<u64> = const { StdCell::new(0) };
    static LIVE: StdCell<i64> = const { StdCell::new(0) };
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = TRACKING.try_with(|on| {
            if on.get() {
                ALLOCS.with(|a| a.set(a.get() + 1));
                BYTES.with(|b| b.set(b.get() + layout.size() as u64));
                LIVE.with(|l| l.set(l.get() + layout.size() as i64));
            }
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _ = TRACKING.try_with(|on| {
            if on.get() {
                LIVE.with(|l| l.set(l.get() - layout.size() as i64));
            }
        });
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // Counts `realloc` as one allocation of `new_size` bytes (upper bound when growing in place).
        let _ = TRACKING.try_with(|on| {
            if on.get() {
                ALLOCS.with(|a| a.set(a.get() + 1));
                BYTES.with(|b| b.set(b.get() + new_size as u64));
                LIVE.with(|l| l.set(l.get() + new_size as i64 - layout.size() as i64));
            }
        });
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn reset_counters() {
    ALLOCS.with(|a| a.set(0));
    BYTES.with(|b| b.set(0));
    LIVE.with(|l| l.set(0));
}

fn with_tracking<T>(f: impl FnOnce() -> T) -> (T, u64, u64, i64) {
    reset_counters();
    TRACKING.with(|on| on.set(true));
    let out = f();
    TRACKING.with(|on| on.set(false));
    let allocs = ALLOCS.with(StdCell::get);
    let bytes = BYTES.with(StdCell::get);
    let live = LIVE.with(StdCell::get);
    (out, allocs, bytes, live)
}

// ---------------------------------------------------------------------------
// Synthetic steady-state parse and reflow workloads
// ---------------------------------------------------------------------------

const COLS: usize = 120;
const ROWS: usize = 40;

fn plain_load() -> Vec<u8> {
    let mut b = String::new();
    for n in 0..800u32 {
        let _ = writeln!(
            b,
            "{n:06}  crates/g3d-vt/src/lib.rs: pure-Rust VT parser steady-state ASCII throughput baseline\r"
        );
    }
    b.into_bytes()
}

fn sgr_load() -> Vec<u8> {
    let mut buf = String::new();
    for line_no in 0..400u32 {
        let r = ((line_no * 37) & 0xff) as u8;
        let g = ((line_no * 73) & 0xff) as u8;
        let b = ((line_no * 19) & 0xff) as u8;
        let pal = (16 + (line_no % 216)) as u8;
        let _ = write!(
            buf,
            "\x1b[38;5;244m{line_no:05}\x1b[0m \x1b[1;34mfn\x1b[0m \x1b[38;2;{r};{g};{b}mrender_row\x1b[0m(\x1b[3;33mscreen\x1b[0m: \x1b[32m&mut Screen\x1b[0m) -> \x1b[4:3;58;5;{pal};38;5;{pal}mbool\x1b[0m \x1b[7;36m OK \x1b[0m\r\n"
        );
    }
    buf.into_bytes()
}

fn redraw_load() -> Vec<u8> {
    let mut buf = String::new();
    for frame in 0..12u32 {
        buf.push_str("\x1b[?2026h\x1b[H");
        for row in 1..=ROWS {
            let _ = write!(buf, "\x1b[{row};1H");
            let fg = 240 + (row as u8 % 10);
            let _ = write!(
                buf,
                "\x1b[38;5;{fg}m{:4} │\x1b[0m \x1b[1;35mpub fn\x1b[0m step_frame_{frame:02}_{row:02}(ctx: &Context, dt: f32) {{ ctx.draw_cells(0..120); }}\x1b[K",
                row as u32 + frame
            );
        }
        buf.push_str("\x1b[?2026l");
    }
    buf.into_bytes()
}

fn unicode_load() -> Vec<u8> {
    let mut b = String::new();
    for n in 0..500u32 {
        let _ = writeln!(
            b,
            "{n:05} 日本語のテキスト 한국어 텍스트 — naïve café ✓ ✗ → ← ║ ═ ╬ 👍 🎉 e\u{301} 中文字符宽度测试 ▁▂▃▄▅▆▇█\r"
        );
    }
    b.into_bytes()
}

fn wrapflood_load() -> Vec<u8> {
    let mut b = Vec::new();
    let line: Vec<u8> = (0..997u32).map(|i| b'!' + (i * 7 % 90) as u8).collect();
    for _ in 0..100 {
        b.extend_from_slice(&line);
        b.extend_from_slice(b"\r\n");
    }
    b
}

fn history_load(lines: u32) -> Vec<u8> {
    let mut b = String::new();
    for n in 0..lines {
        let len = 20 + (n * 37 % 200) as usize;
        let _ = write!(b, "\x1b[3{}m{n:06}\x1b[0m ", n % 8);
        for i in 0..len {
            b.push((b'a' + ((n as usize + i) % 26) as u8) as char);
        }
        b.push_str("\r\n");
    }
    b.into_bytes()
}

/// Baseline benchmark: measures Stage 1 `g3d-vt` struct sizes, steady-state parse throughput and
/// allocation rates across 5 representative workloads, and scrollback memory + reflow timings.
#[test]
fn stage1_parse_alloc_and_reflow_baseline() {
    println!(
        "g3d-vt sizes: Cell={} B, CellContent={} B, Style={} B, Row={} B",
        std::mem::size_of::<Cell>(),
        std::mem::size_of::<CellContent>(),
        std::mem::size_of::<Style>(),
        std::mem::size_of::<Row>(),
    );

    let loads: [(&str, Vec<u8>); 5] = [
        ("plain", plain_load()),
        ("sgr", sgr_load()),
        ("redraw", redraw_load()),
        ("unicode", unicode_load()),
        ("wrapflood", wrapflood_load()),
    ];

    for (name, payload) in &loads {
        for &(sb_label, sb_lines) in &[("sb=0", 0usize), ("sb=500", 500usize)] {
            let mut term = Terminal::with_scrollback(COLS, ROWS, sb_lines);
            term.passive = true;
            let mut stream = Stream::new();
            // Warm up until the scrollback ring is full (steady-state eviction path, not growth).
            stream.process(payload, &mut term);
            if sb_lines > 0 && *name != "redraw" {
                while term.screen().scrollback.len() < sb_lines {
                    stream.process(payload, &mut term);
                }
                assert_eq!(
                    term.screen().scrollback.len(),
                    sb_lines,
                    "{name}: scrollback ring must be full before steady-state measurement"
                );
            }

            let trials = 5u32;
            let (best, allocs, bytes, _live) = with_tracking(|| {
                let mut best = Duration::MAX;
                for _ in 0..trials {
                    let t0 = Instant::now();
                    stream.process(black_box(payload), &mut term);
                    best = best.min(t0.elapsed());
                }
                best
            });
            let mb = payload.len() as f64 / 1e6;
            let allocs_per_mb = (allocs as f64 / f64::from(trials)) / mb;
            let bytes_per_mb = (bytes as f64 / f64::from(trials)) / mb;
            println!(
                "baseline feed {name:<10} {sb_label:<6} {:>7.1} MB/s  {:>6.2} ns/B  allocs/MB={:>8.0}  alloc_B/MB={:>10.0}",
                mb / best.as_secs_f64().max(1e-9),
                best.as_nanos() as f64 / payload.len() as f64,
                allocs_per_mb,
                bytes_per_mb,
            );
            // Sanity: steady-state zero-scrollback plain ASCII must not allocate per line.
            if *name == "plain" && sb_lines == 0 {
                assert_eq!(allocs, 0, "steady-state sb=0 plain ASCII feed should be zero-alloc");
            }
        }
    }

    // Reflow + live heap bytes/row on 5,000-line history.
    let hist = history_load(5_000);
    let ((mut term, sb_rows, feed_t), _allocs, _bytes, live_bytes) = with_tracking(|| {
        let mut term = Terminal::with_scrollback(COLS, ROWS, 15_000);
        term.passive = true;
        let mut stream = Stream::new();
        let t0 = Instant::now();
        stream.process(black_box(&hist), &mut term);
        let feed_t = t0.elapsed();
        let sb_rows = term.screen().scrollback.len();
        (term, sb_rows, feed_t)
    });
    assert!(sb_rows > 5_000, "wrapped 5k history should produce >5k scrollback rows");
    println!(
        "baseline memory 5k lines: {:.2} MB live heap, {sb_rows} sb rows ({:.0} B/row), feed {:.1} MB/s",
        live_bytes as f64 / 1e6,
        live_bytes as f64 / sb_rows.max(1) as f64,
        hist.len() as f64 / 1e6 / feed_t.as_secs_f64().max(1e-9),
    );
    let mut timings = Vec::new();
    for &(c, r) in &[(80usize, 40usize), (120, 40), (200, 50), (120, 40)] {
        let t0 = Instant::now();
        term.resize(c, r);
        timings.push(format!("{c}x{r}={:.2}ms", t0.elapsed().as_secs_f64() * 1e3));
    }
    println!("baseline reflow 5k lines: {}", timings.join(", "));
}
