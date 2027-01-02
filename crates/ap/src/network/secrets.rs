//! The hidden secrets that the network process puts in requests, by
//! **Hidden** under SECRET in SPEC.md. `ap run` sends them once the process
//! has sent its authority, on the socket that its lookups use, so that a
//! value is never in the process's arguments or its environment.

use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
#[cfg(target_os = "macos")]
use std::os::unix::net::UnixDatagram;
use std::time::Duration;
#[cfg(target_os = "macos")]
use std::time::Instant;

use agentfile::Harness;
use net::Swap;

use crate::adapter;

/// A hidden secret, whose value stays out of the run process and the guest.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Hidden {
    pub name: String,
    /// The value from your host.
    pub value: Vec<u8>,
    /// What the guest holds instead, random for each run.
    pub placeholder: Vec<u8>,
    /// The hosts it is bound to.
    pub hosts: Vec<String>,
    /// Every request to its hosts must carry it, as for `AUTH key`.
    pub required: bool,
}

/// Leaves the secret's value out, so that a `{:?}` in a log, a panic, or a
/// failed `assert_eq!` can't print it.
impl fmt::Debug for Hidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hidden")
            .field("name", &self.name)
            .field("placeholder", &self.placeholder)
            .field("hosts", &self.hosts)
            .field("required", &self.required)
            .finish_non_exhaustive()
    }
}

/// What the network process puts in requests: the headers the harness's
/// adapter lets it fill, and the hidden secrets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Injection {
    pub headers: Vec<String>,
    /// The query parameters that no request to a key's host may have.
    pub parameters: Vec<String>,
    /// The paths that no request to a key's host may have.
    pub paths: Vec<String>,
    /// The headers that no request to a key's host may have.
    pub refused_headers: Vec<String>,
    /// What no header's value may hold in a request to a key's host.
    pub values: Vec<String>,
    pub secrets: Vec<Hidden>,
}

/// Whether a secret bound to `host` is bound to `name`: in any case, and
/// with or without a trailing dot on either.
pub fn same_host(host: &str, name: &str) -> bool {
    agentfile::normal_host(host) == agentfile::normal_host(name)
}

/// The bytes sent at once.
const CHUNK: usize = 16 * 1024;
/// The most bytes the network process takes.
const LONGEST: usize = 16 * 1024 * 1024;

impl Injection {
    /// `secrets`, in a run of `harness`.
    pub fn new(harness: Harness, secrets: Vec<Hidden>) -> Injection {
        let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        Injection {
            headers: owned(adapter::headers(harness)),
            parameters: owned(adapter::parameters(harness)),
            paths: owned(adapter::paths(harness)),
            refused_headers: owned(adapter::refused_headers(harness)),
            values: owned(adapter::values(harness)),
            secrets,
        }
    }

    /// Whether a hidden secret is bound to `name`.
    pub fn binds(&self, name: &str) -> bool {
        self.bound(name).next().is_some()
    }

    /// The placeholders, and their values, of the secrets bound to `name`. On
    /// a key's host, the key's alone, so that no other secret's placeholder
    /// lets a request through to it.
    pub fn swaps(&self, name: &str) -> Vec<Swap<'_>> {
        let required = self.requires(name);
        self.bound(name)
            .filter(|secret| secret.required == required)
            .map(|secret| Swap {
                placeholder: &secret.placeholder,
                value: &secret.value,
            })
            .collect()
    }

    /// Whether `name` is a key's host, where every request must carry the
    /// key's placeholder, and gets refused without it.
    pub fn requires(&self, name: &str) -> bool {
        self.bound(name).any(|secret| secret.required)
    }

    /// The secrets bound to `name`.
    fn bound(&self, name: &str) -> impl Iterator<Item = &Hidden> {
        (self.secrets.iter())
            .filter(move |secret| secret.hosts.iter().any(|host| same_host(host, name)))
    }

    /// The headers, as [`net::inject`] takes them.
    pub fn header_names(&self) -> Vec<&str> {
        self.headers.iter().map(String::as_str).collect()
    }

    /// The parameters, as [`net::has_parameter`] takes them.
    pub fn parameter_names(&self) -> Vec<&str> {
        self.parameters.iter().map(String::as_str).collect()
    }

    /// The paths, as [`net::has_path`] takes them.
    pub fn path_names(&self) -> Vec<&str> {
        self.paths.iter().map(String::as_str).collect()
    }

    /// The refused headers, as [`net::has_header`] takes them.
    pub fn refused_header_names(&self) -> Vec<&str> {
        self.refused_headers.iter().map(String::as_str).collect()
    }

    /// The headers' values, as [`net::has_value`] takes them.
    pub fn value_texts(&self) -> Vec<&str> {
        self.values.iter().map(String::as_str).collect()
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for names in [
            &self.headers,
            &self.parameters,
            &self.paths,
            &self.refused_headers,
            &self.values,
        ] {
            count(&mut out, names.len());
            for name in names {
                field(&mut out, name.as_bytes());
            }
        }
        count(&mut out, self.secrets.len());
        for secret in &self.secrets {
            field(&mut out, secret.name.as_bytes());
            field(&mut out, &secret.value);
            field(&mut out, &secret.placeholder);
            count(&mut out, secret.hosts.len());
            for host in &secret.hosts {
                field(&mut out, host.as_bytes());
            }
            out.push(u8::from(secret.required));
        }
        out
    }

    fn decode(mut bytes: &[u8]) -> Option<Injection> {
        let bytes = &mut bytes;
        let text = |bytes: &mut &[u8]| String::from_utf8(take(bytes)?.to_vec()).ok();
        let texts = |bytes: &mut &[u8]| {
            (0..number(bytes)?)
                .map(|_| text(bytes))
                .collect::<Option<Vec<_>>>()
        };
        let (headers, parameters) = (texts(bytes)?, texts(bytes)?);
        let paths = texts(bytes)?;
        let (refused_headers, values) = (texts(bytes)?, texts(bytes)?);
        let secrets = (0..number(bytes)?)
            .map(|_| {
                Some(Hidden {
                    name: text(bytes)?,
                    value: take(bytes)?.to_vec(),
                    placeholder: take(bytes)?.to_vec(),
                    hosts: texts(bytes)?,
                    required: flag(bytes)?,
                })
            })
            .collect::<Option<_>>()?;
        bytes.is_empty().then_some(Injection {
            headers,
            parameters,
            paths,
            refused_headers,
            values,
            secrets,
        })
    }

    /// Sends this to the network process on `socket`, which keeps message
    /// boundaries: its length, then its bytes, a piece at a time.
    pub fn send(&self, socket: BorrowedFd) -> io::Result<()> {
        let bytes = self.encode();
        send(socket, &(bytes.len() as u64).to_le_bytes())?;
        bytes
            .chunks(CHUNK)
            .try_for_each(|chunk| send(socket, chunk))
    }

    /// What [`Injection::send`] sent on `socket`, which waits as its
    /// timeout says.
    pub fn receive(socket: BorrowedFd) -> io::Result<Injection> {
        let unreadable = || io::Error::other("the hidden secrets don't read");
        let mut buffer = vec![0; CHUNK];
        let length = receive(socket, &mut buffer)?;
        let length: [u8; 8] = buffer[..length].try_into().map_err(|_| unreadable())?;
        let length = u64::from_le_bytes(length) as usize;
        if length > LONGEST {
            return Err(unreadable());
        }
        let mut bytes = Vec::with_capacity(length);
        while bytes.len() < length {
            let read = receive(socket, &mut buffer)?;
            if read == 0 || bytes.len() + read > length {
                return Err(unreadable());
            }
            bytes.extend_from_slice(&buffer[..read]);
        }
        Injection::decode(&bytes).ok_or_else(unreadable)
    }
}

fn count(out: &mut Vec<u8>, count: usize) {
    out.extend((count as u32).to_le_bytes());
}

fn field(out: &mut Vec<u8>, bytes: &[u8]) {
    count(out, bytes.len());
    out.extend_from_slice(bytes);
}

fn number(bytes: &mut &[u8]) -> Option<usize> {
    let (number, rest) = bytes.split_first_chunk::<4>()?;
    *bytes = rest;
    Some(u32::from_le_bytes(*number) as usize)
}

fn flag(bytes: &mut &[u8]) -> Option<bool> {
    let (&flag, rest) = bytes.split_first()?;
    *bytes = rest;
    match flag {
        0 | 1 => Some(flag == 1),
        _ => None,
    }
}

fn take<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let length = number(bytes)?;
    let (taken, rest) = (bytes.len() >= length).then(|| bytes.split_at(length))?;
    *bytes = rest;
    Some(taken)
}

/// Sends one message on `socket`, and waits for room for it.
fn send(socket: BorrowedFd, message: &[u8]) -> io::Result<()> {
    let sent = loop {
        // SAFETY: `message` is valid for the bytes the call reads.
        let sent = unsafe {
            libc::send(
                socket.as_raw_fd(),
                message.as_ptr().cast(),
                message.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        // Linux waits in the call. macOS says that there is no room instead,
        // until there is, or the other end closes.
        let full = cfg!(target_os = "macos")
            && sent == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::ENOBUFS);
        if !full {
            break sent;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "macOS has no call that waits for room in a datagram socket"
        )]
        std::thread::sleep(Duration::from_millis(1));
    };
    match sent {
        -1 => Err(io::Error::last_os_error()),
        sent if sent as usize == message.len() => Ok(()),
        _ => Err(io::Error::other(
            "a message to the network process was cut short",
        )),
    }
}

/// Reads the next message on `socket` into `buffer`, and returns its length,
/// or 0 once the other end has closed. It waits as the socket's timeout says.
#[cfg(target_os = "linux")]
pub(super) fn receive(socket: BorrowedFd, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: `buffer` has room for the bytes the call writes.
        let read = unsafe {
            libc::recv(
                socket.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                0,
            )
        };
        match read {
            -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            -1 => return Err(io::Error::last_os_error()),
            read => return Ok(read as usize),
        }
    }
}

/// How long a wait on macOS lasts before it looks at whether the other end
/// has closed, which doesn't end the wait.
#[cfg(target_os = "macos")]
const LOOK_EVERY: Duration = Duration::from_millis(50);

/// Reads the next message on `socket` into `buffer`, and returns its length,
/// or 0 once the other end has closed. It waits as the socket's timeout says.
#[cfg(target_os = "macos")]
pub(super) fn receive(socket: BorrowedFd, buffer: &mut [u8]) -> io::Result<usize> {
    let timeout = UnixDatagram::from(socket.try_clone_to_owned()?).read_timeout()?;
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    loop {
        if let Some(read) = super::proxy::recv(socket.as_raw_fd(), buffer)? {
            return Ok(read);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        guest::linux::readable_within(socket, LOOK_EVERY.as_millis() as libc::c_int)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_injection_reads_back_as_it_was_sent() {
        let injection = Injection {
            headers: vec!["Authorization".into(), "x-api-key".into()],
            parameters: vec!["access_token".into()],
            paths: vec!["/batch".into()],
            refused_headers: vec!["X-Goog-Upload-Header-Authorization".into()],
            values: vec!["application/x-www-form-urlencoded".into()],
            secrets: vec![
                Hidden {
                    name: "STRIPE_API_KEY".into(),
                    value: vec![b'v'; 3 * CHUNK],
                    placeholder: b"0123".to_vec(),
                    hosts: vec!["api.stripe.com".into()],
                    required: false,
                },
                Hidden {
                    hosts: vec!["api.anthropic.com".into()],
                    required: true,
                    ..Hidden::default()
                },
                Hidden::default(),
            ],
        };
        let (mine, theirs) = super::super::link().unwrap();
        use std::os::fd::AsFd;
        injection.send(mine.as_fd()).unwrap();
        assert_eq!(Injection::receive(theirs.as_fd()).unwrap(), injection);
        assert!(injection.binds("API.stripe.com."));
        assert!(!injection.binds("stripe.com"));
        assert!(!injection.requires("api.stripe.com"));
        assert!(injection.requires("API.anthropic.com."));
        // Bytes that stop short don't read.
        let bytes = injection.encode();
        assert_eq!(Injection::decode(&bytes[..bytes.len() - 1]), None);
    }

    // spec(SECRET): A bound host matches in any case, with or without a final dot.
    #[test]
    fn a_bound_host_matches_in_any_case_with_or_without_a_final_dot() {
        for host in ["github.com", "GitHub.com", "github.com.", "GITHUB.COM."] {
            assert!(same_host(host, "github.com"), "{host}");
            assert!(same_host("github.com", host), "{host}");
        }
        for host in [
            "gist.github.com",
            "github.com.evil",
            "github.com..",
            "",
            ".",
        ] {
            assert!(!same_host(host, "github.com"), "{host}");
        }
    }

    #[test]
    fn hidden_and_injection_debug_leave_the_secret_value_out() {
        let secret_text = "sk-real-value";
        let hidden = Hidden {
            name: "STRIPE_API_KEY".into(),
            value: secret_text.as_bytes().to_vec(),
            placeholder: b"0123".to_vec(),
            hosts: vec!["api.stripe.com".into()],
            required: true,
        };
        let injection = Injection {
            headers: vec!["Authorization".into()],
            parameters: Vec::new(),
            paths: Vec::new(),
            refused_headers: Vec::new(),
            values: Vec::new(),
            secrets: vec![hidden.clone()],
        };
        let value_bytes = format!("{:?}", hidden.value);
        let placeholder_bytes = format!("{:?}", hidden.placeholder);

        let hidden_debug = format!("{hidden:?}");
        assert!(!hidden_debug.contains(&value_bytes), "{hidden_debug}");
        assert!(!hidden_debug.contains(secret_text), "{hidden_debug}");
        assert!(!hidden_debug.contains("value:"), "{hidden_debug}");
        assert!(hidden_debug.contains("Hidden"), "{hidden_debug}");
        assert!(hidden_debug.contains("STRIPE_API_KEY"), "{hidden_debug}");
        assert!(hidden_debug.contains(&placeholder_bytes), "{hidden_debug}");
        assert!(hidden_debug.contains("api.stripe.com"), "{hidden_debug}");
        assert!(hidden_debug.contains("required: true"), "{hidden_debug}");
        assert!(hidden_debug.contains(".."), "{hidden_debug}");

        let hidden_pretty = format!("{hidden:#?}");
        assert!(!hidden_pretty.contains("115"), "{hidden_pretty}");
        assert!(!hidden_pretty.contains(secret_text), "{hidden_pretty}");
        assert!(!hidden_pretty.contains("value:"), "{hidden_pretty}");

        let injection_debug = format!("{injection:?}");
        assert!(!injection_debug.contains(&value_bytes), "{injection_debug}");
        assert!(!injection_debug.contains(secret_text), "{injection_debug}");
        assert!(!injection_debug.contains("value:"), "{injection_debug}");
        assert!(injection_debug.contains("Injection"), "{injection_debug}");
        assert!(
            injection_debug.contains("Authorization"),
            "{injection_debug}"
        );
        assert!(
            injection_debug.contains("STRIPE_API_KEY"),
            "{injection_debug}"
        );

        let injection_pretty = format!("{injection:#?}");
        assert!(!injection_pretty.contains("115"), "{injection_pretty}");
        assert!(
            !injection_pretty.contains(secret_text),
            "{injection_pretty}"
        );
        assert!(!injection_pretty.contains("value:"), "{injection_pretty}");
    }
}
