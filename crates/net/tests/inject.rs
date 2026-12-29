//! A hidden secret's value in a request head, by **Hidden** under SECRET in
//! SPEC.md. The proxy's own tests drive it over TLS. These check each
//! header on its own.

use net::{NameCheck, Swap, has_header, has_parameter, has_path, has_value, inject};

const NAME: &str = "api.example.com";
const PLACEHOLDER: &[u8] = b"0123456789abcdef0123456789abcdef";
const VALUE: &[u8] = b"sk-real-value";
const HEADERS: &[&str] = &["Authorization", "x-api-key"];

fn injected(head: &str) -> String {
    injecting(head, VALUE).0
}

/// `head` with `value` put in, and whether each header on the list held
/// only the placeholder.
fn injecting(head: &str, value: &[u8]) -> (String, bool) {
    let swaps = [Swap {
        placeholder: PLACEHOLDER,
        value,
    }];
    let mut out = Vec::new();
    let held = inject(head.as_bytes(), NAME, HEADERS, &swaps, &mut out);
    (String::from_utf8(out).unwrap(), held)
}

fn placeholder() -> &'static str {
    std::str::from_utf8(PLACEHOLDER).unwrap()
}

// spec(SECRET): in request headers on the adapter's allowlist (for example, `Authorization` and `x-api-key`), never in query strings or bodies
#[test]
fn only_the_headers_on_the_allowlist_get_the_value() {
    let p = placeholder();
    let head = format!(
        "GET /?key={p} HTTP/1.1\r\nHost: {NAME}\r\nauthorization: Bearer {p}\r\n\
         X-API-KEY: {p}\r\nX-Other: {p}\r\n\r\n"
    );
    assert_eq!(
        injected(&head),
        format!(
            "GET /?key={p} HTTP/1.1\r\nHost: {NAME}\r\nauthorization: Bearer sk-real-value\r\n\
             X-API-KEY: sk-real-value\r\nX-Other: {p}\r\n\r\n"
        )
    );
}

// spec(SECRET): In an `Authorization: Basic` header, which git sends over HTTPS, the proxy decodes the credentials, replaces the placeholder in them, and encodes them again.
#[test]
fn basic_credentials_are_decoded_replaced_and_encoded_again() {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    let p = placeholder();
    let sent = STANDARD.encode(format!("x-access-token:{p}"));
    let real = STANDARD.encode("x-access-token:sk-real-value");
    let head = format!("GET / HTTP/1.1\r\nHost: {NAME}\r\nAuthorization: basic  {sent}\r\n\r\n");
    assert_eq!(
        injected(&head),
        format!("GET / HTTP/1.1\r\nHost: {NAME}\r\nAuthorization: basic  {real}\r\n\r\n")
    );
    // Credentials that don't decode are read as any other value.
    let broken = format!("GET / HTTP/1.1\r\nHost: {NAME}\r\nAuthorization: Basic {p}!\r\n\r\n");
    assert_eq!(
        injected(&broken),
        format!("GET / HTTP/1.1\r\nHost: {NAME}\r\nAuthorization: Basic sk-real-value!\r\n\r\n")
    );
}

// spec(SECRET): On any other connection, the placeholder passes through unchanged.
#[test]
fn a_head_whose_host_names_another_host_passes_unchanged() {
    let p = placeholder();
    for host in ["other.example.com", "api.example.com.evil", ""] {
        let head = format!("GET / HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {p}\r\n\r\n");
        assert_eq!(injected(&head), head, "{host}");
    }
    // Two `Host` headers name no one host.
    let two = format!(
        "GET / HTTP/1.1\r\nHost: {NAME}\r\nHost: other.example.com\r\nx-api-key: {p}\r\n\r\n"
    );
    assert_eq!(injected(&two), two);
    // A port, a final dot, and another case still name the host.
    let named = format!("GET / HTTP/1.1\r\nHost: API.example.com.:443\r\nx-api-key: {p}\r\n\r\n");
    assert!(injected(&named).contains("x-api-key: sk-real-value\r\n"));
}

// spec(SECRET): A value that holds a line break replaces the placeholder only in `Basic` credentials, where it is encoded, so the proxy never puts a line break in a header.
#[test]
fn a_value_with_a_line_break_is_never_put_in_a_header() {
    // A server can end a line at either byte alone.
    for value in ["one\r\nX-Injected: two", "one\nX: two", "one\rX: two"] {
        goes_only_in_basic_credentials(value);
    }
}

// spec(SECRET): A value that holds a NUL byte is treated as one that holds a line break is.
#[test]
fn a_value_with_a_nul_byte_is_never_put_in_a_header() {
    goes_only_in_basic_credentials("one\0two");
}

/// Checks that `value` goes in no header as it is, but does go in `Basic`
/// credentials, which are encoded.
#[track_caller]
fn goes_only_in_basic_credentials(value: &str) {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    let p = placeholder();
    for header in ["x-api-key:", "Authorization: Bearer"] {
        let head = format!("GET / HTTP/1.1\r\nHost: {NAME}\r\n{header} {p}\r\n\r\n");
        assert_eq!(injecting(&head, value.as_bytes()).0, head);
    }
    let basic = |key: &str| {
        let credentials = STANDARD.encode(format!("git:{key}"));
        format!("GET / HTTP/1.1\r\nHost: {NAME}\r\nAuthorization: Basic {credentials}\r\n\r\n")
    };
    assert_eq!(injecting(&basic(p), value.as_bytes()).0, basic(value));
}

#[test]
fn a_head_that_would_grow_too_long_passes_unchanged() {
    let p = placeholder();
    let keys: String = (0..64).map(|_| format!("x-api-key: {p}\r\n")).collect();
    let head = format!("GET / HTTP/1.1\r\nHost: {NAME}\r\n{keys}\r\n");
    let value = vec![b'v'; net::LONGEST / 32];
    let swaps = [Swap {
        placeholder: PLACEHOLDER,
        value: &value,
    }];
    let mut out = Vec::new();
    assert!(!inject(head.as_bytes(), NAME, HEADERS, &swaps, &mut out));
    assert_eq!(out, head.as_bytes());
}

#[test]
fn it_says_whether_each_header_on_the_allowlist_held_a_placeholder() {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    let p = placeholder();
    let held = |host: &str, headers: &str| {
        let head = format!("POST / HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n");
        injecting(&head, VALUE).1
    };
    let mine = STANDARD.encode("git:mine");
    assert!(held(NAME, &format!("x-api-key: {p}\r\nX-Other: mine\r\n")));
    assert!(held(
        NAME,
        &format!("Authorization: Bearer {p}\r\nX-API-KEY: {p}\r\n")
    ));
    // A header on the list that holds a key of its own.
    assert!(!held(
        NAME,
        &format!("x-api-key: {p}\r\nAuthorization: Bearer mine\r\n")
    ));
    assert!(!held(
        NAME,
        &format!("Authorization: Bearer {p}\r\nAuthorization: mine\r\n")
    ));
    assert!(!held(
        NAME,
        &format!("Authorization: Basic {mine}\r\nx-api-key: {p}\r\n")
    ));
    // None on the list, and a head for another host.
    assert!(!held(NAME, &format!("X-Other: {p}\r\n")));
    assert!(!held("other.example.com", &format!("x-api-key: {p}\r\n")));
}

#[test]
fn it_says_whether_a_header_held_a_placeholder_and_nothing_else() {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    let p = placeholder();
    let held = |header: &str| {
        let head = format!("GET / HTTP/1.1\r\nHost: {NAME}\r\n{header}\r\n\r\n");
        injecting(&head, VALUE)
    };
    for header in [
        format!("Authorization: {p}"),
        format!("Authorization:Bearer {p}"),
        format!("authorization: \tbearer  {p} \t"),
        format!("x-api-key:{p}"),
    ] {
        assert!(held(&header).1, "{header}");
    }
    // Each still gets the value, as a hidden secret's host takes it.
    for header in [
        format!("Authorization: Bearer mine {p}"),
        format!("Authorization: Bearer {p} mine"),
        format!("Authorization: Bearer {p},Bearer mine"),
        format!("Authorization: Bearer {p}{p}"),
        format!("Authorization: Bearer{p}"),
        format!("Authorization: mine {p}"),
        format!("Authorization: Basic {p}!"),
        format!("x-api-key: mine,{p}"),
        format!("x-api-key: mine {p}"),
        format!("x-api-key: Bearer {p}"),
        format!("x-api-key: {p}mine"),
    ] {
        let (head, held) = held(&header);
        assert!(!held, "{header}");
        assert!(head.contains("sk-real-value"), "{head}");
    }
    // `Basic` credentials can hold a key on either side of the colon.
    for text in [
        format!("mine:{p}"),
        format!("{p}:mine"),
        format!(":{p}"),
        p.to_owned(),
    ] {
        let basic = STANDARD.encode(&text);
        assert!(!held(&format!("Authorization: Basic {basic}")).1, "{text}");
    }
}

#[test]
fn it_says_whether_the_query_has_a_parameter_of_a_name() {
    let has = |target: &str| {
        let head = format!("GET {target} HTTP/1.1\r\nHost: {NAME}\r\nX-Other: /?key=1\r\n\r\n");
        has_parameter(head.as_bytes(), &["access_token", "$key"])
    };
    for target in [
        "/?access_token=1",
        "/?access_token",
        "/?access%5Ftoken=1",
        "/?%61ccess%5ftoken=1",
        "/?$key=1",
        "/?%24key=1",
        "/?a=1&access_token=1",
        "/?%EF%BB%BF$key=1",
        "/?\u{feff}$key=1",
        "/?%zz=1&&access_token=1",
        "*?access_token=1",
    ] {
        assert!(has(target), "{target}");
    }
    for target in [
        "/",
        "/?",
        "/access_token=1",
        "/%3Faccess_token=1",
        "/?a=access_token",
        "/?a=1%26access_token=1",
        "/?my_access_token=1",
        "/?access_token2=1",
        "/?Access_Token=1",
        "/?access%255Ftoken=1",
        "/?access_token%=1",
        "/?key=1",
    ] {
        assert!(!has(target), "{target}");
    }
    // An empty line before the request line is read as the server reads it.
    let late = format!("\r\nGET /?$key=1 HTTP/1.1\r\nHost: {NAME}\r\n\r\n");
    assert!(has_parameter(late.as_bytes(), &["$key"]));
}

#[test]
fn it_says_whether_the_path_is_one_of_a_list() {
    let has = |target: &str| {
        let head = format!("POST {target} HTTP/1.1\r\nHost: {NAME}\r\nX-Other: /batch\r\n\r\n");
        has_path(head.as_bytes(), &["/batch", "/upload/batch"])
    };
    for target in [
        "/batch",
        "/batch?a=1",
        "/batch?%zz",
        "/batch#a?b",
        "/batch/",
        "//batch//",
        "/\\batch\\",
        "/%62atch",
        "/b%61%74ch",
        "/upload/batch",
        "/upload//%62atch",
        "\\upload\\batch",
        "/batch%2F",
        "/upload%2Fbatch",
        "/upload%5Cbatch",
    ] {
        assert!(has(target), "{target}");
    }
    for target in [
        "/",
        "/?/batch",
        "/#/batch",
        "/Batch",
        "/batches",
        "/batch/a",
        "/a/batch",
        "/upload",
        "/uploadbatch",
        "/%2562atch",
        "/batch%zz",
        "/batch;a=1",
        "*",
    ] {
        assert!(!has(target), "{target}");
    }
    // An empty line before the request line is read as the server reads it.
    let late = format!("\r\nPOST /batch HTTP/1.1\r\nHost: {NAME}\r\n\r\n");
    assert!(has_path(late.as_bytes(), &["/batch"]));
}

#[test]
fn it_says_whether_a_head_has_a_header_of_a_list() {
    let has = |fields: &str| {
        let head = format!("POST /?X-Key: HTTP/1.1\r\nHost: {NAME}\r\n{fields}\r\n\r\n");
        has_header(head.as_bytes(), &["X-Key", "X-Token"])
    };
    for fields in ["X-Key: a", "x-token:", "Accept: a\r\nX-KEY: a"] {
        assert!(has(fields), "{fields}");
    }
    for fields in ["Accept: X-Key", "X-Key-Id: a", "My-X-Key: a", "X_Key: a"] {
        assert!(!has(fields), "{fields}");
    }
    // An empty line before the request line is read as the server reads it.
    let late = format!("\r\nPOST / HTTP/1.1\r\nHost: {NAME}\r\nX-Key: a\r\n\r\n");
    assert!(has_header(late.as_bytes(), &["X-Key"]));
}

#[test]
fn it_says_whether_a_header_s_value_holds_one_of_a_list() {
    let has = |fields: &str| {
        let head = format!("POST /?a/form HTTP/1.1\r\nHost: {NAME}\r\n{fields}\r\n\r\n");
        has_value(head.as_bytes(), &["a/form", "b/form"])
    };
    for fields in [
        "Content-Type: a/form",
        "Content-Type:B/Form",
        "X-Other: a/form",
        "X-Other: xa/formx",
        "X-Other: \u{feff}a/form\u{a0}",
        "X-Other: a/json, a/form",
        "Content-Type: a/json\r\nContent-Type: a/form",
        "Content-Type: a/form\r\nContent-Type: a/json",
    ] {
        assert!(has(fields), "{fields}");
    }
    for fields in [
        "Content-Type: a/json",
        "Content-Type:",
        "Content-Type: form",
        "Content-Type: a /form",
        "Content-Type: a%2Fform",
        "Content-Type: a/for\r\nContent-Type: m",
    ] {
        assert!(!has(fields), "{fields}");
    }
    // An empty line before the request line is read as the server reads it.
    let late = format!("\r\nPOST / HTTP/1.1\r\nHost: {NAME}\r\nX: a/form\r\n\r\n");
    assert!(has_value(late.as_bytes(), &["a/form"]));
}

#[test]
fn the_injecting_check_rewrites_each_head_and_passes_bodies_unread() {
    let p = placeholder();
    let first = format!(
        "POST /a HTTP/1.1\r\nHost: {NAME}\r\nx-api-key: {p}\r\nContent-Length: 32\r\n\r\n{p}"
    );
    let second = format!("GET /b HTTP/1.1\r\nHost: other.example.com\r\nx-api-key: {p}\r\n\r\n");
    let input = [first.as_bytes(), second.as_bytes()].concat();
    let swaps = [Swap {
        placeholder: PLACEHOLDER,
        value: VALUE,
    }];
    // Fed a byte at a time, so a head is rewritten only once it is whole.
    let mut check = NameCheck::injecting(NAME);
    let mut out = Vec::new();
    for byte in input.chunks(1) {
        check
            .feed_rewriting(byte, &mut out, &mut |_| true, &mut |head, out| {
                inject(head, NAME, HEADERS, &swaps, out);
            })
            .unwrap();
    }
    let expected = format!(
        "POST /a HTTP/1.1\r\nHost: {NAME}\r\nx-api-key: sk-real-value\r\nContent-Length: 32\r\n\r\n{p}{second}"
    );
    assert_eq!(String::from_utf8(out).unwrap(), expected);
    // The check for a host with URL rules still refuses another host.
    let mut strict = NameCheck::requests(NAME);
    assert!(strict.feed(second.as_bytes(), &mut Vec::new()).is_err());
}

#[test]
fn swap_debug_leaves_the_secret_value_out() {
    let swap = Swap {
        placeholder: PLACEHOLDER,
        value: VALUE,
    };
    let value_bytes = format!("{:?}", swap.value);
    let placeholder_bytes = format!("{:?}", swap.placeholder);
    let shown = format!("{swap:?}");
    assert!(!shown.contains(&value_bytes), "{shown}");
    assert!(!shown.contains("sk-real-value"), "{shown}");
    assert!(!shown.contains("value:"), "{shown}");
    assert!(shown.contains("Swap"), "{shown}");
    assert!(shown.contains(&placeholder_bytes), "{shown}");
    assert!(shown.contains(".."), "{shown}");

    let pretty = format!("{swap:#?}");
    assert!(!pretty.contains("115"), "{pretty}");
    assert!(!pretty.contains("sk-real-value"), "{pretty}");
    assert!(!pretty.contains("value:"), "{pretty}");
}
