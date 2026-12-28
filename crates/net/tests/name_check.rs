//! The name check, by **Name checks** under NETWORK in SPEC.md. The TLS
//! client hellos come from rustls' client, so the hello reader is checked
//! against a writer its author didn't write.

use std::sync::Arc;

use agentfile::{Network, parse};
use net::{Connection, NameCheck, Refused, proxied};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore};

const NAME: &str = "host.ap.internal";

/// The client hello that rustls' client sends to `server`.
fn hello(server: &str) -> Vec<u8> {
    let provider = Arc::new(rustls_graviola::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
    let server = ServerName::try_from(server.to_owned()).unwrap();
    let mut client = ClientConnection::new(Arc::new(config), server).unwrap();
    let mut bytes = Vec::new();
    while client.wants_write() {
        client.write_tls(&mut bytes).unwrap();
    }
    bytes
}

/// What passes of `input`, fed in pieces of `piece` bytes, and whether the
/// check refused it.
fn fed(input: &[u8], piece: usize) -> (Vec<u8>, Result<(), Refused>, bool) {
    let mut check = NameCheck::new(NAME);
    let mut out = Vec::new();
    for chunk in input.chunks(piece) {
        if let Err(refused) = check.feed(chunk, &mut out) {
            return (out, Err(refused), check.holding());
        }
    }
    let holding = check.holding();
    (out, Ok(()), holding)
}

/// Whether all of `input` passes, fed whole and a byte at a time.
#[track_caller]
fn passes(input: &[u8]) {
    for piece in [input.len().max(1), 1, 7] {
        let (out, result, holding) = fed(input, piece);
        assert_eq!(result, Ok(()), "in pieces of {piece}");
        assert!(!holding, "in pieces of {piece}");
        assert_eq!(out, input, "in pieces of {piece}");
    }
}

/// Whether `input` is refused after only `passed` of it passed, fed whole
/// and a byte at a time.
#[track_caller]
fn refused_after(input: &[u8], passed: &[u8]) {
    for piece in [input.len().max(1), 1, 7] {
        let (out, result, _) = fed(input, piece);
        assert_eq!(result, Err(Refused), "in pieces of {piece}");
        assert!(passed.starts_with(&out), "in pieces of {piece}: {out:?}");
        let whole = piece >= input.len();
        if whole {
            assert_eq!(out, passed);
        }
    }
}

#[track_caller]
fn refused(input: &[u8]) {
    refused_after(input, b"");
}

// spec(NETWORK): **Name checks.** When a host or URL rule decides a connection, or when no rule decides one to a harness host, the attributed name must agree with whatever the protocol shows without decrypting: the TLS server name (SNI), or the `Host` header of plain HTTP.
#[test]
fn a_hello_for_the_name_passes_and_one_for_another_is_refused() {
    passes(&hello(NAME));
    passes(&hello("HOST.ap.internal"));
    passes(&hello("host.ap.internal."));
    refused(&hello("example.com"));
    refused(&hello("ap.internal"));
    refused(&hello("evil.host.ap.internal"));
}

#[test]
fn nothing_passes_after_a_refusal() {
    let mut check = NameCheck::new(NAME);
    let mut out = Vec::new();
    assert_eq!(check.feed(&hello("example.com"), &mut out), Err(Refused));
    assert_eq!(check.feed(b"more", &mut out), Err(Refused));
    assert!(out.is_empty());
}

#[test]
fn what_follows_an_agreeing_hello_passes_unread() {
    let mut input = hello(NAME);
    input.extend_from_slice(b"\x17\x03\x03\x00\x02hi GET / HTTP/1.1\r\nHost: example.com\r\n\r\n");
    passes(&input);
}

#[test]
fn a_hello_with_no_server_name_passes() {
    passes(&hello("127.0.0.1"));
}

#[test]
fn a_hello_cut_off_passes_nothing_and_holds() {
    let whole = hello(NAME);
    for end in [1, 5, whole.len() / 2, whole.len() - 1] {
        let (out, result, holding) = fed(&whole[..end], 3);
        assert_eq!(result, Ok(()));
        assert!(out.is_empty());
        assert!(holding, "cut at {end}");
    }
}

#[test]
fn a_malformed_hello_is_refused() {
    refused(b"\x16\x03\x01\x00\x05hello");
    // A record of another type, where a handshake should be.
    let mut wrong = hello(NAME);
    wrong[5] = 0x02;
    refused(&wrong);
}

#[test]
fn a_hello_that_never_ends_is_refused() {
    let mut input = b"\x16\x03\x01\x40\x00\x01\xff\xff\xff".to_vec();
    input.resize(70_000, 0);
    let (out, result, _) = fed(&input, 4096);
    assert_eq!(result, Err(Refused));
    assert!(out.is_empty());
}

#[test]
fn requests_whose_host_agrees_pass() {
    passes(b"GET / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n");
    passes(b"GET /a?b HTTP/1.1\r\nhost: HOST.ap.internal.:8080\r\nAccept: */*\r\n\r\n");
    passes(b"OPTIONS * HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n");
    passes(b"GET / HTTP/1.0\r\nHost:host.ap.internal  \r\n\r\n");
    // An empty line before a request.
    passes(b"\r\nGET / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n");
}

#[test]
fn a_request_whose_host_disagrees_is_refused() {
    refused(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n");
    refused(b"GET / HTTP/1.1\r\nHost: host.ap.internal.example.com\r\n\r\n");
    refused(b"\r\n\r\nGET / HTTP/1.1\r\nHost: example.com\r\n\r\n");
    refused(b"GET / HTTP/1.1\r\nHost: [::1]\r\n\r\n");
    refused(b"GET / HTTP/1.1\r\nHost: host.ap.internal:http\r\n\r\n");
}

#[test]
fn every_request_on_a_connection_is_checked() {
    let first = b"GET / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n";
    let mut input = first.to_vec();
    input.extend_from_slice(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n");
    refused_after(&input, first);

    // A body passes as a body, whatever it looks like.
    let body = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";
    let mut first = format!(
        "POST / HTTP/1.1\r\nHost: host.ap.internal\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    first.extend_from_slice(body);
    passes(&first);
    let mut input = first.clone();
    input.extend_from_slice(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n");
    refused_after(&input, &first);
}

#[test]
fn a_chunked_body_is_read_to_its_end() {
    let first = concat!(
        "POST / HTTP/1.1\r\nHost: host.ap.internal\r\nTransfer-Encoding: chunked\r\n\r\n",
        "5;ext=1\r\nHost:\r\n",
        "19\r\nGET / HTTP/1.1\r\nHost: x\r\n\r\n",
        "0\r\nTrailer: x\r\n\r\n",
    );
    passes(first.as_bytes());
    let input = format!("{first}GET / HTTP/1.1\r\nHost: example.com\r\n\r\n");
    refused_after(input.as_bytes(), first.as_bytes());
    let next = format!("{first}GET / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n");
    passes(next.as_bytes());
}

// spec(NETWORK): The server can get what came before the last chunk of such a request, but never that chunk or the trailers.
#[test]
fn a_check_that_refuses_trailers_holds_the_last_chunk_until_none_follow() {
    let fed = |input: &str, piece: usize| {
        let mut check = NameCheck::injecting(NAME);
        check.refuse_trailers();
        let mut out = Vec::new();
        let fed = (input.as_bytes().chunks(piece)).try_for_each(|part| check.feed(part, &mut out));
        (String::from_utf8(out).unwrap(), fed, check.holding())
    };
    let before = "POST / HTTP/1.1\r\nHost: host.ap.internal\r\n\
                  Transfer-Encoding: chunked\r\n\r\n4\r\ndata\r\n";
    let next = "GET / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n";
    for piece in [usize::MAX, 1, 7] {
        for last in ["0\r\n", "0;ext=1\r\n"] {
            let whole = format!("{before}{last}\r\n{next}");
            assert_eq!(fed(&whole, piece), (whole.clone(), Ok(()), false));
            let held = format!("{before}{last}\r");
            assert_eq!(fed(&held, piece), (before.to_owned(), Ok(()), true));
            for trailers in ["Authorization: Bearer other\r\n\r\n", "X", "\n", "\rX"] {
                let (out, result, _) = fed(&format!("{before}{last}{trailers}"), piece);
                assert_eq!(result, Err(Refused), "{last:?} {trailers:?}");
                assert_eq!(out, before, "{last:?} {trailers:?}");
            }
        }
    }
}

// spec(NETWORK): **What the name check reads.** The proxy refuses plain HTTP that it can't check request by request: a request with no `Host` header or more than one, a `CONNECT` request or one whose target names a host, an `Upgrade` request, and a body whose length a server could read another way.
#[test]
fn a_request_the_server_could_read_another_way_is_refused() {
    let head = "POST / HTTP/1.1\r\nHost: host.ap.internal\r\n";
    for headers in [
        "Content-Length: 1\r\nContent-Length: 1\r\n",
        "Content-Length: 1\r\nTransfer-Encoding: chunked\r\n",
        "Transfer-Encoding: gzip, chunked\r\n",
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
        "Content-Length: +1\r\n",
        "Content-Length: \r\n",
        "Content-Length: 99999999999999999999999\r\n",
        "X-Folded: a\r\n b\r\n",
        "Host: host.ap.internal\r\n",
    ] {
        refused(format!("{head}{headers}\r\nx").as_bytes());
    }
    // A chunk size line needs a digit, and it and a trailer line end only
    // at CRLF, as hyper reads them.
    let bad_chunks = [
        "zz\r\n",
        "1\r\nab\r\n",
        "1\r\na\n0\r\n\r\n",
        "0\r\n\n",
        "0\r\nT: 1\n\r\n",
        "0\r\nT: 1\r\n\n",
        "0;\n\r\n\r\n",
        "\r\n\r\n",
        ";x\r\n\r\n",
        " \r\n\r\n",
    ];
    for chunks in bad_chunks {
        let input = format!("{head}Transfer-Encoding: chunked\r\n\r\n{chunks}");
        let (_, result, _) = fed(input.as_bytes(), input.len());
        assert_eq!(result, Err(Refused), "{chunks:?}");
    }
}

#[test]
fn a_request_with_no_host_of_its_own_is_refused() {
    refused(b"GET / HTTP/1.1\r\n\r\n");
    refused(b"GET / HTTP/1.0\r\n\r\n");
    refused(b"GET http://example.com/ HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n");
    refused(b"CONNECT example.com:443 HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n");
    refused(b"CONNECT / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n");
    // HTTP/2 with prior knowledge, whose names are in frames.
    refused(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
    refused(b"GET / HTTP/1.1 \r\nHost: host.ap.internal\r\n\r\n");
    // HTTP/0.9, which has no version or headers.
    refused(b"GET http://example.com/\r\n");
    refused(b"GET /\r\n");
    refused(b"GET  /x \r\n");
    refused(b"GET /\n");
    refused(b" GET /\r\n");
    refused(b"\r\nGET /\r\n");
    refused(b"GET\t/\r\n");
    refused(b"GET\x0b/\r\n");
    refused(b"GET /\r\nHost: host.ap.internal\r\n\r\n");
}

#[test]
fn any_method_is_checked() {
    passes(b"M-SEARCH * HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n");
    passes(b"x.Y_1 / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n");
    refused(b"M-SEARCH * HTTP/1.1\r\nHost: example.com\r\n\r\n");
    refused(b"get / HTTP/1.1\r\nHost: example.com\r\n\r\n");
    refused(b"PROPFIND! / HTTP/1.1\r\nHost: example.com\r\n\r\n");
}

#[test]
fn a_request_line_a_lenient_server_reads_is_refused() {
    for line in [
        "GET\t/ HTTP/1.1",
        "GET /\tHTTP/1.1",
        "GET  / HTTP/1.1",
        "GET / http/1.1",
        " GET / HTTP/1.1",
        "\tGET / HTTP/1.1",
        "GET /\x0bHTTP/1.1",
        "GET\x0b/ HTTP/1.1",
        "\x0bGET / HTTP/1.1",
    ] {
        for host in ["example.com", NAME] {
            refused(format!("{line}\r\nHost: {host}\r\n\r\n").as_bytes());
        }
    }
    // After an agreeing request too.
    let first = b"GET / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n";
    let mut input = first.to_vec();
    input.extend_from_slice(b"GET\t/ HTTP/1.1\r\nHost: example.com\r\n\r\n");
    refused_after(&input, first);
}

#[test]
fn a_request_after_a_line_of_whitespace_is_checked() {
    // Waitress skips all of these before a request line.
    for lines in [
        " \r\n",
        "\t\r\n",
        " \n",
        "\x0b\r\n",
        "\x0c\r\n",
        "\r\n \r\n",
        " \r\n\r\n",
        " \r\n\t\r\n",
    ] {
        let request = |host| format!("{lines}GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
        refused_after(request("example.com").as_bytes(), lines.as_bytes());
        passes(request(NAME).as_bytes());
        let next = format!(
            "{}GET / HTTP/1.1\r\nHost: example.com\r\n\r\n",
            request(NAME)
        );
        refused_after(next.as_bytes(), request(NAME).as_bytes());
        // A request line that only a lenient server reads.
        let lenient = format!("{lines} GET / HTTP/1.1\r\nHost: {NAME}\r\n\r\n");
        refused_after(lenient.as_bytes(), lines.as_bytes());
        // Anything else passes, as it does without the lines.
        passes(format!("{lines}ping\n").as_bytes());
        passes(format!("{lines}\0\x01").as_bytes());
    }
}

#[test]
fn an_upgrade_is_refused() {
    let first = b"GET / HTTP/1.1\r\nHost: host.ap.internal\r\n\r\n";
    let mut input = first.to_vec();
    input.extend_from_slice(b"GET / HTTP/1.1\r\nHost: host.ap.internal\r\nUpgrade: x\r\n\r\n");
    input.extend_from_slice(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n");
    refused_after(&input, first);
}

#[test]
fn a_request_cut_off_holds() {
    for input in [
        &b"GET / HTTP/1.1\r\nHost: host.ap.internal\r\n"[..],
        b"GET / HTT",
        b"POST / HTTP/1.1\r\nHost: host.ap.internal\r\nContent-Length: 4\r\n\r\nab",
    ] {
        let (_, result, holding) = fed(input, input.len());
        assert_eq!(result, Ok(()));
        assert!(holding, "{input:?}");
    }
}

#[test]
fn traffic_that_is_neither_tls_nor_http_passes() {
    passes(b"SSH-2.0-OpenSSH_9.9\r\n\x00\x00\x01\x00");
    passes(b"EHLO example.com\r\nMAIL FROM:<a@example.com>\r\n");
    passes(b"ping\n");
    passes(b"GET\r\n");
    passes(b"GET \r\n");
    passes(b"get mykey\r\n");
    passes(b"\x00\x01\x02");
}

#[test]
fn a_binary_protocol_that_starts_like_a_request_line_passes_at_once() {
    // `git clone git://`, and an anonymous LDAP bind. Neither client sends
    // more until the server answers.
    passes(b"0033git-upload-pack /project.git\0host=myserver.com\0");
    passes(b"\x30\x0c\x02\x01\x01\x60\x07\x02\x01\x03\x04\x00\x80\x00");
    // Binds whose length byte is other whitespace.
    for length in [b'\t', b'\n', 0x0b, b'\r', b' '] {
        passes(&[b'0', length, 0x02, 0x01, 0x01, 0x60]);
    }
    // A little-endian length whose first byte is whitespace, also with a
    // second byte that is whitespace, a letter, a digit, or not ASCII.
    for length in [b'\t', 0x0b, 0x0c, b' '] {
        for second in [0, b' ', b'A', b'0', 0x80] {
            passes(&[length, second, 0x00, 0x00, 0x01, 0x02, 0x03]);
        }
    }
    // Whitespace before a word that starts with a digit, and a line of only
    // whitespace.
    passes(b" 0 \x02\x01\x01\x60");
    passes(b" \r\n");
    passes(b" \r\n\r\n");
}

#[test]
fn a_request_line_with_a_control_character_is_refused() {
    for line in [
        "GET /\0 HTTP/1.1",
        "GET \0/ HTTP/1.1",
        "GET / HTTP/1.1\0",
        "GET /\0",
        " GET /\0 HTTP/1.1",
        "get /\x01 HTTP/1.1",
        "x.Y_1 /\x7f HTTP/1.1",
    ] {
        refused(format!("{line}\r\nHost: example.com\r\n\r\n").as_bytes());
    }
    // One whose method starts with a digit, with whitespace that is a
    // control character, or with one only after its line.
    refused(b"0GET\x0b/ HTTP/1.1\r\nHost: example.com\r\n\r\n");
    refused(b"0GET\x0c/ HTTP/1.1\r\nHost: example.com\r\n\r\n");
    refused(b"0GET / HTTP/1.1\r\nHost: example.com\r\n\r\n\0");
}

/// What a mail client sends before its TLS starts.
const STARTTLS: &[u8] = b"EHLO\texample.com\r\nSTARTTLS\r\n";

/// `text`, and then a client hello for `server`.
fn after(text: &[u8], server: &str) -> Vec<u8> {
    [text, &hello(server)].concat()
}

// spec(NETWORK): On a connection that starts with text, TLS that starts where the text ends, as it does after `STARTTLS`, gets the same name check as TLS from the first byte.
// spec(NETWORK): The text ends at its first control character other than tab, carriage return, or line feed.
#[test]
fn tls_where_text_ends_gets_the_hello_check() {
    passes(&after(STARTTLS, NAME));
    passes(&after(STARTTLS, "127.0.0.1"));
    refused_after(&after(STARTTLS, "other.example"), STARTTLS);
    // XMPP's TLS starts after a tag, with no line end, and a first line
    // that doesn't read as a request.
    let xmpp = b"<stream:stream><starttls/>";
    refused_after(&after(xmpp, "other.example"), xmpp);
    // So is a word that starts with a digit, and a space.
    refused_after(&after(b"0 ", "other.example"), b"0 ");
    // So is whitespace on its own.
    refused_after(&after(b" ", "other.example"), b" ");
    // Empty lines before a hello are text too, and so are lines of spaces.
    refused_after(&after(b"\r\n", "other.example"), b"\r\n");
    refused_after(&after(b" \r\n", "other.example"), b" \r\n");
    passes(&after(b" \r\n", NAME));
    // A hello cut off holds, as one from the first byte does.
    let cut = after(STARTTLS, NAME);
    let (out, result, holding) = fed(&cut[..cut.len() - 1], 3);
    assert_eq!((&out[..], result, holding), (STARTTLS, Ok(()), true));
    // Where the proxy decrypts every TLS, TLS where text ends is refused.
    let mut check = NameCheck::without_later_tls(NAME);
    let mut out = Vec::new();
    assert_eq!(check.feed(&after(STARTTLS, NAME), &mut out), Err(Refused));
    assert_eq!(out, STARTTLS);
    let mut check = NameCheck::without_later_tls(NAME);
    assert_eq!(
        check.feed(&after(b" \r\n", NAME), &mut Vec::new()),
        Err(Refused)
    );
    let mut check = NameCheck::without_later_tls(NAME);
    assert_eq!(check.feed(&hello(NAME), &mut Vec::new()), Ok(()));
}

// spec(NETWORK): On a host without URL rules, TLS that starts after the control character that ends a connection's text, as PostgreSQL's does, is neither checked nor decrypted, and a client can end its text on purpose with a control character that its server ignores.
#[test]
fn tls_after_text_that_ended_otherwise_passes_unread() {
    let ssl_request = b"\x00\x00\x00\x08\x04\xd2\x16\x2f";
    passes(&after(ssl_request, "other.example"));
    passes(&after(b"EHLO example.com\r\n\x00\r\n", "other.example"));
    // A client can end its text on purpose.
    passes(&after(b"NOOP \x01\r\nSTARTTLS\r\n", "other.example"));
    // A vertical tab ends it too, in a line of only whitespace.
    passes(&after(b"\x0b\r\n", "other.example"));
    passes(&after(b"\x0b\r\n \r\nSTARTTLS\r\n", "other.example"));
}

#[test]
fn a_first_line_that_never_ends_is_refused() {
    let mut input = b"GET /".to_vec();
    input.resize(70_000, b'a');
    let (out, result, _) = fed(&input, 4096);
    assert_eq!(result, Err(Refused));
    assert!(out.is_empty());
}

/// Whether the proxy would check a connection to `name` at `address` on
/// port 443 under `lines`, with `api.anthropic.com` as a harness host.
fn checked(lines: &str, name: Option<&str>, address: &str) -> bool {
    let instructions = parse(&format!("AGENT claude\n{lines}")).unwrap();
    let network = Network::read(&instructions).unwrap();
    let connection = Connection {
        name,
        address: address.parse().unwrap(),
        port: 443,
        request: None,
        on_your_host: false,
    };
    let decided = proxied(&network, &["api.anthropic.com"], &connection);
    assert!(decided.allows());
    decided.by_name()
}

// spec(NETWORK): **Name checks.** When a host or URL rule decides a connection, or when no rule decides one to a harness host, the attributed name must agree with whatever the protocol shows without decrypting: the TLS server name (SNI), or the `Host` header of plain HTTP.
// spec(NETWORK): Any other connection skips this check, so under `NETWORK +`, clients that resolve names on their own (DNS over HTTPS, hard-coded addresses) keep working.
#[test]
fn only_a_connection_a_name_decides_is_checked() {
    assert!(checked(
        "NETWORK -\nNETWORK +kagi.com\n",
        Some("kagi.com"),
        "1.2.3.4"
    ));
    assert!(checked("NETWORK -\n", Some("api.anthropic.com"), "1.2.3.4"));
    assert!(checked("NETWORK +\n", Some("api.anthropic.com"), "1.2.3.4"));
    assert!(checked(
        "NETWORK +\nNETWORK +kagi.com\n",
        Some("kagi.com"),
        "1.2.3.4"
    ));
    assert!(!checked("NETWORK +\n", Some("kagi.com"), "1.2.3.4"));
    assert!(!checked("NETWORK +\n", None, "1.2.3.4"));
    assert!(!checked(
        "NETWORK -\nNETWORK +1.2.3.0/24\n",
        Some("kagi.com"),
        "1.2.3.4"
    ));
    assert!(!checked(
        "NETWORK -\nNETWORK +1.2.3.0/24\n",
        None,
        "1.2.3.4"
    ));
}

// spec(NETWORK): That includes a connection that the default allows to a harness host at a cloud metadata or local address.
#[test]
fn a_harness_host_that_the_default_allows_at_a_local_address_is_checked() {
    let harness = Some("api.anthropic.com");
    for address in ["10.0.0.1", "169.254.169.254", "fd00:ec2::254"] {
        assert!(checked("NETWORK +\n", harness, address), "{address}");
        // A host rule never allows the address, so the default still decides.
        assert!(
            checked("NETWORK +\nNETWORK +anthropic.com\n", harness, address),
            "{address}"
        );
        // Any other name there, and an address alone, skip the check.
        for name in [Some("kagi.com"), None] {
            assert!(!checked("NETWORK +\n", name, address), "{address}");
        }
    }
    // An IP rule that decides it takes the check away.
    for lines in [
        "NETWORK +\nNETWORK +10.0.0.0/8\n",
        "NETWORK -\nNETWORK +10.0.0.0/8\n",
    ] {
        assert!(!checked(lines, harness, "10.0.0.1"), "{lines}");
    }
}
