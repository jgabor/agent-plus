//! The kernel and OS fixtures download with `t1::download`, each with its
//! own `curl` command, and ask GitHub again for a download whose link
//! expired, as `ap` does. A local HTTPS server stands in for the release
//! and its asset host.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{self, Command};
use std::sync::{Arc, Mutex};
use std::thread;

use rustls::{ServerConnection, StreamOwned};
use t1::{kernel, os, upstream};

const BODY: &str = "the pinned file";
const OK: &str = "200 OK";
/// What GitHub's release asset host answers for a download link that has
/// expired.
const EXPIRED: &str = "618 jwt:expired";
/// An answer that ends before the length it gives.
const CUT_SHORT: &str = "200 Cut short";

/// An HTTPS server on `127.0.0.1`, which answers `/release` with a
/// redirect to `/asset`, and `/asset` with each of `statuses` in turn, and
/// then the last again. Writes the authority's certificate to `ca.pem` in
/// `directory`, and returns the URL of `/release` and the paths asked for,
/// in order.
fn release(directory: &Path, statuses: &'static [&str]) -> (String, Arc<Mutex<Vec<String>>>) {
    let (config, authority) = upstream::tls_config("127.0.0.1");
    fs::write(directory.join("ca.pem"), authority).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("https://{}", listener.local_addr().unwrap());
    let paths = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&paths);
    let asset = format!("Location: {origin}/asset\r\n");
    thread::spawn(move || {
        let mut answered = 0;
        for stream in listener.incoming() {
            let connection = ServerConnection::new(Arc::clone(&config)).unwrap();
            let mut stream = BufReader::new(StreamOwned::new(connection, stream.unwrap()));
            let mut line = String::new();
            if stream.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let mut header = String::new();
            while stream.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
                header.clear();
            }
            let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
            let (status, location, body) = if path == "/release" {
                ("302 Found", asset.as_str(), "")
            } else {
                let status = statuses[answered.min(statuses.len() - 1)];
                answered += 1;
                let body = if status.starts_with("200") {
                    BODY
                } else {
                    ""
                };
                (status, "", body)
            };
            seen.lock().unwrap().push(path);
            let length = body.len() + usize::from(status == CUT_SHORT);
            let stream = stream.get_mut();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\n{location}Content-Length: {length}\r\n\
                 Connection: close\r\n\r\n{body}"
            );
            stream.conn.send_close_notify();
            let _ = stream.flush();
        }
    });
    (format!("{origin}/release"), paths)
}

/// Downloads with `curl` from a server that answers the asset with each of
/// `statuses` in turn, and returns whether it succeeded, what it downloaded,
/// and the paths it asked for.
fn download(
    test: &str,
    mut curl: Command,
    statuses: &'static [&str],
) -> (bool, Option<String>, Vec<String>) {
    let directory =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("download-{test}-{}", process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    let (url, paths) = release(&directory, statuses);
    let output = directory.join("download");

    curl.arg("--cacert").arg(directory.join("ca.pem"));
    let downloaded = t1::download(curl, &url, &output);

    let body = fs::read_to_string(&output).ok();
    fs::remove_dir_all(&directory).unwrap();
    let paths = paths.lock().unwrap().clone();
    (downloaded, body, paths)
}

/// Each fixture's name, and the `curl` command it downloads with, and then
/// a `curl` that exits 0 after a failure too, as the one in macOS 27.3.1
/// does when it's given `--retry`.
fn fixtures() -> [(&'static str, Command); 3] {
    let mut exits_0 = Command::new("sh");
    exits_0.args(["-c", "curl \"$@\"; exit 0", "curl"]);
    [
        ("kernel", kernel::curl()),
        ("os", os::curl()),
        ("exits-0", exits_0),
    ]
}

#[test]
fn a_download_link_that_expired_is_asked_for_again_from_the_first_url() {
    for (fixture, curl) in fixtures() {
        let test = format!("expired-once-{fixture}");
        let (downloaded, body, paths) = download(&test, curl, &[EXPIRED, OK]);
        assert!(downloaded, "{fixture}");
        assert_eq!(body.as_deref(), Some(BODY), "{fixture}");
        assert_eq!(
            paths,
            ["/release", "/asset", "/release", "/asset"],
            "{fixture}"
        );
    }
}

#[test]
fn a_download_link_that_always_expires_fails_after_4_tries() {
    for (fixture, curl) in fixtures() {
        let test = format!("expired-always-{fixture}");
        let (downloaded, _, paths) = download(&test, curl, &[EXPIRED]);
        assert!(!downloaded, "{fixture}");
        assert_eq!(paths, ["/release", "/asset"].repeat(4), "{fixture}");
    }
}

#[test]
fn another_error_status_is_not_asked_for_again() {
    for (fixture, curl) in fixtures() {
        let test = format!("not-found-{fixture}");
        let (downloaded, _, paths) = download(&test, curl, &["404 Not Found", OK]);
        assert!(!downloaded, "{fixture}");
        assert_eq!(paths, ["/release", "/asset"], "{fixture}");
    }
}

#[test]
fn a_download_that_is_cut_short_fails() {
    for (fixture, curl) in fixtures() {
        let test = format!("cut-short-{fixture}");
        let (downloaded, _, paths) = download(&test, curl, &[CUT_SHORT]);
        assert!(!downloaded, "{fixture}");
        assert_eq!(paths, ["/release", "/asset"], "{fixture}");
    }
}
