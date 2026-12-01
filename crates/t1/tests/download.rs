//! The kernel and OS fixtures download with `t1::download`, which asks
//! GitHub again for a download whose link expired, as `ap` does. A local
//! HTTPS server stands in for the release and its asset host.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::SystemTime;

use ap::network::Authority;
use rustls::{ServerConfig, ServerConnection, StreamOwned};

const BODY: &str = "the pinned file";
const OK: &str = "200 OK";
/// What GitHub's release asset host answers for a download link that has
/// expired.
const EXPIRED: &str = "618 jwt:expired";

/// An HTTPS server for `localhost`, which answers `/release` with a
/// redirect to `/asset`, and `/asset` with each of `statuses` in turn, and
/// then the last again. Writes the authority's certificate to `ca.pem` in
/// `directory`, and returns the URL of `/release` and the paths asked for,
/// in order.
fn release(directory: &Path, statuses: &'static [&str]) -> (String, Arc<Mutex<Vec<String>>>) {
    let now = SystemTime::now();
    let authority = Authority::generate(now).unwrap();
    let leaf = authority.issue("localhost", now).unwrap();
    fs::write(directory.join("ca.pem"), authority.certificate_pem()).unwrap();
    let provider = Arc::new(rustls_graviola::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.certificate], leaf.key)
        .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    let paths = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&paths);
    let asset = format!("Location: {origin}/asset\r\n");
    thread::spawn(move || {
        let mut answered = 0;
        for stream in listener.incoming() {
            let connection = ServerConnection::new(Arc::clone(&config)).unwrap();
            let mut stream = BufReader::new(StreamOwned::new(connection, stream.unwrap()));
            let mut line = String::new();
            if stream.read_line(&mut line).is_err() {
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
                (status, "", if status == OK { BODY } else { "" })
            };
            seen.lock().unwrap().push(path);
            let stream = stream.get_mut();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\n{location}Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            stream.conn.send_close_notify();
            let _ = stream.flush();
        }
    });
    (format!("{origin}/release"), paths)
}

/// Downloads from a server that answers the asset with each of `statuses`
/// in turn, as the fixtures do, and returns whether it succeeded, what it
/// downloaded, and the paths it asked for.
fn download(test: &str, statuses: &'static [&str]) -> (bool, Option<String>, Vec<String>) {
    let directory: PathBuf =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("download-{test}-{}", process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    let (url, paths) = release(&directory, statuses);
    let output = directory.join("download");

    let mut curl = Command::new("curl");
    curl.arg("--cacert").arg(directory.join("ca.pem"));
    let downloaded = t1::download(&mut curl, &url, &output);

    let body = fs::read_to_string(&output).ok();
    fs::remove_dir_all(&directory).unwrap();
    let paths = paths.lock().unwrap().clone();
    (downloaded, body, paths)
}

#[test]
fn a_download_link_that_expired_is_asked_for_again_from_the_first_url() {
    let (downloaded, body, paths) = download("expired-once", &[EXPIRED, OK]);
    assert!(downloaded);
    assert_eq!(body.as_deref(), Some(BODY));
    assert_eq!(paths, ["/release", "/asset", "/release", "/asset"]);
}

#[test]
fn a_download_link_that_always_expires_fails_after_4_tries() {
    let (downloaded, _, paths) = download("expired-always", &[EXPIRED]);
    assert!(!downloaded);
    assert_eq!(paths, ["/release", "/asset"].repeat(4));
}

#[test]
fn another_error_status_is_not_asked_for_again() {
    let (downloaded, _, paths) = download("not-found", &["404 Not Found", OK]);
    assert!(!downloaded);
    assert_eq!(paths, ["/release", "/asset"]);
}
