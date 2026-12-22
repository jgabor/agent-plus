//! The harness for `t1`'s check of the built-in MCP server, run in the
//! guest by `ap`'s init, as `agent`.
//!
//! With a count of reports as its argument, it draws the screen that
//! `/draw` holds, as `t1::devices::draw` reads it, and opens the keyboard
//! and the pointer. Then it sends each request that `/requests` holds to the
//! server, on a connection of its own, and reads the answer until the
//! server closes it. Meanwhile, it reads events until the devices have made
//! that many reports. `/requests` holds each request as its length in
//! decimal, a newline, and its bytes. The probe prints each answer as
//! `answer `, its length in decimal, a newline, and its bytes, and then the
//! events as `events `, their length, a newline, and a line for each, as
//! `t1::devices::Devices::read` gives them.
//!
//! With `absent` as its argument, it only connects to the server's port,
//! and prints `absent <error kind>`, or `present` if it can.
//!
//! With `screenshot` as its argument, it prints how many processes run the
//! compositor that the kernel command line names, as `compositors`, its
//! length, a newline, and the count. Then it calls `screenshot`, prints the
//! answer as above, and prints how many run it again.
//!
//! With `windows` as its argument, it calls `windows`, which starts the
//! compositor. Then it starts `/window-client` asking for 640 by 200, and
//! once it shows, `/window-client` asking for 300 by 500 with its pattern
//! inverted, which opens over the first. Once that shows too, it calls
//! `windows`, `capture` for windows 1, 2, and 99, and prints each answer as
//! above, with the first `windows`'s first. The clients keep their windows
//! until the machine powers off.
//!
//! With `launch` as its argument, it calls `launch` for `/window-client`
//! asking for 640 by 200, with a title of `a b; c`, and prints the answer
//! as above. Then it prints `launched`, its length, a newline, and a line
//! that says what that process is, as [`launched`] gives it. Then it calls
//! each of these, and prints each answer as above:
//!
//! 1. `windows`.
//! 2. `launch` for `/absent`, which isn't there.
//! 3. `launch` for `/mcp-probe spawn /mcp-probe linger`, which ends, and
//!    leaves a program in its group that opens no window.
//! 4. `launch` for `/mcp-probe spawn /window-client` asking for 300 by 500,
//!    inverted, which ends, and leaves the client to open the window.
//! 5. `focus` for window 1, then `windows`.
//! 6. `move` for window 1 to 1279 and 799, then for window 2 to 1100 and
//!    700 at 200 by 100, then `windows` until window 2 has that size.
//! 7. `close` for window 2, then `windows` until window 2 has gone.
//! 8. `focus`, `move`, and `close` for window 99.
//!
//! Last, it prints `took`, its length, a newline, and how many milliseconds
//! the call for `/absent` took.
//!
//! With `spawn` and a command as its arguments, it starts the command, which
//! stays in its process group, and ends without waiting for it. With
//! `linger` as its argument, it waits until the machine powers off.
//!
//! With `x11` as its argument, it starts `/x11-client` before anything starts
//! the desktop, and waits until the client names its window. Then it lists the
//! windows until the client's shows, calls `launch` for `/x11-client`, then
//! `windows`, and prints each answer as above, the first list's first. Next,
//! it unmaps the second client's window, which has the keyboard, as an app
//! hides one. Once X's input focus is on the first client's window, X says
//! that the unmapped window isn't active, or the probe fails, and it calls
//! `key` for `a`. Once the first client has printed that key, it maps the
//! window again, and once that has X's input focus, calls `launch` for
//! `/x11-client` again. It makes the third window transient for the first,
//! which is under both, and once the compositor has read that, destroys the
//! third. Once X's input focus is on the first, it calls `key` for `b`,
//! `windows`, and `click` at 10 and 10, where all the windows were. It prints
//! those four answers as above, then `x11`, its length, a newline, and what
//! the first client printed after its window's ID, until the click ended it.
//! The other clients keep their windows until the machine powers off.
//!
//! With `x11-keys` as its argument, it calls `windows`, which starts the
//! compositor, and waits until XWayland takes a connection. Then it starts
//! `/x11-client`, and lists the windows until its window, window 1, shows. It
//! calls `move` for window 1 to 700 and 300, and once X's input focus is on
//! that window, `key` for `a`, and `type` for `b`. Then it starts
//! `/window-client` asking for 640 by 200, window 2, and once it shows, calls
//! `type` for `w`, and `focus` for window 1. Once X's input focus is on window
//! 1 again, it calls `windows`, `type` for `Grüße`, `type` for the characters
//! from `®` to `ÿ`, those from `a` to `n`, which makes 96, and `®` again,
//! `type` for `x`, `focus` for window 2, `type` for `Grüße`, `type` for `y`,
//! and `focus` for window 1 again. Once X's input focus is on it, it calls
//! `type` for the printable ASCII characters, three times over, and `click` at
//! 710 and 310, on window 1, then at 10 and 10, on window 2. X says that
//! window 1 is active each time it has X's input focus, and that it isn't each
//! time window 2 has taken the keyboard, or the probe fails. It stops
//! `/x11-client` during each call that presses keys for window 1 but the last,
//! so the client reads the first only once the screen has settled after the
//! last, and then waits until the client has printed them. It prints each
//! answer as above, then `x11`, its length, a newline, and what `/x11-client`
//! printed after its window's ID, until it exited, then `wayland`, its length,
//! a newline, and what `/window-client` printed after it showed, until it
//! closed its stdout.
//!
//! With `x11-menu` as its argument, it calls `windows`, which starts the
//! compositor, and waits until XWayland takes a connection. Then it starts
//! `/x11-client`, whose window, window 1, shows first, and then another, the
//! app that the rest is about, with two windows, the second of 280 by 180,
//! and two menus of 200 by 100, the first at 250 and 150, and the second
//! over it at 420 and 120, and lists the windows until windows 2 and 3 show.
//! It calls `pointer_move` until X has the pointer in the second menu, at a
//! point that only that one covers, and then in the first. Then it calls
//! `focus` for window 2, `screenshot`, `capture` for each window in turn,
//! `click` at 400 and 220, on the first menu, and `windows`. It has the
//! client move the first menu to 500 and 180, under the second, and once X
//! has the pointer in it there, calls `screenshot`. Then it has the client
//! move the first menu to 510 and 190 and raise it, at once, and once X has
//! the pointer in it there, calls `screenshot` again. Next, it makes the
//! first menu transient for window 3, and the second for the first menu, has
//! the client move the first to 200 and 120, and then the second to 230 and
//! 140, over the first, and once X has the pointer in each there, calls
//! `capture` for windows 2 and 3. Then it makes the second menu transient for
//! the root window, has the client move it to 220 and 160, and once X has the
//! pointer in it there, calls `capture` for window 2. Last, it calls `move`
//! for window 1 to 100 and 50, and `focus` for window 1. Once X's input focus
//! is on window 1, it calls `click` at 260 and 170, where the windows and
//! menus overlap, and at 110 and 60, where the windows do. It prints each
//! answer but `pointer_move`'s as above, then `x11`, its length, a newline,
//! and the next line that either client printed. A client that no click
//! reached keeps its windows until the machine powers off.
//!
//! With `batch` as its argument, it starts `/window-client` asking for 640
//! by 200, and once it shows, calls `batch` twice: to click at 5 and 5,
//! move the pointer off the screen, which the host refuses, and type `h`,
//! and then to click at 20 and 30, and type `h`. It prints each answer as
//! above, then `client`, its length, a newline, and what the client printed
//! after it showed, until it closed its stdout.
//!
//! With `settle` as its argument, it calls tools while it draws, and
//! prints each answer as above, then `times`, its length, a newline, and
//! two lines of times, each in nanoseconds from the probe's start:
//!
//! - `once <sent> <redrawn> <flushed> <answered>`: it clicks, and when the
//!   pointer has made the click's three reports, it redraws the screen
//!   once, from `redrawn` until `flushed`.
//! - `endless <sent> <answered> <gap>`: it clicks while it redraws the
//!   screen without end. The gap is the longest time the host could have
//!   seen between two flushes, or between the click and the first, or the
//!   last and the answer. Then it takes a screenshot as it goes on
//!   redrawing.
//!
//! With `descriptors` as its argument, it notes what its own descriptors
//! above 2 are, as [`open_descriptors`] gives them, and keeps redrawing the
//! screen. It clicks at 5 and 5. Once the pointer has made the click's three
//! reports, the init holds the call's connection to the host until the host
//! answers, which it does once the screen settles or the time limit passes.
//! Then the probe calls `launch` for `/mcp-probe descriptors-of launched`,
//! and prints `beside` and a newline, at which the check runs `/mcp-probe
//! descriptors-of exec` beside it. Once both have written to [`FIFO`], it
//! stops redrawing, and waits for both calls' answers. Then it prints
//! `harness` and what it noted, and the two lines from [`FIFO`], sorted,
//! each line ending in a newline.
//!
//! With `drags` as its argument, it opens the keyboard and the pointer, and
//! prints `beside` and a newline, at which the check asks for drags as an
//! app does. Then it calls `drag` 3 times, from 1 and 1 to 1 and 2, and
//! prints the first 36 reports as `events`, as above.
//!
//! With `pose` as its argument, it connects to the port that the init takes
//! the tools of apps from, as [`TOOL_PORT`] says: first from a port that
//! only root may take, and then from any other. It prints `reserved` and
//! the error's kind, then `other` and `closed` if the host took nothing from
//! it, or `open` if it did.
//!
//! With `descriptors-of` and a name as its arguments, it writes the name and
//! what its descriptors above 2 are to [`FIFO`], as one line.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, unused_imports, reason = "only the Linux guest runs this")
)]

use guest::linux::{connect_reserved, connect_to_host, readable_within};
use guest::mcp::PORT;
use guest::protocol::TOOL_PORT;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use t1::devices::{Devices, Display, draw};

/// Where the program that `descriptors` launches, and the command the
/// check runs beside it, each write a line, and the probe reads them.
const FIFO: &str = "/tmp/descriptors";

/// Each request in `requests`, as the module says.
fn requests(mut requests: &[u8]) -> Vec<&[u8]> {
    let mut each = Vec::new();
    while let Some(end) = requests.iter().position(|byte| *byte == b'\n') {
        let length: usize = std::str::from_utf8(&requests[..end])
            .unwrap()
            .parse()
            .unwrap();
        let (request, rest) = requests[end + 1..].split_at(length);
        each.push(request);
        requests = rest;
    }
    each
}

/// Sends `request` on a connection of its own, and returns what the server
/// answers, until it closes the connection.
fn ask(request: &[u8]) -> Vec<u8> {
    let mut server = TcpStream::connect((Ipv4Addr::LOCALHOST, PORT)).unwrap();
    server.write_all(request).unwrap();
    let mut answer = Vec::new();
    server.read_to_end(&mut answer).unwrap();
    answer
}

/// `bytes` after a header of `name`, its length, and a newline.
fn framed(name: &str, bytes: &[u8]) -> Vec<u8> {
    let mut framed = format!("{name} {}\n", bytes.len()).into_bytes();
    framed.extend(bytes);
    framed
}

/// A request to call `tool` with `arguments`, after which the server
/// closes the connection.
fn call(tool: &str, arguments: &str) -> Vec<u8> {
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
    );
    format!(
        "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nConnection: close\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Calls tools while it draws, as the module says, and returns what it
/// prints.
fn settle() -> Vec<u8> {
    let start = Instant::now();
    let since = move |at: Instant| at.duration_since(start).as_nanos();
    let display = Display::open().unwrap();
    display.flush().unwrap();
    let devices = Devices::open().unwrap();
    let click = call("click", r#"{"x":5,"y":5}"#);

    let first = click.clone();
    let asking = thread::spawn(move || {
        let sent = Instant::now();
        let answer = ask(&first);
        (sent, answer, Instant::now())
    });
    devices.read(3).unwrap();
    let redrawn = Instant::now();
    display.flush().unwrap();
    let flushed = Instant::now();
    let (sent, once, answered) = asking.join().unwrap();
    let mut times = format!(
        "once {} {} {} {}\n",
        since(sent),
        since(redrawn),
        since(flushed),
        since(answered)
    );

    let (done, finished) = mpsc::channel();
    let asking = thread::spawn(move || {
        let sent = Instant::now();
        let endless = ask(&click);
        let answered = Instant::now();
        let screenshot = ask(&call("screenshot", "{}"));
        done.send(()).unwrap();
        (sent, endless, answered, screenshot)
    });
    // Each flush, as when it started and when it ended.
    let mut flushes = Vec::new();
    while finished.try_recv().is_err() {
        let began = Instant::now();
        display.flush().unwrap();
        flushes.push((began, Instant::now()));
    }
    let (sent, endless, answered, screenshot) = asking.join().unwrap();
    // The host sees a flush between its start and its end, and sent its
    // answer before the probe read it.
    let mut seen = vec![(sent, sent)];
    seen.extend(flushes.into_iter().filter(|(began, _)| *began < answered));
    seen.push((answered, answered));
    let gap = (seen.windows(2))
        .map(|pair| pair[1].1.duration_since(pair[0].0))
        .max()
        .unwrap_or(Duration::ZERO);
    times += &format!(
        "endless {} {} {}\n",
        since(sent),
        since(answered),
        gap.as_nanos()
    );
    let mut stdout = Vec::new();
    for answer in [once, endless, screenshot] {
        stdout.extend(framed("answer", &answer));
    }
    stdout.extend(framed("times", times.as_bytes()));
    stdout
}

/// Takes a screenshot as the first call, as the module says, and returns
/// what it prints.
fn screenshot() -> Vec<u8> {
    let compositors = || {
        let count = t1::compositors().len();
        framed("compositors", count.to_string().as_bytes())
    };
    let mut stdout = compositors();
    stdout.extend(framed("answer", &ask(&call("screenshot", "{}"))));
    stdout.extend(compositors());
    stdout
}

/// Calls the compositor's tools, as the module says, and returns what it
/// prints.
fn windows() -> Vec<u8> {
    let mut stdout = framed("answer", &ask(&call("windows", "{}")));
    let mut clients = Vec::new();
    for args in [&["640", "200"][..], &["300", "500", "inverted"]] {
        clients.push(window_client(args));
    }
    for (tool, arguments) in [
        ("windows", "{}"),
        ("capture", r#"{"window":1}"#),
        ("capture", r#"{"window":2}"#),
        ("capture", r#"{"window":99}"#),
    ] {
        stdout.extend(framed("answer", &ask(&call(tool, arguments))));
    }
    stdout
}

/// Clicks and types into a window with `batch`, as the module says, and
/// returns what it prints.
fn batch() -> Vec<u8> {
    let (client, mut said) = window_client(&["640", "200"]);
    let mut stdout = Vec::new();
    for steps in [
        concat!(
            r#"[{"name":"click","arguments":{"x":5,"y":5}},"#,
            r#"{"name":"pointer_move","arguments":{"x":1280,"y":0}},"#,
            r#"{"name":"type","arguments":{"text":"h"}}]"#
        ),
        concat!(
            r#"[{"name":"click","arguments":{"x":20,"y":30}},"#,
            r#"{"name":"type","arguments":{"text":"h"}}]"#
        ),
    ] {
        let answer = ask(&call("batch", &format!(r#"{{"steps":{steps}}}"#)));
        stdout.extend(framed("answer", &answer));
    }
    let mut rest = Vec::new();
    said.read_to_end(&mut rest).unwrap();
    // The client stops itself, and keeps its window until the machine
    // powers off, so nothing waits for it.
    drop(client);
    stdout.extend(framed("client", &rest));
    stdout
}

/// Starts an X11 client before anything has started the desktop, as the
/// module says, and returns what it prints.
#[cfg(target_os = "linux")]
fn x11() -> Vec<u8> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
    use x11rb::wrapper::ConnectionExt as _;

    let mut x11 = (Command::new("/x11-client").stdout(Stdio::piped()))
        .spawn()
        .unwrap();
    // The client names its window once X has answered it, which only its
    // own connection can have started.
    let mut said = BufReader::new(x11.stdout.take().unwrap());
    let window = x11_id(&mut said, "window");
    let shown = windows_until(|said| said.contains(r#""title":"x11-client""#));
    let mut stdout = framed("answer", &shown);
    let (display, screen) = x11rb::connect(None).unwrap();
    focused(&display, window);
    for answer in [
        ask(&call("launch", r#"{"command":["/x11-client"]}"#)),
        ask(&call("windows", "{}")),
    ] {
        stdout.extend(framed("answer", &answer));
    }
    // X itself gives the focus to none once the window that has it unmaps,
    // and the compositor to the next window, after all it did for the unmap.
    let other = |not: &[u32]| loop {
        let focus = display.get_input_focus().unwrap().reply().unwrap().focus;
        if focus != x11rb::NONE && !not.contains(&focus) {
            return focus;
        }
    };
    let second = other(&[window]);
    display.unmap_window(second).unwrap().check().unwrap();
    focused(&display, window);
    assert!(!active(&display, second), "the unmapped window is active");
    let mut answers = vec![ask(&call("key", r#"{"keys":"a"}"#))];
    // The focus can reach X before a key does, so the first client has the
    // press and the release before the focus moves.
    let mut heard = String::new();
    for _ in 0..2 {
        assert_ne!(said.read_line(&mut heard).unwrap(), 0);
    }
    // The window manager gives a window back to the root as it handles the
    // unmap, and hears that the window maps again only after that.
    let root = display.setup().roots[screen].root;
    while display.query_tree(second).unwrap().reply().unwrap().parent != root {}
    display.map_window(second).unwrap().check().unwrap();
    focused(&display, second);
    // The second window is over the first, and the third over both.
    ask(&call("launch", r#"{"command":["/x11-client"]}"#));
    let third = other(&[window, second]);
    let (name, kind) = (AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW);
    (display.change_property32(PropMode::REPLACE, third, name, kind, &[window])).unwrap();
    // The compositor asks X for each property as it hears that it changed,
    // in order, so once it has the class, it has what the window is for.
    let (name, class) = (AtomEnum::WM_CLASS, b"third\0third\0");
    (display.change_property8(PropMode::REPLACE, third, name, AtomEnum::STRING, class)).unwrap();
    display.flush().unwrap();
    windows_until(|said| said.contains(r#""app_id":"third""#));
    display.destroy_window(third).unwrap().check().unwrap();
    focused(&display, window);
    answers.push(ask(&call("key", r#"{"keys":"b"}"#)));
    answers.push(ask(&call("windows", "{}")));
    answers.push(ask(&call("click", r#"{"x":10,"y":10}"#)));
    for answer in answers {
        stdout.extend(framed("answer", &answer));
    }
    // The click ends the first client.
    said.read_to_string(&mut heard).unwrap();
    x11.wait().unwrap();
    stdout.extend(framed("x11", heard.as_bytes()));
    stdout
}

/// Sends keys to an X11 window and a Wayland one, and moves the keyboard
/// between them, as the module says, and returns what it prints.
#[cfg(target_os = "linux")]
fn x11_keys() -> Vec<u8> {
    ask(&call("windows", "{}"));
    // XWayland answers a connection once it is ready.
    let (display, _) = x11rb::connect(None).unwrap();
    let mut x11 = (Command::new("/x11-client").stdout(Stdio::piped()))
        .spawn()
        .unwrap();
    let mut keys = BufReader::new(x11.stdout.take().unwrap());
    let window = x11_id(&mut keys, "window");
    windows_until(|said| said.contains(r#""title":"x11-client""#));
    let pid = libc::pid_t::try_from(x11.id()).unwrap();
    let signal = |signal| {
        // SAFETY: this takes no pointer, and the client isn't reaped yet, so
        // the PID is still its own.
        let sent = unsafe { libc::kill(pid, signal) };
        assert_eq!(sent, 0, "{}", std::io::Error::last_os_error());
    };
    // The desktop's keymap comes back before a key, and changes what the
    // keys before it type too, so each call waits until the client has asked
    // X about the last one's keys, a press and a release of each but Shift,
    // unless the call failed.
    let mut printed = String::new();
    let mut typed = |tool: &str, arguments: &str, count: usize| {
        signal(libc::SIGSTOP);
        let mut status = 0;
        // SAFETY: `status` is valid for writes, and checking `WIFSTOPPED`
        // confirms the client stopped and wasn't reaped.
        let stopped = unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED) };
        assert_eq!(stopped, pid, "{}", std::io::Error::last_os_error());
        assert!(libc::WIFSTOPPED(status), "x11-client exited: {status}");
        let answer = ask(&call(tool, arguments));
        signal(libc::SIGCONT);
        if !String::from_utf8_lossy(&answer).contains("isError") {
            let mut left = 2 * count;
            while left > 0 {
                let from = printed.len();
                assert_ne!(keys.read_line(&mut printed).unwrap(), 0);
                left -= usize::from(!printed[from..].starts_with("key 42 "));
            }
        }
        answer
    };
    let many: String = ('®'..='ÿ').chain('a'..='n').chain(['®']).collect();
    let ascii: String = (' '..='~').collect();
    let long = ascii.repeat(3).replace('\\', r"\\").replace('"', r#"\""#);
    let mut stdout = Vec::new();
    for answer in [
        ask(&call("move", r#"{"window":1,"x":700,"y":300}"#)),
        {
            focused(&display, window);
            typed("key", r#"{"keys":"a"}"#, 1)
        },
        typed("type", r#"{"text":"b"}"#, 1),
    ] {
        stdout.extend(framed("answer", &answer));
    }
    let (wayland, mut said) = window_client(&["640", "200"]);
    unfocused(&display, window);
    for answer in [
        ask(&call("type", r#"{"text":"w"}"#)),
        ask(&call("focus", r#"{"window":1}"#)),
        {
            focused(&display, window);
            ask(&call("windows", "{}"))
        },
        typed("type", r#"{"text":"Grüße"}"#, 5),
        typed("type", &format!(r#"{{"text":"{many}"}}"#), 97),
        typed("type", r#"{"text":"x"}"#, 1),
        ask(&call("focus", r#"{"window":2}"#)),
        {
            unfocused(&display, window);
            ask(&call("type", r#"{"text":"Grüße"}"#))
        },
        ask(&call("type", r#"{"text":"y"}"#)),
        ask(&call("focus", r#"{"window":1}"#)),
        {
            // No key comes after these, so the client can read them at its
            // own pace, and one that is lost leaves the probe no wait.
            focused(&display, window);
            ask(&call("type", &format!(r#"{{"text":"{long}"}}"#)))
        },
        ask(&call("click", r#"{"x":710,"y":310}"#)),
        ask(&call("click", r#"{"x":10,"y":10}"#)),
    ] {
        stdout.extend(framed("answer", &answer));
    }
    keys.read_to_string(&mut printed).unwrap();
    x11.wait().unwrap();
    stdout.extend(framed("x11", printed.as_bytes()));
    let mut rest = Vec::new();
    said.read_to_end(&mut rest).unwrap();
    // The Wayland client stops itself, and keeps its window until the
    // machine powers off, so nothing waits for it.
    drop(wayland);
    stdout.extend(framed("wayland", &rest));
    stdout
}

/// Opens X11 windows with two menus over them, captures each, clicks a menu,
/// has the menus moved and raised, and clicks a menu and the first window
/// once focus has raised it, as the module says, and returns what it prints.
#[cfg(target_os = "linux")]
fn x11_menu() -> Vec<u8> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{
        AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, PropMode,
    };
    use x11rb::wrapper::ConnectionExt as _;

    ask(&call("windows", "{}"));
    // XWayland answers a connection once it is ready.
    let (display, screen) = x11rb::connect(None).unwrap();
    let root = display.setup().roots[screen].root;
    let shown = |count: usize| {
        windows_until(|said| said.matches(r#""title":"x11-client""#).count() == count);
    };
    let (said, stdout_of_both) = io::pipe().unwrap();
    let mut said = BufReader::new(said);
    let client = |args: &[&str]| {
        (Command::new("/x11-client").args(args))
            .stdout(stdout_of_both.try_clone().unwrap())
            .spawn()
            .unwrap()
    };
    let other = client(&[]);
    let other_window = x11_id(&mut said, "window");
    shown(1);
    focused(&display, other_window);
    let x11 = client(&[
        "250", "150", "200", "100", "420", "120", "200", "100", "280", "180",
    ]);
    // Only the clients hold the pipe now, so a read ends if both do.
    drop(stdout_of_both);
    let [_, window] = [(); 2].map(|()| x11_id(&mut said, "window"));
    let [first, second] = [(); 2].map(|()| x11_id(&mut said, "menu"));
    shown(3);
    // So the last wait for the focus sees no focus from before this.
    unfocused(&display, other_window);
    // X has the pointer in a menu only once the compositor gives the menu's
    // surface the pointer, which takes a buffer the compositor has, and
    // XWayland hears of it only after the compositor draws what it has.
    // Until then X has the pointer at the last point it heard of, which may
    // be in the menu too, so the point counts as well. X finds the menu
    // under the point by its own places and stack, which change before the
    // compositor's. So no surface may cover the points, `x` and `y` and the
    // one beside it, until the compositor has the menu where X does.
    let pointed = |menu: u32, x: i16, y: i16| {
        for x in [x, x + 1].into_iter().cycle() {
            ask(&call("pointer_move", &format!(r#"{{"x":{x},"y":{y}}}"#)));
            let pointer = display.query_pointer(root).unwrap().reply().unwrap();
            if (pointer.child, pointer.root_x, pointer.root_y) == (menu, x, y) {
                break;
            }
        }
    };
    // With no event mask, a client message goes to the window's own client.
    let moved = |menu: u32, x: u32, y: u32, raise: bool| {
        let data = [x, y, raise.into(), 0, 0];
        let message = ClientMessageEvent::new(32, menu, AtomEnum::POINT, data);
        (display.send_event(false, menu, EventMask::NO_EVENT, message)).unwrap();
        display.flush().unwrap();
    };
    let transient = |menu: u32, window: u32| {
        let (name, kind) = (AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW);
        (display.change_property32(PropMode::REPLACE, menu, name, kind, &[window])).unwrap();
    };
    let capture = |window: u32| ask(&call("capture", &format!(r#"{{"window":{window}}}"#)));
    pointed(second, 500, 130);
    pointed(first, 400, 220);
    let mut stdout = Vec::new();
    for answer in [
        ask(&call("focus", r#"{"window":2}"#)),
        ask(&call("screenshot", "{}")),
        capture(1),
        capture(2),
        capture(3),
        ask(&call("click", r#"{"x":400,"y":220}"#)),
        ask(&call("windows", "{}")),
        {
            moved(first, 500, 180, false);
            pointed(first, 640, 260);
            ask(&call("screenshot", "{}"))
        },
        {
            // X tells of both in one event, so the compositor that has
            // moved the menu has raised it too.
            moved(first, 510, 190, true);
            pointed(first, 650, 285);
            ask(&call("screenshot", "{}"))
        },
        {
            // X tells of what each menu is for before it tells of the
            // moves, so the compositor that has moved them has heard both.
            transient(first, window);
            transient(second, first);
            moved(first, 200, 120, false);
            pointed(first, 390, 130);
            moved(second, 230, 140, true);
            pointed(second, 420, 230);
            capture(2)
        },
        capture(3),
        {
            transient(second, root);
            moved(second, 220, 160, false);
            pointed(second, 410, 250);
            capture(2)
        },
        ask(&call("move", r#"{"window":1,"x":100,"y":50}"#)),
        ask(&call("focus", r#"{"window":1}"#)),
        {
            // The compositor restacks X's windows before it gives X's input
            // focus, on one connection, so X has done both.
            focused(&display, other_window);
            ask(&call("click", r#"{"x":260,"y":170}"#))
        },
        ask(&call("click", r#"{"x":110,"y":60}"#)),
    ] {
        stdout.extend(framed("answer", &answer));
    }
    let mut clicked = String::new();
    said.read_line(&mut clicked).unwrap();
    stdout.extend(framed("x11", clicked.as_bytes()));
    // A client that no click reached keeps its windows until the machine
    // powers off, so nothing waits for either.
    drop((other, x11));
    stdout
}

/// Waits until X's input focus is on `window`, and checks that X says the
/// window is active. The compositor gives it the focus on its own connection
/// to X, and keys and clicks on XWayland's to the compositor, so what should
/// reach `window` waits for this. The compositor changes which window is
/// active first, on the connection that moves the focus, so X has done both.
#[cfg(target_os = "linux")]
fn focused(display: &impl x11rb::protocol::xproto::ConnectionExt, window: u32) {
    while display.get_input_focus().unwrap().reply().unwrap().focus != window {}
    assert!(active(display, window), "{window} has the focus, inactive");
}

/// Waits until X's input focus isn't on `window`, and checks that X says the
/// window isn't active, as [`focused`] does.
#[cfg(target_os = "linux")]
fn unfocused(display: &impl x11rb::protocol::xproto::ConnectionExt, window: u32) {
    while display.get_input_focus().unwrap().reply().unwrap().focus == window {}
    assert!(!active(display, window), "{window} is active, unfocused");
}

/// Whether X says that `window` is active, in its `_NET_WM_STATE`.
#[cfg(target_os = "linux")]
fn active(display: &impl x11rb::protocol::xproto::ConnectionExt, window: u32) -> bool {
    use x11rb::protocol::xproto::AtomEnum;

    let [state, focused] = [&b"_NET_WM_STATE"[..], b"_NET_WM_STATE_FOCUSED"]
        .map(|name| (display.intern_atom(false, name).unwrap().reply().unwrap()).atom);
    let states = (display.get_property(false, window, state, AtomEnum::ATOM, 0, u32::MAX))
        .unwrap()
        .reply()
        .unwrap();
    // A window that never was active has no such property.
    states
        .value32()
        .is_some_and(|mut atoms| atoms.any(|atom| atom == focused))
}

/// The X11 window ID on the next line that `/x11-client` prints, which
/// names it `name`.
fn x11_id(said: &mut impl BufRead, name: &str) -> u32 {
    let mut line = String::new();
    said.read_line(&mut line).unwrap();
    (line.strip_prefix(name))
        .and_then(|rest| rest.strip_prefix(' '))
        .and_then(|id| id.trim_end().parse().ok())
        .unwrap_or_else(|| panic!("{line:?}"))
}

/// Starts `/window-client` with `args`, which begin with the width and the
/// height it asks for, and waits until it shows. Returns the client, and
/// its stdout after `shown`.
fn window_client(args: &[&str]) -> (Child, BufReader<ChildStdout>) {
    let mut client = Command::new("/window-client")
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(client.stdout.take().unwrap());
    let mut shown = String::new();
    said.read_line(&mut shown).unwrap();
    assert_eq!(shown, format!("shown {} {}\n", args[0], args[1]));
    (client, said)
}

/// Lists the windows until `until` holds for what the answer says, with
/// the JSON's escapes taken out, and returns that answer.
fn windows_until(until: impl Fn(&str) -> bool) -> Vec<u8> {
    loop {
        let answer = ask(&call("windows", "{}"));
        if until(&String::from_utf8_lossy(&answer).replace('\\', "")) {
            return answer;
        }
    }
}

/// Calls the window tools on windows that `launch` opens, as the module
/// says, and returns what it prints.
fn launch() -> Vec<u8> {
    let titled = ["/window-client", "640", "200", "a b; c"];
    let command = |argv: &[&str]| {
        let argv: Vec<String> = argv.iter().map(|arg| format!("{arg:?}")).collect();
        format!(r#"{{"command":[{}]}}"#, argv.join(","))
    };
    let mut stdout = framed("answer", &ask(&call("launch", &command(&titled))));
    stdout.extend(framed("launched", launched(&titled).as_bytes()));
    let windows = || ask(&call("windows", "{}"));
    let mut answers = vec![windows()];
    let asked = Instant::now();
    answers.push(ask(&call("launch", &command(&["/absent"]))));
    let took = asked.elapsed();
    let resized = r#""id":2,"title":"inverted","app_id":"window-client","x":1080,"y":700,"width":200,"height":100"#;
    answers.extend([
        ask(&call(
            "launch",
            &command(&["/mcp-probe", "spawn", "/mcp-probe", "linger"]),
        )),
        ask(&call(
            "launch",
            &command(&[
                "/mcp-probe",
                "spawn",
                "/window-client",
                "300",
                "500",
                "inverted",
            ]),
        )),
        ask(&call("focus", r#"{"window":1}"#)),
        windows(),
        ask(&call("move", r#"{"window":1,"x":1279,"y":799}"#)),
        ask(&call(
            "move",
            r#"{"window":2,"x":1100,"y":700,"width":200,"height":100}"#,
        )),
        windows_until(|said| said.contains(resized)),
        ask(&call("close", r#"{"window":2}"#)),
        windows_until(|said| !said.contains(r#""id":2"#)),
        ask(&call("focus", r#"{"window":99}"#)),
        ask(&call("move", r#"{"window":99,"x":0,"y":0}"#)),
        ask(&call("close", r#"{"window":99}"#)),
    ]);
    for answer in answers {
        stdout.extend(framed("answer", &answer));
    }
    stdout.extend(framed("took", took.as_millis().to_string().as_bytes()));
    stdout
}

/// What the process whose arguments are `argv` is: `uid`, its user's ID,
/// `ppid`, its parent's process ID, `group`, `own` if its process group is
/// its own, `directory` and `environment`, `same` if they are the probe's,
/// and `input`, `output`, and `error`, what each of its standard streams
/// is, each name followed by its value, all on one line.
fn launched(argv: &[&str]) -> String {
    let cmdline: Vec<u8> = argv
        .iter()
        .flat_map(|arg| [arg.as_bytes(), b"\0"].concat())
        .collect();
    let [pid] = t1::processes(|line| line == cmdline)[..] else {
        panic!("no one process runs {argv:?}");
    };
    let process = PathBuf::from(format!("/proc/{pid}"));
    let status = fs::read_to_string(process.join("status")).unwrap();
    let field = |name: &str| {
        (status.lines())
            .find_map(|line| line.strip_prefix(&format!("{name}:")))
            .and_then(|value| value.split_whitespace().next())
            .unwrap()
            .to_owned()
    };
    let stat = fs::read_to_string(process.join("stat")).unwrap();
    // The fields after the name, which ends at the last `)`: the state, the
    // parent, and the process group.
    let after: Vec<&str> = stat[stat.rfind(')').unwrap() + 1..]
        .split_whitespace()
        .collect();
    let group = if after[2] == pid.to_string() {
        "own"
    } else {
        "other"
    };
    let same = |left: PathBuf, right: PathBuf| {
        if left == right { "same" } else { "other" }
    };
    let environment = |path: &str| {
        let mut variables: Vec<Vec<u8>> = (fs::read(path).unwrap().split(|byte| *byte == 0))
            .map(<[u8]>::to_vec)
            .collect();
        variables.sort();
        variables
    };
    // Each variable that the program has and the harness hasn't, after a
    // `+`, and each the harness has and the program hasn't, after a `-`, or
    // `same` when there are none.
    let (program, harness) = (
        environment(process.join("environ").to_str().unwrap()),
        environment("/proc/self/environ"),
    );
    let differ = |sign: &str, from: &[Vec<u8>], without: &[Vec<u8>]| -> Vec<String> {
        (from.iter())
            .filter(|variable| !variable.is_empty() && !without.contains(variable))
            .map(|variable| format!("{sign}{}", String::from_utf8_lossy(variable)))
            .collect()
    };
    let differences = [
        differ("+", &program, &harness),
        differ("-", &harness, &program),
    ]
    .concat();
    let environment = match differences.is_empty() {
        true => "same".to_owned(),
        false => differences.join(" "),
    };
    let stream = |fd: u8| {
        let target = fs::read_link(process.join("fd").join(fd.to_string())).unwrap();
        target.display().to_string()
    };
    format!(
        "uid {} ppid {} group {group} directory {} environment {environment} input {} output {} error {}",
        field("Uid"),
        field("PPid"),
        same(
            fs::read_link(process.join("cwd")).unwrap(),
            std::env::current_dir().unwrap()
        ),
        stream(0),
        stream(1),
        stream(2),
    )
}

/// Starts two programs while a click holds its connection to the host, as
/// the module says, and returns what it prints.
fn descriptors() -> Vec<u8> {
    let harness = format!("harness{}", open_descriptors());
    t1::make_fifo(FIFO);
    // Open to write too, so that opening it waits for no writer, and reading
    // goes on after the first writer closes it.
    let fifo = OpenOptions::new()
        .read(true)
        .write(true)
        .open(FIFO)
        .unwrap();
    let display = Display::open().unwrap();
    let devices = Devices::open().unwrap();
    let (done, finished) = mpsc::channel();
    let holding = thread::spawn(move || {
        let clicking = thread::spawn(|| ask(&call("click", r#"{"x":5,"y":5}"#)));
        devices.read(3).unwrap();
        let launching = thread::spawn(|| {
            let command = r#"{"command":["/mcp-probe","descriptors-of","launched"]}"#;
            ask(&call("launch", command))
        });
        io::stdout().write_all(b"beside\n").unwrap();
        let lines: Vec<String> = (BufReader::new(fifo).lines().take(2))
            .collect::<io::Result<_>>()
            .unwrap();
        done.send(()).unwrap();
        clicking.join().unwrap();
        launching.join().unwrap();
        lines
    });
    // Until the other thread is done, or has panicked.
    while let Err(mpsc::TryRecvError::Empty) = finished.try_recv() {
        display.flush().unwrap();
    }
    let mut lines = holding.join().unwrap();
    lines.sort();
    lines.insert(0, harness);
    lines
        .iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>()
        .into_bytes()
}

/// Drags beside the drags of apps, as the module says, and returns the
/// events of them all.
fn drags() -> Vec<u8> {
    // Each drag moves, presses, moves, and releases.
    const REPORTS: usize = 9 * 4;
    let devices = Devices::open().unwrap();
    let reading = thread::spawn(move || devices.read(REPORTS));
    io::stdout().write_all(b"beside\n").unwrap();
    for _ in 0..3 {
        ask(&call("drag", r#"{"x":1,"y":1,"to_x":1,"to_y":2}"#));
    }
    framed("events", reading.join().unwrap().unwrap().as_bytes())
}

/// Tries to take the init's place for an app, as the module says, and
/// returns what it prints.
fn pose() -> String {
    let reserved = match connect_reserved(TOOL_PORT) {
        Ok(_) => "connected".to_owned(),
        Err(error) => format!("{:?}", error.kind()),
    };
    // The host sends nothing before an app asks for a tool, so a connection
    // that it takes stays quiet, and one that it doesn't ends.
    let other = connect_to_host(TOOL_PORT).and_then(|host| {
        // Far past the time a reset takes.
        readable_within(host.as_fd(), 10_000)
    });
    let other = match other {
        Ok(false) => "open",
        _ => "closed",
    };
    format!("reserved {reserved}\nother {other}\n")
}

/// What each of this process's descriptors above 2 is, each after a space,
/// as its number, `=`, and then `vsock:` and the host's port it connects
/// to for a vsock socket, or `vsock` once it has no peer, `socket:` and the
/// family's number for another socket, or what its link in `/proc` names.
fn open_descriptors() -> String {
    let numbers: Vec<i32> = (fs::read_dir("/proc/self/fd").unwrap())
        .map(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_str()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    let mut said = String::new();
    // The descriptor that listed them is closed by now, so it has no link.
    for fd in numbers.into_iter().filter(|fd| *fd > 2) {
        let Ok(target) = fs::read_link(format!("/proc/self/fd/{fd}")) else {
            continue;
        };
        let target = target.display().to_string();
        let what = match target.starts_with("socket:") {
            true => socket(fd),
            false => target,
        };
        said += &format!(" {fd}={what}");
    }
    said
}

/// What the socket `fd` is, as [`open_descriptors`] says.
fn socket(fd: i32) -> String {
    // Linux's number for vsock.
    const AF_VSOCK: u16 = 40;
    let own = address(fd, libc::getsockname).unwrap();
    match u16::from_ne_bytes([own[0], own[1]]) {
        // A `struct sockaddr_vm` holds the family, two bytes, and the port.
        AF_VSOCK => match address(fd, libc::getpeername) {
            Ok(peer) => format!(
                "vsock:{}",
                u32::from_ne_bytes(peer[4..8].try_into().unwrap())
            ),
            Err(_) => "vsock".to_owned(),
        },
        family => format!("socket:{family}"),
    }
}

/// The address that `get`, which is `getsockname` or `getpeername`, gives
/// the socket `fd`, as the kernel writes it.
fn address(
    fd: i32,
    get: unsafe extern "C" fn(
        libc::c_int,
        *mut libc::sockaddr,
        *mut libc::socklen_t,
    ) -> libc::c_int,
) -> io::Result<[u8; 128]> {
    let mut address = [0; 128];
    let mut length = address.len() as libc::socklen_t;
    // SAFETY: the kernel writes at most `length` bytes through the address
    // pointer, which `address` has room for, and the length through the
    // other, and both are valid for the whole call.
    match unsafe { get(fd, address.as_mut_ptr().cast(), &mut length) } {
        0 => Ok(address),
        _ => Err(io::Error::last_os_error()),
    }
}

/// This runs only in the Linux guest.
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    let argument = std::env::args().nth(1).unwrap();
    if argument == "absent" {
        let said = match TcpStream::connect((Ipv4Addr::LOCALHOST, PORT)) {
            Ok(_) => "present".to_owned(),
            Err(error) => format!("absent {:?}", error.kind()),
        };
        println!("{said}");
        return;
    }
    if argument == "settle" {
        io::stdout().write_all(&settle()).unwrap();
        return;
    }
    if argument == "screenshot" {
        io::stdout().write_all(&screenshot()).unwrap();
        return;
    }
    if argument == "windows" {
        io::stdout().write_all(&windows()).unwrap();
        return;
    }
    if argument == "launch" {
        io::stdout().write_all(&launch()).unwrap();
        return;
    }
    if argument == "x11" {
        io::stdout().write_all(&x11()).unwrap();
        return;
    }
    if argument == "x11-keys" {
        io::stdout().write_all(&x11_keys()).unwrap();
        return;
    }
    if argument == "x11-menu" {
        io::stdout().write_all(&x11_menu()).unwrap();
        return;
    }
    if argument == "batch" {
        io::stdout().write_all(&batch()).unwrap();
        return;
    }
    if argument == "descriptors" {
        io::stdout().write_all(&descriptors()).unwrap();
        return;
    }
    if argument == "drags" {
        io::stdout().write_all(&drags()).unwrap();
        return;
    }
    if argument == "pose" {
        io::stdout().write_all(pose().as_bytes()).unwrap();
        return;
    }
    if argument == "spawn" {
        let command: Vec<String> = std::env::args().skip(2).collect();
        #[expect(
            clippy::zombie_processes,
            reason = "the probe ends at once, and leaves the command to the init"
        )]
        Command::new(&command[0])
            .args(&command[1..])
            .spawn()
            .unwrap();
        return;
    }
    if argument == "linger" {
        loop {
            thread::park();
        }
    }
    if argument == "descriptors-of" {
        let name = std::env::args().nth(2).unwrap();
        // One write, which reaches the reader whole beside the other's.
        fs::write(FIFO, format!("{name}{}\n", open_descriptors())).unwrap();
        return;
    }
    let reports: usize = argument.parse().unwrap();
    draw(&fs::read("/draw").unwrap()).unwrap();
    let devices = Devices::open().unwrap();
    let reading = thread::spawn(move || devices.read(reports));
    let mut stdout = Vec::new();
    for request in requests(&fs::read("/requests").unwrap()) {
        stdout.extend(framed("answer", &ask(request)));
    }
    let events = reading.join().unwrap().unwrap();
    stdout.extend(framed("events", events.as_bytes()));
    io::stdout().write_all(&stdout).unwrap();
}
