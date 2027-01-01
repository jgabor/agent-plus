//! The kernel and layer downloads, against a real TLS server on localhost.

mod common;

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use agentfile::Os;
use ap::fetch::{self, Arch, Client, Pin};
use ap::store::{self, Store};
use common::{RESET, Server, ends_early, ok, redirect, tls_config, trusting_client};
use counting_alloc::{Counting, peak};
use rustls::{ServerConnection, StreamOwned};

#[global_allocator]
static COUNTING: Counting = Counting;

const BODY: &[u8] = b"a kernel, more or less";
// `printf 'a kernel, more or less' | sha256sum`
const BODY_SHA256: &str = "4a72eb507fca8c6741b689e8f002848b132c919f273b76244e44d715e23cd44a";
const OTHER_SHA256: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// A new, empty store root for one test.
fn empty_root(test: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("store")
        .join(test);
    let _ = fs::remove_dir_all(&root);
    root
}

/// Every file under `dir`, at any depth.
fn files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flat_map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

/// An agent built in `directory`, which declares `lines`.
fn agent(directory: &str, lines: &str) -> ::store::Agent {
    let instructions = agentfile::parse(lines).unwrap();
    let kinds = (instructions.iter())
        .filter(|instruction| instruction.name == "SHARE")
        .map(|instruction| ::store::Kind {
            source: instruction.arguments[0].clone(),
            directory: true,
        });
    let layer = |content: &str, instruction: &str| ::store::Layer {
        key: format!("key of {content}"),
        digest: ::store::sha256(content.as_bytes()),
        instruction: instruction.to_owned(),
    };
    ::store::Agent {
        name: "notes".to_owned(),
        edition: ::store::DEFAULT_EDITION,
        directory: directory.to_owned(),
        directory_id: None,
        agentfile: format!("{directory}/Agentfile"),
        layers: vec![
            layer("os", "OS minimal"),
            layer("harness", "AGENT claude:2.1.3"),
        ],
        sealed: Vec::new(),
        kinds: kinds.collect(),
        declared: (instructions.into_iter())
            .map(|instruction| ::store::Declared {
                name: instruction.name,
                arguments: instruction.arguments,
            })
            .collect(),
    }
}

// spec(Grants): An image's digest covers its layers, the instructions its Agentfile declared, whether each `SHARE` was a file or a directory, and the guest path of each `ADD`, `SHARE`, and `REPO`.
#[test]
fn a_change_to_what_an_image_is_changes_its_digest() {
    let lines = "AGENT claude\nMODEL opus\nSHARE ./data\nSHARE ./notes\n";
    let built = agent("/home/me/notes", lines);
    let digest = store::image_digest(&built).unwrap();
    assert!(::store::is_digest(&digest), "{digest}");

    let declares = |lines| agent("/home/me/notes", lines);
    let mut changed = vec![
        declares("AGENT claude\nMODEL sonnet\nSHARE ./data\nSHARE ./notes\n"),
        declares("AGENT claude\nMODEL opus\nSHARE ./data rw\nSHARE ./notes\n"),
        declares("AGENT claude\nMODEL opus\nSHARE ./data\n"),
        declares("AGENT claude\nMODEL opus\nSHARE ./notes\nSHARE ./data\n"),
    ];
    let mut change = |change: fn(&mut ::store::Agent)| {
        let mut agent = built.clone();
        change(&mut agent);
        changed.push(agent);
    };
    change(|agent| agent.kinds[0].directory = false);
    change(|agent| agent.layers[0].digest = ::store::sha256(b"another"));
    change(|agent| agent.layers[1].instruction = "AGENT claude:2.1.4".to_owned());
    change(|agent| agent.layers.swap(0, 1));
    change(|agent| drop(agent.layers.pop()));
    let mut digests = vec![digest];
    for agent in &changed {
        let digest = store::image_digest(agent).unwrap();
        assert!(!digests.contains(&digest), "{agent:?}");
        digests.push(digest);
    }
}

// spec(Grants): The agent's name, and the directory it was built from, change nothing in the digest, unless a guest path has that directory's name (see [Paths](#paths)).
#[test]
fn where_an_image_was_built_changes_its_digest_only_in_a_guest_path() {
    let digest = |agent: &::store::Agent| store::image_digest(agent).unwrap();
    let lines = "AGENT claude\nSHARE ./data\nSHARE . ~/work\n";
    let here = agent("/home/me/notes", lines);
    let mut there = agent("/srv/other", lines);
    there.name = "other".to_owned();
    for layer in &mut there.layers {
        layer.key.push_str(" on another machine");
    }
    assert_eq!(digest(&here), digest(&there));

    // Without a destination, `.` has the name of the directory.
    for line in ["SHARE .", "ADD .", "REPO ."] {
        let lines = format!("AGENT claude\n{line}\n");
        let here = agent("/home/me/notes", &lines);
        assert_eq!(
            digest(&here),
            digest(&agent("/srv/notes", &lines)),
            "{line}"
        );
        assert_ne!(
            digest(&here),
            digest(&agent("/srv/other", &lines)),
            "{line}"
        );
    }
}

#[test]
fn the_kernel_is_fetched_once_and_a_second_call_makes_no_request() {
    let server = Server::start(|_| vec![("/vmlinux", ok(BODY))]);
    let root = empty_root("once");
    let store = Store::new(&root);
    let url = server.url("/vmlinux");
    let pin = Pin {
        url: &url,
        sha256: BODY_SHA256,
    };

    let first = fetch::fetch(&store, &trusting_client(), &pin).unwrap();
    assert_eq!(fs::read(&first).unwrap(), BODY);
    assert_eq!(server.requests(), 1);
    assert!(first.starts_with(&root));
    assert_eq!(first.file_name().unwrap(), BODY_SHA256);
    assert_eq!(
        files(&root),
        std::slice::from_ref(&first),
        "no temporary file may remain"
    );

    let second = fetch::fetch(&store, &trusting_client(), &pin).unwrap();
    assert_eq!(second, first);
    assert_eq!(
        server.requests(),
        1,
        "the second call must not reach the network"
    );
}

#[test]
fn one_redirect_is_followed_with_its_query() {
    let server = Server::start(|origin| {
        vec![
            ("/release", redirect(&format!("{origin}/asset?sig=abc"))),
            ("/asset?sig=abc", ok(BODY)),
        ]
    });
    let root = empty_root("redirect");
    let url = server.url("/release");
    let pin = Pin {
        url: &url,
        sha256: BODY_SHA256,
    };

    let path = fetch::fetch(&Store::new(&root), &trusting_client(), &pin).unwrap();
    assert_eq!(fs::read(path).unwrap(), BODY);
    assert_eq!(
        *server.paths.lock().unwrap(),
        ["/release", "/asset?sig=abc"]
    );
}

// GitHub's API answers 403 to a request with no `User-Agent`.
#[test]
fn each_download_request_names_ap_and_its_version() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    let replies = [redirect(&format!("{origin}/asset")), ok(BODY)];
    let server = thread::spawn(move || {
        replies.map(|reply| {
            let (stream, _) = listener.accept().unwrap();
            let connection = ServerConnection::new(tls_config()).unwrap();
            let mut tls = BufReader::new(StreamOwned::new(connection, stream));
            let head: Vec<String> = (tls.by_ref().lines())
                .map(Result::unwrap)
                .take_while(|line| !line.is_empty())
                .collect();
            let tls = tls.get_mut();
            tls.write_all(&reply).unwrap();
            tls.conn.send_close_notify();
            tls.flush().unwrap();
            head
        })
    });

    let text = fetch::text(&trusting_client(), &format!("{origin}/release"), 100).unwrap();
    assert_eq!(text.as_bytes(), BODY);
    let named = format!("User-Agent: ap/{}", env!("CARGO_PKG_VERSION"));
    for head in server.join().unwrap() {
        assert!(head.contains(&named), "{head:?}");
    }
}

/// Asserts that fetching `path` fails, leaves the store empty, and says `why`.
fn fails_and_stores_nothing(server: &Server, test: &str, path: &str, sha256: &str, why: &str) {
    let root = empty_root(test);
    let url = server.url(path);
    let pin = Pin { url: &url, sha256 };
    let error = fetch::fetch(&Store::new(&root), &trusting_client(), &pin).unwrap_err();
    assert!(error.to_string().contains(why), "{error}");
    assert_eq!(files(&root), Vec::<PathBuf>::new());
}

#[test]
fn a_second_redirect_is_refused() {
    let server = Server::start(|origin| {
        vec![
            ("/one", redirect(&format!("{origin}/two"))),
            ("/two", redirect(&format!("{origin}/three"))),
            ("/three", ok(BODY)),
        ]
    });
    fails_and_stores_nothing(&server, "two-redirects", "/one", BODY_SHA256, "redirect");
    assert_eq!(server.requests(), 2);
}

#[test]
fn a_redirect_to_plain_http_is_refused() {
    let server = Server::start(|_| vec![("/one", redirect("http://localhost:1/two"))]);
    fails_and_stores_nothing(&server, "downgrade", "/one", BODY_SHA256, "https");
}

#[test]
fn a_wrong_digest_leaves_nothing_in_the_store() {
    let server = Server::start(|_| vec![("/vmlinux", ok(BODY))]);
    fails_and_stores_nothing(&server, "wrong-digest", "/vmlinux", OTHER_SHA256, "digest");
}

#[test]
fn a_partial_download_leaves_nothing_in_the_store() {
    let server = Server::start(|_| vec![("/vmlinux", ends_early(BODY))]);
    fails_and_stores_nothing(&server, "partial", "/vmlinux", BODY_SHA256, "ended early");
}

/// Asserts that fetching `/vmlinux` from a server that answers with `first`,
/// then with `BODY`, stores `BODY` after 2 requests.
fn starts_over_after(test: &str, first: Vec<u8>) {
    let server = Server::start(|_| vec![("/vmlinux", first), ("/vmlinux", ok(BODY))]);
    let root = empty_root(test);
    let url = server.url("/vmlinux");
    let pin = Pin {
        url: &url,
        sha256: BODY_SHA256,
    };
    let path = fetch::fetch(&Store::new(&root), &trusting_client(), &pin).unwrap();
    assert_eq!(fs::read(&path).unwrap(), BODY);
    assert_eq!(server.requests(), 2);
    assert_eq!(files(&root), [path], "no partial file may remain");
}

// spec(Build): When the connection ends before a download is complete, or a server answers with status 618, which GitHub sends for a download link that has expired, `ap` starts the download over from its first URL and its first byte, at most 3 more times.
#[test]
fn a_reset_connection_starts_the_download_over() {
    starts_over_after("reset", RESET.to_vec());
}

// spec(Build): When the connection ends before a download is complete, or a server answers with status 618, which GitHub sends for a download link that has expired, `ap` starts the download over from its first URL and its first byte, at most 3 more times.
#[test]
fn a_chunked_body_that_ends_between_chunks_starts_over() {
    let mut first = one_chunk(BODY);
    first.truncate(first.len() - b"0\r\n\r\n".len());
    starts_over_after("between-chunks", first);
}

/// What GitHub's release asset host answers for a download link that has
/// expired.
fn expired() -> Vec<u8> {
    b"HTTP/1.1 618 jwt:expired\r\nContent-Length: 0\r\n\r\n".to_vec()
}

// spec(Build): When the connection ends before a download is complete, or a server answers with status 618, which GitHub sends for a download link that has expired, `ap` starts the download over from its first URL and its first byte, at most 3 more times.
#[test]
fn a_download_link_that_expired_is_asked_for_again_from_the_first_url() {
    let server = Server::start(|origin| {
        vec![
            ("/release", redirect(&format!("{origin}/asset?sig=old"))),
            ("/release", redirect(&format!("{origin}/asset?sig=new"))),
            ("/asset?sig=old", expired()),
            ("/asset?sig=new", ok(BODY)),
        ]
    });
    let root = empty_root("expired");
    let url = server.url("/release");
    let pin = Pin {
        url: &url,
        sha256: BODY_SHA256,
    };
    let path = fetch::fetch(&Store::new(&root), &trusting_client(), &pin).unwrap();
    assert_eq!(fs::read(&path).unwrap(), BODY);
    assert_eq!(
        *server.paths.lock().unwrap(),
        ["/release", "/asset?sig=old", "/release", "/asset?sig=new"]
    );
}

// spec(Build): When the connection ends before a download is complete, or a server answers with status 618, which GitHub sends for a download link that has expired, `ap` starts the download over from its first URL and its first byte, at most 3 more times.
// spec(Build): If the last try fails too, the error is that try's, and says so when the link expired.
#[test]
fn a_download_link_that_always_expires_fails_after_4_tries_and_says_so() {
    let server = Server::start(|origin| {
        vec![
            ("/release", redirect(&format!("{origin}/asset?sig=old"))),
            ("/asset?sig=old", expired()),
        ]
    });
    fails_and_stores_nothing(
        &server,
        "always-expired",
        "/release",
        BODY_SHA256,
        "the server sent status 618, for a download link that expired",
    );
    assert_eq!(server.requests(), 8);
}

/// The port of an HTTPS server that answers one connection with the head of a
/// response, and then sends nothing until the client hangs up.
fn stalls() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let connection = ServerConnection::new(tls_config()).unwrap();
        let mut tls = StreamOwned::new(connection, stream);
        let _ = tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n");
        let _ = io::copy(&mut tls, &mut io::sink());
    });
    port
}

// spec(Build): When a connected server sends nothing for too long, the download fails, and the error says how long that was and names the URL `ap` asked for first.
#[test]
fn a_download_that_stalls_says_that_the_server_sent_nothing_and_names_its_url() {
    let asset = format!("https://localhost:{}/asset?sig=abc", stalls());
    let server = Server::start(|_| vec![("/release", redirect(&asset))]);
    let root = empty_root("stalls");
    let url = server.url("/release");
    let pin = Pin {
        url: &url,
        sha256: BODY_SHA256,
    };
    let client = trusting_client().with_read_timeout(Duration::from_millis(500));
    let error = fetch::fetch(&Store::new(&root), &client, &pin).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("the server for {url} sent nothing for 500ms")
    );
    assert_eq!(files(&root), Vec::<PathBuf>::new());
}

#[test]
fn an_error_status_is_refused() {
    let server = Server::start(|_| Vec::new());
    fails_and_stores_nothing(&server, "status", "/missing", BODY_SHA256, "404");
}

#[test]
fn a_response_with_no_length_is_refused() {
    let server = Server::start(|_| vec![("/vmlinux", b"HTTP/1.1 200 OK\r\n\r\nbody".to_vec())]);
    fails_and_stores_nothing(
        &server,
        "no-length",
        "/vmlinux",
        BODY_SHA256,
        "Content-Length",
    );
}

#[test]
fn an_oversized_response_is_refused_before_its_body() {
    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n".to_vec();
    let server = Server::start(|_| vec![("/vmlinux", reply)]);
    fails_and_stores_nothing(&server, "oversized", "/vmlinux", BODY_SHA256, "too large");
}

#[test]
fn a_server_outside_the_web_roots_is_refused() {
    let server = Server::start(|_| vec![("/vmlinux", ok(BODY))]);
    let root = empty_root("untrusted");
    let url = server.url("/vmlinux");
    let pin = Pin {
        url: &url,
        sha256: BODY_SHA256,
    };
    assert!(fetch::fetch(&Store::new(&root), &Client::new(), &pin).is_err());
    assert_eq!(server.requests(), 0);
    assert_eq!(files(&root), Vec::<PathBuf>::new());
}

#[test]
fn a_plain_http_pin_is_refused() {
    let root = empty_root("http-pin");
    let pin = Pin {
        url: "http://localhost:1/vmlinux",
        sha256: BODY_SHA256,
    };
    let error = fetch::fetch(&Store::new(&root), &trusting_client(), &pin).unwrap_err();
    assert!(error.to_string().contains("https"), "{error}");
}

#[test]
fn a_malformed_digest_never_becomes_a_path() {
    let server = Server::start(|_| vec![("/vmlinux", ok(BODY))]);
    fails_and_stores_nothing(&server, "bad-digest", "/vmlinux", "../../escape", "digest");
    assert_eq!(server.requests(), 0);
}

#[test]
fn the_pin_names_this_architectures_kernel_in_pin_toml() {
    let toml = include_str!("../../../guest/kernel/pin.toml");
    let (x86_64, arm64) = toml.split_once("\n[arm64]\n").unwrap();
    let (own, other) = match cfg!(target_arch = "aarch64") {
        true => (arm64, x86_64),
        false => (x86_64, arm64),
    };
    let pin = fetch::kernel();
    for line in [
        format!("url = \"{}\"", pin.url),
        format!("sha256 = \"{}\"", pin.sha256),
    ] {
        assert!(own.contains(&line), "{line}");
        assert!(!other.contains(&line), "{line}");
    }
    for part in [x86_64, arm64] {
        assert!(part.contains("url = \"https://"), "{part}");
        let (_, digest) = part.split_once("sha256 = \"").unwrap();
        assert_eq!(digest.find('"'), Some(64), "{part}");
    }
}

#[test]
fn the_store_is_under_xdg_data_home_when_it_is_absolute() {
    let root = store::default_root(Some(OsStr::new("/data")), Some(OsStr::new("/home/u")));
    assert_eq!(root.unwrap(), Path::new("/data/ap"));
}

#[test]
fn the_store_falls_back_to_local_share() {
    let home = Some(OsStr::new("/home/u"));
    let expected = Path::new("/home/u/.local/share/ap");
    assert_eq!(store::default_root(None, home).unwrap(), expected);
    // The XDG spec says to treat empty and relative values as unset.
    assert_eq!(
        store::default_root(Some(OsStr::new("")), home).unwrap(),
        expected
    );
    assert_eq!(
        store::default_root(Some(OsStr::new("data")), home).unwrap(),
        expected
    );
}

#[test]
fn the_store_needs_an_absolute_home_without_xdg() {
    assert_eq!(store::default_root(None, None), None);
    assert_eq!(store::default_root(None, Some(OsStr::new(""))), None);
    assert_eq!(store::default_root(None, Some(OsStr::new("home"))), None);
}

#[test]
fn a_temporary_file_left_by_a_crash_is_neither_fatal_nor_deleted() {
    let root = empty_root("stale");
    let store = Store::new(&root);
    let layers = root.join("layers");
    fs::create_dir_all(&layers).unwrap();
    // Every name this process could pick next, as a crashed process with
    // the same id would have left them.
    let stale: Vec<PathBuf> = (0..1000)
        .map(|id| layers.join(format!(".{BODY_SHA256}.{}.{id}", std::process::id())))
        .collect();
    for path in &stale {
        fs::write(path, "left behind").unwrap();
    }

    let path = store.put(BODY_SHA256, BODY).unwrap();

    assert_eq!(fs::read(path).unwrap(), BODY);
    assert!(stale.iter().all(|path| path.exists()));
}

// spec(Build): A kernel, OS, or harness layer is downloaded once, however many agents use it.
#[test]
fn a_layer_is_downloaded_once_and_kept_by_its_digest() {
    let server = Server::start(|_| vec![("/minimal.erofs", ok(BODY))]);
    let root = empty_root("layer-once");
    let layers = ::store::Layers::new(&root);
    let url = server.url("/minimal.erofs");
    let pin = Pin {
        url: &url,
        sha256: BODY_SHA256,
    };

    assert!(fetch::layer(&layers, &trusting_client(), &pin, 3).unwrap());
    assert_eq!(server.requests(), 1);
    assert_eq!(layers.get(BODY_SHA256).unwrap(), BODY);
    assert_eq!(layers.level(BODY_SHA256).unwrap(), Some(3));
    assert_eq!(
        files(&root),
        [root.join("zstd-layers").join(BODY_SHA256)],
        "no temporary file may remain"
    );

    // Another agent, at any level, finds the layer in the store.
    for level in [3, 19] {
        assert!(!fetch::layer(&layers, &trusting_client(), &pin, level).unwrap());
    }
    assert_eq!(
        server.requests(),
        1,
        "a layer in the store must not be downloaded again"
    );
    assert_eq!(layers.level(BODY_SHA256).unwrap(), Some(3));
}

// spec(Build): A kernel, OS, or harness layer is downloaded once, however many agents use it.
#[cfg(target_os = "linux")]
#[test]
fn two_fetches_that_miss_a_layer_at_once_download_it_once() {
    let server = Server::held(|_| vec![("/minimal.erofs", ok(BODY))]);
    let root = empty_root("layer-at-once");
    let lock = root
        .join("zstd-layers")
        .join(format!(".{BODY_SHA256}.lock"));
    let url = server.url("/minimal.erofs");
    let fetch = || {
        let pin = Pin {
            url: &url,
            sha256: BODY_SHA256,
        };
        fetch::layer(&::store::Layers::new(&root), &trusting_client(), &pin, 3).unwrap()
    };

    let downloaded = std::thread::scope(|scope| {
        let first = scope.spawn(fetch);
        common::wait_until("the first download", || server.requests() == 1);
        // The server holds the first download until the second fetch has
        // missed the layer too, and waits for the first or downloads it.
        let second = scope.spawn(fetch);
        common::wait_until("the second fetch", || {
            common::waits_for_a_lock(std::process::id(), Some(&lock)) || server.requests() == 2
        });
        server.release();
        [first.join().unwrap(), second.join().unwrap()]
    });

    assert_eq!(
        server.requests(),
        1,
        "two fetches that miss a layer at once must download it once"
    );
    assert_eq!(downloaded, [true, false]);
    assert_eq!(::store::Layers::new(&root).get(BODY_SHA256).unwrap(), BODY);
    assert_eq!(
        files(&root),
        [root.join("zstd-layers").join(BODY_SHA256)],
        "no lock or temporary file may remain"
    );
}

/// The `standard` OS layer is about 1.7 GB, and a build can download four
/// layers. The test counts what its thread allocates. The server's threads
/// hold the layer they send.
#[test]
fn a_layer_is_stored_as_it_downloads_without_holding_it() {
    let data: Vec<u8> = (0..32u32 << 20).map(|i| (i % 251) as u8).collect();
    let sha256 = common::digest(&data);
    let server = Server::start(|_| vec![("/standard.erofs", ok(&data))]);
    let root = empty_root("layer-memory");
    let layers = ::store::Layers::new(&root);
    let url = server.url("/standard.erofs");
    let pin = Pin {
        url: &url,
        sha256: &sha256,
    };

    let (fetched, held) = peak(|| fetch::layer(&layers, &trusting_client(), &pin, 3));

    assert!(fetched.unwrap());
    assert!(
        held < data.len() / 4,
        "downloading {} bytes held {held} more",
        data.len()
    );
    assert_eq!(layers.get(&sha256).unwrap(), data);
}

#[test]
fn a_layer_download_that_ends_early_starts_over_in_a_file_of_its_own() {
    let server = Server::start(|_| {
        vec![
            ("/minimal.erofs", ends_early(BODY)),
            ("/minimal.erofs", ok(BODY)),
        ]
    });
    let root = empty_root("layer-ends-early");
    let layers = ::store::Layers::new(&root);
    let url = server.url("/minimal.erofs");
    let pin = Pin {
        url: &url,
        sha256: BODY_SHA256,
    };

    assert!(fetch::layer(&layers, &trusting_client(), &pin, 3).unwrap());
    assert_eq!(server.requests(), 2);
    assert_eq!(layers.get(BODY_SHA256).unwrap(), BODY);
    assert_eq!(
        files(&root),
        [root.join("zstd-layers").join(BODY_SHA256)],
        "no temporary file may remain"
    );
}

#[test]
fn a_layer_whose_digest_is_not_the_pin_is_refused_and_not_stored() {
    let server = Server::start(|_| vec![("/minimal.erofs", ok(BODY))]);
    let root = empty_root("layer-wrong-digest");
    let url = server.url("/minimal.erofs");
    let pin = Pin {
        url: &url,
        sha256: OTHER_SHA256,
    };
    let layers = ::store::Layers::new(&root);
    let error = fetch::layer(&layers, &trusting_client(), &pin, 3).unwrap_err();
    assert!(error.to_string().contains("digest"), "{error}");
    assert_eq!(files(&root), Vec::<PathBuf>::new());
}

/// Each OS layer's pin names the layer in its own release, and a lockfile that
/// names another version of the layer gets it from that version's release.
#[test]
fn the_pins_name_each_os_layer_in_pin_toml() {
    let toml = include_str!("../../../guest/os/pin.toml");
    for mut image in ap::lock::pinned(Os::Desktop) {
        let name = image.layer.name();
        let release = |arch: Arch, version: &str| {
            // Each layer has a release of its own for arm64.
            let arch = match arch {
                Arch::X86_64 => "",
                Arch::Arm64 => "arm64-",
            };
            format!(
                "https://github.com/jgabor/agent-plus-guest/releases/download/\
                 os-{name}-{arch}{version}/{name}.erofs"
            )
        };
        for arch in Arch::ALL {
            let pin = fetch::os_on(arch, name);
            assert_eq!(pin.url, release(arch, fetch::os_version(name)));
            assert_eq!(image.url(arch), pin.url);
            assert!(toml.contains(&format!("sha256 = \"{}\"", pin.sha256)));
            assert_eq!(pin.sha256.len(), 64);
        }
        image.version = "12-ap.34".to_string();
        for arch in Arch::ALL {
            assert_eq!(image.url(arch), release(arch, "12-ap.34"));
        }
    }
}

#[test]
fn a_long_head_is_read() {
    // Past 1 KiB, and well under the 64 KiB a head may hold.
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\nX-Padding: {}\r\nContent-Length: {}\r\n\r\n",
        "x".repeat(4096),
        BODY.len()
    )
    .into_bytes();
    reply.extend_from_slice(BODY);
    let server = Server::start(|_| vec![("/vmlinux", reply)]);
    let root = empty_root("long-head");
    let url = server.url("/vmlinux");
    let pin = Pin {
        url: &url,
        sha256: BODY_SHA256,
    };
    let path = fetch::fetch(&Store::new(&root), &trusting_client(), &pin).unwrap();
    assert_eq!(fs::read(path).unwrap(), BODY);
}

#[test]
fn a_head_longer_than_64_kib_is_refused_without_a_retry() {
    let reply = format!(
        "HTTP/1.1 200 OK\r\nX-Padding: {}\r\nContent-Length: 0\r\n\r\n",
        "x".repeat(64 * 1024)
    )
    .into_bytes();
    let server = Server::start(|_| vec![("/vmlinux", reply)]);
    fails_and_stores_nothing(
        &server,
        "too-long-head",
        "/vmlinux",
        BODY_SHA256,
        "truncated head",
    );
    assert_eq!(server.requests(), 1);
}

#[test]
fn a_body_of_exactly_the_most_a_download_may_hold_is_accepted() {
    // The server sends less than it says, so the download ends early, after
    // the length was accepted. The most is 4 GiB, since the `standard` OS
    // layer alone holds more than 1 GiB.
    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 4294967296\r\n\r\nbody".to_vec();
    let server = Server::start(|_| vec![("/vmlinux", reply)]);
    fails_and_stores_nothing(&server, "most", "/vmlinux", BODY_SHA256, "ended early");
}

/// `body` as a chunked response of one chunk.
fn one_chunk(body: &[u8]) -> Vec<u8> {
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
        body.len()
    )
    .into_bytes();
    reply.extend_from_slice(body);
    reply.extend_from_slice(b"\r\n0\r\n\r\n");
    reply
}

#[test]
fn a_text_may_hold_exactly_its_most_and_no_more() {
    let server = Server::start(|_| {
        vec![
            ("/most", ok(b"12345")),
            ("/more", ok(b"123456")),
            ("/most-chunked", one_chunk(b"12345")),
            ("/more-chunked", one_chunk(b"123456")),
            // Refused for its length, before a body that ends early.
            (
                "/said-more",
                b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\n1".to_vec(),
            ),
        ]
    });
    let client = trusting_client();
    for path in ["/most", "/most-chunked"] {
        let text = fetch::text(&client, &server.url(path), 5).unwrap();
        assert_eq!(text, "12345", "{path}");
    }
    for path in ["/more", "/more-chunked", "/said-more"] {
        let error = fetch::text(&client, &server.url(path), 5).unwrap_err();
        assert!(error.to_string().contains("too large"), "{path}: {error}");
    }
}

#[test]
fn a_digest_is_64_lowercase_hex_digits() {
    let store = Store::new("/nowhere");
    assert!(store.path(BODY_SHA256).is_ok());
    let short = &BODY_SHA256[1..];
    let upper = BODY_SHA256.to_uppercase();
    let other = format!("{short}g");
    for digest in [short, &upper, &other] {
        let error = store.path(digest).unwrap_err();
        assert!(error.to_string().contains("isn't a SHA-256"), "{digest}");
    }
}

#[test]
fn a_store_nobody_can_write_to_fails_instead_of_retrying() {
    use std::os::unix::fs::PermissionsExt;
    let root = empty_root("read-only");
    let layers = root.join("layers");
    fs::create_dir_all(&layers).unwrap();
    fs::set_permissions(&layers, fs::Permissions::from_mode(0o555)).unwrap();
    let result = Store::new(&root).put(BODY_SHA256, BODY);
    fs::set_permissions(&layers, fs::Permissions::from_mode(0o755)).unwrap();
    let error = result.unwrap_err();
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied,
        "{error}"
    );
}

/// Asserts that a download fails on a CPU without any one of the `needed`
/// features, before it makes a connection, and works without all those that
/// only make graviola `faster`. A debug build of graviola takes it that a CPU
/// lacks each feature that a variable names, so a process of its own makes
/// each download, from this process's server. That process runs `test`, the
/// caller, again.
#[cfg(all(
    debug_assertions,
    any(
        target_arch = "x86_64",
        all(target_os = "macos", target_arch = "aarch64")
    )
))]
fn only_a_cpu_with_the_needed_features_downloads(test: &str, needed: &[&str], faster: &[&str]) {
    // In the process that downloads, these hold the URL and the store.
    const URL: &str = "AP_STORE_CPU_URL";
    const ROOT: &str = "AP_STORE_CPU_ROOT";
    if let (Ok(url), Some(root)) = (std::env::var(URL), std::env::var_os(ROOT)) {
        let pin = Pin {
            url: &url,
            sha256: BODY_SHA256,
        };
        fetch::fetch(&Store::new(Path::new(&root)), &trusting_client(), &pin).unwrap();
        return;
    }
    let server = Server::start(|_| vec![("/vmlinux", ok(BODY))]);
    let without = |features: &[&str]| {
        let root = empty_root(&format!("cpu-without-{}", features[0]));
        let hidden = features
            .iter()
            .map(|it| format!("GRAVIOLA_CPU_DISABLE_{it}"));
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", test])
            .env(URL, server.url("/vmlinux"))
            .env(ROOT, &root)
            .envs(hidden.map(|name| (name, "1")))
            .output()
            .unwrap();
        (output, files(&root).len())
    };
    for feature in needed {
        let (output, stored) = without(&[feature]);
        assert!(!output.status.success(), "{feature}: {output:?}");
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains("graviola requires"), "{feature}: {said}");
        assert_eq!((server.requests(), stored), (0, 0), "{feature}");
    }
    let (output, stored) = without(faster);
    assert!(output.status.success(), "{output:?}");
    assert_eq!((server.requests(), stored), (1, 1));
}

/// graviola checks BMI1 where SPEC.md names BMI2, and each CPU with BMI2 has
/// BMI1 too. No variable hides BMI2, AVX, or SSSE3 from its check, because a
/// CPU without one of them lacks another that it checks: each CPU with ADX
/// has BMI2, and each with AVX2 has AVX, and so SSSE3.
// spec(Host requirements): **x86_64:** AES-NI, SSSE3, AVX, AVX2, ADX, BMI2, and PCLMULQDQ.
#[cfg(all(target_arch = "x86_64", debug_assertions))]
#[test]
fn a_cpu_below_the_floor_of_graviola_makes_no_tls_connection() {
    only_a_cpu_with_the_needed_features_downloads(
        "a_cpu_below_the_floor_of_graviola_makes_no_tls_connection",
        &["aes", "pclmulqdq", "bmi1", "adx", "avx2"],
        &[
            "vaes",
            "vpclmulqdq",
            "avx512f",
            "avx512bw",
            "avx512vl",
            "avx512vbmi",
            "avx512vbmi2",
            "sha",
        ],
    );
}

// spec(Host requirements): **arm64:** AES, SHA2, PMULL, and NEON (the ARMv8 crypto extensions).
#[cfg(all(target_os = "macos", target_arch = "aarch64", debug_assertions))]
#[test]
fn an_arm64_cpu_below_the_floor_of_graviola_makes_no_tls_connection() {
    only_a_cpu_with_the_needed_features_downloads(
        "an_arm64_cpu_below_the_floor_of_graviola_makes_no_tls_connection",
        &["aes", "sha2", "pmull", "neon"],
        &["sha3", "dit"],
    );
}
