//! The guest's built-in MCP server, on a real guest. No tier has a desktop
//! yet, so the machine comes from `boot::boot_desktop`, with `ap`'s own init,
//! and no compositor, unless a check adds it, as `t1::desktop` gives it. The
//! harness is `mcp-probe`, which says what it does.

#![cfg(target_os = "linux")]

use ap::boot::{self, COMPOSITOR, Guest, Input, Report};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use extensions::json::{self, Value};
use guest::mcp::MAX_BODY;
use guest::protocol::{Start, ToGuest};
use std::fs;
use std::time::Duration;
use t1::{desktop, first_difference, guest_binary, kernel, pattern};
use vmm::deadline::Deadline;
use vmm::gpu::{HEIGHT, LIMIT, QUIET, WIDTH};
use vmm::initramfs::Entry;

/// A guard against a hang, far past the few seconds a boot takes.
const TIMEOUT: Duration = Duration::from_secs(60);

/// A request to the server with `body`, after which it closes the
/// connection.
fn post(body: &str) -> String {
    format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:999\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nConnection: close\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn call(id: u32, tool: &str, arguments: &str) -> String {
    post(&format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
    ))
}

/// Starts `/mcp-probe` with `argument` as the harness, on a machine with a
/// desktop if `desktop`, with `files` beside it. Returns its status, what it
/// printed, and its standard error.
fn boot(desktop: bool, argument: &str, files: &[Entry]) -> (Option<u8>, Vec<u8>, String) {
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::ap()).unwrap();
    let probe = fs::read(guest_binary::build("mcp-probe")).unwrap();
    let mut entries = vec![Entry::File {
        path: "mcp-probe",
        mode: 0o755,
        contents: &probe,
    }];
    entries.extend_from_slice(files);
    let input = Input::new([-1, -1]);
    let guest = Guest {
        kernel: (&image).into(),
        init: (&init).into(),
        files: &entries,
        layers: Vec::new(),
        request: Some(ToGuest::Start(Start {
            argv: vec![b"/mcp-probe".to_vec()],
            env: Vec::new(),
            directory: b"/".to_vec(),
            shares: Vec::new(),
            files: Vec::new(),
            absent_files: Vec::new(),
            authority: Vec::new(),
            // The harness's last argument.
            prompt: Some(argument.as_bytes().to_vec()),
            terminal: None,
        })),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: desktop.then_some(&input),
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let on_report = |report: Report| match report {
        Report::Stdout(bytes) => stdout.extend_from_slice(bytes),
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
        _ => {}
    };
    let status = match desktop {
        true => boot::boot_desktop(guest, None, &mut None, on_report),
        false => boot::boot(guest, on_report),
    };
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    let status = status.unwrap_or_else(|error| panic!("{error:?}\n{stderr}"));
    (status, stdout, stderr)
}

/// What follows each header named `name` in `stdout`, as `mcp-probe` frames
/// it, and what is left after them.
fn frames<'a>(mut stdout: &'a [u8], name: &str) -> (Vec<&'a [u8]>, &'a [u8]) {
    let mut frames = Vec::new();
    let header = format!("{name} ");
    while let Some(rest) = stdout.strip_prefix(header.as_bytes()) {
        let end = rest.iter().position(|byte| *byte == b'\n').unwrap();
        let length: usize = std::str::from_utf8(&rest[..end]).unwrap().parse().unwrap();
        let (frame, after) = rest[end + 1..].split_at(length);
        frames.push(frame);
        stdout = after;
    }
    (frames, stdout)
}

/// An HTTP answer's status, and its body as JSON, or `Null` if it has none.
fn answer(bytes: &[u8]) -> (u16, Value) {
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let body = match head.contains("application/json") {
        true => json::parse(body).unwrap_or_else(|| panic!("{text}")),
        false => Value::Null,
    };
    (status, body)
}

fn at<'a>(value: &'a Value, path: &[&str]) -> &'a Value {
    path.iter()
        .fold(value, |value, name| match name.parse::<usize>() {
            Ok(index) => &value.as_array().unwrap()[index],
            Err(_) => value
                .get(name)
                .unwrap_or_else(|| panic!("{name} in {value:?}")),
        })
}

fn text<'a>(value: &'a Value, path: &[&str]) -> &'a str {
    match at(value, path) {
        Value::String(text) | Value::Number(text) => text,
        other => panic!("{other:?}"),
    }
}

// spec(OS): **Computer use.** In the `desktop` tier, the guest's built-in MCP server (see [Agents calling agents](#agents-calling-agents)) gives every harness computer-use tools for the agent's own desktop.
// spec(Agents calling agents): The server is named `ap`, and serves MCP's streamable HTTP transport at `http://127.0.0.1:999/mcp` in the guest.
#[test]
fn a_program_in_the_guest_calls_each_pixel_level_tool_through_the_built_in_server() {
    let (mut drawn, mut expected_screen) = (Vec::new(), Vec::new());
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let [blue, green, red, unused] = pattern(x, y).to_le_bytes();
            drawn.extend([blue, green, red, unused]);
            expected_screen.extend([red, green, blue]);
        }
    }
    let oversized = format!(
        "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        MAX_BODY + 1,
        " ".repeat(MAX_BODY + 1)
    );
    let requests = [
        post(
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"1"}}}"#,
        ),
        post(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
        post(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#),
        // What the server refuses, after which it serves the rest.
        oversized,
        post(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call""#),
        call(3, "click", r#"{"x":1,"y":1,"button":"fourth"}"#),
        call(4, "pointer_move", r#"{"x":1280,"y":0}"#),
        // Each tool.
        call(5, "screenshot", "{}"),
        call(6, "pointer_move", r#"{"x":100,"y":200}"#),
        call(7, "click", r#"{"x":101,"y":201}"#),
        call(8, "drag", r#"{"x":10,"y":20,"to_x":1279,"to_y":799}"#),
        call(9, "scroll", r#"{"x":0,"y":0,"dx":-2,"dy":3}"#),
        call(10, "key", r#"{"keys":"ctrl+l"}"#),
        call(11, "type", r#"{"text":"Hi"}"#),
    ];
    let framed: Vec<u8> = (requests.iter())
        .flat_map(|request| {
            [
                format!("{}\n", request.len()).as_bytes(),
                request.as_bytes(),
            ]
            .concat()
        })
        .collect();
    let files = [
        Entry::File {
            path: "draw",
            mode: 0o644,
            contents: &drawn,
        },
        Entry::File {
            path: "requests",
            mode: 0o644,
            contents: &framed,
        },
    ];
    // The pointer makes 10 reports, and the keyboard 10.
    let (status, stdout, stderr) = boot(true, "20", &files);
    let (answers, rest) = frames(&stdout, "answer");
    let (events, rest) = frames(rest, "events");
    assert_eq!(
        (status, answers.len(), events.len(), rest),
        (Some(0), requests.len(), 1, &b""[..]),
        "{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
    let answers: Vec<(u16, Value)> = answers.into_iter().map(answer).collect();

    // It answers `initialize` with its name, and lists the nine tools.
    assert_eq!(answers[0].0, 200);
    assert_eq!(text(&answers[0].1, &["result", "serverInfo", "name"]), "ap");
    assert_eq!(
        text(&answers[0].1, &["result", "protocolVersion"]),
        "2025-06-18"
    );
    assert_eq!(answers[1], (202, Value::Null));
    let tools = at(&answers[2].1, &["result", "tools"]).as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|tool| text(tool, &["name"])).collect();
    assert_eq!(
        names,
        [
            "screenshot",
            "pointer_move",
            "click",
            "drag",
            "scroll",
            "key",
            "type",
            "windows",
            "capture"
        ]
    );

    // An oversized body and malformed JSON are refused, and a bad argument
    // and the host's refusal are tool errors.
    assert_eq!(answers[3], (413, Value::Null));
    assert_eq!(answers[4].0, 400);
    assert_eq!(text(&answers[4].1, &["error", "code"]), "-32700");
    for (answer, reason) in answers[5..7].iter().zip([
        "button is left, middle, or right",
        "(1280, 0) is outside the 1280 by 800 screen",
    ]) {
        assert_eq!(answer.0, 200);
        assert_eq!(at(&answer.1, &["result", "isError"]), &Value::Bool(true));
        assert_eq!(text(&answer.1, &["result", "content", "0", "text"]), reason);
    }

    // The screenshot is the screen the probe drew.
    let screenshot = &answers[7].1;
    assert_eq!(
        text(screenshot, &["result", "content", "0", "type"]),
        "image"
    );
    let png = STANDARD
        .decode(text(screenshot, &["result", "content", "0", "data"]))
        .unwrap();
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!((info.width, info.height), (WIDTH, HEIGHT));
    assert_eq!(info.color_type, png::ColorType::Rgb);
    assert_eq!(
        first_difference(&pixels, &expected_screen),
        None,
        "the first pixel that differs, as x and y"
    );
    // Each tool that sends input waits, and the screen settles, because
    // nothing draws.
    for answer in &answers[8..] {
        assert_eq!(answer.0, 200);
        let result = at(&answer.1, &["result"]);
        assert_eq!(result.get("isError"), None, "{answer:?}");
        assert_eq!(text(result, &["content", "0", "text"]), SETTLED);
    }

    // The probe read the events each tool names.
    let events = String::from_utf8(events[0].to_vec()).unwrap();
    let read = |device: &str| -> Vec<&str> {
        let prefix = format!("Agent+ {device} ");
        (events.lines())
            .filter_map(|line| line.strip_prefix(&prefix))
            .collect()
    };
    let syn = "0 0 0";
    let key = |code: u16, value: i32| format!("1 {code} {value}");
    let mut keyboard = Vec::new();
    // `ctrl+l`, then `Hi`, with Shift for the H.
    let presses = [
        (29, 1),
        (38, 1),
        (38, 0),
        (29, 0),
        (42, 1),
        (35, 1),
        (35, 0),
        (42, 0),
        (23, 1),
        (23, 0),
    ];
    for (code, value) in presses {
        keyboard.extend([key(code, value), syn.to_owned()]);
    }
    assert_eq!(read("keyboard"), keyboard, "{events}");
    assert_eq!(
        read("pointer"),
        [
            // The move.
            "3 0 100", "3 1 200", syn, // The click.
            "3 0 101", "3 1 201", syn, "1 272 1", syn, "1 272 0", syn,
            // The drag, from near the top left to the bottom right pixel.
            "3 0 10", "3 1 20", syn, "1 272 1", syn, "3 0 1279", "3 1 799", syn, "1 272 0", syn,
            // The scroll at the top left, 2 steps left and 3 down.
            "3 0 0", "3 1 0", syn, "2 6 -2", "2 8 -3", syn,
        ],
        "{events}"
    );
    assert_eq!(events.lines().count(), 46, "{events}");
}

/// What a tool that sends input says when the screen settled, and when it
/// didn't.
const SETTLED: &str = "Done. The screen settled.";
const UNSETTLED: &str = "Done. The screen was still changing when the time limit passed.";

// spec(OS): **Settled results.** An action returns once the screen has stopped changing, which the compositor knows from its damage tracking.
// spec(OS): If it doesn't settle within a time limit, as with a video or a spinner, the action returns anyway and says so.
// spec(OS): Every tool that sends input or changes a window waits this way, the pixel-level tools too, and each step of a batch waits before the next one starts.
#[test]
fn a_pixel_tool_returns_once_the_screen_settles_or_at_the_limit_and_says_which() {
    let (status, stdout, stderr) = boot(true, "settle", &[]);
    let (answers, rest) = frames(&stdout, "answer");
    let (times, rest) = frames(rest, "times");
    assert_eq!(
        (status, answers.len(), times.len(), rest),
        (Some(0), 3, 1, &b""[..]),
        "{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
    let results: Vec<Value> = (answers.into_iter())
        .map(|bytes| {
            let (status, body) = answer(bytes);
            assert_eq!(status, 200, "{body:?}");
            at(&body, &["result"]).clone()
        })
        .collect();
    let said = |result: &Value| text(result, &["content", "0", "text"]).to_owned();
    let times = String::from_utf8(times[0].to_vec()).unwrap();
    let timed = |name: &str| -> Vec<Duration> {
        let line = (times.lines())
            .find_map(|line| line.strip_prefix(&format!("{name} ")))
            .unwrap_or_else(|| panic!("{times}"));
        (line.split(' '))
            .map(|nanos| Duration::from_nanos(nanos.parse().unwrap()))
            .collect()
    };

    // The click that the probe answers with one redraw settles, a quiet
    // time after its input at the soonest. A redraw that the host has seen
    // within a quiet time of the click comes before the host can answer,
    // which then waits a quiet time after it too.
    let [sent, redrawn, flushed, answered] = timed("once")[..] else {
        panic!("{times}");
    };
    assert_eq!(said(&results[0]), SETTLED);
    assert!(answered >= sent + QUIET, "{times}");
    if flushed < sent + QUIET {
        assert!(answered >= redrawn + QUIET, "{times}");
    }

    // The click that the probe answers with redraws without end, with
    // never a quiet time between two, is still changing at the limit.
    let [sent, answered, gap] = timed("endless")[..] else {
        panic!("{times}");
    };
    let endless = said(&results[1]);
    assert!(
        [SETTLED, UNSETTLED].contains(&endless.as_str()),
        "{endless}"
    );
    if gap < QUIET {
        assert_eq!(endless, UNSETTLED, "{times}");
    }
    if endless == UNSETTLED {
        assert!(answered >= sent + LIMIT, "{times}");
    }

    // A screenshot as the screen goes on changing comes back too.
    assert_eq!(text(&results[2], &["content", "0", "type"]), "image");
}

/// The pixels of `png`, as red, green, and blue, and its width and height.
fn decoded(png: &[u8]) -> (Vec<u8>, u32, u32) {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgb);
    pixels.truncate(info.buffer_size());
    (pixels, info.width, info.height)
}

/// `t1::pattern` in a window of `width` by `height`, as red, green, and
/// blue, each pixel's bits flipped with `mask`.
fn window_pattern(width: u32, height: u32, mask: u32) -> Vec<u8> {
    let mut pixels = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let [blue, green, red, _] = (pattern(x, y) ^ mask).to_le_bytes();
            pixels.extend([red, green, blue]);
        }
    }
    pixels
}

// spec(OS): | `windows` | none | Lists the windows, each with its ID, title, app ID, position, size, and whether it has the keyboard |
// spec(OS): | `capture` | `window` | Returns the window as a PNG |
// spec(OS): `screenshot`, `capture`, `windows`, and `ui_tree` don't wait, and return what is there.
// spec(OS): The `desktop` tier starts lazily: when a program in the guest first opens the display, on the first computer-use call, or when a window opens with `--gui`.
#[test]
fn a_program_in_the_guest_lists_the_windows_and_captures_each_through_the_built_in_server() {
    let compositor = desktop::compositor(COMPOSITOR);
    let client = fs::read(guest_binary::build("window-client")).unwrap();
    let mut files: Vec<Entry> = compositor.iter().map(desktop::File::entry).collect();
    files.push(Entry::File {
        path: "window-client",
        mode: 0o755,
        contents: &client,
    });
    let (status, stdout, stderr) = boot(true, "windows", &files);
    let (answers, rest) = frames(&stdout, "answer");
    assert_eq!(
        (status, answers.len(), rest),
        (Some(0), 5, &b""[..]),
        "{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
    let results: Vec<Value> = (answers.into_iter())
        .map(|bytes| {
            let (status, body) = answer(bytes);
            assert_eq!(status, 200, "{body:?}");
            at(&body, &["result"]).clone()
        })
        .collect();
    let listed = |result: &Value| -> Value {
        assert_eq!(result.get("isError"), None, "{result:?}");
        json::parse(text(result, &["content", "0", "text"])).unwrap()
    };

    // The first call started the compositor, which had no window yet. Each
    // answer is only what is there, with no word of the screen settling.
    assert_eq!(listed(&results[0]), Value::Array(Vec::new()));

    // Each window, with the second over the first, and with the keyboard.
    let windows = listed(&results[1]);
    let windows = windows.as_array().unwrap();
    let each: Vec<String> = (windows.iter())
        .map(|window| {
            let field = |name| match at(window, &[name]) {
                Value::String(text) | Value::Number(text) => text.clone(),
                Value::Bool(value) => value.to_string(),
                other => panic!("{other:?}"),
            };
            [
                "id", "title", "app_id", "x", "y", "width", "height", "focused",
            ]
            .map(field)
            .join(" ")
        })
        .collect();
    assert_eq!(
        each,
        [
            "1 pattern window-client 0 0 640 200 false",
            "2 inverted window-client 0 0 300 500 true",
        ]
    );

    // Each capture is the window's own pattern, and none of the other's,
    // though the second covers part of the first.
    for (result, (width, height, mask)) in results[2..4]
        .iter()
        .zip([(640, 200, 0), (300, 500, 0x00ff_ffff)])
    {
        assert_eq!(result.get("isError"), None, "{result:?}");
        assert_eq!(text(result, &["content", "0", "type"]), "image");
        assert_eq!(text(result, &["content", "0", "mimeType"]), "image/png");
        let png = STANDARD
            .decode(text(result, &["content", "0", "data"]))
            .unwrap();
        let (pixels, seen_width, seen_height) = decoded(&png);
        assert_eq!((seen_width, seen_height), (width, height));
        let expected = window_pattern(width, height, mask);
        let differs = (pixels.iter().zip(&expected)).position(|(seen, drawn)| seen != drawn);
        let differs = differs.map(|at| (at / 3 % width as usize, at / 3 / width as usize));
        assert_eq!(differs, None, "the first pixel that differs, as x and y");
    }

    // A window that isn't there is a tool error that says so.
    assert_eq!(at(&results[4], &["isError"]), &Value::Bool(true));
    assert_eq!(
        text(&results[4], &["content", "0", "text"]),
        "no window has the ID 99"
    );
}

/// SPEC.md's `Agents calling agents` serves the server in every guest. Only
/// the `desktop` tier serves it until the tools for calling agents come, so
/// this check holds what every other tier does today, not the contract.
#[test]
fn a_run_with_no_desktop_serves_nothing_on_the_server_s_port() {
    let (status, stdout, stderr) = boot(false, "absent", &[]);
    let said = String::from_utf8_lossy(&stdout);
    assert_eq!(status, Some(0), "{said}\n{stderr}");
    assert_eq!(said, "absent ConnectionRefused\n", "{stderr}");
}
