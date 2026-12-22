//! The guest's built-in MCP server, on a real guest. Most checks boot the
//! machine with `boot::boot_desktop`, with `ap`'s own init, and no
//! compositor, unless a check adds it, as `t1::desktop` gives it. Their
//! harness is `mcp-probe`, which says what it does. The check
//! `the_fake_harness_calls_the_built_in_server_from_its_prompt_in_a_desktop_run`
//! has a static `ap` build and run an agent of the fake harness with
//! `OS desktop`, on the layers that `guest/os/pin.toml` pins, which `t1::os`
//! fetches once.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use ap::boot::{self, COMPOSITOR, Guest, Input, Report};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use extensions::json::{self, Value};
use guest::mcp::MAX_BODY;
use guest::protocol::{Computer, Exec, LAUNCH_WAIT, Point, Start, ToGuest, Tool};
use std::fs;
use std::io::BufRead;
use std::time::Duration;
use t1::scratch::{Run, Scratch};
use t1::{desktop, first_difference, first_difference_in, guest_binary, kernel, os, pattern};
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
/// desktop if `desktop`, with `files` beside it. Once the harness prints
/// `beside` on a line of its own, each of `beside` starts beside it, as `ap
/// exec` starts a command, and `ap mcp` a tool. Returns the harness's status, what it printed, and
/// its standard error.
fn boot(
    desktop: bool,
    argument: &str,
    files: &[Entry],
    beside: &[ToGuest],
) -> (Option<u8>, Vec<u8>, String) {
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
            transcripts: None,
            servers: None,
            session_files: None,
            replay: None,
            // The harness's last argument.
            prompt: Some(argument.as_bytes().to_vec()),
            terminal: None,
        })),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: desktop.then_some(&input),
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut beside = Some(beside);
    let asked = |stdout: &[u8]| {
        stdout
            .split_inclusive(|byte| *byte == b'\n')
            .any(|line| line == b"beside\n")
    };
    let on_report = |report: Report| match report {
        Report::Stdout(bytes) => {
            stdout.extend_from_slice(bytes);
            if let Some(beside) = beside.take_if(|_| asked(&stdout)) {
                for (id, start) in (1..).zip(beside) {
                    input.send_exec(id, start).unwrap();
                }
            }
        }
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

/// Boots a desktop as `boot` does, with the compositor and each guest
/// program in `clients` as its files, and runs nothing beside the harness.
fn boot_compositor(argument: &str, clients: &[&str]) -> (Option<u8>, Vec<u8>, String) {
    let compositor = desktop::compositor(COMPOSITOR);
    let clients: Vec<(&str, Vec<u8>)> = (clients.iter())
        .map(|name| (*name, fs::read(guest_binary::build(name)).unwrap()))
        .collect();
    let mut files: Vec<Entry> = compositor.iter().map(desktop::File::entry).collect();
    files.extend(clients.iter().map(|(path, contents)| Entry::File {
        path,
        mode: 0o755,
        contents,
    }));
    boot(true, argument, &files, None)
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

/// The `result` of an HTTP answer, whose status is 200.
fn result(bytes: &[u8]) -> Value {
    let (status, body) = answer(bytes);
    assert_eq!(status, 200, "{body:?}");
    at(&body, &["result"]).clone()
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
// spec(OS): | `screenshot` | none | Returns the whole screen as a PNG |
// spec(OS): | `pointer_move` | `x` and `y` | Moves the pointer |
// spec(OS): | `click` | `x`, `y`, and optionally `button` (`left`, `middle`, or `right`, `left` by default) and `count` (1 by default, 2 for a double click, or 3 for a triple click) | Moves the pointer there and clicks |
// spec(OS): | `drag` | `x`, `y`, `to_x`, and `to_y` | Presses the left button at one point, moves to the other, and releases it |
// spec(OS): | `scroll` | `x`, `y`, `dx`, and `dy` | Moves the pointer there, and turns the wheel `dx` steps right and `dy` steps down, where a negative count turns it left or up |
// spec(OS): | `key` | `keys`, key names joined by `+`, such as `ctrl+l` or `Return` | Presses the keys in order, and releases them in reverse order. `ctrl`, `alt`, `shift`, and `super` name the modifiers, and every other key name is an XKB keysym name |
// spec(OS): | `type` | `text` | Types the text |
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
        call(7, "click", r#"{"x":101,"y":201,"button":"left"}"#),
        call(8, "click", r#"{"x":102,"y":202,"button":"middle"}"#),
        call(9, "click", r#"{"x":3,"y":4,"button":"right","count":2}"#),
        call(10, "drag", r#"{"x":10,"y":20,"to_x":1279,"to_y":799}"#),
        call(11, "scroll", r#"{"x":0,"y":0,"dx":-2,"dy":3}"#),
        call(12, "scroll", r#"{"x":1,"y":1,"dx":4,"dy":-1}"#),
        call(13, "key", r#"{"keys":"ctrl+l"}"#),
        call(14, "key", r#"{"keys":"super+alt+shift+ctrl+Return"}"#),
        call(15, "type", r#"{"text":"Hi"}"#),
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
    // The pointer makes 20 reports, and the keyboard 20.
    let (status, stdout, stderr) = boot(true, "40", &files, &[]);
    let (answers, rest) = frames(&stdout, "answer");
    let (events, rest) = frames(rest, "events");
    assert_eq!(
        (status, answers.len(), events.len(), rest),
        (Some(0), requests.len(), 1, &b""[..]),
        "{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
    let answers: Vec<(u16, Value)> = answers.into_iter().map(answer).collect();

    // It answers `initialize` with its name, and lists every tool.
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
            "launch",
            "focus",
            "move",
            "close",
            "capture",
            "ui_tree",
            "ui_act",
            "batch"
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
    let (pixels, width, height) = decoded(&png);
    assert_eq!((width, height), (WIDTH, HEIGHT));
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
    // `ctrl+l`, then Super, Alt, Shift, Ctrl, and Return pressed in that
    // order and released in reverse, then `Hi`, with Shift for the H.
    let presses = [
        (29, 1),
        (38, 1),
        (38, 0),
        (29, 0),
        (125, 1),
        (56, 1),
        (42, 1),
        (29, 1),
        (28, 1),
        (28, 0),
        (29, 0),
        (42, 0),
        (56, 0),
        (125, 0),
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
            // The middle click.
            "3 0 102", "3 1 202", syn, "1 274 1", syn, "1 274 0", syn,
            // The right double click.
            "3 0 3", "3 1 4", syn, "1 273 1", syn, "1 273 0", syn, "1 273 1", syn, "1 273 0", syn,
            // The drag, from near the top left to the bottom right pixel.
            "3 0 10", "3 1 20", syn, "1 272 1", syn, "3 0 1279", "3 1 799", syn, "1 272 0", syn,
            // The scroll at the top left, 2 steps left and 3 down.
            "3 0 0", "3 1 0", syn, "2 6 -2", "2 8 -3", syn,
            // The scroll near it, 4 steps right and 1 up.
            "3 0 1", "3 1 1", syn, "2 6 4", "2 8 1", syn,
        ],
        "{events}"
    );
    assert_eq!(events.lines().count(), 90, "{events}");
}

/// What a tool that sends input says when the screen settled, and when it
/// didn't.
const SETTLED: &str = "Done. The screen settled.";
const UNSETTLED: &str = "Done. The screen was still changing when the time limit passed.";

// spec(OS): **Settled results.** An action returns once the screen has stopped changing, which is when the compositor has drawn nothing new for 250 milliseconds.
// spec(OS): If the screen is still changing 3 seconds after the action sent its last input, as with a video or a spinner, the action returns anyway and says so.
// spec(OS): Every tool that sends input or changes a window waits this way, the pixel-level tools too, and each step of a batch waits before the next one starts.
#[test]
fn a_pixel_tool_returns_once_the_screen_settles_or_at_the_limit_and_says_which() {
    let (status, stdout, stderr) = boot(true, "settle", &[], &[]);
    let (answers, rest) = frames(&stdout, "answer");
    let (times, rest) = frames(rest, "times");
    assert_eq!(
        (status, answers.len(), times.len(), rest),
        (Some(0), 3, 1, &b""[..]),
        "{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
    let results: Vec<Value> = answers.into_iter().map(result).collect();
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

/// A rectangle's x, y, width, and height, and its color.
type Filled = (u32, u32, u32, u32, [u8; 3]);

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

// spec(OS): The `desktop` tier starts lazily: when a program in the guest first opens the display, on the first computer-use call, or when a window opens with `--gui`.
#[test]
fn a_screenshot_as_the_first_computer_use_call_starts_the_compositor() {
    let compositor = desktop::compositor(COMPOSITOR);
    let files: Vec<Entry> = compositor.iter().map(desktop::File::entry).collect();
    let (status, stdout, stderr) = boot(true, "screenshot", &files, &[]);
    let (before, rest) = frames(&stdout, "compositors");
    let (answers, rest) = frames(rest, "answer");
    let (after, rest) = frames(rest, "compositors");
    assert_eq!(
        (status, answers.len(), rest),
        (Some(0), 1, &b""[..]),
        "{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
    // Nothing ran the compositor until the screenshot, which is the whole
    // screen, and it runs once the screenshot returns.
    assert_eq!(before, [&b"0"[..]], "{stderr}");
    let result = result(answers[0]);
    assert_eq!(result.get("isError"), None, "{result:?}");
    let png = STANDARD
        .decode(text(&result, &["content", "0", "data"]))
        .unwrap();
    let (_, width, height) = decoded(&png);
    assert_eq!((width, height), (WIDTH, HEIGHT));
    assert_eq!(after, [&b"1"[..]], "{stderr}");
}

// spec(OS): | `windows` | none | Lists the windows, each with its ID, title, app ID, position, size, and whether it has the keyboard |
// spec(OS): | `capture` | `window` | Returns the window as a PNG |
// spec(OS): `windows` returns a JSON array, with an object for each window, whose fields are `id`, `title`, `app_id`, `x`, `y`, `width`, `height`, and `focused`.
// spec(OS): `capture` draws the window from its own pixels, so a window under another comes back whole.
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
    let (status, stdout, stderr) = boot(true, "windows", &files, &[]);
    let (answers, rest) = frames(&stdout, "answer");
    assert_eq!(
        (status, answers.len(), rest),
        (Some(0), 5, &b""[..]),
        "{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
    let results: Vec<Value> = answers.into_iter().map(result).collect();
    // The first call started the compositor, which had no window yet. Each
    // answer is only what is there, with no word of the screen settling.
    assert_eq!(listed(&results[0]), Vec::<String>::new());

    // Each window, with the second over the first, and with the keyboard.
    assert_eq!(
        listed(&results[1]),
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
        assert_eq!(
            first_difference_in(&pixels, &expected, width),
            None,
            "the first pixel that differs, as x and y"
        );
    }

    // A window that isn't there is a tool error that says so.
    assert_eq!(at(&results[4], &["isError"]), &Value::Bool(true));
    assert_eq!(
        text(&results[4], &["content", "0", "text"]),
        "no window has the ID 99"
    );
}

/// The fields of each window that `result`, an answer to `windows`, lists,
/// as one line each.
fn listed(result: &Value) -> Vec<String> {
    assert_eq!(result.get("isError"), None, "{result:?}");
    let windows = json::parse(text(result, &["content", "0", "text"])).unwrap();
    (windows.as_array().unwrap().iter())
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
        .collect()
}

// spec(OS): | `launch` | `command`, a program and its arguments | Starts the program as `agent`, with no shell, and returns the ID of the first window it opens, or says that none opened within 10 seconds |
// spec(OS): | `focus` | `window` | Raises the window and gives it the keyboard |
// spec(OS): | `move` | `window`, `x`, and `y`, and optionally `width` and `height` together | Moves the window, and resizes it when given a size |
// spec(OS): | `close` | `window` | Asks the window to close, as its own close button would |
// spec(OS): Every tool that sends input or changes a window waits this way, the pixel-level tools too, and each step of a batch waits before the next one starts.
// spec(OS): `launch` runs the program in a process group of its own, with the harness's environment and working directory, as `ap exec` runs a command, with an empty input, and its output goes nowhere.
// spec(OS): A program that `launch` starts has `AT_SPI_BUS_ADDRESS` in its environment too, which names the compositor's accessibility bus, and `ACCESSIBILITY_ENABLED` set to `1`.
// spec(OS): The first window that a process in that group opens is the program's, and `launch` waits 10 seconds at most for it.
// spec(OS): `launch` stops waiting once the program, and every process in its group, has ended, and says that the program ended, with the status that `ap exec` would exit with.
// spec(OS): A window stays wholly on the screen, so one that is moved or grows where it wouldn't fit goes as far left and up as it must.
#[test]
fn a_program_in_the_guest_launches_focuses_moves_and_closes_windows_through_the_built_in_server() {
    let compositor = desktop::compositor(COMPOSITOR);
    let client = fs::read(guest_binary::build("window-client")).unwrap();
    let mut files: Vec<Entry> = compositor.iter().map(desktop::File::entry).collect();
    files.push(Entry::File {
        path: "window-client",
        mode: 0o755,
        contents: &client,
    });
    let (status, stdout, stderr) = boot(true, "launch", &files, &[]);
    let (first, rest) = frames(&stdout, "answer");
    let (launched, rest) = frames(rest, "launched");
    let (answers, rest) = frames(rest, "answer");
    let (took, rest) = frames(rest, "took");
    assert_eq!(
        (
            status,
            first.len(),
            launched.len(),
            answers.len(),
            took.len(),
            rest
        ),
        (Some(0), 1, 1, 14, 1, &b""[..]),
        "{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
    let results: Vec<Value> = first.into_iter().chain(answers).map(result).collect();
    let said = |result: &Value| -> (String, bool) {
        let failed = result.get("isError") == Some(&Value::Bool(true));
        (text(result, &["content", "0", "text"]).to_owned(), failed)
    };
    let done = |text: &str| (text.to_owned(), false);
    let failed = |text: &str| (text.to_owned(), true);

    // The program runs as `agent`, the init's child, in a group of its own,
    // with the harness's environment, and the accessibility bus's, and its
    // directory, and nothing to read or write. Its title is its argument as
    // it was given, which no shell split.
    assert_eq!(
        said(&results[0]),
        done("Opened window 1. The screen settled.")
    );
    assert_eq!(
        String::from_utf8_lossy(launched[0]),
        "uid 1000 ppid 1 group own directory same environment \
         +ACCESSIBILITY_ENABLED=1 +AT_SPI_BUS_ADDRESS=unix:path=/run/user/1000/at-spi-bus \
         input /dev/null output /dev/null error /dev/null"
    );
    assert_eq!(
        listed(&results[1]),
        ["1 a b; c window-client 0 0 640 200 true"]
    );

    // A program that isn't there ends at once, with the status that `ap
    // exec` gives it, and `launch` says so well before the time limit.
    assert_eq!(
        said(&results[2]),
        failed("\"/absent\" ended with status 127")
    );
    let took = Duration::from_millis(String::from_utf8_lossy(took[0]).parse().unwrap());
    assert!(took < LAUNCH_WAIT, "{took:?}");

    // A program that ended, but left one in its group that opens no window,
    // is a tool error once the time limit passes.
    assert_eq!(
        said(&results[3]),
        failed("no window opened within 10 seconds")
    );

    // A program that ended, and left one in its group to open its window,
    // gets that window. The second window opens over the first, and takes
    // the keyboard, and focus gives it back.
    assert_eq!(
        said(&results[4]),
        done("Opened window 2. The screen settled.")
    );
    assert_eq!(said(&results[5]), done(SETTLED));
    assert_eq!(
        listed(&results[6]),
        [
            "1 a b; c window-client 0 0 640 200 true",
            "2 inverted window-client 0 0 300 500 false",
        ]
    );

    // Each move keeps the window wholly on the screen, and the second takes
    // the size it was given.
    assert_eq!(said(&results[7]), done(SETTLED));
    assert_eq!(said(&results[8]), done(SETTLED));
    assert_eq!(
        listed(&results[9]),
        [
            "1 a b; c window-client 640 600 640 200 true",
            "2 inverted window-client 1080 700 200 100 false",
        ]
    );

    // The client closes its window when it is asked to.
    assert_eq!(said(&results[10]), done(SETTLED));
    assert_eq!(
        listed(&results[11]),
        ["1 a b; c window-client 640 600 640 200 true"]
    );

    // Each fails for a window that isn't there.
    for result in &results[12..] {
        assert_eq!(said(result), failed("no window has the ID 99"));
    }
}

// spec(OS): **Compositor.** The desktop runs our own Wayland compositor, built on Smithay, with XWayland for X11 apps.
// spec(OS): The `desktop` tier starts lazily: when a program in the guest first opens the display, on the first computer-use call, or when a window opens with `--gui`.
// spec(OS): An X11 window's app ID is its class, and its title and class each end before their first NUL.
// spec(OS): A window's app is told that the window is active while the window or one of its menus has the keyboard, and at no other time.
// spec(OS): When the window that has the keyboard closes, or its app hides it, the window that its app says it belongs to is raised and gets the keyboard, or else the topmost window left gets it.
#[test]
fn an_x11_app_that_connects_first_starts_the_desktop_and_opens_its_window() {
    let compositor = desktop::compositor(COMPOSITOR);
    let client = fs::read(guest_binary::build("x11-client")).unwrap();
    let mut files: Vec<Entry> = compositor.iter().map(desktop::File::entry).collect();
    files.push(Entry::File {
        path: "x11-client",
        mode: 0o755,
        contents: &client,
    });
    let (status, stdout, stderr) = boot(true, "x11", &files, &[]);
    let printed = String::from_utf8_lossy(&stdout);
    let (answers, rest) = frames(&stdout, "answer");
    let (x11, rest) = frames(rest, "x11");
    assert_eq!(
        (status, answers.len(), x11.len(), rest),
        (Some(0), 7, 1, &b""[..]),
        "{printed}\n{stderr}"
    );
    let results: Vec<Value> = answers.into_iter().map(result).collect();

    // The client's own connection started the desktop, and its window
    // opens as a Wayland window does, and the tools see it, with its class
    // as its app ID. `launch` finds a second though the client doesn't name
    // its process.
    assert_eq!(
        listed(&results[0]),
        ["1 x11-client x11-client 0 0 300 200 true"]
    );
    assert_eq!(
        text(&results[1], &["content", "0", "text"]),
        "Opened window 2. The screen settled.",
        "{stderr}"
    );
    assert_eq!(
        listed(&results[2]),
        [
            "1 x11-client x11-client 0 0 300 200 false",
            "2 x11-client x11-client 0 0 300 200 true",
        ]
    );

    // The first window got `a` once the second hid, and `b` once the third,
    // which was transient for it, closed, though the second was over it. That
    // raised the first, so it got the click where both are. The probe checks
    // that the hidden window was active no more.
    for result in [&results[3], &results[4], &results[6]] {
        assert_eq!(text(result, &["content", "0", "text"]), SETTLED);
    }
    assert_eq!(
        listed(&results[5]),
        [
            "1 x11-client x11-client 0 0 300 200 true",
            "3 x11-client x11-client 0 0 300 200 false",
        ]
    );
    assert_eq!(
        String::from_utf8_lossy(x11[0]),
        "key 30 1 a\nkey 30 0 a\nkey 48 1 b\nkey 48 0 b\nclick 10 10\n",
        "{stderr}"
    );
}

// spec(OS): **Compositor.** The desktop runs our own Wayland compositor, built on Smithay, with XWayland for X11 apps.
// spec(OS): | `key` | `keys`, key names joined by `+`, such as `ctrl+l` or `Return` | Presses the keys in order, and releases them in reverse order. `ctrl`, `alt`, `shift`, and `super` name the modifiers, and every other key name is an XKB keysym name |
// spec(OS): | `type` | `text` | Types the text |
// spec(OS): When `key` or `type` presses keys for a keysym, those keys give it in the desktop's keyboard layout, alone or with Shift, AltGr, or both held, and a keysym that no key gives that way is refused.
// spec(OS): `type` is the exception, because it types any text: the compositor in the guest, and not the virtual keyboard, types a text with a character that isn't printable ASCII, a newline, or a tab, or that the layout has no keys for.
// spec(OS): The compositor also types a text that would take more than 15 key presses, counting each press of Shift or AltGr, because the guest can lose virtual keys that come faster than the compositor reads them.
// spec(OS): An X11 app that reads a text's keys late, but before the next input or change of layout, still gets each character of a text with at most 96 different characters, besides spaces, tabs, and newlines.
// spec(OS): | `focus` | `window` | Raises the window and gives it the keyboard |
// spec(OS): A window's app is told that the window is active while the window or one of its menus has the keyboard, and at no other time.
#[test]
fn keys_reach_an_x11_window_and_focus_moves_them_between_it_and_a_wayland_one() {
    let compositor = desktop::compositor(COMPOSITOR);
    let x11 = fs::read(guest_binary::build("x11-client")).unwrap();
    let wayland = fs::read(guest_binary::build("window-client")).unwrap();
    let mut files: Vec<Entry> = compositor.iter().map(desktop::File::entry).collect();
    for (path, contents) in [("x11-client", &x11), ("window-client", &wayland)] {
        files.push(Entry::File {
            path,
            mode: 0o755,
            contents,
        });
    }
    let (status, stdout, stderr) = boot(true, "x11-keys", &files, &[]);
    let (answers, rest) = frames(&stdout, "answer");
    let (x11, rest) = frames(rest, "x11");
    let (wayland, rest) = frames(rest, "wayland");
    assert_eq!(
        (status, answers.len(), x11.len(), wayland.len(), rest),
        (Some(0), 16, 1, 1, &b""[..]),
        "{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
    let results: Vec<Value> = answers.into_iter().map(result).collect();
    let lines = |printed: &[u8]| -> Vec<String> {
        (String::from_utf8_lossy(printed).lines())
            .map(str::to_owned)
            .collect()
    };

    // Each call but `windows` settled. Focus gave the X11 window the
    // keyboard back from the Wayland window, which had taken it as it
    // opened.
    for result in results[..5].iter().chain(&results[6..]) {
        assert_eq!(result.get("isError"), None, "{result:?}");
        assert_eq!(text(result, &["content", "0", "text"]), SETTLED);
    }
    assert_eq!(
        listed(&results[5]),
        [
            "1 x11-client x11-client 700 300 300 200 true",
            "2 pattern window-client 0 0 640 200 false",
        ]
    );

    // The X11 window got `a` and `b` as it opened with the keyboard, and
    // `Grüße`, 96 more characters, and `x` once focus gave the keyboard back
    // to it, though the pointer wasn't over it yet, so only X's input focus
    // sent them there. The compositor gave a text's letters keys from `1`
    // on, and `x` has its own again. Last, focus gave it the keyboard once
    // more, for the long text.
    let x11 = lines(x11[0]);
    let (before, rest) = x11.split_at(14);
    let x = (rest.iter().position(|line| line == "key 45 1 x"))
        .unwrap_or_else(|| panic!("{rest:?}\n{stderr}"));
    let (many, after) = rest.split_at(x);
    let (x, after) = after.split_at(2);
    let (click, long) = after.split_last().unwrap();
    assert_eq!(
        before,
        [
            "key 30 1 a",
            "key 30 0 a",
            "key 48 1 b",
            "key 48 0 b",
            "key 2 1 G",
            "key 2 0 G",
            "key 3 1 r",
            "key 3 0 r",
            "key 4 1 ü",
            "key 4 0 ü",
            "key 5 1 ß",
            "key 5 0 ß",
            "key 6 1 e",
            "key 6 0 e",
        ],
        "{stderr}"
    );
    assert_eq!(
        (x, click.as_str()),
        (
            &["key 45 1 x", "key 45 0 x"].map(str::to_owned)[..],
            "click 10 10"
        ),
        "{stderr}"
    );
    // The characters of the keys pressed, but for Shift's.
    let pressed = |lines: &[String]| -> String {
        (lines.iter())
            .filter_map(|line| line.strip_prefix("key ")?.split_once(" 1 "))
            .filter(|(code, _)| *code != "42")
            .map(|(_, character)| character)
            .collect()
    };
    // The client read none of the 96 until the call had pressed the last
    // one's key and settled, and still got each character, those that Shift
    // gives too.
    let typed: String = ('®'..='ÿ').chain('a'..='n').chain(['®']).collect();
    assert_eq!(pressed(many), typed, "{stderr}");
    // It got each character of a text that is far longer than what the
    // guest's kernel keeps of the virtual keyboard's events.
    let typed: String = (' '..='~').collect();
    assert_eq!(pressed(long), typed.repeat(3), "{stderr}");
    // The Wayland window got `w` as it opened with the keyboard, and
    // `Grüße` and `y` once focus gave the keyboard back to it, and no key
    // while the X11 window had it, but each keymap, as every client does. It
    // was active only while it had the keyboard, and the probe checks that
    // of the X11 window.
    assert_eq!(
        lines(wayland[0]),
        [
            "key 17 1 w",
            "key 17 0 w",
            "inactive",
            "keymap ?",
            "keymap ?",
            "keymap English (US)",
            "active",
            "keymap ?",
            "key 2 1 G",
            "key 2 0 G",
            "key 3 1 r",
            "key 3 0 r",
            "key 4 1 ü",
            "key 4 0 ü",
            "key 5 1 ß",
            "key 5 0 ß",
            "key 6 1 e",
            "key 6 0 e",
            "keymap English (US)",
            "key 21 1 y",
            "key 21 0 y",
            "inactive",
            "keymap ?",
            "active",
            "button 272 1 at 10 10",
            "button 272 0 at 10 10",
        ]
    );
}

// spec(OS): A window's popups, such as its menus and tooltips, show over it, where its app puts them.
// spec(OS): As an X11 app moves or restacks its menus and tooltips, they move and restack on the screen.
// spec(OS): A click on an X11 app's menu or tooltip leaves the keyboard where it was.
// spec(OS): A capture holds the window's popups too, as far as they lie over the window.
// spec(OS): An X11 app's menu or tooltip is a popup of the window that the app makes it transient for, directly or through other open menus.
// spec(OS): When the app names no window that is open, it is a popup of each window that the app opened on the same connection to X.
// spec(OS): | `focus` | `window` | Raises the window and gives it the keyboard |
#[test]
fn an_x11_app_s_menus_show_and_are_captured_where_it_has_them_and_clicks_reach_what_focus_raised() {
    let compositor = desktop::compositor(COMPOSITOR);
    let client = fs::read(guest_binary::build("x11-client")).unwrap();
    let mut files: Vec<Entry> = compositor.iter().map(desktop::File::entry).collect();
    files.push(Entry::File {
        path: "x11-client",
        mode: 0o755,
        contents: &client,
    });
    let (status, stdout, stderr) = boot(true, "x11-menu", &files, &[]);
    let (answers, rest) = frames(&stdout, "answer");
    let (x11, rest) = frames(rest, "x11");
    assert_eq!(
        (status, answers.len(), x11.len(), rest),
        (Some(0), 16, 1, &b""[..]),
        "{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
    let results: Vec<Value> = answers.into_iter().map(result).collect();

    // The image is `width` by `height`, and shows the rectangles in
    // `expected`, bottom first, each as far as it lies in the image.
    let shows = |result: &Value, width: u32, height: u32, expected: &[Filled]| {
        let png = STANDARD
            .decode(text(result, &["content", "0", "data"]))
            .unwrap();
        let (pixels, seen_width, seen_height) = decoded(&png);
        assert_eq!((seen_width, seen_height), (width, height));
        let mut drawn = vec![0; (width * height * 3) as usize];
        for &(x, y, across, down, color) in expected {
            for row in y..(y + down).min(height) {
                let ends = [x, x + across].map(|x| ((row * width + x.min(width)) * 3) as usize);
                for pixel in drawn[ends[0]..ends[1]].chunks_mut(3) {
                    pixel.copy_from_slice(&color);
                }
            }
        }
        assert_eq!(
            first_difference_in(&pixels, &drawn, width),
            None,
            "the first pixel that differs, as x and y, with {expected:?}\n{stderr}"
        );
    };
    let window = (0, 0, 300, 200, [0x33, 0x66, 0xcc]);
    let small = (0, 0, 280, 180, [0x99, 0x33, 0xcc]);
    let first = |x, y| (x, y, 200, 100, [0xcc, 0x66, 0x33]);
    let second = |x, y| (x, y, 200, 100, [0x66, 0xcc, 0x33]);
    let screen = |result: &Value, menus: [Filled; 2]| {
        shows(result, WIDTH, HEIGHT, &[window, menus[0], menus[1]]);
    };

    // The menus, override-redirect windows, show where the client put
    // them, over the client's windows, and partly past them, though focus
    // raised a window after they opened.
    assert_eq!(text(&results[0], &["content", "0", "text"]), SETTLED);
    screen(&results[1], [first(250, 150), second(420, 120)]);

    // The client said of neither menu which window it is for, so a capture
    // of each of its windows holds the part of the first menu that lies over
    // it. A capture of the other client's window, in the same place, holds
    // none.
    shows(&results[2], 300, 200, &[window]);
    shows(&results[3], 300, 200, &[window, first(250, 150)]);
    shows(&results[4], 280, 180, &[small, first(250, 150)]);

    // A click on a menu leaves the keyboard with the client's window, and
    // a menu isn't a window the tools list.
    assert_eq!(text(&results[5], &["content", "0", "text"]), SETTLED);
    assert_eq!(
        listed(&results[6]),
        [
            "1 x11-client x11-client 0 0 300 200 false",
            "2 x11-client x11-client 0 0 300 200 true",
            "3 x11-client x11-client 0 0 280 180 false",
        ]
    );

    // The first menu moved and stayed under the second, and the window
    // shows again where it was. Then the client moved it and raised it over
    // the second at once.
    screen(&results[7], [first(500, 180), second(420, 120)]);
    screen(&results[8], [second(420, 120), first(510, 190)]);

    // Once the first menu is transient for the client's small window, and
    // the second for the first menu, only a capture of that window holds
    // them, as they stack on the screen.
    shows(&results[9], 300, 200, &[window]);
    let expected = [small, first(200, 120), second(230, 140)];
    shows(&results[10], 280, 180, &expected);

    // Once the second is transient for the root window, which isn't one of
    // the client's, a capture of the client's first window holds it again.
    shows(&results[11], 300, 200, &[window, second(220, 160)]);

    // Window 1 opened under the other client's windows, moved 100 to the
    // right and 50 down, and focus raised it over them. X sent the click
    // where the windows and menus overlap to a menu, and the one where only
    // the windows do to window 1, as the screen shows them. Either of the
    // other client's windows would have said `click 110 60`.
    for result in &results[12..] {
        assert_eq!(text(result, &["content", "0", "text"]), SETTLED);
    }
    assert_eq!(String::from_utf8_lossy(x11[0]), "click 10 10\n", "{stderr}");
}

// spec(OS): | `batch` | `steps`, each a tool's name and its arguments | Runs the steps in order as one call, stops at the first that fails, and returns how many ran and the last one's result |
// spec(OS): Every tool that sends input or changes a window waits this way, the pixel-level tools too, and each step of a batch waits before the next one starts.
#[test]
fn a_program_in_the_guest_clicks_and_types_into_a_window_with_one_batch_call() {
    let compositor = desktop::compositor(COMPOSITOR);
    let client = fs::read(guest_binary::build("window-client")).unwrap();
    let mut files: Vec<Entry> = compositor.iter().map(desktop::File::entry).collect();
    files.push(Entry::File {
        path: "window-client",
        mode: 0o755,
        contents: &client,
    });
    let (status, stdout, stderr) = boot(true, "batch", &files, &[]);
    let (answers, rest) = frames(&stdout, "answer");
    let (client, rest) = frames(rest, "client");
    assert_eq!(
        (status, answers.len(), client.len(), rest),
        (Some(0), 2, 1, &b""[..]),
        "{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
    let results: Vec<Value> = answers.into_iter().map(result).collect();
    let said = |result: &Value| -> Vec<String> {
        (at(result, &["content"]).as_array().unwrap().iter())
            .map(|item| text(item, &["text"]).to_owned())
            .collect()
    };

    // The first batch clicked, and stopped where the host refused the
    // pointer's move, so it never typed.
    assert_eq!(at(&results[0], &["isError"]), &Value::Bool(true));
    assert_eq!(
        said(&results[0]),
        [
            "Ran 2 of 3 steps.",
            "(1280, 0) is outside the 1280 by 800 screen"
        ]
    );
    // The second clicked and typed, and the screen settled.
    assert_eq!(results[1].get("isError"), None, "{:?}", results[1]);
    assert_eq!(said(&results[1]), ["Ran 2 of 2 steps.", SETTLED]);

    // The window got each click, and the key only after the second.
    assert_eq!(
        String::from_utf8_lossy(client[0])
            .lines()
            .collect::<Vec<_>>(),
        [
            "button 272 1 at 5 5",
            "button 272 0 at 5 5",
            "button 272 1 at 20 30",
            "button 272 0 at 20 30",
            "key 35 1 h",
            "key 35 0 h",
        ]
    );
}

/// The init's connections to the host stay its own: the harness, a command
/// beside it, and a program that `launch` starts hold none of them, though
/// the init holds a computer-use call's connection as it starts the two.
#[test]
fn no_program_the_init_starts_holds_its_connections_to_the_host() {
    let argv = ["/mcp-probe", "descriptors-of", "exec"];
    let beside = ToGuest::Exec(Exec {
        argv: argv.map(|arg| arg.as_bytes().to_vec()).to_vec(),
        terminal: None,
    });
    let (status, stdout, stderr) = boot(true, "descriptors", &[], &[beside]);
    let said = String::from_utf8_lossy(&stdout);
    assert_eq!(status, Some(0), "{said}\n{stderr}");
    let names: Vec<&str> = (said.lines())
        .map(|line| line.split(' ').next().unwrap())
        .collect();
    assert_eq!(
        names,
        ["beside", "harness", "exec", "launched"],
        "{said}\n{stderr}"
    );
    assert!(!said.contains("=vsock"), "{said}");
}

// spec(ap mcp): The pixel-level tools run one at a time for all of them, so one's pixel-level call waits while another's runs.
#[test]
fn the_drags_of_the_agent_and_of_two_apps_never_overlap() {
    // Each app drags in a column of its own, and the agent in column 1.
    let drag = |x| {
        ToGuest::Tool(Tool::Host(Computer::Drag {
            from: Point { x, y: 1 },
            to: Point { x, y: 2 },
        }))
    };
    let apps: Vec<ToGuest> = [2, 3, 2, 3, 2, 3].map(drag).to_vec();
    let (status, stdout, stderr) = boot(true, "drags", &[], &apps);
    let said = String::from_utf8_lossy(&stdout);
    let printed = stdout.strip_prefix(b"beside\n").unwrap_or_default();
    let (events, rest) = frames(printed, "events");
    assert_eq!(
        (status, events.len(), rest),
        (Some(0), 1, &b""[..]),
        "{said}\n{stderr}"
    );
    // Where the pointer was at each press and release of the left button.
    let (mut at, mut buttons) = ([0, 0], Vec::new());
    for line in std::str::from_utf8(events[0]).unwrap().lines() {
        let event = line.strip_prefix("Agent+ pointer ").unwrap();
        let numbers: Vec<i32> = (event.split(' '))
            .map(|number| number.parse().unwrap())
            .collect();
        match numbers[..] {
            [3, axis, value] => at[axis as usize] = value,
            [1, 272, value] => buttons.push((value, at)),
            _ => {}
        }
    }
    assert_eq!(buttons.len(), 2 * 9, "{said}");
    let mut columns: Vec<i32> = (buttons.chunks(2))
        .map(|drag| {
            let [(1, [x, 1]), (0, [to_x, 2])] = drag[..] else {
                panic!("{drag:?} in {said}");
            };
            assert_eq!(x, to_x, "{said}");
            x
        })
        .collect();
    columns.sort_unstable();
    assert_eq!(columns, [1, 1, 1, 2, 2, 2, 3, 3, 3], "{said}");
}

/// The host answers an app only from a connection that comes from a port
/// below 1024, and Linux gives `agent` none of those.
#[test]
fn the_agent_can_t_take_the_place_of_what_answers_an_app() {
    let (status, stdout, stderr) = boot(true, "pose", &[], &[]);
    let said = String::from_utf8_lossy(&stdout);
    assert_eq!(status, Some(0), "{said}\n{stderr}");
    assert_eq!(said, "reserved PermissionDenied\nother closed\n");
}

/// A run with no desktop, whose init isn't told that `POLICY` allows an
/// agent, offers no tool, so it serves nothing on the server's port.
#[test]
fn a_run_with_no_desktop_serves_nothing_on_the_server_s_port() {
    let (status, stdout, stderr) = boot(false, "absent", &[], &[]);
    let said = String::from_utf8_lossy(&stdout);
    assert_eq!(status, Some(0), "{said}\n{stderr}");
    assert_eq!(said, "absent ConnectionRefused\n", "{stderr}");
}

/// How long `ap build` or `ap run` may take before `timeout` stops it, and
/// the VM it holds with it. A guard against a hang, far past the seconds a
/// run takes.
const RUN_TIMEOUT: Duration = Duration::from_secs(180);

/// A scratch home for the test `test`.
fn scratch(test: &str) -> Scratch {
    let name = format!("desktop-mcp-{test}");
    Scratch::new(
        env!("CARGO_TARGET_TMPDIR"),
        &name,
        os::put_desktop,
        RUN_TIMEOUT,
    )
}

/// The fake harness's prompt: it lists the windows, takes a screenshot, and
/// captures a window that isn't there, on the server named `ap`.
const PROMPT: &str = "call ap windows {}\ncall ap screenshot {}\ncall ap capture {\"window\":99}";

#[test]
fn the_fake_harness_calls_the_built_in_server_from_its_prompt_in_a_desktop_run() {
    let scratch = scratch("caller");
    scratch.build("caller", "AGENT claude:0.0.0\nOS desktop\nNETWORK -\n");
    // The run ends with the harness, which the failed capture stops.
    let run = scratch.ap(&["run", "caller", "-p", PROMPT]);
    let stdout = String::from_utf8(run.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(stdout.starts_with("{\"arguments\":"), "{stdout}");
    // Each call that answered prints a line after the report.
    let called: Vec<(&str, Value)> = (stdout.lines().skip(1))
        .map(|line| {
            let (tool, result) = (line.strip_prefix("called ap "))
                .and_then(|rest| rest.split_once(' '))
                .unwrap_or_else(|| panic!("{line}"));
            let result = json::parse(result).unwrap_or_else(|| panic!("{line}"));
            assert_eq!(result.get("isError"), None, "{line}");
            (tool, result)
        })
        .collect();
    let tools: Vec<&str> = called.iter().map(|(tool, _)| *tool).collect();
    assert_eq!(tools, ["windows", "screenshot"], "{stdout}\n{stderr}");

    // The first call started the desktop, which has no window yet.
    assert_eq!(listed(&called[0].1), Vec::<String>::new());

    // The screenshot is a PNG of the whole screen.
    let screenshot = &called[1].1;
    assert_eq!(text(screenshot, &["content", "0", "type"]), "image");
    assert_eq!(text(screenshot, &["content", "0", "mimeType"]), "image/png");
    let png = STANDARD
        .decode(text(screenshot, &["content", "0", "data"]))
        .unwrap();
    let (_, width, height) = decoded(&png);
    assert_eq!((width, height), (WIDTH, HEIGHT));

    // The tool error fails the step, and the harness says why.
    assert!(
        stderr.contains(
            "fake-harness: the tool capture of the MCP server ap failed: no window has the ID 99"
        ),
        "{stderr}"
    );
}

/// A page with a button, `Go`, that counts its presses in the page's title.
const PAGE: &str = "data:text/html,<title>Ready</title>\
    <button onclick=\"document.title='Pressed%20'+(++n)\">Go</button><script>n=0</script>";

/// What the guest runs with Node.js to call the built-in server: `call`,
/// which calls a tool, `said`, which gives a result's text, `sleep`, and
/// `title`, which gives a window's title once it is `want`, or what it is
/// after 20 seconds, a guard far past the time Chromium takes, and short
/// enough that each wait can fail within the time limit of `ap exec`. A
/// window that isn't there yet has none.
const CALLS: &str = r#"
const call = async (name, args) => {
  const answer = await fetch("http://127.0.0.1:999/mcp", {
    method: "POST",
    headers: { "Content-Type": "application/json", Accept: "application/json, text/event-stream" },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } }),
  });
  return (await answer.json()).result;
};
const said = (result) => (result.isError ? "error " : "") + result.content.map((c) => c.text).join(" | ");
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
const title = async (window, want) => {
  for (let tries = 0; ; tries++) {
    const windows = JSON.parse((await call("windows", {})).content[0].text);
    const now = windows.find((listed) => listed.id === window)?.title;
    if (now === want || tries === 80) return now;
    await sleep(250);
  }
};
"#;

/// What the guest runs after [`CALLS`]: it launches Chromium on the page in
/// its first argument, and prints what `launch` said.
const LAUNCH: &str = r#"
const [page] = process.argv.slice(1);
const launched = await call("launch", { command: ["chromium", page] });
console.log(`launch ${said(launched)}`);
"#;

/// What the guest runs after [`CALLS`] and [`LAUNCH`] on [`PAGE`]: it waits
/// for the button in window 1's UI tree, and presses it with `ui_act`, then
/// with `ui_act` in a batch, and then with a click at the middle of its
/// place. It prints each result, and the window's title after each press.
/// Then it asks for what isn't there.
///
/// The compositor numbers windows from 1, so Chromium's is 1. On a busy
/// machine `launch` may stop waiting before the window opens, so the wait
/// for the button waits for the window too. Its 240 tries take a minute at
/// least, a guard far past the seconds Chromium takes to start and fill its
/// tree.
const BROWSE: &str = r#"
const find = (element, found) =>
  found(element) ? element : element.children.map((child) => find(child, found)).find(Boolean);
const window = 1;
let button, tree;
for (let tries = 0; tries < 240 && !button; tries++) {
  tree = await call("ui_tree", { window });
  if (!tree.isError) button = find(JSON.parse(tree.content[0].text), (e) => e.name === "Go");
  if (!button) await sleep(250);
}
if (!button) throw new Error(`no button: ${said(tree)}`);
const { id, role, actions, x, y, width, height, children } = button;
console.log(`button ${JSON.stringify({ role, actions, placed: [x, y, width, height].every(Number.isInteger), children })}`);
const press = { window, element: id, action: actions[0] };
console.log(`title ${await title(window, "Ready - Chromium")}`);
console.log(`act ${said(await call("ui_act", press))}`);
console.log(`title ${await title(window, "Pressed 1 - Chromium")}`);
const steps = [{ name: "ui_tree", arguments: { window } }, { name: "ui_act", arguments: press }];
console.log(`batch ${said(await call("batch", { steps }))}`);
console.log(`title ${await title(window, "Pressed 2 - Chromium")}`);
const middle = { x: x + Math.floor(width / 2), y: y + Math.floor(height / 2) };
console.log(`click ${said(await call("click", middle))}`);
console.log(`title ${await title(window, "Pressed 3 - Chromium")}`);
console.log(`no window ${said(await call("ui_tree", { window: 99 }))}`);
console.log(`no action ${said(await call("ui_act", { ...press, action: "toss" }))}`);
const stranger = { window, element: "/org/a11y/atspi/accessible/nothing", action: actions[0] };
console.log(`no element ${said(await call("ui_act", stranger))}`);
"#;

/// Runs `script` with Node.js after [`CALLS`] and [`LAUNCH`] on `page`, in a
/// desktop run of an agent named `name`, and returns what it wrote on
/// stdout and stderr, once it succeeded.
fn browse(name: &str, script: &str, page: &str) -> (String, String) {
    let scratch = scratch(name);
    let agentfile = "AGENT claude:0.0.0\nOS desktop\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n";
    scratch.build(name, agentfile);
    let Run {
        process: mut run,
        name,
        ..
    } = Run::start(
        &scratch,
        &mut scratch.command(&["run", name, "-p", "Browse."]),
    );

    let script = format!("{CALLS}{LAUNCH}{script}");
    let node = ["exec", &name, "node", "--input-type=module", "-e"];
    let browsed = scratch.ap(&[&node[..], &[script.as_str(), page]].concat());
    let stdout = String::from_utf8_lossy(&browsed.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&browsed.stderr).into_owned();
    println!("{stdout}{stderr}");
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let _ = run.0.wait();
    assert_eq!(browsed.status.code(), Some(0), "{stdout}{stderr}");
    (stdout, stderr)
}

// spec(OS): | `ui_tree` | `window` | Returns the window's UI tree, each element with its ID, role, name, position, size, and the actions it takes |
// spec(OS): | `ui_act` | `window`, `element`, and `action` | Performs one of the element's actions, such as pressing a button |
// spec(OS): The tree is built from each app's AT-SPI data.
// spec(OS): `ui_tree` returns a JSON object for the window's element, whose fields are `id`, `role`, `name`, `actions`, and `children`, which holds an object of the same kind for each element under it.
// spec(OS): An element with a place on the screen has `x`, `y`, `width`, and `height` too, in the screen's pixels, as `click` takes them.
// spec(OS): Chromium that `launch` starts puts its pages' elements in its tree.
#[test]
fn a_program_in_the_guest_presses_chromium_s_button_by_its_name_in_the_ui_tree() {
    let (stdout, stderr) = browse("browser", BROWSE, PAGE);

    // Each action either settled or says that it didn't.
    let settled = |line: &str, tool: &str| {
        line == format!("{tool} {SETTLED}") || line == format!("{tool} {UNSETTLED}")
    };
    let lines: Vec<&str> = stdout.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines.len(), 12, "{stdout}{stderr}");
    assert!(
        lines[0].starts_with("launch Opened window 1. ")
            || lines[0] == "launch error no window opened within 10 seconds",
        "{stdout}"
    );
    assert_eq!(
        lines[1],
        r#"button {"role":"button","actions":["press","showContextMenu"],"placed":true,"children":[]}"#
    );
    assert_eq!(lines[2], "title Ready - Chromium");
    assert!(settled(lines[3], "act"), "{stdout}");
    assert_eq!(lines[4], "title Pressed 1 - Chromium");
    assert!(settled(lines[5], "batch Ran 2 of 2 steps. |"), "{stdout}");
    assert_eq!(lines[6], "title Pressed 2 - Chromium");
    // The button's place is on the screen, where a click presses it too.
    assert!(settled(lines[7], "click"), "{stdout}");
    assert_eq!(lines[8], "title Pressed 3 - Chromium");
    assert_eq!(lines[9], "no window error no window has the ID 99");
    assert_eq!(
        lines[10],
        "no action error the element takes no action `toss`"
    );
    assert!(
        lines[11].starts_with("no element error the app answered "),
        "{stdout}"
    );
}

/// What the guest runs after [`CALLS`]: it prints the title of the window
/// with the ID in its first argument, once it is its second argument.
const TITLED: &str = r#"
const [window, want] = process.argv.slice(1);
console.log(`title ${await title(Number(window), want)}`);
"#;

#[test]
fn the_fake_harness_presses_chromium_s_button_by_its_name_from_its_prompt() {
    let scratch = scratch("presser");
    // `act` waits for Chromium to start, and then for its button, so it waits
    // 2 minutes, a guard far past the seconds both take. A failed `act` still
    // ends the run within [`RUN_TIMEOUT`].
    let agentfile = "AGENT claude:0.0.0\nOS desktop\nNETWORK -\n\
        ENV FAKE_HARNESS_SLEEP 300\nENV FAKE_HARNESS_WAIT 120\n";
    scratch.build("presser", agentfile);
    // The compositor numbers windows from 1, so Chromium's is 1. Neither the
    // window nor its button is there when the harness starts, so `act` waits
    // for them.
    let Run {
        process: mut run,
        mut stdout,
        name,
        ..
    } = Run::start(
        &scratch,
        &mut scratch.command(&["run", "presser", "-p", "act ap 1 Go press"]),
    );
    // A program beside the harness launches Chromium, so the prompt doesn't
    // depend on whether the window opens before `launch` stops waiting. On a
    // busy machine it may not.
    let node = ["exec", &name, "node", "--input-type=module", "-e"];
    let script = format!("{CALLS}{LAUNCH}");
    let launched = scratch.ap(&[&node[..], &[script.as_str(), PAGE]].concat());
    let launched = String::from_utf8_lossy(&launched.stdout).into_owned()
        + &String::from_utf8_lossy(&launched.stderr);
    let mut acted = String::new();
    stdout.read_line(&mut acted).unwrap();
    // A step that fails ends the run, so this check comes before anything
    // that needs the run.
    let result = (acted.trim_end().strip_prefix("called ap ui_act "))
        .and_then(json::parse)
        .unwrap_or_else(|| panic!("{acted:?}\n{launched}"));
    let said = text(&result, &["content", "0", "text"]);
    assert!([SETTLED, UNSETTLED].contains(&said), "{acted}");

    let script = format!("{CALLS}{TITLED}");
    let titled = scratch.ap(&[&node[..], &[script.as_str(), "1", "Pressed 1 - Chromium"]].concat());
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let _ = run.0.wait();
    // The press changed the page's title, which names the window.
    let stdout = String::from_utf8_lossy(&titled.stdout);
    let stderr = String::from_utf8_lossy(&titled.stderr);
    assert_eq!(stdout, "title Pressed 1 - Chromium\n", "{stderr}");
}

/// A page that is one text field, which puts what it holds in the page's
/// title. Once the field has the keyboard, the title is `Focused`, two
/// frames later, so Chromium has told the compositor of the field first.
const FIELD: &str = "data:text/html,<title>Ready</title>\
    <textarea style=\"position:fixed;inset:0\" oninput=\"document.title=value\" \
    onfocus=\"requestAnimationFrame(()=>requestAnimationFrame(()=>document.title='Focused'))\">\
    </textarea>";

/// What the guest runs after [`CALLS`] and [`LAUNCH`] on [`FIELD`]: it
/// clicks the field, types into it, selects all of that with a shortcut,
/// and types over it. Then it does the same with Caps Lock on, and presses a
/// letter's key and types again, before and after it turns Caps Lock off.
/// Meanwhile it turns the keyboard's Caps Lock LED off once, as the guest's
/// kernel can, which counts that key's presses by itself. It prints the page's
/// title after each. On a busy machine `launch` may stop waiting before the
/// window opens, so the first wait goes on for a minute.
const WRITE: &str = r#"
import { readdirSync, writeFileSync } from "node:fs";
const ready = "Ready - Chromium";
let first;
for (let waits = 0; waits < 3 && first !== ready; waits++) first = await title(1, ready);
console.log(`title ${first}`);
const { x, y, width, height } = JSON.parse((await call("windows", {})).content[0].text)[0];
await call("click", { x: x + Math.floor(width / 2), y: y + Math.floor(height / 2) });
console.log(`title ${await title(1, "Focused - Chromium")}`);
await call("type", { text: "漢字 😀 ok" });
console.log(`title ${await title(1, "漢字 😀 ok - Chromium")}`);
await call("key", { keys: "ctrl+a" });
await call("type", { text: "a👩‍💻" });
console.log(`title ${await title(1, "a👩‍💻 - Chromium")}`);
await call("key", { keys: "Caps_Lock" });
await call("key", { keys: "ctrl+a" });
await call("type", { text: "Hello" });
console.log(`title ${await title(1, "Hello - Chromium")}`);
// Two `struct input_event`s: `EV_LED`, `LED_CAPSL`, and 0, then a report.
const off = Buffer.alloc(48);
off.writeUInt16LE(0x11, 16);
off.writeUInt16LE(1, 18);
for (const name of readdirSync("/dev/input")) writeFileSync(`/dev/input/${name}`, off);
await call("key", { keys: "b" });
console.log(`title ${await title(1, "HelloB - Chromium")}`);
await call("type", { text: "yE" });
console.log(`title ${await title(1, "HelloByE - Chromium")}`);
await call("key", { keys: "Caps_Lock" });
await call("key", { keys: "b" });
console.log(`title ${await title(1, "HelloByEb - Chromium")}`);
await call("type", { text: "yE" });
console.log(`title ${await title(1, "HelloByEbyE - Chromium")}`);
"#;

// spec(OS): `type` is the exception, because it types any text: the compositor in the guest, and not the virtual keyboard, types a text with a character that isn't printable ASCII, a newline, or a tab, or that the layout has no keys for.
// spec(OS): While Caps Lock is on, the compositor types every text, so each letter keeps the case it was given, and Caps Lock stays on.
// spec(OS): `key` presses the same keys whether Caps Lock is on or off, as a person does, so while it is on, a letter that `key` presses comes in the other case.
#[test]
fn chromium_s_text_field_gets_an_emoji_and_with_caps_lock_on_each_letter_as_typed() {
    let (stdout, stderr) = browse("writer", WRITE, FIELD);
    let titles: Vec<&str> = (stdout.lines())
        .filter_map(|line| line.strip_prefix("title "))
        .collect();
    assert_eq!(
        titles,
        [
            "Ready - Chromium",
            "Focused - Chromium",
            "漢字 😀 ok - Chromium",
            "a👩‍💻 - Chromium",
            "Hello - Chromium",
            "HelloB - Chromium",
            "HelloByE - Chromium",
            "HelloByEb - Chromium",
            "HelloByEbyE - Chromium",
        ],
        "{stdout}{stderr}"
    );
}
