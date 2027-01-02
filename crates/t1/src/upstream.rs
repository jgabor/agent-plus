//! The fake upstream, which stands in for a server on your host, as the
//! journey runs it: on the host, and on Linux, static, for the musl target. A
//! check that needs another server serves its own, with [`tls_config`].

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
#[cfg(not(target_env = "musl"))]
use std::{sync::Arc, time::SystemTime};

#[cfg(not(target_env = "musl"))]
use ap::network::Authority;
#[cfg(not(target_env = "musl"))]
use rustls::ServerConfig;

use crate::guest_binary;
use crate::started::Started;

/// How long the fake upstream may run, in seconds.
const TIMEOUT: &str = "600";

/// Starts the fake upstream in `directory`, and returns it with the port
/// its HTTPS listener took. Its authority is then in `directory/ca.pem`.
pub fn start(directory: &Path) -> (Started, u16) {
    fs::create_dir_all(directory).unwrap();
    let mut upstream = Started(
        Command::new("timeout")
            .args(["-k", "5", TIMEOUT])
            .arg(guest_binary::fake_upstream())
            .arg(directory)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(upstream.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let words: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(words.get(2), Some(&"tls"), "{line}");
    (upstream, words[3].parse().unwrap())
}

/// The configuration of a TLS server that presents a certificate for `name`,
/// which a new authority signed, and that authority's own certificate, in
/// PEM.
#[cfg(not(target_env = "musl"))]
pub fn tls_config(name: &str) -> (Arc<ServerConfig>, String) {
    let now = SystemTime::now();
    let authority = Authority::generate(now).unwrap();
    let leaf = authority.issue(name, now).unwrap();
    let provider = Arc::new(rustls_graviola::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.certificate], leaf.key)
        .unwrap();
    (Arc::new(config), authority.certificate_pem().to_owned())
}

/// The requests the upstream in `directory` kept, once there are `want` of
/// them.
pub fn kept(directory: &Path, want: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut requests = Vec::new();
        for entry in fs::read_dir(directory.join("requests")).unwrap() {
            requests.push(fs::read_to_string(entry.unwrap().path()).unwrap());
        }
        if requests.len() >= want || Instant::now() > deadline {
            assert_eq!(requests.len(), want, "{requests:?}");
            return requests;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(50));
    }
}
