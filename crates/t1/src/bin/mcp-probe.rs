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
//! With `windows` as its argument, it calls `windows`, which starts the
//! compositor. Then it starts `/window-client` asking for 640 by 200, and
//! once it shows, `/window-client` asking for 300 by 500 with its pattern
//! inverted, which opens over the first. Once that shows too, it calls
//! `windows`, `capture` for windows 1, 2, and 99, and prints each answer as
//! above, with the first `windows`'s first. The clients keep their windows
//! until the machine powers off.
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

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, unused_imports, reason = "only the Linux guest runs this")
)]

use guest::mcp::PORT;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use t1::devices::{Devices, Display, draw};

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

/// Calls the compositor's tools, as the module says, and returns what it
/// prints.
fn windows() -> Vec<u8> {
    let mut stdout = framed("answer", &ask(&call("windows", "{}")));
    let mut clients = Vec::new();
    for args in [&["640", "200"][..], &["300", "500", "inverted"]] {
        let mut client = Command::new("/window-client")
            .args(args)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut shown = String::new();
        BufReader::new(client.stdout.take().unwrap())
            .read_line(&mut shown)
            .unwrap();
        assert_eq!(shown, format!("shown {} {}\n", args[0], args[1]));
        clients.push(client);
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
    if argument == "windows" {
        io::stdout().write_all(&windows()).unwrap();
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
