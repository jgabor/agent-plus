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

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, unused_imports, reason = "only the Linux guest runs this")
)]

use guest::mcp::PORT;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::thread;
use t1::devices::{Devices, draw};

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
