//! The frames, and what the guest and the host refuse to read.

use guest::protocol::{
    Button, Call, Computer, ConfigKey, ConfigSetting, Driver, Exec, FromCompositor, GuestFile,
    MAX_ACP, MAX_BODY, MAX_OUTPUT, MAX_PROMPT, MAX_TEXT, PassThroughConfig, Point, ProtocolError,
    Replay, Servers, SessionFiles, SessionFormat, Share, Size, Start, ToCompositor, ToGuest,
    ToHost, Tool, Window, frames, is_reserved,
};
use std::io::{self, Cursor, Read};

const RUN: u8 = 1;
const STDOUT: u8 = 2;
const EXITED: u8 = 4;
const READY: u8 = 5;
const START: u8 = 6;
const FAILED: u8 = 7;
const START_IN_TERMINAL: u8 = 8;
const INPUT: u8 = 9;
const RESIZE: u8 = 10;
const EXEC: u8 = 11;
const EXEC_IN_TERMINAL: u8 = 12;
const END_OF_INPUT: u8 = 13;
const TERMINATE: u8 = 14;
const OPEN: u8 = 15;
const CONNECT: u8 = 16;
const COMPUTER: u8 = 17;
const PNG: u8 = 18;
const DONE: u8 = 19;
const REFUSED: u8 = 20;
const OPEN_DISPLAY: u8 = 21;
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
const ACP: u8 = 35;
const SESSION: u8 = 36;
const LAYOUT: u8 = 37;
const CALL: u8 = 38;
const AGENT: u8 = 39;
const TEXT: u8 = 40;
const TURN: u8 = 41;
const MODEL: u8 = 42;
const NO_KEY: u8 = 43;
const TYPE_TEXT: u8 = 44;
const LEFT_OUT: u8 = 45;
const TOOL: u8 = 46;

fn frame(body: &[u8]) -> Vec<u8> {
    let mut bytes = (body.len() as u32).to_le_bytes().to_vec();
    bytes.extend_from_slice(body);
    bytes
}

fn to_guest(bytes: Vec<u8>) -> Result<Option<ToGuest>, ProtocolError> {
    ToGuest::read(&mut Cursor::new(bytes))
}

fn to_host(bytes: Vec<u8>) -> Result<Option<ToHost>, ProtocolError> {
    ToHost::read(&mut Cursor::new(bytes))
}

fn run(argv: &[&[u8]]) -> ToGuest {
    ToGuest::Run {
        argv: argv.iter().map(|arg| arg.to_vec()).collect(),
    }
}

fn start(prompt: Option<&[u8]>) -> ToGuest {
    ToGuest::Start(Start {
        argv: vec![b"/usr/local/bin/claude".to_vec(), b"-p".to_vec()],
        env: vec![
            (b"HOME".to_vec(), b"/home/agent".to_vec()),
            (b"EMPTY".to_vec(), Vec::new()),
            (b"EQUALS".to_vec(), b"a=b".to_vec()),
        ],
        directory: b"/home/agent".to_vec(),
        shares: vec![
            Share {
                path: b"/srv/notes".to_vec(),
                file: None,
                from_image: Vec::new(),
                overlay: false,
            },
            Share {
                path: b"/home/agent".to_vec(),
                file: None,
                from_image: vec![
                    b".claude/settings.json".to_vec(),
                    b".agents/skills".to_vec(),
                ],
                overlay: true,
            },
            Share {
                path: b"/home/agent/notes.txt".to_vec(),
                file: Some(b"notes.txt".to_vec()),
                from_image: Vec::new(),
                overlay: false,
            },
            Share {
                path: b"/home/agent/.claude".to_vec(),
                file: None,
                from_image: vec![b"settings.json".to_vec(), b"skills".to_vec()],
                overlay: false,
            },
        ],
        files: vec![
            guest_file(b"/home/agent/.claude/settings.json", b"{}\n"),
            guest_file(b"/etc/empty", b""),
        ],
        absent_files: vec![
            guest_file(b"/home/agent/.claude/.claude.json", b"{}\n"),
            guest_file(b"/home/agent/.claude/empty", b""),
        ],
        authority: b"-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n".to_vec(),
        transcripts: Some(b"/home/agent/.harness/runs".to_vec()),
        servers: Some(Servers {
            config: "/home/agent/.harness/config".to_owned(),
            started: "/home/agent/.harness/started".to_owned(),
        }),
        session_files: Some(SessionFiles {
            directory: b"/home/agent/.harness/sessions".to_vec(),
            format: SessionFormat::Claude,
        }),
        replay: None,
        prompt: prompt.map(<[u8]>::to_vec),
        terminal: None,
    })
}

fn without_authority(message: ToGuest) -> ToGuest {
    let ToGuest::Start(start) = message else {
        panic!("not a start");
    };
    ToGuest::Start(Start {
        authority: Vec::new(),
        ..start
    })
}

fn without_transcripts(message: ToGuest) -> ToGuest {
    let ToGuest::Start(start) = message else {
        panic!("not a start");
    };
    ToGuest::Start(Start {
        transcripts: None,
        ..start
    })
}

fn without_servers(message: ToGuest) -> ToGuest {
    let ToGuest::Start(start) = message else {
        panic!("not a start");
    };
    ToGuest::Start(Start {
        servers: None,
        ..start
    })
}

fn without_session_files(message: ToGuest) -> ToGuest {
    let ToGuest::Start(start) = message else {
        panic!("not a start");
    };
    ToGuest::Start(Start {
        session_files: None,
        ..start
    })
}

fn without_files(message: ToGuest) -> ToGuest {
    let ToGuest::Start(start) = message else {
        panic!("not a start");
    };
    ToGuest::Start(Start {
        files: Vec::new(),
        ..start
    })
}

fn without_absent_files(message: ToGuest) -> ToGuest {
    let ToGuest::Start(start) = message else {
        panic!("not a start");
    };
    ToGuest::Start(Start {
        absent_files: Vec::new(),
        ..start
    })
}

fn guest_file(path: &[u8], contents: &[u8]) -> GuestFile {
    GuestFile {
        path: path.to_vec(),
        contents: contents.to_vec(),
    }
}

fn directory_share(path: &[u8]) -> Share {
    Share {
        path: path.to_vec(),
        file: None,
        from_image: Vec::new(),
        overlay: false,
    }
}

fn file_share(path: &[u8], file: &[u8]) -> Share {
    Share {
        path: path.to_vec(),
        file: Some(file.to_vec()),
        from_image: Vec::new(),
        overlay: false,
    }
}

fn share_from_image(path: &[u8], names: &[&[u8]]) -> Share {
    Share {
        path: path.to_vec(),
        file: None,
        from_image: names.iter().map(|name| name.to_vec()).collect(),
        overlay: false,
    }
}

fn overlay_share(path: &[u8], names: &[&[u8]]) -> Share {
    Share {
        overlay: true,
        ..share_from_image(path, names)
    }
}

fn at(x: u16, y: u16) -> Point {
    Point { x, y }
}

/// Each tool, with its arguments at their edges.
fn computer_requests() -> Vec<Computer> {
    vec![
        Computer::Screenshot,
        Computer::PointerMove(at(0, 0)),
        Computer::PointerMove(at(u16::MAX, u16::MAX)),
        Computer::Click {
            at: at(1279, 799),
            button: Button::Left,
            count: 1,
        },
        Computer::Click {
            at: at(1, 2),
            button: Button::Middle,
            count: 0,
        },
        Computer::Click {
            at: at(1, 2),
            button: Button::Right,
            count: u8::MAX,
        },
        Computer::Drag {
            from: at(10, 20),
            to: at(30, 40),
        },
        Computer::Scroll {
            at: at(5, 6),
            dx: i16::MIN,
            dy: i16::MAX,
        },
        Computer::Scroll {
            at: at(5, 6),
            dx: -1,
            dy: 0,
        },
        Computer::Key("ctrl+l".to_owned()),
        Computer::Key(String::new()),
        Computer::Type("héllo, 🦀\n".to_owned()),
        Computer::Type("x".repeat(MAX_TEXT)),
    ]
}

fn calls() -> Vec<Call> {
    vec![
        Call::List,
        Call::Start {
            agent: "reviewer".to_owned(),
            prompt: "Review the diff.".to_owned(),
        },
        Call::Start {
            agent: "x".repeat(MAX_TEXT),
            prompt: "é\0🦀".repeat(MAX_PROMPT / 7),
        },
        Call::Message {
            run: "ab12cd34".to_owned(),
            prompt: String::new(),
        },
        Call::Message {
            run: "r".to_owned(),
            prompt: "x".repeat(MAX_PROMPT),
        },
        Call::Wait {
            run: "ab12cd34".to_owned(),
        },
        Call::Stop {
            run: "x".repeat(MAX_TEXT),
        },
    ]
}

fn session(message: ToGuest) -> ToGuest {
    driven(message, Driver::PassThrough(PassThroughConfig::default()))
}

fn driven(message: ToGuest, driver: Driver) -> ToGuest {
    let ToGuest::Start(start) = without_session_files(message) else {
        panic!("not a start");
    };
    ToGuest::Session(start, driver)
}

fn in_terminal(message: ToGuest, rows: u16, columns: u16) -> ToGuest {
    let ToGuest::Start(start) = message else {
        panic!("not a start");
    };
    ToGuest::Start(Start {
        terminal: Some(Size { rows, columns }),
        ..start
    })
}

#[test]
fn every_message_survives_the_wire() {
    for message in [
        run(&[b"sh"]),
        run(&[b"sh", b"", b"\xff a"]),
        run(&[b""]),
        start(None),
        start(Some(b"Say what you can see.")),
        start(Some(b"")),
        without_authority(start(Some(b"Hi"))),
        without_transcripts(start(None)),
        without_transcripts(start(Some(b"Hi"))),
        without_servers(start(None)),
        without_servers(start(Some(b"Hi"))),
        without_session_files(start(None)),
        without_session_files(start(Some(b"Hi"))),
        without_files(start(Some(b"Hi"))),
        without_absent_files(start(Some(b"Hi"))),
        in_terminal(start(None), 24, 80),
        in_terminal(start(Some(b"Hi")), u16::MAX, 0),
        ToGuest::Input(b"\x03q\r".to_vec()),
        ToGuest::Input(Vec::new()),
        ToGuest::Resize(Size {
            rows: 50,
            columns: 200,
        }),
        ToGuest::Exec(Exec {
            argv: vec![b"id".to_vec(), b"".to_vec(), b"-un".to_vec()],
            terminal: None,
        }),
        ToGuest::Exec(Exec {
            argv: vec![b"sh".to_vec()],
            terminal: Some(Size {
                rows: 24,
                columns: 80,
            }),
        }),
        ToGuest::EndOfInput,
        ToGuest::Terminate,
        ToGuest::Connect(0),
        ToGuest::Connect(54545),
        ToGuest::Tool(Tool::Host(Computer::Screenshot)),
        ToGuest::Tool(Tool::Host(Computer::Type("é\n".repeat(MAX_TEXT / 3)))),
        ToGuest::Tool(Tool::Compositor(ToCompositor::Windows)),
        ToGuest::Tool(Tool::Compositor(ToCompositor::Move {
            window: 7,
            to: Point { x: 1, y: 2 },
            size: Some((3, 4)),
        })),
        ToGuest::Tool(Tool::Launch(vec!["xterm".to_owned(), String::new()])),
        ToGuest::Png(b"\x89PNG".to_vec()),
        ToGuest::Png(Vec::new()),
        ToGuest::Done,
        ToGuest::Unsettled,
        ToGuest::Refused(b"no desktop".to_vec()),
        ToGuest::NoKey,
        ToGuest::OpenDisplay,
        ToGuest::Keymap(b"xkb_keymap {".to_vec()),
        ToGuest::Keymap(vec![b'x'; MAX_OUTPUT]),
        ToGuest::Keymap(Vec::new()),
        ToGuest::Layout(0),
        ToGuest::Layout(u32::MAX),
        session(start(None)),
        session(without_files(without_authority(start(None)))),
        driven(
            start(None),
            Driver::PassThrough(PassThroughConfig {
                auth_method: Some("gemini-api-key".to_owned()),
                mode: Some("auto".to_owned()),
                config_options: vec![
                    ConfigSetting {
                        key: ConfigKey::Category("model".to_owned()),
                        value: "gemini-4-neon".to_owned(),
                    },
                    ConfigSetting {
                        key: ConfigKey::Id("effort".to_owned()),
                        value: String::new(),
                    },
                ],
                reject_permissions: true,
                servers: Some(Servers {
                    config: "/home/agent/.gemini/config".to_owned(),
                    started: "/home/agent/.gemini/antigravity-cli/mcp".to_owned(),
                }),
                signed_out_error: Some("CatalogNotReady".to_owned()),
            }),
        ),
        driven(start(None), Driver::Claude),
        driven(start(None), Driver::Codex),
        ToGuest::Acp(br#"{"jsonrpc":"2.0","method":"session/cancel"}"#.to_vec()),
        ToGuest::Acp(Vec::new()),
        ToGuest::Acp(vec![b'x'; MAX_ACP]),
        ToGuest::Agent("reviewer".to_owned()),
        ToGuest::Agent("x".repeat(MAX_TEXT)),
        ToGuest::Text("héllo\n".as_bytes().to_vec()),
        ToGuest::Text(vec![0, 0xff]),
        ToGuest::Text(Vec::new()),
        ToGuest::Turn {
            run: "ab12cd34".to_owned(),
            stop: Some("end_turn".to_owned()),
        },
        ToGuest::Turn {
            run: "x".repeat(MAX_TEXT),
            stop: None,
        },
    ] {
        let mut wire = Vec::new();
        message.write(&mut wire).unwrap();
        assert_eq!(to_guest(wire).unwrap(), Some(message));
    }
    for message in [
        ToHost::Stdout(b"out".to_vec()),
        ToHost::Stderr(vec![0, 255]),
        ToHost::Stdout(Vec::new()),
        ToHost::Exited(0),
        ToHost::Exited(255),
        ToHost::Failed(b"no prompt".to_vec()),
        ToHost::Open(b"https://example.com/sign-in".to_vec()),
        ToHost::Open(vec![0, 255, b'\n']),
        ToHost::Acp(br#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_vec()),
        ToHost::Acp(vec![0, 255, b'\n']),
        ToHost::Acp(vec![b'x'; MAX_ACP]),
        ToHost::LeftOut,
        ToHost::Model(b"claude-opus-5-5".to_vec()),
        ToHost::Model(Vec::new()),
        ToHost::Model(vec![0, 255, b'\n']),
    ]
    .into_iter()
    .chain(computer_requests().into_iter().map(ToHost::Computer))
    .chain(calls().into_iter().map(ToHost::Call))
    {
        let mut wire = Vec::new();
        message.write(&mut wire).unwrap();
        assert_eq!(to_host(wire).unwrap(), Some(message));
    }
}

#[test]
fn frames_are_each_message_s_in_order_without_one_that_has_none() {
    let text = ToGuest::Text(b"hi".to_vec());
    let too_long = ToGuest::Text(vec![0; MAX_BODY]);
    let wire = frames(&[text, too_long, ToGuest::Done]);
    assert_eq!(wire, [frame(&[TEXT, b'h', b'i']), frame(&[DONE])].concat());
    assert!(frames(&[]).is_empty());
}

#[test]
fn an_exec_is_its_arguments_after_its_terminal_s_size() {
    let mut wire = Vec::new();
    ToGuest::Exec(Exec {
        argv: vec![b"a".to_vec(), b"bc".to_vec()],
        terminal: Some(Size {
            rows: 0x0102,
            columns: 3,
        }),
    })
    .write(&mut wire)
    .unwrap();
    assert_eq!(
        wire,
        [
            10,
            0,
            0,
            0,
            EXEC_IN_TERMINAL,
            2,
            1,
            3,
            0,
            b'a',
            0,
            b'b',
            b'c',
            0
        ]
    );
    for bad in [
        frame(&[EXEC]),
        frame(&[EXEC, b'a']),
        frame(&[EXEC_IN_TERMINAL, 24, 0, 80]),
        frame(&[END_OF_INPUT, 0]),
        frame(&[TERMINATE, 0]),
        frame(&[OPEN_DISPLAY, 0]),
        frame(&[UNSETTLED, 0]),
        frame(&[NO_KEY, 0]),
        frame(&[CONNECT]),
        frame(&[CONNECT, 1]),
        frame(&[CONNECT, 1, 2, 3]),
        frame(&[LAYOUT, 1, 0, 0]),
        frame(&[LAYOUT, 1, 0, 0, 0, 0]),
    ] {
        assert!(
            matches!(to_guest(bad.clone()), Err(ProtocolError::Malformed)),
            "{bad:?}"
        );
    }
    for argv in [vec![], vec![b"a\0b".to_vec()]] {
        let exec = ToGuest::Exec(Exec {
            argv,
            terminal: None,
        });
        assert!(exec.write(&mut Vec::new()).is_err(), "{exec:?}");
    }
}

#[test]
fn the_format_is_a_little_endian_length_a_tag_and_a_payload() {
    let mut wire = Vec::new();
    run(&[b"a", b"bc"]).write(&mut wire).unwrap();
    assert_eq!(wire, [6, 0, 0, 0, RUN, b'a', 0, b'b', b'c', 0]);

    let mut wire = Vec::new();
    ToHost::Exited(7).write(&mut wire).unwrap();
    assert_eq!(wire, [2, 0, 0, 0, EXITED, 7]);
}

#[test]
fn a_start_counts_its_arguments_variables_shares_and_files_and_ends_each_string_with_a_nul() {
    let mut wire = Vec::new();
    ToGuest::Start(Start {
        argv: vec![b"h".to_vec()],
        env: vec![(b"K".to_vec(), b"v".to_vec())],
        directory: b"/d".to_vec(),
        shares: vec![
            directory_share(b"/s"),
            file_share(b"/f", b"n"),
            share_from_image(b"/i", &[b"x", b"y"]),
            overlay_share(b"/h", &[b".c/s"]),
        ],
        files: vec![guest_file(b"/w", b"c")],
        absent_files: vec![guest_file(b"/v", b"e")],
        authority: b"a".to_vec(),
        transcripts: Some(b"/t".to_vec()),
        servers: Some(Servers {
            config: "/m".to_owned(),
            started: "/o".to_owned(),
        }),
        session_files: Some(SessionFiles {
            directory: b"/n".to_vec(),
            format: SessionFormat::PassThrough,
        }),
        replay: None,
        prompt: Some(b"p".to_vec()),
        terminal: None,
    })
    .write(&mut wire)
    .unwrap();
    // Each share's guest path, then its file's name, empty for a directory,
    // then `overlay` for an overlay's share and nothing for any other, then
    // each of its paths from the image, and an empty string after them.
    // Then each file's path and contents, each file's written only when
    // absent, and the authority, the transcripts' directory, and the session
    // files' directory and format after the directory.
    let payload = [
        &1u32.to_le_bytes()[..],
        &1u32.to_le_bytes(),
        &4u32.to_le_bytes(),
        &1u32.to_le_bytes(),
        &1u32.to_le_bytes(),
        &0u32.to_le_bytes(),
        &0u32.to_le_bytes(),
        b"h\0K=v\0/s\0\0\0\0/f\0n\0\0\0/i\0\0\0x\0y\0\0/h\0\0overlay\0.c/s\0\0/w\0c\0/v\0e\0/d\0a\0/t\0/m\0/o\0/n\0passthrough\0p\0",
    ]
    .concat();
    assert_eq!(wire, frame(&[&[START][..], &payload].concat()));

    // In a terminal, its rows and columns come first.
    let mut wire = Vec::new();
    in_terminal(
        ToGuest::Start(Start {
            argv: vec![b"h".to_vec()],
            env: vec![(b"K".to_vec(), b"v".to_vec())],
            directory: b"/d".to_vec(),
            shares: vec![
                directory_share(b"/s"),
                file_share(b"/f", b"n"),
                share_from_image(b"/i", &[b"x", b"y"]),
                overlay_share(b"/h", &[b".c/s"]),
            ],
            files: vec![guest_file(b"/w", b"c")],
            absent_files: vec![guest_file(b"/v", b"e")],
            authority: b"a".to_vec(),
            transcripts: Some(b"/t".to_vec()),
            servers: Some(Servers {
                config: "/m".to_owned(),
                started: "/o".to_owned(),
            }),
            session_files: Some(SessionFiles {
                directory: b"/n".to_vec(),
                format: SessionFormat::PassThrough,
            }),
            replay: None,
            prompt: Some(b"p".to_vec()),
            terminal: None,
        }),
        0x0102,
        0x0304,
    )
    .write(&mut wire)
    .unwrap();
    assert_eq!(
        wire,
        frame(&[&[START_IN_TERMINAL, 2, 1, 4, 3][..], &payload].concat())
    );

    let mut wire = Vec::new();
    ToGuest::Resize(Size {
        rows: 1,
        columns: 2,
    })
    .write(&mut wire)
    .unwrap();
    assert_eq!(wire, frame(&[RESIZE, 1, 0, 2, 0]));
}

#[test]
fn a_start_that_execve_or_chdir_would_refuse_is_never_written() {
    let base = Start {
        argv: vec![b"h".to_vec()],
        env: Vec::new(),
        directory: b"/".to_vec(),
        shares: Vec::new(),
        files: Vec::new(),
        absent_files: Vec::new(),
        authority: Vec::new(),
        transcripts: None,
        servers: None,
        session_files: None,
        replay: None,
        prompt: None,
        terminal: None,
    };
    let refused = [
        Start {
            argv: Vec::new(),
            ..base.clone()
        },
        Start {
            argv: vec![b"h\0".to_vec()],
            ..base.clone()
        },
        Start {
            env: vec![(Vec::new(), b"v".to_vec())],
            ..base.clone()
        },
        Start {
            env: vec![(b"K=".to_vec(), b"v".to_vec())],
            ..base.clone()
        },
        Start {
            env: vec![(b"K".to_vec(), b"v\0".to_vec())],
            ..base.clone()
        },
        Start {
            directory: b"/\0".to_vec(),
            ..base.clone()
        },
        Start {
            shares: vec![directory_share(b"/s\0")],
            ..base.clone()
        },
        Start {
            shares: vec![directory_share(b"s")],
            ..base.clone()
        },
        // A file share's file is one name in the share's root.
        Start {
            shares: vec![file_share(b"/f", b"")],
            ..base.clone()
        },
        Start {
            shares: vec![file_share(b"/f", b"a/b")],
            ..base.clone()
        },
        Start {
            shares: vec![file_share(b"/f", b"..")],
            ..base.clone()
        },
        Start {
            shares: vec![file_share(b"/f", b"n\0")],
            ..base.clone()
        },
        // A path from the image is relative, and names a place beneath the
        // share's root. Only a directory share has any, and an overlay's
        // share is a directory.
        Start {
            shares: vec![share_from_image(b"/i", &[b""])],
            ..base.clone()
        },
        Start {
            shares: vec![share_from_image(b"/i", &[b"/a"])],
            ..base.clone()
        },
        Start {
            shares: vec![share_from_image(b"/i", &[b"a//b"])],
            ..base.clone()
        },
        Start {
            shares: vec![share_from_image(b"/i", &[b"a/"])],
            ..base.clone()
        },
        Start {
            shares: vec![overlay_share(b"/i", &[b"a/../b"])],
            ..base.clone()
        },
        Start {
            shares: vec![Share {
                overlay: true,
                ..file_share(b"/f", b"n")
            }],
            ..base.clone()
        },
        Start {
            shares: vec![share_from_image(b"/i", &[b"."])],
            ..base.clone()
        },
        Start {
            shares: vec![share_from_image(b"/i", &[b"x", b".."])],
            ..base.clone()
        },
        Start {
            shares: vec![share_from_image(b"/i", &[b"n\0"])],
            ..base.clone()
        },
        Start {
            shares: vec![Share {
                from_image: vec![b"x".to_vec()],
                ..file_share(b"/f", b"n")
            }],
            ..base.clone()
        },
        // A file's path is absolute, and neither it nor the contents hold a
        // NUL.
        Start {
            files: vec![guest_file(b"w", b"c")],
            ..base.clone()
        },
        Start {
            files: vec![guest_file(b"/w\0", b"c")],
            ..base.clone()
        },
        Start {
            files: vec![guest_file(b"/w", b"c\0")],
            ..base.clone()
        },
        Start {
            absent_files: vec![guest_file(b"v", b"e")],
            ..base.clone()
        },
        Start {
            absent_files: vec![guest_file(b"/v", b"e\0")],
            ..base.clone()
        },
        Start {
            authority: b"a\0".to_vec(),
            ..base.clone()
        },
        Start {
            transcripts: Some(b"t".to_vec()),
            ..base.clone()
        },
        Start {
            transcripts: Some(b"/t\0".to_vec()),
            ..base.clone()
        },
        Start {
            servers: Some(Servers {
                config: "m".to_owned(),
                started: "/o".to_owned(),
            }),
            ..base.clone()
        },
        Start {
            servers: Some(Servers {
                config: "/m".to_owned(),
                started: "/o\0".to_owned(),
            }),
            ..base.clone()
        },
        Start {
            session_files: Some(SessionFiles {
                directory: b"n".to_vec(),
                format: SessionFormat::Claude,
            }),
            ..base.clone()
        },
        Start {
            session_files: Some(SessionFiles {
                directory: b"/n\0".to_vec(),
                format: SessionFormat::Claude,
            }),
            ..base.clone()
        },
        Start {
            prompt: Some(b"p\0".to_vec()),
            ..base
        },
    ];
    for start in refused {
        let message = ToGuest::Start(start);
        assert!(
            matches!(
                message.write(&mut Vec::new()),
                Err(ProtocolError::Malformed)
            ),
            "{message:?}"
        );
    }
}

#[test]
fn a_start_whose_counts_dont_match_its_strings_is_refused() {
    // The counts are of arguments, variables, shares, files, files written
    // only when absent, and a replay's arguments and variables.
    type Body<'a> = ([u32; 7], &'a [u8]);
    let read = |(counts, strings): Body| {
        let counts = counts.map(u32::to_le_bytes).concat();
        to_guest(frame(&[&[START][..], &counts, strings].concat()))
    };
    // Each body that is read, then bodies that differ from it by one defect,
    // so that the reader gets as far as the check for that defect.
    let cases: [(Body, &[Body]); 7] = [
        (
            ([1, 0, 0, 0, 0, 0, 0], b"h\0/d\0\0\0\0\0p\0"),
            &[
                // No strings, and no directory.
                ([1, 0, 0, 0, 0, 0, 0], b""),
                ([1, 0, 0, 0, 0, 0, 0], b"h\0"),
                // No arguments.
                ([0, 0, 0, 0, 0, 0, 0], b"/d\0\0\0\0\0p\0"),
                // More arguments than strings, which leaves no directory.
                ([u32::MAX, u32::MAX, 0, 0, 0, 0, 0], b"h\0/d\0\0\0\0\0p\0"),
                // A string after the prompt, and a prompt with no NUL.
                ([1, 0, 0, 0, 0, 0, 0], b"h\0/d\0\0\0\0\0p\0extra\0"),
                ([1, 0, 0, 0, 0, 0, 0], b"h\0/d\0\0\0\0\0p"),
                // Transcripts whose directory isn't absolute, and none at all.
                ([1, 0, 0, 0, 0, 0, 0], b"h\0/d\0\0t\0\0\0p\0"),
                ([1, 0, 0, 0, 0, 0, 0], b"h\0/d\0\0"),
                // Servers whose configuration isn't absolute, and with no more.
                ([1, 0, 0, 0, 0, 0, 0], b"h\0/d\0\0\0m\0/o\0\0p\0"),
                ([1, 0, 0, 0, 0, 0, 0], b"h\0/d\0\0\0/m\0"),
                // A replay's variable without its arguments.
                ([1, 0, 0, 0, 0, 0, 1], b"h\0/d\0\0\0\0\0p\0"),
            ],
        ),
        (
            ([1, 1, 0, 0, 0, 0, 0], b"h\0K=v\0/d\0\0\0\0\0"),
            &[
                // No variable, and one with no name.
                ([1, 1, 0, 0, 0, 0, 0], b"h\0/d\0\0\0\0\0"),
                ([1, 1, 0, 0, 0, 0, 0], b"h\0=v\0/d\0\0\0\0\0"),
            ],
        ),
        (
            ([1, 0, 1, 0, 0, 0, 0], b"h\0/i\0\0\0x/y\0\0/d\0\0\0\0\0"),
            &[
                // Names from the image that aren't each one name.
                ([1, 0, 1, 0, 0, 0, 0], b"h\0/i\0\0\0x//y\0\0/d\0\0\0\0\0"),
                ([1, 0, 1, 0, 0, 0, 0], b"h\0/i\0\0\0/x\0\0/d\0\0\0\0\0"),
                ([1, 0, 1, 0, 0, 0, 0], b"h\0/i\0\0\0x/..\0\0/d\0\0\0\0\0"),
                ([1, 0, 1, 0, 0, 0, 0], b"h\0/i\0\0\0.\0\0/d\0\0\0\0\0"),
            ],
        ),
        (
            ([1, 0, 1, 0, 0, 0, 0], b"h\0/f\0n\0\0\0/d\0\0\0\0\0"),
            // A file share with a path from the image.
            &[([1, 0, 1, 0, 0, 0, 0], b"h\0/f\0n\0\0x\0\0/d\0\0\0\0\0")],
        ),
        (
            ([1, 0, 0, 1, 0, 0, 0], b"h\0/w\0c\0/d\0\0\0\0\0"),
            &[
                // A file whose path isn't absolute, and one with no contents.
                ([1, 0, 0, 1, 0, 0, 0], b"h\0w\0c\0/d\0\0\0\0\0"),
                ([1, 0, 0, 1, 0, 0, 0], b"h\0/w\0"),
            ],
        ),
        (
            ([1, 0, 0, 0, 1, 0, 0], b"h\0/v\0e\0/d\0\0\0\0\0"),
            // A file written only when absent whose path isn't absolute.
            &[([1, 0, 0, 0, 1, 0, 0], b"h\0v\0e\0/d\0\0\0\0\0")],
        ),
        (
            (
                [1, 0, 0, 0, 0, 1, 0],
                b"h\0/d\0\0\0\0\0r\0r\0\0\0find\0\0\0",
            ),
            &[
                // A replay with unknown flags, one that finds a session that
                // the run doesn't resume, or that it knows, and one whose
                // command doesn't end.
                (
                    [1, 0, 0, 0, 0, 1, 0],
                    b"h\0/d\0\0\0\0\0r\0x\0\0\0find\0\0\0",
                ),
                ([1, 0, 0, 0, 0, 1, 0], b"h\0/d\0\0\0\0\0r\0\0\0\0find\0\0\0"),
                (
                    [1, 0, 0, 0, 0, 1, 0],
                    b"h\0/d\0\0\0\0\0r\0r\0\0s\0find\0\0\0",
                ),
                ([1, 0, 0, 0, 0, 1, 0], b"h\0/d\0\0\0\0\0r\0r\0\0\0find\0"),
            ],
        ),
    ];
    for (good, bad) in cases {
        assert!(
            matches!(read(good), Ok(Some(ToGuest::Start(_)))),
            "{good:?}"
        );
        for &bad in bad {
            assert!(
                matches!(read(bad), Err(ProtocolError::Malformed)),
                "{bad:?}"
            );
        }
    }
    // Counts that are cut short, and sizes that are cut short or too long.
    for body in [
        &[START][..],
        &[START, 1, 0, 0, 0],
        &[START_IN_TERMINAL, 1, 0, 0],
        &[RESIZE, 1, 0, 2],
        &[RESIZE, 1, 0, 2, 0, 0],
    ] {
        assert!(
            matches!(to_guest(frame(body)), Err(ProtocolError::Malformed)),
            "{body:?}"
        );
    }
}

#[test]
fn ready_carries_the_kernel_release() {
    let ready = ToHost::Ready(b"7.3.3-ap.1".to_vec());
    let mut bytes = Vec::new();
    ready.write(&mut bytes).unwrap();
    assert_eq!(bytes, frame(&[&[READY], &b"7.3.3-ap.1"[..]].concat()));
    assert_eq!(to_host(bytes).unwrap(), Some(ready));
}

#[test]
fn an_end_between_frames_is_clean() {
    assert!(to_guest(Vec::new()).unwrap().is_none());
    assert!(to_host(Vec::new()).unwrap().is_none());
}

#[test]
fn no_message_to_the_host_can_ask_it_to_run_anything() {
    assert!(matches!(
        to_host(frame(&[RUN, b's', b'h', 0])),
        Err(ProtocolError::UnknownTag(RUN))
    ));
    let mut wire = Vec::new();
    start(None).write(&mut wire).unwrap();
    assert!(matches!(
        to_host(wire),
        Err(ProtocolError::UnknownTag(START))
    ));
}

#[test]
fn the_guest_refuses_what_only_the_host_reads() {
    for tag in [STDOUT, OPEN, COMPUTER, CALL] {
        assert!(matches!(
            to_guest(frame(&[tag, b'x'])),
            Err(ProtocolError::UnknownTag(found)) if found == tag
        ));
    }
}

#[test]
fn the_host_refuses_what_only_the_guest_reads() {
    for tag in [PNG, DONE, UNSETTLED, REFUSED, NO_KEY, AGENT, TEXT, TURN] {
        assert!(matches!(
            to_host(frame(&[tag])),
            Err(ProtocolError::UnknownTag(found)) if found == tag
        ));
    }
}

#[test]
fn a_request_to_open_a_url_carries_its_bytes_as_they_are() {
    let url = b"-https://example.com/\x1b[2J\0".to_vec();
    let mut wire = Vec::new();
    ToHost::Open(url.clone()).write(&mut wire).unwrap();
    assert_eq!(wire[4], OPEN);
    assert_eq!(to_host(wire).unwrap(), Some(ToHost::Open(url)));
}

#[test]
fn a_computer_use_request_is_its_tool_then_its_arguments() {
    let wire = |request: Computer| {
        let mut wire = Vec::new();
        ToHost::Computer(request).write(&mut wire).unwrap();
        wire
    };
    assert_eq!(wire(Computer::Screenshot), frame(&[COMPUTER, 1]));
    assert_eq!(
        wire(Computer::PointerMove(at(0x0102, 0x0304))),
        frame(&[COMPUTER, 2, 2, 1, 4, 3])
    );
    let click = Computer::Click {
        at: at(1, 2),
        button: Button::Right,
        count: 2,
    };
    assert_eq!(wire(click), frame(&[COMPUTER, 3, 1, 0, 2, 0, 2, 2]));
    let drag = Computer::Drag {
        from: at(1, 2),
        to: at(3, 4),
    };
    assert_eq!(wire(drag), frame(&[COMPUTER, 4, 1, 0, 2, 0, 3, 0, 4, 0]));
    let scroll = Computer::Scroll {
        at: at(1, 2),
        dx: -1,
        dy: 3,
    };
    assert_eq!(
        wire(scroll),
        frame(&[COMPUTER, 5, 1, 0, 2, 0, 0xff, 0xff, 3, 0])
    );
    assert_eq!(
        wire(Computer::Key("ctrl+l".to_owned())),
        frame(b"\x11\x06ctrl+l")
    );
    assert_eq!(wire(Computer::Type("hi".to_owned())), frame(b"\x11\x07hi"));
}

#[test]
fn a_computer_use_request_the_writer_wouldn_t_write_is_refused() {
    let mut text = vec![COMPUTER, 7];
    text.extend(b"x".repeat(MAX_TEXT + 1));
    let mut keys = text.clone();
    keys[1] = 6;
    let bodies: [&[u8]; 17] = [
        &[COMPUTER],
        &[COMPUTER, 0],
        &[COMPUTER, 8],
        &[COMPUTER, 255],
        &[COMPUTER, 1, 0],
        &[COMPUTER, 2, 1, 0, 2],
        &[COMPUTER, 2, 1, 0, 2, 0, 0],
        &[COMPUTER, 3, 1, 0, 2, 0, 0],
        &[COMPUTER, 3, 1, 0, 2, 0, 3, 1],
        &[COMPUTER, 3, 1, 0, 2, 0, 255, 1],
        &[COMPUTER, 4, 1, 0, 2, 0, 3, 0],
        &[COMPUTER, 5, 1, 0, 2, 0, 3, 0, 4],
        &[COMPUTER, 6, 0xff],
        &[COMPUTER, 7, 0xc3],
        &text,
        &keys,
        &[DONE, 0],
    ];
    for body in bodies {
        let refused = match body[0] {
            DONE => matches!(to_guest(frame(body)), Err(ProtocolError::Malformed)),
            _ => matches!(to_host(frame(body)), Err(ProtocolError::Malformed)),
        };
        assert!(refused, "{:?}", &body[..body.len().min(8)]);
    }
    let mut wire = Vec::new();
    for request in [
        Computer::Key("x".repeat(MAX_TEXT + 1)),
        Computer::Type("x".repeat(MAX_TEXT + 1)),
    ] {
        assert!(matches!(
            ToHost::Computer(request).write(&mut wire),
            Err(ProtocolError::TooLarge(_))
        ));
    }
    assert!(wire.is_empty());
}

#[test]
fn a_call_is_its_tool_then_a_name_and_a_nul_and_the_prompt_if_it_has_one() {
    let wire = |call: Call| {
        let mut wire = Vec::new();
        ToHost::Call(call).write(&mut wire).unwrap();
        wire
    };
    assert_eq!(wire(Call::List), frame(&[CALL, 1]));
    let start = Call::Start {
        agent: "a".to_owned(),
        prompt: "hi".to_owned(),
    };
    assert_eq!(wire(start), frame(b"\x26\x02a\0hi"));
    let message = Call::Message {
        run: "r1".to_owned(),
        prompt: String::new(),
    };
    assert_eq!(wire(message), frame(b"\x26\x03r1\0"));
    let wait = Call::Wait {
        run: "r1".to_owned(),
    };
    assert_eq!(wire(wait), frame(b"\x26\x04r1"));
    let stop = Call::Stop {
        run: "r1".to_owned(),
    };
    assert_eq!(wire(stop), frame(b"\x26\x05r1"));
}

/// The host reads a call from the guest, which chose every byte, so it
/// takes only what the guest's writer writes.
#[test]
fn a_call_the_writer_wouldn_t_write_is_refused() {
    let long_name = [&[CALL, 4][..], &b"x".repeat(MAX_TEXT + 1)].concat();
    let long_prompt = [&[CALL, 2, b'a', 0][..], &b"x".repeat(MAX_PROMPT + 1)].concat();
    let bodies: [&[u8]; 15] = [
        &[CALL],
        &[CALL, 0],
        &[CALL, 6],
        &[CALL, 255],
        &[CALL, 1, 0],
        &[CALL, 2, b'a'],
        &[CALL, 2, 0, b'h', b'i'],
        &[CALL, 2, 0xc3, 0, b'h', b'i'],
        &[CALL, 3, b'r', 0, 0xc3],
        &[CALL, 4],
        &[CALL, 4, b'r', 0],
        &[CALL, 5, b'r', 0, b'r'],
        &[CALL, 5, 0xff],
        &long_name,
        &long_prompt,
    ];
    for body in bodies {
        assert!(
            matches!(to_host(frame(body)), Err(ProtocolError::Malformed)),
            "{:?}",
            &body[..body.len().min(8)]
        );
    }
    let mut wire = Vec::new();
    for call in [
        Call::Start {
            agent: String::new(),
            prompt: "hi".to_owned(),
        },
        Call::Start {
            agent: "a\0b".to_owned(),
            prompt: "hi".to_owned(),
        },
        Call::Message {
            run: "r".to_owned(),
            prompt: "x".repeat(MAX_PROMPT + 1),
        },
        Call::Wait {
            run: "x".repeat(MAX_TEXT + 1),
        },
        Call::Stop { run: String::new() },
    ] {
        assert!(matches!(
            ToHost::Call(call).write(&mut wire),
            Err(ProtocolError::Malformed)
        ));
    }
    assert!(wire.is_empty());
}

#[test]
fn a_turn_is_its_run_then_a_nul_and_its_stop_reason_if_it_has_one() {
    let wire = |message: ToGuest| {
        let mut wire = Vec::new();
        message.write(&mut wire).unwrap();
        wire
    };
    let ended = ToGuest::Turn {
        run: "r1".to_owned(),
        stop: Some("end_turn".to_owned()),
    };
    assert_eq!(wire(ended), frame(b"\x29r1\0end_turn"));
    let going = ToGuest::Turn {
        run: "r1".to_owned(),
        stop: None,
    };
    assert_eq!(wire(going), frame(b"\x29r1"));
    assert_eq!(wire(ToGuest::Text(b"hi".to_vec())), frame(b"\x28hi"));
    assert_eq!(
        wire(ToGuest::Agent("reviewer".to_owned())),
        frame(b"\x27reviewer")
    );
    for body in [
        &[TURN][..],
        &[TURN, 0, b'e'],
        &[TURN, b'r', 0],
        &[TURN, b'r', 0, b'e', 0, b'e'],
        &[TURN, 0xff],
        &[AGENT],
        &[AGENT, b'a', 0],
        &[AGENT, 0xc3],
    ] {
        assert!(
            matches!(to_guest(frame(body)), Err(ProtocolError::Malformed)),
            "{body:?}"
        );
    }
    let mut wire = Vec::new();
    for message in [
        ToGuest::Agent(String::new()),
        ToGuest::Turn {
            run: String::new(),
            stop: None,
        },
        ToGuest::Turn {
            run: "r".to_owned(),
            stop: Some("a\0b".to_owned()),
        },
    ] {
        assert!(message.write(&mut wire).is_err(), "{message:?}");
    }
    assert!(wire.is_empty());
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

#[test]
fn a_connection_names_its_port_in_two_little_endian_bytes() {
    let mut wire = Vec::new();
    ToGuest::Connect(0x0102).write(&mut wire).unwrap();
    assert_eq!(wire, [3, 0, 0, 0, CONNECT, 2, 1]);
}

/// An app calls no agent through the run, so a tool that would is refused, as
/// is a frame that holds less than a tool, or more.
#[test]
fn a_tool_for_an_app_is_one_of_the_desktop_s_and_nothing_else() {
    let mut wire = Vec::new();
    ToGuest::Tool(Tool::Compositor(ToCompositor::Focus(7)))
        .write(&mut wire)
        .unwrap();
    assert_eq!(wire, [11, 0, 0, 0, TOOL, 2, 5, 0, 0, 0, FOCUS, 7, 0, 0, 0]);
    for refused in [Tool::Call(Call::List), Tool::Launch(Vec::new())] {
        let mut wire = Vec::new();
        assert!(ToGuest::Tool(refused).write(&mut wire).is_err());
        assert!(wire.is_empty());
    }
    for body in [
        &[TOOL][..],
        &[TOOL, 0],
        // A screenshot, with a byte more.
        &[TOOL, 1, 1, 0],
        // A window list that is cut short, that has a byte more, and that
        // isn't there.
        &[TOOL, 2, 1, 0, 0, 0],
        &[TOOL, 2, 1, 0, 0, 0, WINDOWS, 0],
        &[TOOL, 2],
        // A command that is no text, that no NUL ends, and that is empty.
        &[TOOL, 3, 0xff, 0],
        &[TOOL, 3, b'a'],
        &[TOOL, 3],
        // A kind past the last.
        &[TOOL, 4, 1],
    ] {
        assert!(to_guest(frame(body)).is_err(), "{body:?}");
    }
}

#[test]
fn only_the_ports_below_1024_are_reserved() {
    assert!(is_reserved(1) && is_reserved(1023));
    assert!(!is_reserved(1024) && !is_reserved(u32::MAX));
}

#[test]
fn the_host_refuses_a_connection_request() {
    assert!(matches!(
        to_host(frame(&[CONNECT, 2, 1])),
        Err(ProtocolError::UnknownTag(CONNECT))
    ));
}

#[test]
fn every_unknown_tag_is_refused() {
    for tag in 0..=u8::MAX {
        if ![
            RUN,
            START,
            START_IN_TERMINAL,
            INPUT,
            RESIZE,
            EXEC,
            EXEC_IN_TERMINAL,
            END_OF_INPUT,
            TERMINATE,
            CONNECT,
            TOOL,
            PNG,
            DONE,
            UNSETTLED,
            REFUSED,
            NO_KEY,
            OPEN_DISPLAY,
            KEYMAP,
            LAYOUT,
            ACP,
            SESSION,
            AGENT,
            TEXT,
            TURN,
        ]
        .contains(&tag)
        {
            assert!(matches!(
                to_guest(frame(&[tag, 0])),
                Err(ProtocolError::UnknownTag(found)) if found == tag
            ));
        }
        if !(STDOUT..=READY).contains(&tag)
            && ![FAILED, OPEN, COMPUTER, ACP, CALL, MODEL, LEFT_OUT].contains(&tag)
        {
            assert!(matches!(
                to_host(frame(&[tag, 0])),
                Err(ProtocolError::UnknownTag(found)) if found == tag
            ));
        }
    }
}

/// Only an ACP message may pass a body's limit, which its tag says, so a
/// longer frame is refused once its tag arrives, and before the rest does.
#[test]
fn an_oversized_length_is_refused_before_its_body_arrives() {
    for length in [MAX_BODY as u32 + 1, u32::MAX] {
        let header = length.to_le_bytes().to_vec();
        assert!(matches!(
            to_guest([&header[..], &[INPUT]].concat()),
            Err(ProtocolError::TooLarge(found)) if found == length as usize
        ));
        assert!(matches!(
            to_host([&header[..], &[STDOUT]].concat()),
            Err(ProtocolError::TooLarge(found)) if found == length as usize
        ));
        assert!(matches!(
            to_host([&header[..], &[MODEL]].concat()),
            Err(ProtocolError::TooLarge(found)) if found == length as usize
        ));
        for read in [to_compositor_error, from_compositor_error] {
            assert!(matches!(
                read(header.clone()),
                Some(ProtocolError::TooLarge(found)) if found == length as usize
            ));
        }
    }
}

fn to_compositor_error(bytes: Vec<u8>) -> Option<ProtocolError> {
    to_compositor(bytes).err()
}

fn from_compositor_error(bytes: Vec<u8>) -> Option<ProtocolError> {
    from_compositor(bytes).err()
}

#[test]
fn an_acp_message_is_its_tag_then_its_bytes() {
    let mut wire = Vec::new();
    ToHost::Acp(b"{}".to_vec()).write(&mut wire).unwrap();
    assert_eq!(wire, [3, 0, 0, 0, ACP, b'{', b'}']);
    let mut wire = Vec::new();
    ToGuest::Acp(b"{}".to_vec()).write(&mut wire).unwrap();
    assert_eq!(wire, [3, 0, 0, 0, ACP, b'{', b'}']);
}

/// The limit is ACP's own for a message, so it is spelled out in bytes
/// here.
#[test]
fn an_acp_message_holds_at_most_4_mib() {
    assert_eq!(MAX_ACP, 4 << 20);
    let mut body = vec![ACP];
    body.resize(1 + MAX_ACP, b'x');
    let Some(ToHost::Acp(message)) = to_host(frame(&body)).unwrap() else {
        panic!("not an ACP message");
    };
    assert_eq!(message.len(), MAX_ACP);
    let Some(ToGuest::Acp(message)) = to_guest(frame(&body)).unwrap() else {
        panic!("not an ACP message");
    };
    assert_eq!(message.len(), MAX_ACP);
    // Nothing past the length arrives, and none is needed.
    let header = (MAX_ACP as u32 + 2).to_le_bytes().to_vec();
    assert!(matches!(
        to_guest(header.clone()),
        Err(ProtocolError::TooLarge(found)) if found == MAX_ACP + 2
    ));
    assert!(matches!(
        to_host(header),
        Err(ProtocolError::TooLarge(found)) if found == MAX_ACP + 2
    ));
    let mut wire = Vec::new();
    assert!(matches!(
        ToHost::Acp(vec![b'x'; MAX_ACP + 1]).write(&mut wire),
        Err(ProtocolError::TooLarge(_))
    ));
    assert!(matches!(
        ToGuest::Acp(vec![b'x'; MAX_ACP + 1]).write(&mut wire),
        Err(ProtocolError::TooLarge(_))
    ));
    assert!(wire.is_empty());
}

#[test]
fn a_session_is_its_driver_then_what_a_start_holds() {
    let mut started = Vec::new();
    (without_session_files(start(None)).write(&mut started)).unwrap();
    let mut wire = Vec::new();
    session(start(None)).write(&mut wire).unwrap();
    // Driver 1 (PassThrough): flags=0, auth_method="", mode="",
    // signed_out_error="", config_count=0, no servers.
    assert_eq!(wire[4..15], [SESSION, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(wire[15..], started[5..]);
    assert_eq!(
        u32::from_le_bytes(wire[..4].try_into().unwrap()) as usize,
        wire.len() - 4
    );

    let mut claude_wire = Vec::new();
    driven(start(None), Driver::Claude)
        .write(&mut claude_wire)
        .unwrap();
    assert_eq!(claude_wire[4..6], [SESSION, 2]);
    assert_eq!(claude_wire[6..], started[5..]);
}

/// A session's harness takes ACP on its standard input, and its prompts as
/// ACP's, so it has no terminal and no prompt, and the guest reads its turns
/// in no file.
#[test]
fn a_session_with_a_terminal_a_prompt_or_an_unknown_driver_is_refused() {
    let mut wire = Vec::new();
    let ToGuest::Start(followed) = start(None) else {
        panic!("not a start");
    };
    for message in [
        ToGuest::Session(followed, Driver::Claude),
        session(in_terminal(start(None), 24, 80)),
        session(start(Some(b"Hi"))),
        session(start(Some(b""))),
        driven(
            start(None),
            Driver::PassThrough(PassThroughConfig {
                auth_method: Some(String::new()),
                ..PassThroughConfig::default()
            }),
        ),
        driven(
            start(None),
            Driver::PassThrough(PassThroughConfig {
                auth_method: Some("a\0b".to_owned()),
                ..PassThroughConfig::default()
            }),
        ),
        driven(
            start(None),
            Driver::PassThrough(PassThroughConfig {
                mode: Some(String::new()),
                ..PassThroughConfig::default()
            }),
        ),
        driven(
            start(None),
            Driver::PassThrough(PassThroughConfig {
                signed_out_error: Some(String::new()),
                ..PassThroughConfig::default()
            }),
        ),
        driven(
            start(None),
            Driver::PassThrough(PassThroughConfig {
                signed_out_error: Some("a\0b".to_owned()),
                ..PassThroughConfig::default()
            }),
        ),
        driven(
            start(None),
            Driver::PassThrough(PassThroughConfig {
                config_options: vec![ConfigSetting {
                    key: ConfigKey::Id(String::new()),
                    value: "v".to_owned(),
                }],
                ..PassThroughConfig::default()
            }),
        ),
        driven(
            start(None),
            Driver::PassThrough(PassThroughConfig {
                config_options: vec![ConfigSetting {
                    key: ConfigKey::Category("model".to_owned()),
                    value: "a\0b".to_owned(),
                }],
                ..PassThroughConfig::default()
            }),
        ),
    ] {
        assert!(
            matches!(message.write(&mut wire), Err(ProtocolError::Malformed)),
            "{message:?}"
        );
    }
    assert!(wire.is_empty());
    let mut prompted = Vec::new();
    (without_session_files(start(Some(b"Hi"))).write(&mut prompted)).unwrap();
    let default_prefix = [SESSION, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let start_body = &wire_of(without_session_files(start(None)))[5..];
    let followed = &wire_of(start(None))[5..];
    for body in [
        [&default_prefix[..], followed].concat(),
        [&default_prefix[..], &prompted[5..]].concat(),
        [&[SESSION, 0][..], start_body].concat(),
        [&[SESSION, 4][..], start_body].concat(),
        // Bad flags byte (2 instead of 0/1).
        [&[SESSION, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0][..], start_body].concat(),
        // Bad config key kind (2 instead of 0/1).
        [
            &[SESSION, 1, 0, 0, 0, 0, 1, 0, 0, 0, 2, b'k', 0, b'v', 0, 0][..],
            start_body,
        ]
        .concat(),
        // Empty config key.
        [
            &[SESSION, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, b'v', 0, 0][..],
            start_body,
        ]
        .concat(),
        // Huge config count with no entries.
        [
            &[SESSION, 1, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff][..],
            start_body,
        ]
        .concat(),
        vec![SESSION],
        vec![SESSION, 1],
        vec![SESSION, 1, 0],
    ] {
        assert!(
            matches!(to_guest(frame(&body)), Err(ProtocolError::Malformed)),
            "{body:?}"
        );
    }
}

fn wire_of(message: ToGuest) -> Vec<u8> {
    let mut wire = Vec::new();
    message.write(&mut wire).unwrap();
    wire
}

#[test]
fn the_host_refuses_a_session() {
    let session = wire_of(session(start(None)));
    assert!(matches!(
        to_host(session),
        Err(ProtocolError::UnknownTag(SESSION))
    ));
}

#[test]
fn the_largest_body_is_accepted() {
    let mut body = vec![STDOUT];
    body.resize(MAX_BODY, b'x');
    let Some(ToHost::Stdout(output)) = to_host(frame(&body)).unwrap() else {
        panic!("not stdout");
    };
    assert_eq!(output.len(), MAX_BODY - 1);
}

/// The limit is part of the format, so it is spelled out in bytes here.
#[test]
fn a_body_holds_at_most_64_kib() {
    let mut body = vec![STDOUT];
    body.resize(65_536, b'x');
    assert!(to_host(frame(&body)).is_ok());
    body.push(b'x');
    assert!(matches!(
        to_host(frame(&body)),
        Err(ProtocolError::TooLarge(65_537))
    ));
}

#[test]
fn the_largest_body_is_written() {
    let mut wire = Vec::new();
    ToHost::Stdout(vec![b'x'; MAX_BODY - 1])
        .write(&mut wire)
        .unwrap();
    assert_eq!(wire.len(), 4 + MAX_BODY);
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
    ToHost::Exited(3).write(&mut wire).unwrap();
    let mut interrupted = FailsFirst {
        error: Some(io::ErrorKind::Interrupted),
        bytes: Cursor::new(wire.clone()),
    };
    assert_eq!(
        ToHost::read(&mut interrupted).unwrap(),
        Some(ToHost::Exited(3))
    );
    let mut reset = FailsFirst {
        error: Some(io::ErrorKind::ConnectionReset),
        bytes: Cursor::new(wire),
    };
    assert!(matches!(
        ToHost::read(&mut reset),
        Err(ProtocolError::Io(error)) if error.kind() == io::ErrorKind::ConnectionReset
    ));
}

#[test]
fn malformed_bodies_are_refused() {
    let bad_runs: [&[u8]; 3] = [&[], &[RUN], &[RUN, b's', b'h']];
    for body in bad_runs {
        assert!(
            matches!(to_guest(frame(body)), Err(ProtocolError::Malformed)),
            "{body:?}"
        );
    }
    let bad_reports: [&[u8]; 3] = [&[], &[EXITED], &[EXITED, 1, 2]];
    for body in bad_reports {
        assert!(
            matches!(to_host(frame(body)), Err(ProtocolError::Malformed)),
            "{body:?}"
        );
    }
}

#[test]
fn a_stream_cut_inside_a_frame_is_an_error() {
    let mut wire = Vec::new();
    run(&[b"sh", b"-c"]).write(&mut wire).unwrap();
    for length in 1..wire.len() {
        assert!(
            matches!(to_guest(wire[..length].to_vec()), Err(ProtocolError::Io(_))),
            "{length}"
        );
    }
}

#[test]
fn a_writer_cannot_make_a_frame_the_reader_would_misread() {
    let mut wire = Vec::new();
    assert!(matches!(
        run(&[b"a\0b"]).write(&mut wire),
        Err(ProtocolError::Malformed)
    ));
    assert!(matches!(
        ToGuest::Run { argv: Vec::new() }.write(&mut wire),
        Err(ProtocolError::Malformed)
    ));
    assert!(matches!(
        ToHost::Stdout(vec![0; MAX_BODY]).write(&mut wire),
        Err(ProtocolError::TooLarge(_))
    ));
    assert!(matches!(
        ToGuest::Input(vec![0; MAX_BODY]).write(&mut wire),
        Err(ProtocolError::TooLarge(_))
    ));
    assert!(wire.is_empty());
}

#[test]
fn a_full_output_chunk_fits_in_a_frame() {
    let mut wire = Vec::new();
    ToHost::Stderr(vec![0; MAX_OUTPUT])
        .write(&mut wire)
        .unwrap();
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
        let _ = to_guest(bytes.clone());
        let _ = to_compositor(bytes.clone());
        let _ = from_compositor(bytes.clone());
        let _ = to_host(bytes);
    }
}

#[test]
fn replay_round_trips_and_validates() {
    let base = Start {
        argv: vec![b"/usr/local/bin/agy".to_vec()],
        env: vec![(b"HOME".to_vec(), b"/home/agent".to_vec())],
        directory: b"/work".to_vec(),
        shares: Vec::new(),
        files: Vec::new(),
        absent_files: Vec::new(),
        authority: Vec::new(),
        transcripts: None,
        servers: None,
        session_files: None,
        replay: None,
        prompt: Some(b"hello".to_vec()),
        terminal: None,
    };
    let valid = [
        Replay {
            argv: vec![b"/usr/local/bin/agy".to_vec(), b"acp".to_vec()],
            env: vec![
                (b"GEMINI_API_KEY".to_vec(), Some(b"placeholder".to_vec())),
                (b"OPENCODE_DISABLE_FREE_MODELS".to_vec(), None),
            ],
            auth_method: Some("gemini-api-key".to_owned()),
            read_model: false,
            resume: true,
            has_prior_sessions: true,
            resumed_session: Some("11111111-2222-3333-4444-555555555555".to_owned()),
            find_resumed: Vec::new(),
            preserve_files: vec![
                b"/home/agent/.gemini/antigravity-cli/cache/acp-auth-state.json".to_vec(),
            ],
        },
        Replay {
            argv: vec![b"/usr/local/bin/opencode".to_vec(), b"acp".to_vec()],
            env: Vec::new(),
            auth_method: None,
            read_model: true,
            resume: false,
            has_prior_sessions: false,
            resumed_session: None,
            find_resumed: Vec::new(),
            preserve_files: Vec::new(),
        },
        Replay {
            argv: vec![b"/usr/local/bin/opencode".to_vec(), b"acp".to_vec()],
            env: Vec::new(),
            auth_method: None,
            read_model: true,
            resume: false,
            has_prior_sessions: true,
            resumed_session: None,
            find_resumed: Vec::new(),
            preserve_files: Vec::new(),
        },
        Replay {
            argv: vec![b"/usr/local/bin/opencode".to_vec(), b"acp".to_vec()],
            env: Vec::new(),
            auth_method: None,
            read_model: true,
            resume: true,
            has_prior_sessions: true,
            resumed_session: None,
            find_resumed: vec![b"/bin/sh".to_vec(), b"-c".to_vec()],
            preserve_files: Vec::new(),
        },
    ];
    for replay in valid {
        let message = ToGuest::Start(Start {
            replay: Some(replay),
            ..base.clone()
        });
        assert_eq!(to_guest(wire_of(message.clone())).unwrap(), Some(message));
    }

    let finds = |resume, session: Option<&str>, argument: &[u8]| {
        ToGuest::Start(Start {
            replay: Some(Replay {
                argv: vec![b"h".to_vec()],
                env: Vec::new(),
                auth_method: None,
                read_model: false,
                resume,
                has_prior_sessions: false,
                resumed_session: session.map(str::to_owned),
                find_resumed: vec![argument.to_vec()],
                preserve_files: Vec::new(),
            }),
            ..base.clone()
        })
    };
    // `session_files` and `replay` together are refused, as is `replay` on a session,
    // empty replay argv, bad env key, NUL bytes, `resumed_session` or `find_resumed`
    // without `resume`, both of them, an empty argument in `find_resumed`, or a
    // relative preserve path.
    let invalid = [
        ToGuest::Start(Start {
            session_files: Some(SessionFiles {
                directory: b"/sessions".to_vec(),
                format: SessionFormat::PassThrough,
            }),
            replay: Some(Replay {
                argv: vec![b"h".to_vec()],
                env: Vec::new(),
                auth_method: None,
                read_model: false,
                resume: false,
                has_prior_sessions: false,
                resumed_session: None,
                find_resumed: Vec::new(),
                preserve_files: Vec::new(),
            }),
            ..base.clone()
        }),
        ToGuest::Session(
            Start {
                prompt: None,
                replay: Some(Replay {
                    argv: vec![b"h".to_vec()],
                    env: Vec::new(),
                    auth_method: None,
                    read_model: false,
                    resume: false,
                    has_prior_sessions: false,
                    resumed_session: None,
                    find_resumed: Vec::new(),
                    preserve_files: Vec::new(),
                }),
                ..base.clone()
            },
            Driver::PassThrough(PassThroughConfig::default()),
        ),
        ToGuest::Start(Start {
            replay: Some(Replay {
                argv: Vec::new(),
                env: Vec::new(),
                auth_method: None,
                read_model: false,
                resume: false,
                has_prior_sessions: false,
                resumed_session: None,
                find_resumed: Vec::new(),
                preserve_files: Vec::new(),
            }),
            ..base.clone()
        }),
        ToGuest::Start(Start {
            replay: Some(Replay {
                argv: vec![b"h".to_vec()],
                env: vec![(b"BAD=KEY".to_vec(), Some(b"1".to_vec()))],
                auth_method: None,
                read_model: false,
                resume: false,
                has_prior_sessions: false,
                resumed_session: None,
                find_resumed: Vec::new(),
                preserve_files: Vec::new(),
            }),
            ..base.clone()
        }),
        ToGuest::Start(Start {
            replay: Some(Replay {
                argv: vec![b"h".to_vec()],
                env: Vec::new(),
                auth_method: None,
                read_model: false,
                resume: false,
                has_prior_sessions: false,
                resumed_session: Some("sess-1".to_owned()),
                find_resumed: Vec::new(),
                preserve_files: Vec::new(),
            }),
            ..base.clone()
        }),
        finds(false, None, b"sh"),
        finds(true, Some("ses_1"), b"sh"),
        finds(true, None, b""),
        ToGuest::Start(Start {
            replay: Some(Replay {
                argv: vec![b"h".to_vec()],
                env: Vec::new(),
                auth_method: None,
                read_model: false,
                resume: false,
                has_prior_sessions: false,
                resumed_session: None,
                find_resumed: Vec::new(),
                preserve_files: vec![b"relative/path".to_vec()],
            }),
            ..base
        }),
    ];
    for message in invalid {
        assert!(
            matches!(
                message.write(&mut Vec::new()),
                Err(ProtocolError::Malformed)
            ),
            "{message:?}"
        );
    }

    let translated = |format| {
        ToGuest::Start(Start {
            argv: vec![b"h".to_vec()],
            env: Vec::new(),
            directory: b"/d".to_vec(),
            shares: Vec::new(),
            files: Vec::new(),
            absent_files: Vec::new(),
            authority: Vec::new(),
            transcripts: None,
            servers: None,
            session_files: Some(SessionFiles {
                directory: b"/n".to_vec(),
                format,
            }),
            replay: None,
            prompt: None,
            terminal: None,
        })
    };
    for format in [SessionFormat::Claude, SessionFormat::Codex] {
        let start = translated(format);
        assert_eq!(to_guest(wire_of(start.clone())).unwrap(), Some(start));
    }

    // An unknown or missing `session_files` format tag is refused on read.
    let mut bad_format = [
        &[START][..],
        &1u32.to_le_bytes(),
        &0u32.to_le_bytes(),
        &0u32.to_le_bytes(),
        &0u32.to_le_bytes(),
        &0u32.to_le_bytes(),
        &0u32.to_le_bytes(),
        &0u32.to_le_bytes(),
        b"h\0/d\0\0\0/n\0bogus\0",
    ]
    .concat();
    assert!(matches!(
        to_guest(frame(&bad_format)),
        Err(ProtocolError::Malformed)
    ));
    bad_format.truncate(bad_format.len() - b"bogus\0".len());
    assert!(matches!(
        to_guest(frame(&bad_format)),
        Err(ProtocolError::Malformed)
    ));
}
