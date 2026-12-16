//! A hidden secret's value, put in a request's head, by **Hidden** under
//! SECRET in SPEC.md. The proxy calls it on a TLS connection to a bound
//! host whose server name names that host, with each head that the guest
//! sends on it. The head has been read already, so its lines are whole.

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// A hidden secret's placeholder, and the value that replaces it.
#[derive(Clone, Copy)]
pub struct Swap<'a> {
    pub placeholder: &'a [u8],
    pub value: &'a [u8],
}

/// Leaves the secret's value out, so that a `{:?}` in a log, a panic, or a
/// failed `assert_eq!` can't print it.
impl fmt::Debug for Swap<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Swap")
            .field("placeholder", &self.placeholder)
            .finish_non_exhaustive()
    }
}

/// Adds `head`, a request head on a connection to `name`, to `out`, with
/// each placeholder of `swaps` replaced by its value in the headers that
/// `headers` names, in any case. In an `Authorization: Basic` header, it
/// replaces the placeholder in the decoded credentials, which it encodes
/// again. A head whose `Host` names another host is added unchanged. A
/// value that holds a line break replaces no placeholder outside `Basic`
/// credentials, so no line break is ever put in a header. A head that would
/// grow past [`LONGEST`] is added unchanged too.
///
/// Returns whether `head` carries a header that `headers` names, and each one
/// held a placeholder that it replaced, and no other key. A key's host
/// requires both, by NETWORK in SPEC.md.
pub fn inject(
    head: &[u8],
    name: &str,
    headers: &[&str],
    swaps: &[Swap],
    out: &mut Vec<u8>,
) -> bool {
    if !hosts_name(head, name) {
        out.extend_from_slice(head);
        return false;
    }
    let mut rewritten = Vec::with_capacity(head.len());
    let each = rewrite(head, headers, swaps, &mut rewritten);
    match rewritten.len() > LONGEST {
        true => {
            out.extend_from_slice(head);
            false
        }
        false => {
            out.append(&mut rewritten);
            each
        }
    }
}

/// The longest head that [`inject`] makes. A guest's head with many
/// placeholders would otherwise grow without bound.
pub const LONGEST: usize = 1024 * 1024;

/// Rewrites `head` into `out`, and returns whether the head has a header on
/// the list, and each one held only a placeholder that it replaced.
fn rewrite(head: &[u8], headers: &[&str], swaps: &[Swap], out: &mut Vec<u8>) -> bool {
    let mut lines = head.split_inclusive(|&byte| byte == b'\n');
    // The request line.
    out.extend_from_slice(lines.next().unwrap_or_default());
    let (mut any, mut each) = (false, true);
    for line in lines {
        let colon = line.iter().position(|&byte| byte == b':');
        let named = colon.filter(|&colon| {
            let field = &line[..colon];
            (headers.iter()).any(|header| header.as_bytes().eq_ignore_ascii_case(field))
        });
        let Some(colon) = named else {
            out.extend_from_slice(line);
            continue;
        };
        let (field, value) = line.split_at(colon + 1);
        out.extend_from_slice(field);
        let authorization = field[..colon].eq_ignore_ascii_case(b"authorization");
        let basic = authorization.then(|| basic(value, swaps)).flatten();
        let (value, only) = basic.unwrap_or_else(|| {
            let bearer = authorization.then(|| credentials(value, b"bearer"));
            replaced(value, bearer.flatten().unwrap_or(value), swaps)
        });
        out.extend_from_slice(&value);
        any = true;
        each &= only;
    }
    any && each
}

/// Whether `head`'s one `Host` header names `name`.
fn hosts_name(head: &[u8], name: &str) -> bool {
    let mut fields = [httparse::EMPTY_HEADER; crate::check::HEADERS];
    let mut request = httparse::Request::new(&mut fields);
    if !matches!(request.parse(head), Ok(httparse::Status::Complete(_))) {
        return false;
    }
    let mut hosts = (request.headers.iter())
        .filter(|header| header.name.eq_ignore_ascii_case("host"))
        .map(|header| header.value.trim_ascii());
    match (hosts.next(), hosts.next()) {
        (Some(host), None) => {
            crate::check::host_name(host).is_some_and(|host| host == agentfile::normal_host(name))
        }
        _ => false,
    }
}

/// `value`, with each placeholder replaced, unless a value would put a
/// line break in it, and whether one was that is the whole of `key`, the
/// part of `value` that a server reads as a key.
fn replaced(value: &[u8], key: &[u8], swaps: &[Swap]) -> (Vec<u8>, bool) {
    let mut out = value.to_vec();
    let mut only = false;
    for swap in swaps {
        let breaks = swap
            .value
            .iter()
            .any(|&byte| matches!(byte, b'\r' | b'\n' | 0));
        if !breaks && !swap.placeholder.is_empty() {
            out = replace(&out, swap.placeholder, swap.value);
            only |= key.trim_ascii() == swap.placeholder;
        }
    }
    (out, only)
}

/// What follows `scheme` and its spaces in an `Authorization` header's
/// `value`, if it starts with that scheme, in any case.
fn credentials<'a>(value: &'a [u8], scheme: &[u8]) -> Option<&'a [u8]> {
    let (named, rest) = value.trim_ascii_start().split_at_checked(scheme.len())?;
    let spaces = rest.iter().take_while(|&&byte| byte == b' ').count();
    (named.eq_ignore_ascii_case(scheme) && spaces > 0).then(|| &rest[spaces..])
}

/// An `Authorization` header's `value`, after its colon, with the
/// placeholders replaced in its credentials, and whether one was and nothing
/// follows them, if it is `Basic`, and its credentials decode.
fn basic(value: &[u8], swaps: &[Swap]) -> Option<(Vec<u8>, bool)> {
    let token = credentials(value, b"basic")?;
    let before = value.len() - token.len();
    let length = token
        .iter()
        .take_while(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        .count();
    let (token, rest) = token.split_at(length);
    let decoded = STANDARD.decode(token).ok()?;
    let mut swapped = decoded.clone();
    for swap in swaps {
        if !swap.placeholder.is_empty() {
            swapped = replace(&swapped, swap.placeholder, swap.value);
        }
    }
    let mut out = value[..before].to_vec();
    out.extend_from_slice(STANDARD.encode(&swapped).as_bytes());
    out.extend_from_slice(rest);
    let only = swapped != decoded && rest.trim_ascii().is_empty();
    Some((out, only))
}

/// `bytes`, with each `from` replaced by `to`.
fn replace(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at..].starts_with(from) {
            out.extend_from_slice(to);
            at += from.len();
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    out
}
