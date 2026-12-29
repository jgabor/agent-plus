//! What the init and the compositor say to each other, the frames that carry
//! it, and what each refuses to read.

use desktop::protocol::{
    FromCompositor, MAX_BODY, MAX_OUTPUT, MAX_TEXT, Point, ProtocolError, ToCompositor, Window,
    read_body, write_frame,
};
use std::io::{self, Cursor, Read};

const RUN: u8 = 1;
const COMPUTER: u8 = 17;
const PNG: u8 = 18;
const DONE: u8 = 19;
const REFUSED: u8 = 20;
const UNSETTLED: u8 = 22;
const WINDOWS: u8 = 23;
const CAPTURE: u8 = 24;
const WINDOW: u8 = 25;
const FOCUS: u8 = 26;
const MOVE: u8 = 27;
const CLOSE: u8 = 28;
const LAUNCHED: u8 = 29;
const OPENED: u8 = 30;
const UI_TREE: u8 = 31;
const UI_ACT: u8 = 32;
const TREE: u8 = 33;
const KEYMAP: u8 = 34;
const TYPE_TEXT: u8 = 44;

fn frame(body: &[u8]) -> Vec<u8> {
    let mut bytes = (body.len() as u32).to_le_bytes().to_vec();
    bytes.extend_from_slice(body);
    bytes
}

fn at(x: u16, y: u16) -> Point {
    Point { x, y }
}

fn to_compositor(bytes: Vec<u8>) -> Result<Option<ToCompositor>, ProtocolError> {
    ToCompositor::read(&mut Cursor::new(bytes))
}

fn from_compositor(bytes: Vec<u8>) -> Result<Option<FromCompositor>, ProtocolError> {
    FromCompositor::read(&mut Cursor::new(bytes))
}

fn window() -> Window {
    Window {
        id: 0x0102_0304,
        title: "Ünïcode".to_owned(),
        app_id: "org.example".to_owned(),
        x: -1,
        y: 2,
        width: 640,
        height: 0x0100_0000,
        focused: true,
    }
}

#[test]
fn what_the_init_and_the_compositor_say_survives_the_wire() {
    for request in [
        ToCompositor::Windows,
        ToCompositor::Capture(u32::MAX),
        ToCompositor::Focus(1),
        ToCompositor::Move {
            window: 2,
            to: at(u16::MAX, 0),
            size: None,
        },
        ToCompositor::Move {
            window: u32::MAX,
            to: at(0, 799),
            size: Some((1, u16::MAX)),
        },
        ToCompositor::Close(3),
        ToCompositor::Launched(u32::MAX),
        ToCompositor::UiTree(4),
        ToCompositor::Keymap,
        ToCompositor::Type("Grüße\n😀".to_owned()),
        ToCompositor::Type(String::new()),
        ToCompositor::Type("t".repeat(MAX_TEXT)),
        act("/org/a11y/atspi/accessible/1", "press"),
        act("", ""),
        act(&"e".repeat(MAX_TEXT), &"ä".repeat(MAX_TEXT / 2)),
    ] {
        let mut wire = Vec::new();
        request.write(&mut wire).unwrap();
        assert_eq!(to_compositor(wire).unwrap(), Some(request));
    }
    let untitled = Window {
        title: String::new(),
        app_id: String::new(),
        focused: false,
        ..window()
    };
    let longest = Window {
        title: "t".repeat(MAX_TEXT),
        app_id: "a".repeat(MAX_TEXT),
        ..window()
    };
    for answer in [
        FromCompositor::Window(window()),
        FromCompositor::Window(untitled),
        FromCompositor::Window(longest),
        FromCompositor::Png(b"\x89PNG".to_vec()),
        FromCompositor::Png(vec![0; MAX_OUTPUT]),
        FromCompositor::Tree(b"{\"id\":".to_vec()),
        FromCompositor::Tree(vec![b'a'; MAX_OUTPUT]),
        FromCompositor::Opened(u32::MAX),
        FromCompositor::Done,
        FromCompositor::Unsettled,
        FromCompositor::Refused(b"no window has the ID 7".to_vec()),
    ] {
        let mut wire = Vec::new();
        answer.write(&mut wire).unwrap();
        assert_eq!(from_compositor(wire).unwrap(), Some(answer));
    }
}

/// A request to act on the element `element` of window 5's tree.
fn act(element: &str, action: &str) -> ToCompositor {
    ToCompositor::UiAct {
        window: 5,
        element: element.to_owned(),
        action: action.to_owned(),
    }
}

#[test]
fn an_act_is_the_window_s_id_then_the_element_a_nul_and_the_action() {
    let mut wire = Vec::new();
    ToCompositor::UiAct {
        window: 0x0102_0304,
        element: "/é".to_owned(),
        action: "press".to_owned(),
    }
    .write(&mut wire)
    .unwrap();
    let body = [&[UI_ACT, 4, 3, 2, 1][..], "/é".as_bytes(), b"\0press"].concat();
    assert_eq!(wire, frame(&body));
    let long = [&b"e".repeat(MAX_TEXT + 1)[..], b"\0press"].concat();
    for texts in [
        &b""[..],
        b"/a",
        b"/a\0b\0c",
        b"\xc3\0press",
        b"/a\0\xc3",
        &long,
    ] {
        let body = [&[UI_ACT, 5, 0, 0, 0][..], texts].concat();
        assert!(
            matches!(to_compositor(frame(&body)), Err(ProtocolError::Malformed)),
            "{texts:?}"
        );
    }
    assert!(matches!(
        to_compositor(frame(&[UI_ACT, 5, 0, 0])),
        Err(ProtocolError::Malformed)
    ));
    for request in [act("/a\0b", "press"), act("/a", &"p".repeat(MAX_TEXT + 1))] {
        let mut wire = Vec::new();
        assert!(request.write(&mut wire).is_err());
        assert!(wire.is_empty());
    }
}

#[test]
fn a_text_to_type_is_its_tag_then_its_bytes() {
    let mut wire = Vec::new();
    ToCompositor::Type("ü".to_owned()).write(&mut wire).unwrap();
    assert_eq!(wire, frame(&[TYPE_TEXT, 0xc3, 0xbc]));
    let long = [&[TYPE_TEXT][..], &b"t".repeat(MAX_TEXT + 1)].concat();
    for body in [&[TYPE_TEXT, 0xc3][..], &[TYPE_TEXT, b'a', 0], &long] {
        assert!(
            matches!(to_compositor(frame(body)), Err(ProtocolError::Malformed)),
            "{body:?}"
        );
    }
    for text in ["a\0b".to_owned(), "t".repeat(MAX_TEXT + 1)] {
        let mut wire = Vec::new();
        assert!(ToCompositor::Type(text).write(&mut wire).is_err());
        assert!(wire.is_empty());
    }
}

#[test]
fn a_tree_is_its_tag_then_a_part_of_the_json() {
    let mut wire = Vec::new();
    FromCompositor::Tree(b"{}".to_vec())
        .write(&mut wire)
        .unwrap();
    assert_eq!(wire, frame(&[TREE, b'{', b'}']));
    // The compositor reads no answer, and the init no request.
    assert!(matches!(
        to_compositor(frame(&[TREE])),
        Err(ProtocolError::UnknownTag(TREE))
    ));
    for tag in [UI_TREE, UI_ACT] {
        assert!(matches!(
            from_compositor(frame(&[tag, 1, 0, 0, 0])),
            Err(ProtocolError::UnknownTag(_))
        ));
    }
}

#[test]
fn a_request_to_the_compositor_is_its_tag_then_a_window_s_id() {
    let wire = |request: ToCompositor| {
        let mut wire = Vec::new();
        request.write(&mut wire).unwrap();
        wire
    };
    assert_eq!(wire(ToCompositor::Windows), frame(&[WINDOWS]));
    assert_eq!(wire(ToCompositor::Keymap), frame(&[KEYMAP]));
    assert_eq!(
        wire(ToCompositor::Capture(0x0102_0304)),
        frame(&[CAPTURE, 4, 3, 2, 1])
    );
    for (request, tag) in [
        (ToCompositor::Focus(0x0102_0304), FOCUS),
        (ToCompositor::Close(0x0102_0304), CLOSE),
        (ToCompositor::Launched(0x0102_0304), LAUNCHED),
        (ToCompositor::UiTree(0x0102_0304), UI_TREE),
    ] {
        assert_eq!(wire(request), frame(&[tag, 4, 3, 2, 1]));
    }
    for body in [
        &[WINDOWS, 0][..],
        &[CAPTURE, 1, 2, 3],
        &[CAPTURE, 1, 2, 3, 4, 5],
        &[FOCUS, 1, 2, 3],
        &[CLOSE, 1, 2, 3, 4, 5],
        &[LAUNCHED],
        &[UI_TREE, 1, 2, 3],
        &[KEYMAP, 0],
    ] {
        assert!(
            matches!(to_compositor(frame(body)), Err(ProtocolError::Malformed)),
            "{body:?}"
        );
    }
    // The compositor reads nothing but the init's requests.
    for tag in [COMPUTER, DONE, WINDOW, OPENED, RUN] {
        assert!(matches!(
            to_compositor(frame(&[tag])),
            Err(ProtocolError::UnknownTag(_))
        ));
    }
}

#[test]
fn a_move_is_the_window_s_id_then_the_point_and_the_size_if_it_has_one() {
    let wire = |request: ToCompositor| {
        let mut wire = Vec::new();
        request.write(&mut wire).map(|()| wire)
    };
    let to = at(0x0201, 0x0403);
    let moved = |size| ToCompositor::Move {
        window: 0x0102_0304,
        to,
        size,
    };
    assert_eq!(
        wire(moved(None)).unwrap(),
        frame(&[MOVE, 4, 3, 2, 1, 1, 2, 3, 4])
    );
    assert_eq!(
        wire(moved(Some((0x0605, 0x0807)))).unwrap(),
        frame(&[MOVE, 4, 3, 2, 1, 1, 2, 3, 4, 5, 6, 7, 8])
    );
    // A size of nothing is never written, and never read.
    for size in [(0, 1), (1, 0)] {
        assert!(matches!(
            wire(moved(Some(size))),
            Err(ProtocolError::Malformed)
        ));
    }
    for body in [
        &[MOVE, 1, 0, 0, 0, 1, 0, 1][..],
        &[MOVE, 1, 0, 0, 0, 1, 0, 1, 0, 1, 0],
        &[MOVE, 1, 0, 0, 0, 1, 0, 1, 0, 0, 0, 1, 0],
        &[MOVE, 1, 0, 0, 0, 1, 0, 1, 0, 1, 0, 0, 0],
        &[MOVE, 1, 0, 0, 0, 1, 0, 1, 0, 1, 0, 1, 0, 0],
    ] {
        assert!(
            matches!(to_compositor(frame(body)), Err(ProtocolError::Malformed)),
            "{body:?}"
        );
    }
}

#[test]
fn an_opened_window_is_its_id_and_an_unsettled_answer_is_its_tag() {
    let mut wire = Vec::new();
    FromCompositor::Opened(0x0102_0304)
        .write(&mut wire)
        .unwrap();
    FromCompositor::Unsettled.write(&mut wire).unwrap();
    assert_eq!(
        wire,
        [frame(&[OPENED, 4, 3, 2, 1]), frame(&[UNSETTLED])].concat()
    );
    for body in [
        &[OPENED, 1, 2, 3][..],
        &[OPENED, 1, 2, 3, 4, 5],
        &[UNSETTLED, 0],
    ] {
        assert!(
            matches!(from_compositor(frame(body)), Err(ProtocolError::Malformed)),
            "{body:?}"
        );
    }
}

#[test]
fn a_window_is_its_numbers_whether_it_has_the_keyboard_its_title_a_nul_and_its_app_s_id() {
    let mut wire = Vec::new();
    FromCompositor::Window(window()).write(&mut wire).unwrap();
    let mut body = vec![WINDOW, 4, 3, 2, 1, 0xff, 0xff, 0xff, 0xff, 2, 0, 0, 0];
    body.extend([0x80, 2, 0, 0, 0, 0, 0, 1, 1]);
    body.extend("Ünïcode".as_bytes());
    body.push(0);
    body.extend(b"org.example");
    assert_eq!(wire, frame(&body));
}

#[test]
fn a_window_the_compositor_wouldn_t_write_is_refused() {
    let fields = [
        WINDOW, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0,
    ];
    let with = |focused: u8, texts: &[u8]| [&fields[..], &[focused], texts].concat();
    let long = [&b"t".repeat(MAX_TEXT + 1)[..], b"\0"].concat();
    let bodies = [
        fields[..20].to_vec(),
        with(0, b""),
        with(2, b"\0"),
        with(0, b"a\0b\0c"),
        with(0, b"\xc3\0"),
        with(0, b"\0\xc3"),
        with(0, &long),
        [&with(0, b"\0")[..], &b"a".repeat(MAX_TEXT + 1)].concat(),
    ];
    for body in bodies {
        assert!(
            matches!(from_compositor(frame(&body)), Err(ProtocolError::Malformed)),
            "{:?}",
            &body[..body.len().min(24)]
        );
    }
    assert_eq!(
        from_compositor(frame(&with(0, b"\0"))).unwrap(),
        Some(FromCompositor::Window(Window {
            id: 1,
            title: String::new(),
            app_id: String::new(),
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            focused: false,
        }))
    );
    for window in [
        Window {
            title: "a\0b".to_owned(),
            ..window()
        },
        Window {
            app_id: "a".repeat(MAX_TEXT + 1),
            ..window()
        },
    ] {
        let mut wire = Vec::new();
        assert!(FromCompositor::Window(window).write(&mut wire).is_err());
        assert!(wire.is_empty());
    }
    // The init reads nothing but the compositor's answers.
    for body in [
        &[DONE, 0][..],
        &[COMPUTER, 1],
        &[CAPTURE, 0, 0, 0, 0],
        &[FOCUS, 0, 0, 0, 0],
        &[LAUNCHED, 0, 0, 0, 0],
    ] {
        assert!(from_compositor(frame(body)).is_err(), "{body:?}");
    }
}

/// Fails the first read with `error`, then reads `bytes`.
struct FailsFirst {
    error: Option<io::ErrorKind>,
    bytes: Cursor<Vec<u8>>,
}

impl Read for FailsFirst {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.error.take() {
            Some(kind) => Err(kind.into()),
            None => self.bytes.read(buffer),
        }
    }
}

#[test]
fn an_interrupted_read_is_retried_and_any_other_failure_is_an_error() {
    let mut wire = Vec::new();
    FromCompositor::Opened(3).write(&mut wire).unwrap();
    let mut interrupted = FailsFirst {
        error: Some(io::ErrorKind::Interrupted),
        bytes: Cursor::new(wire.clone()),
    };
    assert_eq!(
        FromCompositor::read(&mut interrupted).unwrap(),
        Some(FromCompositor::Opened(3))
    );
    let mut reset = FailsFirst {
        error: Some(io::ErrorKind::ConnectionReset),
        bytes: Cursor::new(wire),
    };
    assert!(matches!(
        FromCompositor::read(&mut reset),
        Err(ProtocolError::Io(error)) if error.kind() == io::ErrorKind::ConnectionReset
    ));
}

#[test]
fn a_stream_cut_inside_a_frame_is_an_error() {
    let mut wire = Vec::new();
    act("a", "b").write(&mut wire).unwrap();
    for length in 1..wire.len() {
        assert!(
            matches!(
                to_compositor(wire[..length].to_vec()),
                Err(ProtocolError::Io(_))
            ),
            "{length}"
        );
    }
}

/// The limit is part of the format, so it is spelled out in bytes here.
#[test]
fn only_the_longer_tag_s_body_may_pass_64_kib() {
    const LONG: u8 = 200;
    let read = |tag: u8, length: usize, longer| {
        let mut body = vec![tag];
        body.resize(length, b'x');
        read_body(&mut Cursor::new(frame(&body)), longer)
    };
    let write = |tag: u8, length: usize, longer| {
        let mut wire = Vec::new();
        write_frame(&mut wire, tag, &vec![b'x'; length - 1], longer).map(|()| wire.len() - 4)
    };
    let longer = Some((LONG, 65_540));
    for (tag, longer, most) in [
        (PNG, None, 65_536),
        (LONG, None, 65_536),
        (PNG, longer, 65_536),
        (LONG, longer, 65_540),
    ] {
        let body = read(tag, most, longer).unwrap().unwrap();
        assert_eq!((body[0], body.len()), (tag, most));
        assert_eq!(write(tag, most, longer).unwrap(), most);
        assert!(matches!(
            read(tag, most + 1, longer),
            Err(ProtocolError::TooLarge(found)) if found == most + 1
        ));
        assert!(matches!(
            write(tag, most + 1, longer),
            Err(ProtocolError::TooLarge(found)) if found == most + 1
        ));
    }
}

#[test]
fn an_oversized_length_is_refused_before_its_body_arrives() {
    for length in [MAX_BODY as u32 + 1, u32::MAX] {
        let header = length.to_le_bytes().to_vec();
        for error in [
            to_compositor(header.clone()).err(),
            from_compositor(header).err(),
        ] {
            assert!(matches!(
                error,
                Some(ProtocolError::TooLarge(found)) if found == length as usize
            ));
        }
    }
}

#[test]
fn an_end_between_frames_is_clean() {
    assert!(to_compositor(Vec::new()).unwrap().is_none());
    assert!(from_compositor(Vec::new()).unwrap().is_none());
}

/// Any bytes at all give an answer, never a panic.
#[test]
fn arbitrary_bytes_never_panic() {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..20_000 {
        let length = (next() % 32) as usize;
        let mut bytes: Vec<u8> = (0..length).map(|_| next() as u8).collect();
        // Half the inputs get a plausible length, so that bodies get parsed.
        if next() % 2 == 0 {
            bytes = frame(&bytes);
        }
        let _ = to_compositor(bytes.clone());
        let _ = from_compositor(bytes);
    }
}
