//! The termd wire protocol (docs/PROTOCOL.md): the frame codec, the JSON payload
//! types and the terminal-query filter. No I/O and no libghostty, so any client can use it.

pub mod cells;
pub mod chord;
pub mod filter;
pub mod frame;
pub mod msg;
pub mod paste;
pub mod sanitize;

pub use cells::*;
pub use filter::QueryFilter;
pub use frame::{Frame, FrameDecoder, FrameError, RepaintHead, encode_frame_ack, parse_frame_ack, ty};
pub use msg::*;
pub use sanitize::{
    MAX_CLIENT_BYTES, MAX_LABEL_BYTES, is_disallowed_client_char, needs_client_sanitize, sanitize_client,
    sanitize_label,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::*;

    /// The hex dumps in PROTOCOL.md's "one session, byte by byte", in order. The spec's
    /// examples are this crate's test vectors.
    fn spec_vectors() -> Vec<Vec<u8>> {
        let spec = include_str!("../../../docs/PROTOCOL.md");
        let mut blocks = Vec::new();
        let mut cur: Option<Vec<u8>> = None;
        for line in spec.lines() {
            if line.starts_with("```") {
                if let Some(b) = cur.take() {
                    if !b.is_empty() {
                        blocks.push(b);
                    }
                } else {
                    cur = Some(Vec::new());
                }
                continue;
            }
            let Some(buf) = cur.as_mut() else { continue };
            // "0000  2e 00 …   ascii": a 4-hex-digit offset, two spaces, up to 16 bytes.
            let bytes = line
                .get(..4)
                .filter(|o| o.chars().all(|c| c.is_ascii_hexdigit()))
                .and_then(|_| line.get(6..).map(|r| r.get(..48).unwrap_or(r)));
            if let Some(hex) = bytes {
                for tok in hex.split_whitespace() {
                    if tok.len() != 2 {
                        break;
                    }
                    match u8::from_str_radix(tok, 16) {
                        Ok(b) => buf.push(b),
                        Err(_) => break,
                    }
                }
            }
        }
        blocks
    }

    fn one_frame(bytes: &[u8]) -> Frame {
        let mut d = FrameDecoder::default();
        // Fed in two pieces: partial reads are the normal case.
        d.feed(&bytes[..5]);
        assert_eq!(d.next_frame().unwrap(), None);
        d.feed(&bytes[5..]);
        let f = d.next_frame().unwrap().expect("a whole frame");
        assert_eq!(d.next_frame().unwrap(), None);
        assert_eq!(d.pending(), 0);
        f
    }

    #[test]
    fn protocol_md_examples_round_trip() {
        let v = spec_vectors();
        assert_eq!(v.len(), 14, "PROTOCOL.md has fourteen hex examples");

        // HELLO
        let f = one_frame(&v[0]);
        assert_eq!((f.ty, f.stream), (ty::HELLO, 0));
        let hello: Hello = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(hello, Hello { proto: [1, 0], client: "example/0.1".into() });
        assert_eq!(encode_json(ty::HELLO, 0, &hello), v[0]);

        // WELCOME
        let f = one_frame(&v[1]);
        assert_eq!(f.ty, ty::WELCOME);
        let w: Welcome = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(w.ns.as_deref(), Some("test"));
        assert_eq!(w.features, FEATURES.map(String::from).to_vec());
        assert_eq!(w.max_frame, DEFAULT_MAX_FRAME as u64);
        assert_eq!(encode_json(ty::WELCOME, 0, &w), v[1]);

        // REQUEST create
        let f = one_frame(&v[2]);
        assert_eq!(f.ty, ty::REQUEST);
        let r: Request = serde_json::from_slice(&f.payload).unwrap();
        let want = Request {
            req: 1,
            op: Op::Create(Create {
                id: "t1".into(),
                argv: Some(vec!["bash".into(), "-l".into()]),
                cols: 80,
                rows: 24,
                ..Default::default()
            }),
        };
        assert_eq!(r, want);
        assert_eq!(encode_json(ty::REQUEST, 0, &want), v[2]);

        // REPLY subscribe
        let f = one_frame(&v[3]);
        assert_eq!(f.ty, ty::REPLY);
        let head: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
        assert!(head.ok && head.req == 2 && head.error.is_none());
        let body: SubscribeReply = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(
            body,
            SubscribeReply {
                handle: 7,
                role: Role::Attach,
                seq: 2,
                cols: 80,
                rows: 24,
                transient: None,
                generation: None,
                lease: None,
                owner_seq: None,
                created_at: None,
            }
        );
        assert_eq!(encode_json(ty::REPLY, 0, &ReplyOk { req: 2, ok: true, body: &body }), v[3]);

        // REPAINT
        let f = one_frame(&v[4]);
        assert_eq!((f.ty, f.stream), (ty::REPAINT, 7));
        let (head, vt) = parse_repaint(&f.payload).unwrap();
        assert_eq!(head, RepaintHead { seq: 2, cols: 80, rows: 24, flags: 0 });
        assert_eq!(vt, b"\x1b[!p\x1b[H\x1b[2J$ ");
        assert_eq!(encode_repaint(7, head, vt), v[4]);

        // INPUT
        let f = one_frame(&v[5]);
        assert_eq!((f.ty, f.stream, f.payload.as_slice()), (ty::INPUT, 7, b"ls\r".as_slice()));
        assert_eq!(encode(ty::INPUT, 7, b"ls\r"), v[5]);

        // OUTPUT
        let f = one_frame(&v[6]);
        assert_eq!((f.ty, f.stream), (ty::OUTPUT, 7));
        let (seq, bytes) = parse_output(&f.payload).unwrap();
        assert_eq!((seq, bytes), (2, b"ls\r\n".as_slice()));
        assert_eq!(encode_output(7, 2, b"ls\r\n"), v[6]);

        // EVENT size
        let f = one_frame(&v[7]);
        assert_eq!((f.ty, f.stream), (ty::EVENT, 7));
        let ev: Event = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(ev, Event::Size { cols: 100, rows: 30, seq: 4096 });
        assert_eq!(encode_json(ty::EVENT, 7, &ev), v[7]);

        // ERROR version
        let f = one_frame(&v[8]);
        assert_eq!(f.ty, ty::ERROR);
        let e: WireError = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(e, WireError::new(code::VERSION, "daemon speaks 1.x; client sent 2.0"));
        assert_eq!(encode_json(ty::ERROR, 0, &e), v[8]);

        // CELLS (FULL)
        let f = one_frame(&v[9]);
        assert_eq!((f.ty, f.stream), (ty::CELLS, 7));
        let cells_full = decode_cells(&f.payload).unwrap();
        let want_full = CellsFrame {
            header: CellsHeader {
                seq: 2,
                frame_id: 1,
                cols: 80,
                rows: 24,
                flags: cells_flags::FULL,
                cursor_col: 2,
                cursor_row: 0,
                cursor_flags: CellsHeader::pack_cursor_flags(true, false, false, WireCursorShape::Block, false),
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: 1,
            },
            scroll: None,
            colors: None,
            styles: vec![WireStyle::DEFAULT],
            rows: vec![WireRow {
                row_y: 0,
                flags: 0,
                cells: vec![
                    WireCell { content: '$' as u32, style_idx: 0, width: 1 },
                    WireCell { content: ' ' as u32, style_idx: 0, width: 1 },
                ],
            }],
            clusters: vec![],
            hyperlinks: None,
        };
        assert_eq!(cells_full, want_full);
        assert_eq!(encode_cells(7, &want_full).unwrap(), v[9]);

        // CELLS (delta with HAS_SCROLL | HAS_COLORS | HAS_HYPERLINKS + cluster)
        let f = one_frame(&v[10]);
        assert_eq!((f.ty, f.stream), (ty::CELLS, 7));
        let cells_delta = decode_cells(&f.payload).unwrap();
        let want_delta = CellsFrame {
            header: CellsHeader {
                seq: 6,
                frame_id: 2,
                cols: 80,
                rows: 24,
                flags: cells_flags::HAS_SCROLL | cells_flags::HAS_COLORS | cells_flags::HAS_HYPERLINKS,
                cursor_col: 0,
                cursor_row: 23,
                cursor_flags: CellsHeader::pack_cursor_flags(true, false, false, WireCursorShape::Bar, false),
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: 1,
            },
            scroll: Some(ScrollShift { top: 0, bottom: 24, delta: -1 }),
            colors: Some(ColorOverrides {
                fg: ColorSpec::Default,
                bg: ColorSpec::Default,
                cursor: ColorSpec::Rgb(0x11, 0x22, 0x33),
                palette: vec![PaletteOverride { idx: 1, r: 0xff, g: 0x00, b: 0x00 }],
            }),
            styles: vec![
                WireStyle::DEFAULT,
                WireStyle {
                    fg: ColorSpec::Palette(1),
                    bg: ColorSpec::Default,
                    ul: ColorSpec::Default,
                    attrs: cell_attrs::BOLD,
                },
            ],
            rows: vec![WireRow {
                row_y: 23,
                flags: 0,
                cells: vec![
                    WireCell { content: 'h' as u32, style_idx: 1, width: 1 },
                    WireCell { content: 'i' as u32, style_idx: 1, width: 1 },
                    WireCell { content: CELLS_CLUSTER_BASE, style_idx: 0, width: 1 },
                ],
            }],
            clusters: vec!["e\u{0301}".into()],
            hyperlinks: Some(WireHyperlinks {
                uris: vec!["https://example.org".into()],
                spans: vec![WireLinkSpan { row: 23, start_col: 0, end_col: 2, uri_idx: 0 }],
            }),
        };
        assert_eq!(cells_delta, want_delta);
        assert_eq!(encode_cells(7, &want_delta).unwrap(), v[10]);

        // EVENT clipboard (1.12)
        let f = one_frame(&v[11]);
        assert_eq!((f.ty, f.stream), (ty::EVENT, 7));
        let ev: Event = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(ev, Event::Clipboard { selection: "c".into(), text: "hi".into() });
        assert_eq!(encode_json(ty::EVENT, 7, &ev), v[11]);

        // FRAME_ACK (1.14/1.15; renamed from CREDIT in 1.16)
        let f = one_frame(&v[12]);
        assert_eq!((f.ty, f.stream), (ty::FRAME_ACK, 7));
        assert_eq!(parse_frame_ack(&f.payload), Some(1));
        assert_eq!(encode_frame_ack(7, 1), v[12]);

        // REQUEST set_pace (1.15)
        let f = one_frame(&v[13]);
        assert_eq!((f.ty, f.stream), (ty::REQUEST, 0));
        let sp: Request = serde_json::from_slice(&f.payload).unwrap();
        let want_sp = Request { req: 31, op: Op::SetPace(SetPace { handle: Some(7), all: None, hz: 120 }) };
        assert_eq!(sp, want_sp);
        assert_eq!(encode_json(ty::REQUEST, 0, &want_sp), v[13]);
    }

    #[test]
    fn every_op_round_trips() {
        let ops = vec![
            Op::List,
            Op::Ping,
            Op::Stop,
            Op::Kill(Kill { id: "t".into(), signal: Some("TERM".into()) }),
            Op::Subscribe(Subscribe {
                id: "t".into(),
                mode: Mode::Raw,
                role: Role::Own,
                history_rows: Some(10),
                flow: Some(Flow::Block),
                cols: Some(100),
                rows: Some(30),
                if_vacant: Some(true),
                transient: Some(true),
                lease: Some("deadbeef".into()),
                viewport: Some(Size { cols: 80, rows: 24 }),
                state_events: Some(true),
                suspended: Some(true),
                last_created_at: Some(1_794_480_000_123),
                pace_hz: Some(120),
            }),
            Op::Unsubscribe(HandleOnly { handle: 3 }),
            Op::Take(Take { handle: 3, ..Default::default() }),
            Op::Take(Take {
                handle: 3,
                cols: Some(48),
                rows: Some(28),
                if_vacant: Some(true),
                transient: Some(true),
                lease: Some("0123456789abcdef".into()),
                recall: Some(true),
            }),
            Op::Release(Release { handle: 3, restore: None }),
            Op::Release(Release { handle: 3, restore: Some(Size { cols: 120, rows: 40 }) }),
            Op::Viewport(Viewport { handle: 3, cols: 80, rows: 24 }),
            Op::Sync(HandleOnly { handle: 3 }),
            Op::Suspend(Suspend { handle: Some(3), all: None, suspended: true }),
            Op::Suspend(Suspend { handle: None, all: Some(true), suspended: false }),
            Op::SetLabel(SetLabel { id: "t".into(), label: "builder".into() }),
            Op::SetLabel(SetLabel { id: "t".into(), label: String::new() }),
            Op::SetPace(SetPace { handle: Some(3), all: None, hz: 120 }),
            Op::SetPace(SetPace { handle: None, all: Some(true), hz: 60 }),
            Op::Resize(Resize { handle: 3, cols: 1, rows: 4096 }),
            Op::Repaint(RepaintOp { handle: 3, history_rows: None }),
            Op::View(View { handle: 3, delta: Some(-5), live: None }),
            Op::Capture(Capture {
                id: "t".into(),
                format: Some(CaptureFormat::Vt),
                history_rows: Some(9),
                unwrap: Some(true),
            }),
            Op::Capture(Capture {
                id: "t".into(),
                format: Some(CaptureFormat::Grid),
                history_rows: None,
                unwrap: None,
            }),
            Op::Status,
            Op::StatusFollow(StatusFollow { interval_ms: Some(250) }),
            Op::StatusFollow(StatusFollow::default()),
            Op::StatusUnfollow,
            Op::Env(EnvQuery { id: "t".into() }),
            Op::Key(Key {
                handle: 3,
                code: "Enter".into(),
                key: "Enter".into(),
                mods: vec!["Shift".into()],
                text: String::new(),
                action: Some(KeyAction::Repeat),
                option_as_alt: OptionAsAlt::False,
            }),
            Op::Key(Key { handle: 3, key: "é".into(), text: "é".into(), ..Default::default() }),
            Op::Key(Key {
                handle: 3,
                key: "å".into(),
                text: "å".into(),
                option_as_alt: OptionAsAlt::True,
                ..Default::default()
            }),
            Op::Paste(Paste { handle: 3, text: "a\nb".into(), allow_unsafe: Some(true), more: Some(true) }),
            Op::Mouse(Mouse {
                handle: 3,
                action: MouseAction::Move,
                button: MouseButton::None,
                col: 4.5,
                row: 0.0,
                mods: vec!["Control".into()],
            }),
            Op::Mouse(Mouse { handle: 3, button: MouseButton::WheelDown, col: 1.0, row: 2.0, ..Default::default() }),
            Op::Mouse(Mouse { handle: 3, button: MouseButton::Extra(9), ..Default::default() }),
            Op::TerminalsFollow,
            Op::TerminalsUnfollow,
        ];
        for op in ops {
            let r = Request { req: 9, op };
            let bytes = encode_json(ty::REQUEST, 0, &r);
            let f = one_frame(&bytes);
            let back: Request = serde_json::from_slice(&f.payload).unwrap();
            assert_eq!(back, r);
        }
        // A newer minor's extra fields are ignored.
        let r: Request = serde_json::from_str(r#"{"req":1,"op":"list","future":{"x":1}}"#).unwrap();
        assert_eq!(r.op, Op::List);
    }

    /// (1.3) `option_as_alt` is `"auto"`, `true` or `false` on the wire; absent is auto, and auto
    /// is left out when sent.
    #[test]
    fn option_as_alt_is_auto_true_or_false() {
        let key = |json: &str| match serde_json::from_str::<Request>(json).map(|r| r.op) {
            Ok(Op::Key(k)) => Ok(k.option_as_alt),
            Ok(op) => panic!("{op:?}"),
            Err(e) => Err(e.to_string()),
        };
        assert_eq!(key(r#"{"req":1,"op":"key","handle":1}"#), Ok(OptionAsAlt::Auto));
        assert_eq!(key(r#"{"req":1,"op":"key","handle":1,"option_as_alt":"auto"}"#), Ok(OptionAsAlt::Auto));
        assert_eq!(key(r#"{"req":1,"op":"key","handle":1,"option_as_alt":true}"#), Ok(OptionAsAlt::True));
        assert_eq!(key(r#"{"req":1,"op":"key","handle":1,"option_as_alt":false}"#), Ok(OptionAsAlt::False));
        for bad in [r#""true""#, r#""left""#, "1", "null"] {
            let e = key(&format!(r#"{{"req":1,"op":"key","handle":1,"option_as_alt":{bad}}}"#)).unwrap_err();
            assert!(e.contains(r#""auto", true or false"#), "{bad}: {e}");
        }
        let json = |o| serde_json::to_string(&Key { handle: 1, option_as_alt: o, ..Default::default() }).unwrap();
        assert_eq!(json(OptionAsAlt::Auto), r#"{"handle":1}"#);
        assert_eq!(json(OptionAsAlt::False), r#"{"handle":1,"option_as_alt":false}"#);
        assert_eq!("false".parse(), Ok(OptionAsAlt::False));
        assert!("left".parse::<OptionAsAlt>().is_err());
    }

    /// (1.4) A `mouse` button is a name, or a number for X11's buttons 8–11; 1–7 go by name, and
    /// `button` is required.
    #[test]
    fn a_mouse_button_is_a_name_or_an_extra_buttons_number() {
        let button = |b: &str| match serde_json::from_str::<Request>(&format!(
            r#"{{"req":1,"op":"mouse","handle":1,"col":0,"row":0,"button":{b}}}"#
        ))
        .map(|r| r.op)
        {
            Ok(Op::Mouse(m)) => Ok(m.button),
            Ok(op) => panic!("{op:?}"),
            Err(e) => Err(e.to_string()),
        };
        assert_eq!(button(r#""left""#), Ok(MouseButton::Left));
        assert_eq!(button(r#""wheel-right""#), Ok(MouseButton::WheelRight));
        assert_eq!(button("8"), Ok(MouseButton::Extra(8)));
        assert_eq!(button("11"), Ok(MouseButton::Extra(11)));
        assert!(button("4").unwrap_err().contains("goes by its name"));
        for bad in ["12", "0", "-1", r#""8""#, r#""back""#, "null"] {
            assert!(button(bad).is_err(), "{bad}");
        }
        let r: Result<Request, _> = serde_json::from_str(r#"{"req":1,"op":"mouse","handle":1,"col":0,"row":0}"#);
        assert!(r.unwrap_err().to_string().contains("button"));
        let m: Request =
            serde_json::from_str(r#"{"req":1,"op":"mouse","handle":1,"button":"left","col":2,"row":3}"#).unwrap();
        assert_eq!(
            m.op,
            Op::Mouse(Mouse { handle: 1, button: MouseButton::Left, col: 2.0, row: 3.0, ..Default::default() })
        );
        assert_eq!("wheel-up".parse(), Ok(MouseButton::WheelUp));
        assert_eq!("10".parse(), Ok(MouseButton::Extra(10)));
        assert_eq!(MouseButton::Extra(10).to_string(), "10");
        assert_eq!(serde_json::to_string(&MouseButton::Extra(8)).unwrap(), "8");
        assert_eq!(serde_json::to_string(&MouseButton::WheelLeft).unwrap(), r#""wheel-left""#);
    }

    #[test]
    fn every_event_round_trips() {
        let evs = vec![
            Event::State(Box::new(StateEvent {
                ver: 4,
                generation: 2,
                created_at: 1_794_480_000_123,
                cols: 120,
                rows: 40,
                modes: Modes { bracketed_paste: true, ..Default::default() },
                title: "vim".into(),
                pwd: "/srv/src".into(),
                owner: Some(OwnerInfo { conn: 12, client: "example-client/1.0".into(), transient: true }),
                last_writer: Some(WriterInfo { conn: 12, client: "example-client/1.0".into() }),
                you: StateYou {
                    conn: 12,
                    role: Role::Own,
                    transient: true,
                    lease: Some("0123456789abcdef".into()),
                    viewport: Some(Size { cols: 120, rows: 40 }),
                    suspended: false,
                },
                reason: Some(StateReason::Take),
            })),
            Event::State(Box::new(StateEvent {
                ver: 5,
                generation: 2,
                created_at: 1_794_480_000_123,
                cols: 80,
                rows: 24,
                modes: Modes::default(),
                title: String::new(),
                pwd: String::new(),
                owner: None,
                last_writer: None,
                you: StateYou {
                    conn: 13,
                    role: Role::Watch,
                    transient: false,
                    lease: None,
                    viewport: None,
                    suspended: true,
                },
                reason: None,
            })),
            Event::Size { cols: 1, rows: 2, seq: 3 },
            Event::Title { title: "t".into() },
            Event::Modes(Modes { alt: true, mouse: true, ..Default::default() }),
            Event::Bell,
            Event::Clipboard { selection: "c".into(), text: "hello".into() },
            Event::Clipboard { selection: "p".into(), text: String::new() },
            Event::Pwd { pwd: "/".into() },
            Event::Role { role: Role::Attach, reason: None },
            Event::Role { role: Role::Attach, reason: Some("upgrade".into()) },
            Event::Owner {
                owner: Some(OwnerInfo { conn: 12, client: "example-client/1.0".into(), transient: true }),
                owner_seq: Some(3),
                reason: None,
            },
            Event::Owner { owner: None, owner_seq: Some(4), reason: None },
            Event::Owner { owner: None, owner_seq: Some(5), reason: Some("upgrade".into()) },
            Event::Owner { owner: None, owner_seq: None, reason: None },
            Event::Writer { writer: Some(WriterInfo { conn: 12, client: "example-client/1.0".into() }) },
            Event::Writer { writer: None },
            Event::Lagged { dropped: 9, seq: 10 },
            Event::Exit { code: Some(0), signal: None, seq: 11, ver: None },
            Event::Exit { code: None, signal: Some("HUP".into()), seq: 11, ver: Some(5) },
            Event::Closed { ver: None },
            Event::Closed { ver: Some(5) },
            Event::Error { code: code::READ_ONLY.into(), message: "m".into() },
            Event::Terminal(TerminalChange::Exited {
                id: "t".into(),
                handle: 7,
                code: None,
                signal: Some("HUP".into()),
                seq: 12,
            }),
            Event::Terminal(TerminalChange::Closed { id: "t".into(), handle: 7 }),
            Event::Terminal(TerminalChange::Labeled { id: "t".into(), handle: 7, label: "builder".into() }),
            Event::Terminal(TerminalChange::Labeled { id: "t".into(), handle: 7, label: String::new() }),
            Event::TerminalsLagged,
            Event::Namespace { exiting: true, exit_reason: Some(exit_reason::IDLE.into()) },
        ];
        for ev in evs {
            let s = serde_json::to_vec(&ev).unwrap();
            assert_eq!(serde_json::from_slice::<Event>(&s).unwrap(), ev);
        }
        let unknown: Event = serde_json::from_str(r#"{"ev":"from_the_future","x":1}"#).unwrap();
        assert_eq!(unknown, Event::Unknown);
    }

    /// PROTOCOL.md's example status document is a `Status`, field for field: the spec and the
    /// types can't drift apart.
    #[test]
    fn protocol_md_status_example_is_a_status() {
        let spec = include_str!("../../../docs/PROTOCOL.md");
        let start = spec.find("```json\n{\"at\":").expect("the status example") + "```json\n".len();
        let end = start + spec[start..].find("\n```").unwrap();
        let example: serde_json::Value = serde_json::from_str(&spec[start..end]).unwrap();
        let doc: Status = serde_json::from_value(example.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&doc).unwrap(),
            example,
            "a field in the example the type doesn't carry, or the reverse"
        );
        let ev: Event = serde_json::from_str(&{
            let mut v = example.clone();
            v["ev"] = "status".into();
            v.to_string()
        })
        .unwrap();
        assert_eq!(ev, Event::Status(Box::new(doc)));
    }

    /// (1.8) PROTOCOL.md's `terminals_follow` reply is a `TerminalsFollowReply` and each of its
    /// example events an `Event`, field for field.
    #[test]
    fn protocol_md_terminals_follow_examples_are_wire_types() {
        let spec = include_str!("../../../docs/PROTOCOL.md");
        let block = |head: &str| {
            let start = spec.find(&format!("```json\n{head}")).unwrap_or_else(|| panic!("no example {head}")) + 8;
            &spec[start..start + spec[start..].find("\n```").unwrap()]
        };
        let example: serde_json::Value = serde_json::from_str(block(r#"{"req": 20, "ok": true, "terminals""#)).unwrap();
        let body: TerminalsFollowReply = serde_json::from_value(example.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(ReplyOk { req: 20, ok: true, body: &body }).unwrap(),
            example,
            "a field in the example the type doesn't carry, or the reverse"
        );
        assert_eq!(body.terminals[0].id, "t1");

        let lines: Vec<&str> = block(r#"{"ev": "terminal", "change": "created""#).lines().collect();
        let evs: Vec<Event> = lines
            .iter()
            .map(|l| {
                let v: serde_json::Value = serde_json::from_str(l).unwrap();
                let ev: Event = serde_json::from_value(v.clone()).unwrap();
                assert_eq!(serde_json::to_value(&ev).unwrap(), v, "{l}");
                ev
            })
            .collect();
        let Event::Terminal(TerminalChange::Created(t)) = &evs[0] else { panic!("{:?}", evs[0]) };
        assert_eq!((t.id.as_str(), t.handle, t.seq), ("t2", 8, 0));
        assert_eq!(body.terminals[0].label, "builder");
        assert_eq!(t.label, "", "a terminal created without a label has none (and the field is absent)");
        assert_eq!(
            evs[1..],
            [
                Event::Terminal(TerminalChange::Labeled { id: "t2".into(), handle: 8, label: "reviewer".into() }),
                Event::Terminal(TerminalChange::Exited {
                    id: "t2".into(),
                    handle: 8,
                    code: Some(0),
                    signal: None,
                    seq: 412
                }),
                Event::Terminal(TerminalChange::Closed { id: "t2".into(), handle: 8 }),
                Event::TerminalsLagged,
                Event::Namespace { exiting: true, exit_reason: Some(exit_reason::STOP.into()) },
            ]
        );
        // A change from a later minor is read as unknown, not refused.
        let later: Event = serde_json::from_str(r#"{"ev":"terminal","change":"renamed","id":"t","handle":1}"#).unwrap();
        assert_eq!(later, Event::Terminal(TerminalChange::Unknown));
    }

    /// (1.9) PROTOCOL.md's `take`, `owned`, `release`, `viewport`, `sync` and `WELCOME` examples
    /// round-trip through the wire types field for field, and every `Op` name is in `KNOWN_OPS`.
    #[test]
    fn protocol_md_1_9_examples_are_wire_types() {
        let spec = include_str!("../../../docs/PROTOCOL.md");
        let block = |head: &str| {
            let start = spec.find(&format!("```json\n{head}")).unwrap_or_else(|| panic!("no example {head}")) + 8;
            &spec[start..start + spec[start..].find("\n```").unwrap()]
        };

        // WELCOME example lists PROTO and DAEMON_FEATURES.
        let w_val: serde_json::Value = serde_json::from_str(block(r#"{"proto": [1, 16]"#)).unwrap();
        let w: Welcome = serde_json::from_value(w_val.clone()).unwrap();
        assert_eq!(w.proto, PROTO);
        assert_eq!(w.conn, Some(12));
        assert_eq!(w.features, DAEMON_FEATURES.map(String::from).to_vec());
        assert_eq!(serde_json::to_value(&w).unwrap(), w_val);

        // take request, reply, and `owned` refusal.
        let take_req_v: serde_json::Value =
            serde_json::from_str(block(r#"{"req": 6, "op": "take", "handle": 7"#)).unwrap();
        let take_req: Request = serde_json::from_value(take_req_v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&take_req).unwrap(), take_req_v);

        let take_rep_v: serde_json::Value =
            serde_json::from_str(block(r#"{"req": 6, "ok": true, "role": "own""#)).unwrap();
        let take_rep: TakeReply = serde_json::from_value(take_rep_v.clone()).unwrap();
        assert_eq!(serde_json::to_value(ReplyOk { req: 6, ok: true, body: &take_rep }).unwrap(), take_rep_v);
        assert_eq!(
            (take_rep.cols, take_rep.rows, take_rep.transient, take_rep.generation, take_rep.owner_seq),
            (Some(120), Some(40), Some(true), Some(2), Some(3))
        );
        assert!(take_rep.lease.is_some());

        let owned_v: serde_json::Value =
            serde_json::from_str(block(r#"{"req": 6, "ok": false, "error": {"code": "owned""#)).unwrap();
        let owned: ReplyErr = serde_json::from_value(owned_v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&owned).unwrap(), owned_v);
        assert_eq!(
            owned.error.owner,
            Some(OwnerInfo { conn: 12, client: "example-client/1.0".into(), transient: false })
        );

        // release request & reply.
        let rel_req_v: serde_json::Value = serde_json::from_str(block(r#"{"req": 22, "op": "release""#)).unwrap();
        let rel_req: Request = serde_json::from_value(rel_req_v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&rel_req).unwrap(), rel_req_v);

        let rel_rep_v: serde_json::Value = serde_json::from_str(block(r#"{"req": 22, "ok": true"#)).unwrap();
        let rel_rep: ReleaseReply = serde_json::from_value(rel_rep_v.clone()).unwrap();
        assert_eq!(rel_rep.owner_seq, Some(4));
        assert_eq!(serde_json::to_value(ReplyOk { req: 22, ok: true, body: &rel_rep }).unwrap(), rel_rep_v);

        // viewport request.
        let vp_req_v: serde_json::Value = serde_json::from_str(block(r#"{"req": 23, "op": "viewport""#)).unwrap();
        let vp_req: Request = serde_json::from_value(vp_req_v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&vp_req).unwrap(), vp_req_v);

        // sync request & reply.
        let sy_req_v: serde_json::Value = serde_json::from_str(block(r#"{"req": 24, "op": "sync""#)).unwrap();
        let sy_req: Request = serde_json::from_value(sy_req_v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&sy_req).unwrap(), sy_req_v);

        let sy_rep_v: serde_json::Value = serde_json::from_str(block(r#"{"req": 24, "ok": true"#)).unwrap();
        let sy_rep: SyncReply = serde_json::from_value(sy_rep_v.clone()).unwrap();
        assert_eq!(serde_json::to_value(ReplyOk { req: 24, ok: true, body: &sy_rep }).unwrap(), sy_rep_v);

        // 1.8 and earlier 1.9 replies/events without the optional fields still decode.
        let old_welcome: Welcome =
            serde_json::from_str(r#"{"proto":[1,8],"daemon":"d","engine":"e","features":[],"max_frame":1024}"#)
                .unwrap();
        assert_eq!(old_welcome.conn, None);
        let old_sub: SubscribeReply =
            serde_json::from_str(r#"{"handle":7,"role":"attach","seq":1,"cols":80,"rows":24}"#).unwrap();
        assert_eq!(old_sub.owner_seq, None);
        assert_eq!(old_sub.created_at, None);
        let old_take: TakeReply = serde_json::from_str(r#"{"role":"own"}"#).unwrap();
        assert_eq!(
            old_take,
            TakeReply {
                role: Role::Own,
                cols: None,
                rows: None,
                transient: None,
                generation: None,
                lease: None,
                owner_seq: None,
            }
        );
        let old_rel: ReleaseReply = serde_json::from_str(r#"{"role":"attach","cols":80,"rows":24}"#).unwrap();
        assert_eq!(old_rel, ReleaseReply { role: Role::Attach, cols: 80, rows: 24, owner_seq: None });
        let old_owner_null: Event = serde_json::from_str(r#"{"ev":"owner","owner":null}"#).unwrap();
        assert_eq!(old_owner_null, Event::Owner { owner: None, owner_seq: None, reason: None });
        let old_owner_some: Event =
            serde_json::from_str(r#"{"ev":"owner","owner":{"conn":12,"client":"c","transient":false}}"#).unwrap();
        assert_eq!(
            old_owner_some,
            Event::Owner {
                owner: Some(OwnerInfo { conn: 12, client: "c".into(), transient: false }),
                owner_seq: None,
                reason: None,
            }
        );
        let old_err: WireError = serde_json::from_str(r#"{"code":"not_owner","message":"m"}"#).unwrap();
        assert_eq!(old_err.owner, None);

        // EVENT owner, EVENT writer, and EVENT role with reason examples (including explicit `null`).
        let ev_lines: Vec<&str> = block(r#"{"ev": "owner", "owner": {"conn""#).lines().collect();
        assert_eq!(ev_lines.len(), 6, "{ev_lines:?}");
        for l in &ev_lines {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            let ev: Event = serde_json::from_value(v.clone()).unwrap();
            assert_eq!(serde_json::to_value(&ev).unwrap(), v, "{l}");
        }
        assert_eq!(
            serde_json::to_string(&Event::Owner { owner: None, owner_seq: None, reason: None }).unwrap(),
            r#"{"ev":"owner","owner":null}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::Owner { owner: None, owner_seq: Some(5), reason: Some("upgrade".into()) })
                .unwrap(),
            r#"{"ev":"owner","owner":null,"owner_seq":5,"reason":"upgrade"}"#
        );
        assert_eq!(serde_json::to_string(&Event::Writer { writer: None }).unwrap(), r#"{"ev":"writer","writer":null}"#);
        assert_eq!(
            serde_json::to_string(&Event::Role { role: Role::Attach, reason: None }).unwrap(),
            r#"{"ev":"role","role":"attach"}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::Role { role: Role::Attach, reason: Some("upgrade".into()) }).unwrap(),
            r#"{"ev":"role","role":"attach","reason":"upgrade"}"#
        );
    }

    /// (1.10) PROTOCOL.md's `EVENT state`, `exit` (with `ver`), and `closed` (with `ver`) examples
    /// round-trip through the wire types field for field, unknown `StateReason` values decode as
    /// `Unknown`, and 1.9 `exit`/`closed` payloads without `ver` decode cleanly.
    #[test]
    fn protocol_md_1_10_examples_are_wire_types() {
        let spec = include_str!("../../../docs/PROTOCOL.md");
        let block = |head: &str| {
            let start = spec.find(&format!("```json\n{head}")).unwrap_or_else(|| panic!("no example {head}")) + 8;
            &spec[start..start + spec[start..].find("\n```").unwrap()]
        };

        let ev_lines: Vec<&str> = block(r#"{"ev": "state", "ver": 4"#).lines().collect();
        assert_eq!(ev_lines.len(), 3, "{ev_lines:?}");
        for l in &ev_lines {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            let ev: Event = serde_json::from_value(v.clone()).unwrap();
            assert_eq!(serde_json::to_value(&ev).unwrap(), v, "{l}");
        }

        // suspend per-handle and connection-wide (`all: true`) examples.
        for head in [r#"{"req": 25, "op": "suspend""#, r#"{"req": 26, "op": "suspend""#] {
            let v: serde_json::Value = serde_json::from_str(block(head)).unwrap();
            let r: Request = serde_json::from_value(v.clone()).unwrap();
            assert_eq!(serde_json::to_value(&r).unwrap(), v, "{head}");
        }

        // `no_terminal` with `error.ended` example.
        let ended_v: serde_json::Value =
            serde_json::from_str(block(r#"{"req": 27, "ok": false, "error": {"code": "no_terminal""#)).unwrap();
        let ended: ReplyErr = serde_json::from_value(ended_v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&ended).unwrap(), ended_v);
        assert_eq!(
            ended.error.ended.as_deref(),
            Some(&EndedInfo { at_ms: 1_794_519_127_500, exit: Some(ExitStatus { code: Some(0), signal: None }) })
        );
        // 1.9 WireError without `ended` decodes with `ended: None` and omits `"ended"`.
        let old_nt: WireError = serde_json::from_str(r#"{"code":"no_terminal","message":"gone"}"#).unwrap();
        assert_eq!(old_nt.ended, None);
        assert_eq!(serde_json::to_string(&old_nt).unwrap(), r#"{"code":"no_terminal","message":"gone"}"#);

        // All closed StateReason variants and future unknown values decode cleanly.
        for (wire, want) in [
            ("upgrade", StateReason::Upgrade),
            ("take", StateReason::Take),
            ("release", StateReason::Release),
            ("recall", StateReason::Recall),
            ("exit", StateReason::Exit),
            ("from_the_future", StateReason::Unknown),
        ] {
            let r: StateReason = serde_json::from_str(&format!(r#""{wire}""#)).unwrap();
            assert_eq!(r, want, "{wire}");
        }

        // 1.9 exit/closed without `ver` decode with `ver: None` and serialize without `"ver"`.
        let old_exit: Event = serde_json::from_str(r#"{"ev":"exit","code":0,"seq":11}"#).unwrap();
        assert_eq!(old_exit, Event::Exit { code: Some(0), signal: None, seq: 11, ver: None });
        assert_eq!(serde_json::to_string(&old_exit).unwrap(), r#"{"ev":"exit","code":0,"seq":11}"#);
        let old_closed: Event = serde_json::from_str(r#"{"ev":"closed"}"#).unwrap();
        assert_eq!(old_closed, Event::Closed { ver: None });
        assert_eq!(serde_json::to_string(&old_closed).unwrap(), r#"{"ev":"closed"}"#);
    }

    /// (1.12) PROTOCOL.md's `EVENT clipboard` examples round-trip through `Event::Clipboard` field
    /// for field, and `"clipboard"` is announced in `DAEMON_FEATURES`.
    #[test]
    fn protocol_md_1_12_examples_are_wire_types() {
        assert!(PROTO >= [1, 12]);
        assert!(DAEMON_FEATURES.contains(&"clipboard"));
        assert_eq!(MAX_CLIPBOARD_BYTES, 1024 * 1024);

        let spec = include_str!("../../../docs/PROTOCOL.md");
        let start = spec.find("```json\n{\"ev\": \"clipboard\"").expect("clipboard example") + 8;
        let block = &spec[start..start + spec[start..].find("\n```").unwrap()];
        let lines: Vec<&str> = block.lines().collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        let mut decoded = Vec::new();
        for l in &lines {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            let ev: Event = serde_json::from_value(v.clone()).unwrap();
            assert_eq!(serde_json::to_value(&ev).unwrap(), v, "{l}");
            decoded.push(ev);
        }
        assert_eq!(
            decoded,
            [
                Event::Clipboard { selection: "c".into(), text: "hello".into() },
                Event::Clipboard { selection: "p".into(), text: String::new() },
            ]
        );
    }

    /// (1.13) PROTOCOL.md's `set_label` request and reply round-trip through `Op::SetLabel` and
    /// `SetLabelReply` field for field; `label` is announced, and an absent `label` stays absent on
    /// `list` entries and status terminals (so a 1.12 reader sees exactly what it saw before).
    #[test]
    fn protocol_md_1_13_examples_are_wire_types() {
        assert!(PROTO >= [1, 13]);
        assert!(DAEMON_FEATURES.contains(&"label"));
        assert!(KNOWN_OPS.contains(&"set_label"));
        let spec = include_str!("../../../docs/PROTOCOL.md");
        let block = |head: &str| {
            let start = spec.find(&format!("```json\n{head}")).unwrap_or_else(|| panic!("no example {head}")) + 8;
            &spec[start..start + spec[start..].find("\n```").unwrap()]
        };
        let req_val: serde_json::Value = serde_json::from_str(block(r#"{"req": 30, "op": "set_label""#)).unwrap();
        let req: Request = serde_json::from_value(req_val.clone()).unwrap();
        assert_eq!(req.op, Op::SetLabel(SetLabel { id: "t1".into(), label: "builder".into() }));
        assert_eq!(serde_json::to_value(&req).unwrap(), req_val);
        let rep_val: serde_json::Value = serde_json::from_str(block(r#"{"req": 30, "ok": true"#)).unwrap();
        let rep: SetLabelReply = serde_json::from_value(rep_val.clone()).unwrap();
        assert_eq!(serde_json::to_value(ReplyOk { req: 30, ok: true, body: &rep }).unwrap(), rep_val);

        let listed: ListReply = serde_json::from_value({
            let v: serde_json::Value = serde_json::from_str(block(r#"{"req": 2, "ok": true, "terminals""#)).unwrap();
            v
        })
        .unwrap();
        let mut t = listed.terminals[0].clone();
        assert_eq!(t.label, "builder");
        t.label.clear();
        assert!(serde_json::to_value(&t).unwrap().get("label").is_none(), "no label, no field");
        let status_val: serde_json::Value = serde_json::from_str(block(r#"{"at": 1794519127407,"#)).unwrap();
        let mut st: StatusTerminal = serde_json::from_value(status_val["terminals"][0].clone()).unwrap();
        assert_eq!(st.label, "builder");
        st.label.clear();
        assert!(serde_json::to_value(&st).unwrap().get("label").is_none(), "no status label, no field");
        // A 1.12 entry (no `label`) reads as unlabeled; `create` without one sends none.
        let old: Create = serde_json::from_str(r#"{"id":"t","cols":80,"rows":24}"#).unwrap();
        assert_eq!(old.label, None);
        assert!(!serde_json::to_string(&old).unwrap().contains("label"));
    }

    /// (1.14/1.16) Protocol version is at least `[1, 16]` and `FRAME_ACK` is `0x04`.
    #[test]
    fn protocol_md_1_14_version_and_frame_ack() {
        assert!(PROTO >= [1, 14]);
        assert_eq!(ty::FRAME_ACK, 0x04);
        assert!(DAEMON_FEATURES.contains(&"cells"));
    }

    /// (1.15/1.16) Protocol version is `[1, 16]`, `"pace"` is announced, `"set_pace"` is in
    /// `KNOWN_OPS`, PROTOCOL.md's `set_pace` examples round-trip field for field, `Subscribe.pace_hz`
    /// is omitted when `None`, and multi-frame `FRAME_ACK(count)` encodes/decodes cleanly.
    #[test]
    fn protocol_md_1_16_examples_are_wire_types() {
        assert_eq!(PROTO, [1, 16]);
        assert!(DAEMON_FEATURES.contains(&"pace"));
        assert!(KNOWN_OPS.contains(&"set_pace"));
        assert_eq!((MIN_PACE_HZ, DEFAULT_PACE_HZ, MAX_PACE_HZ, CELLS_INFLIGHT_WINDOW), (1, 60, 1000, 3));

        let spec = include_str!("../../../docs/PROTOCOL.md");
        let block = |head: &str| {
            let start = spec.find(&format!("```json\n{head}")).unwrap_or_else(|| panic!("no example {head}")) + 8;
            &spec[start..start + spec[start..].find("\n```").unwrap()]
        };

        for (head, want) in [
            (
                r#"{"req": 31, "op": "set_pace""#,
                Request { req: 31, op: Op::SetPace(SetPace { handle: Some(7), all: None, hz: 120 }) },
            ),
            (
                r#"{"req": 32, "op": "set_pace""#,
                Request { req: 32, op: Op::SetPace(SetPace { handle: None, all: Some(true), hz: 60 }) },
            ),
        ] {
            let v: serde_json::Value = serde_json::from_str(block(head)).unwrap();
            let r: Request = serde_json::from_value(v.clone()).unwrap();
            assert_eq!(r, want, "{head}");
            assert_eq!(serde_json::to_value(&r).unwrap(), v, "{head}");
        }

        // `Subscribe.pace_hz` is optional and omitted when `None` (1.14 clients unaffected).
        let old_sub: Subscribe = serde_json::from_str(r#"{"id":"t1","mode":"cells","role":"watch"}"#).unwrap();
        assert_eq!(old_sub.pace_hz, None);
        assert!(!serde_json::to_string(&old_sub).unwrap().contains("pace_hz"));

        let paced_sub: Subscribe =
            serde_json::from_str(r#"{"id":"t1","mode":"cells","role":"watch","pace_hz":120}"#).unwrap();
        assert_eq!(paced_sub.pace_hz, Some(120));
        assert!(serde_json::to_string(&paced_sub).unwrap().contains(r#""pace_hz":120"#));

        // Windowed FRAME_ACK counts 1..=3 round-trip through frame codec.
        for count in [1u16, 2, 3] {
            let bytes = encode_frame_ack(7, count);
            let f = one_frame(&bytes);
            assert_eq!((f.ty, f.stream), (ty::FRAME_ACK, 7));
            assert_eq!(parse_frame_ack(&f.payload), Some(count));
        }
    }

    /// (1.7) PROTOCOL.md's grid capture reply is a `CaptureGridReply`, field for field.
    #[test]
    fn protocol_md_grid_capture_example_is_a_capture_grid_reply() {
        let spec = include_str!("../../../docs/PROTOCOL.md");
        let start = spec.find("```json\n{\"req\": 11, \"ok\": true, \"rows\"").expect("the grid example") + 8;
        let end = start + spec[start..].find("\n```").unwrap();
        let example: serde_json::Value = serde_json::from_str(&spec[start..end]).unwrap();
        let head: ReplyHead = serde_json::from_value(example.clone()).unwrap();
        assert!(head.ok && head.req == 11);
        let body: CaptureGridReply = serde_json::from_value(example.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(ReplyOk { req: 11, ok: true, body: &body }).unwrap(),
            example,
            "a field in the example the type doesn't carry, or the reverse"
        );
        assert_eq!((body.rows, body.cols, body.grid.len()), (3, 12, 3));
        // A wrapped row carries all its cells (a wide character two): the example is whole.
        let width = |t: &str| {
            t.chars().map(|c| if c == '漢' || c == '字' { 2 } else { 1 }).sum::<u16>()
                - t.chars().filter(|&c| c == '\u{301}').count() as u16
        };
        assert_eq!(body.grid[1].runs.iter().map(|r| width(&r.text)).sum::<u16>(), body.cols);
        let row = &body.grid[1];
        assert!(row.wrapped && !body.grid[0].wrapped);
        assert_eq!(row.runs[0].fg, Some(GridColor::Rgb(0x80, 0xa0, 0xff)));
        assert_eq!(row.runs[0].bg, Some(GridColor::Palette(236)));
        assert_eq!(row.runs[1].underline_color, Some(GridColor::Palette(9)));
        assert_eq!(row.runs[1].attrs, [GridAttr::UnderlineCurly]);
        assert_eq!(body.grid[0].runs[1].attrs, [GridAttr::Bold]);
        assert_eq!(body.cursor, Some(GridCursor { row: 2, col: 4, visible: true }));
    }

    /// (1.7) A grid colour is a palette index (a number) or `"#rrggbb"`; anything else is refused.
    /// An attribute name from a later minor reads as `Unknown`, and defaults are left out.
    #[test]
    fn grid_colours_and_attrs_on_the_wire() {
        let color = |json: &str| serde_json::from_str::<GridColor>(json).map_err(|e| e.to_string());
        assert_eq!(color("0"), Ok(GridColor::Palette(0)));
        assert_eq!(color("255"), Ok(GridColor::Palette(255)));
        assert_eq!(color(r##""#80A0ff""##), Ok(GridColor::Rgb(0x80, 0xa0, 0xff)));
        for bad in ["256", "-1", "1.5", r#""red""#, r##""#12345""##, r##""#1234567""##, r#""80a0ff""#, r##""#gg0000""##]
        {
            assert!(color(bad).is_err(), "{bad}");
        }
        assert_eq!(serde_json::to_string(&GridColor::Rgb(1, 0xab, 255)).unwrap(), r##""#01abff""##);
        assert_eq!(serde_json::to_string(&GridColor::Palette(7)).unwrap(), "7");

        let run: GridRun = serde_json::from_str(r#"{"text":"x","attrs":["bold","sparkle"],"future":1}"#).unwrap();
        assert_eq!(run.attrs, [GridAttr::Bold, GridAttr::Unknown]);
        assert_eq!(
            serde_json::to_string(&GridRun { text: "a".into(), ..Default::default() }).unwrap(),
            r#"{"text":"a"}"#
        );
        assert_eq!(serde_json::to_string(&GridRow::default()).unwrap(), r#"{"runs":[]}"#);
        let r: CaptureGridReply = serde_json::from_str(r#"{"rows":1,"cols":2,"grid":[{"runs":[]}]}"#).unwrap();
        assert_eq!(r.cursor, None);
    }

    #[test]
    fn decoder_rejects_bad_frames() {
        let mut d = FrameDecoder::default();
        d.feed(&[3, 0, 0, 0, 1, 0, 0]);
        assert_eq!(d.next_frame(), Err(FrameError::BadLen(3)));
        let mut d = FrameDecoder::new(16);
        d.feed(&encode(ty::INPUT, 1, &[0; 17]));
        assert!(matches!(d.next_frame(), Err(FrameError::TooLarge { len: 17, max: 16 })));
    }

    /// Every error code this crate names is in PROTOCOL.md's table for the way it is sent: in a
    /// request's `REPLY`, in an `ERROR` frame, or only in an `error` event. The three groups are
    /// the `code` module's own, read from its source, so a code added there and not to the spec
    /// (or filed under the wrong heading there) fails here.
    #[test]
    fn protocol_md_lists_every_error_code_where_it_is_sent() {
        let src = include_str!("msg.rs");
        let module = &src[src.find("pub mod code {").expect("the code module")..];
        let module = &module[..module.find("\n}\n").expect("its end")];
        let mut groups: Vec<Vec<&str>> = vec![Vec::new()];
        for line in module.lines().map(str::trim) {
            if line.starts_with("// Connection-level") || line.starts_with("// `error` events only") {
                groups.push(Vec::new());
            }
            if let Some(rest) = line.strip_prefix("pub const ") {
                groups.last_mut().unwrap().push(rest.split('"').nth(1).expect("a string constant"));
            }
        }
        assert_eq!(groups.len(), 3, "request codes, then connection codes, then event-only codes: {groups:?}");

        let spec = include_str!("../../../docs/PROTOCOL.md");
        // The codes of the first `| code | … |` table after `heading`.
        let table = |heading: &str| -> Vec<&str> {
            let at = spec.find(heading).unwrap_or_else(|| panic!("PROTOCOL.md has no {heading:?}"));
            spec[at..]
                .lines()
                .skip_while(|l| !l.starts_with("| code |"))
                .skip(2)
                .take_while(|l| l.starts_with("| `"))
                .map(|l| l.split('`').nth(1).expect("a code in backticks"))
                .collect()
        };
        let tables = [
            ("request", table("Error codes, the same for every op:")),
            ("connection", table("## Errors and closing")),
            ("event-only", table("The `error` event's codes are")),
        ];
        for ((what, table), codes) in tables.iter().zip(&groups) {
            assert!(!table.is_empty(), "PROTOCOL.md's {what} error table was not found");
            for c in codes {
                assert!(table.contains(c), "PROTOCOL.md's {what} error table lacks `{c}`: it has {table:?}");
            }
            for c in table {
                assert!(
                    groups.iter().flatten().any(|k| k == c),
                    "PROTOCOL.md's {what} table has `{c}`, no code of ours"
                );
            }
        }
    }

    /// `json_len` is the payload `encode_json` writes, for every character JSON escapes: what a
    /// sender compares with `max_frame`. The text's own length is not that size.
    #[test]
    fn json_len_is_the_payload_a_reply_takes() {
        let mut text: String = (0u8..0x80).map(char::from).collect();
        text.push_str("é漢🙂\u{80}\u{2028}");
        for text in [String::new(), "plain".into(), text, "\x1b[1mA\x1b[0mB".repeat(1000), "\"\\".repeat(1000)] {
            let reply = ReplyOk { req: 10, ok: true, body: &CaptureReply { text: text.clone(), rows: 124 } };
            let frame = encode_json(ty::REPLY, 0, &reply);
            assert_eq!(json_len(&reply), frame.len() - HEADER_LEN, "{text:?}");
        }
        // An ESC is six bytes as JSON, a quote two: a styled capture is far larger than its text.
        let styled = CaptureReply { text: "\x1b".repeat(1000), rows: 1 };
        assert_eq!(json_len(&styled), 6 * 1000 + json_len(&CaptureReply { text: String::new(), rows: 1 }));
    }

    #[test]
    fn try_encode_json_bounds_and_matches_encode_json() {
        let cases: Vec<(u8, u32, String)> = vec![
            (ty::REPLY, 0, String::new()),
            (ty::REPLY, 0, "plain text".into()),
            (ty::EVENT, 7, "\x1b[31m\"hello\"\\world\n\té漢🙂".into()),
            (ty::REPLY, 0, "\x1b[1mA\x1b[0mB".repeat(256)),
        ];
        for (frame_ty, stream, text) in cases {
            let reply = ReplyOk { req: 42, ok: true, body: &CaptureReply { text: text.clone(), rows: 12 } };
            let want = encode_json(frame_ty, stream, &reply);
            let exact = want.len() - HEADER_LEN;

            // Exact fit at `max == exact` matches `encode_json` byte-for-byte.
            let got = try_encode_json(frame_ty, stream, &reply, exact).expect("exact fit succeeds");
            assert_eq!(got, want, "exact fit must match encode_json ({text:?})");

            // Headroom above `exact` also matches `encode_json` byte-for-byte.
            let got_room = try_encode_json(frame_ty, stream, &reply, exact + 64).expect("fit with headroom");
            assert_eq!(got_room, want, "headroom fit must match encode_json ({text:?})");

            // One byte over `max` (`max == exact - 1`) returns `Err(> max)`.
            let over = try_encode_json(frame_ty, stream, &reply, exact - 1).expect_err("1 byte over must fail");
            assert!(over > exact - 1, "expected Err(>{}), got Err({over})", exact - 1);

            // `max == 0` always fails with `Err(> 0)`.
            let zero = try_encode_json(frame_ty, stream, &reply, 0).expect_err("max=0 must fail");
            assert!(zero > 0, "expected Err(>0), got Err({zero})");
        }

        // Early stop: a large payload fails well before serializing the whole value when `max` is small.
        let big = ReplyOk { req: 1, ok: true, body: &CaptureReply { text: "x".repeat(100_000), rows: 100 } };
        let full_len = json_len(&big);
        let seen = try_encode_json(ty::REPLY, 0, &big, 64).expect_err("oversized payload must fail");
        assert!(seen > 64, "seen={seen} must exceed max=64");
        assert!(seen <= full_len, "seen={seen} must not exceed full length {full_len}");
    }

    #[test]
    fn decoder_handles_many_frames_in_one_read() {
        let mut bytes = Vec::new();
        for i in 0..1000u32 {
            bytes.extend(encode_output(i, u64::from(i) * 3, b"abc"));
        }
        let mut d = FrameDecoder::default();
        let mut n = 0;
        for chunk in bytes.chunks(7) {
            d.feed(chunk);
            while let Some(f) = d.next_frame().unwrap() {
                assert_eq!(f.stream, n);
                assert_eq!(parse_output(&f.payload).unwrap(), (u64::from(n) * 3, b"abc".as_slice()));
                n += 1;
            }
        }
        assert_eq!(n, 1000);
    }

    #[test]
    fn op_name_matches_serialized_op_and_known_ops() {
        let all_ops = vec![
            Op::Create(Create { id: "t".into(), cols: 80, rows: 24, ..Default::default() }),
            Op::List,
            Op::Kill(Kill { id: "t".into(), signal: None }),
            Op::Subscribe(Subscribe {
                id: "t".into(),
                mode: Mode::Raw,
                role: Role::Watch,
                history_rows: None,
                flow: None,
                cols: None,
                rows: None,
                if_vacant: None,
                transient: None,
                lease: None,
                viewport: None,
                state_events: None,
                suspended: None,
                last_created_at: None,
                pace_hz: None,
            }),
            Op::Unsubscribe(HandleOnly { handle: 1 }),
            Op::Take(Take { handle: 1, ..Default::default() }),
            Op::Resize(Resize { handle: 1, cols: 80, rows: 24 }),
            Op::Repaint(RepaintOp { handle: 1, history_rows: None }),
            Op::View(View { handle: 1, delta: None, live: Some(true) }),
            Op::Capture(Capture { id: "t".into(), format: None, history_rows: None, unwrap: None }),
            Op::Ping,
            Op::Stop,
            Op::Upgrade(Upgrade::default()),
            Op::Status,
            Op::StatusFollow(StatusFollow::default()),
            Op::StatusUnfollow,
            Op::Env(EnvQuery { id: "t".into() }),
            Op::Key(Key { handle: 1, ..Default::default() }),
            Op::Paste(Paste { handle: 1, text: "hi".into(), allow_unsafe: None, more: None }),
            Op::Mouse(Mouse { handle: 1, ..Default::default() }),
            Op::TerminalsFollow,
            Op::TerminalsUnfollow,
            Op::Release(Release { handle: 1, restore: None }),
            Op::Viewport(Viewport { handle: 1, cols: 80, rows: 24 }),
            Op::Sync(HandleOnly { handle: 1 }),
            Op::Suspend(Suspend { handle: Some(1), all: None, suspended: true }),
            Op::SetLabel(SetLabel { id: "t".into(), label: "x".into() }),
            Op::SetPace(SetPace { handle: Some(1), all: None, hz: 60 }),
        ];
        assert_eq!(all_ops.len(), KNOWN_OPS.len(), "test list must cover every KNOWN_OPS entry");
        let mut names = Vec::with_capacity(all_ops.len());
        for op in &all_ops {
            let v = serde_json::to_value(Request { req: 1, op: op.clone() }).unwrap();
            let wire_op = v["op"].as_str().expect("serialized Request has string `op`");
            assert_eq!(op.name(), wire_op, "Op::name mismatch for {op:?}");
            assert!(KNOWN_OPS.contains(&op.name()), "{} missing from KNOWN_OPS", op.name());
            names.push(op.name());
        }
        names.sort();
        names.dedup();
        assert_eq!(names.len(), KNOWN_OPS.len(), "duplicate Op::name across variants");
        for known in KNOWN_OPS {
            assert!(names.contains(&known), "KNOWN_OPS entry {known:?} not covered by any Op variant");
        }
    }

    #[test]
    fn validate_name_enforces_protocol_rules() {
        assert!(validate_name("namespace", "default").is_ok());
        assert!(validate_name("id", "a").is_ok());
        assert!(validate_name("id", "A-Z_0.9").is_ok());
        assert!(validate_name("id", &"x".repeat(MAX_NAME_BYTES)).is_ok());

        for bad in ["", &"x".repeat(MAX_NAME_BYTES + 1), "a/b", "a b", "a:b", "é", "a\0b"] {
            let err = validate_name("namespace", bad).unwrap_err();
            assert!(
                err.contains("namespace") && err.contains("must be 1 to 64 bytes of [A-Za-z0-9._-]"),
                "{bad:?}: {err}"
            );
        }
    }
}
