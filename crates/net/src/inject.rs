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
/// held only a placeholder that it replaced, alone or after `Bearer`. A key's
/// host requires that, by NETWORK in SPEC.md.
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
/// the list, and each one held only a placeholder that it replaced. `Basic`
/// credentials never hold only that, because they can hold a second key.
fn rewrite(head: &[u8], headers: &[&str], swaps: &[Swap], out: &mut Vec<u8>) -> bool {
    let mut lines = head.split_inclusive(|&byte| byte == b'\n');
    // The request line.
    out.extend_from_slice(lines.next().unwrap_or_default());
    let (mut any, mut each) = (false, true);
    for line in lines {
        let colon = line.iter().position(|&byte| byte == b':');
        let field = &line[..colon.unwrap_or_default()];
        let is = |header: &&str| header.as_bytes().eq_ignore_ascii_case(field);
        let Some(colon) = colon.filter(|_| headers.iter().any(is)) else {
            out.extend_from_slice(line);
            continue;
        };
        let (field, value) = line.split_at(colon + 1);
        out.extend_from_slice(field);
        let authorization = field[..colon].eq_ignore_ascii_case(b"authorization");
        let basic = authorization.then(|| basic(value, swaps)).flatten();
        let (value, only) = match basic {
            Some(value) => (value, false),
            None => {
                let bearer = authorization.then(|| credentials(value, b"bearer"));
                replaced(value, bearer.flatten().unwrap_or(value), swaps)
            }
        };
        out.extend_from_slice(&value);
        any = true;
        each &= only;
    }
    any && each
}

/// Whether the query of `head`'s target has a parameter that `names` holds,
/// once its escapes are decoded, in the same case. A byte order mark before
/// the name doesn't count, because Google drops it.
pub fn has_parameter(head: &[u8], names: &[&str]) -> bool {
    let query = target(head).and_then(|target| target.split_once('?'));
    query.is_some_and(|(_, query)| {
        query.split('&').any(|parameter| {
            let name = parameter.split('=').next().unwrap_or_default();
            agentfile::percent_decoded(name)
                .is_some_and(|name| names.contains(&name.trim_start_matches('\u{feff}')))
        })
    })
}

/// Whether the path of `head`'s target is one of `paths`, once its escapes
/// are decoded, in the same case. A backslash counts as a slash, and an empty
/// part of the path doesn't count, because Google reads a path so.
pub fn has_path(head: &[u8], paths: &[&str]) -> bool {
    let path = target(head).and_then(|target| target.split(['?', '#']).next());
    path.and_then(agentfile::percent_decoded)
        .is_some_and(|path| paths.iter().any(|named| parts(&path).eq(parts(named))))
}

/// Whether `head` has a header that `names` holds, in any case.
pub fn has_header(head: &[u8], names: &[&str]) -> bool {
    let mut fields = [httparse::EMPTY_HEADER; crate::check::HEADERS];
    parsed(head, &mut fields).is_some_and(|request| {
        let mut fields = request.headers.iter().map(|header| header.name);
        fields.any(|field| names.iter().any(|name| name.eq_ignore_ascii_case(field)))
    })
}

/// Whether a header of `head`, whatever its name, has a value that contains
/// one of `texts`, in any case.
pub fn has_value(head: &[u8], texts: &[&str]) -> bool {
    let mut fields = [httparse::EMPTY_HEADER; crate::check::HEADERS];
    let holds = |value: &[u8], text: &str| {
        let mut windows = value.windows(text.len());
        windows.any(|window| window.eq_ignore_ascii_case(text.as_bytes()))
    };
    parsed(head, &mut fields).is_some_and(|request| {
        let mut values = request.headers.iter().map(|header| header.value);
        values.any(|value| texts.iter().any(|text| holds(value, text)))
    })
}

/// The parts of `path` between its slashes, without the empty ones.
fn parts(path: &str) -> impl Iterator<Item = &str> {
    path.split(['/', '\\']).filter(|part| !part.is_empty())
}

/// The target of `head`, a whole request head, or `None` if it doesn't read.
fn target(head: &[u8]) -> Option<&str> {
    let mut fields = [httparse::EMPTY_HEADER; crate::check::HEADERS];
    parsed(head, &mut fields).and_then(|request| request.path)
}

/// `head`, a whole request head, with its headers in `fields`, or `None` if
/// it doesn't read.
fn parsed<'h, 'b>(
    head: &'b [u8],
    fields: &'h mut [httparse::Header<'b>],
) -> Option<httparse::Request<'h, 'b>> {
    let mut request = httparse::Request::new(fields);
    matches!(request.parse(head), Ok(httparse::Status::Complete(_))).then_some(request)
}

/// Whether `head`'s one `Host` header names `name`.
fn hosts_name(head: &[u8], name: &str) -> bool {
    let mut fields = [httparse::EMPTY_HEADER; crate::check::HEADERS];
    let Some(request) = parsed(head, &mut fields) else {
        return false;
    };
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
/// placeholders replaced in its credentials, if it is `Basic`, and its
/// credentials decode.
fn basic(value: &[u8], swaps: &[Swap]) -> Option<Vec<u8>> {
    let token = credentials(value, b"basic")?;
    let before = value.len() - token.len();
    let length = token
        .iter()
        .take_while(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        .count();
    let (token, rest) = token.split_at(length);
    let mut swapped = STANDARD.decode(token).ok()?;
    for swap in swaps {
        if !swap.placeholder.is_empty() {
            swapped = replace(&swapped, swap.placeholder, swap.value);
        }
    }
    let mut out = value[..before].to_vec();
    out.extend_from_slice(STANDARD.encode(&swapped).as_bytes());
    out.extend_from_slice(rest);
    Some(out)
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
