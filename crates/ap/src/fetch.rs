//! Downloads pinned files and layers over HTTPS into the store.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ::store::Layers;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::store::Store;

const KERNEL_PIN: &str = include_str!("../../../guest/kernel/pin.toml");
const OS_PIN: &str = include_str!("../../../guest/os/pin.toml");
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEAD_BYTES: u64 = 64 * 1024;
/// Far above any file `ap` pins, the largest of which is the `standard` OS
/// layer. A download is written to a file until its digest is checked, so
/// this is also the most a bad server can make `ap` write.
const MAX_BODY_BYTES: u64 = 1 << 32;
/// How many times a download that ends early, or whose link expired, starts
/// over, as many as cargo's `net.retry` allows by default.
const TRIES_AGAIN: u32 = 3;
/// The status GitHub's release asset host answers, as `618 jwt:expired`,
/// for a signed download link that has expired. Asking GitHub for the
/// download again gets a new link.
const EXPIRED: u16 = 618;

/// A CPU architecture that a guest can have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Arm64,
}

impl Arch {
    /// Every architecture, in the order a lockfile gives them.
    pub const ALL: [Arch; 2] = [Arch::X86_64, Arch::Arm64];

    /// This host's, and so its guest's.
    pub const HOST: Arch = match cfg!(target_arch = "aarch64") {
        true => Arch::Arm64,
        false => Arch::X86_64,
    };

    /// The one that isn't this one.
    pub fn other(self) -> Arch {
        match self {
            Arch::X86_64 => Arch::Arm64,
            Arch::Arm64 => Arch::X86_64,
        }
    }

    /// Its name, as SPEC.md writes it.
    pub fn name(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Arm64 => "arm64",
        }
    }
}

/// A file to download, and the digest it must have.
pub struct Pin<'a> {
    pub url: &'a str,
    pub sha256: &'a str,
}

/// The guest kernel named in `guest/kernel/pin.toml`, for a guest of this
/// host's architecture: at the top level for x86_64, and in a table for arm64.
pub fn kernel() -> Pin<'static> {
    let table = (Arch::HOST == Arch::Arm64).then_some("arm64");
    Pin {
        url: value_in(KERNEL_PIN, table, "url"),
        sha256: value_in(KERNEL_PIN, table, "sha256"),
    }
}

/// The OS layer named `name` in `guest/os/pin.toml`, for a guest of this
/// host's architecture, which has to be one the layer is built for.
pub fn os(name: &str) -> Pin<'static> {
    os_on(Arch::HOST, name)
        .unwrap_or_else(|| panic!("`OS {name}` isn't built for {}", Arch::HOST.name()))
}

/// The OS layer named `name` in `guest/os/pin.toml`, for a guest of the
/// architecture `arch`, or `None` when it isn't built for that one yet. The
/// layer is at the top level for `minimal`, and in the table of its name for
/// each layer above it, with `_arm64` after the name for an arm64 guest.
pub fn os_on(arch: Arch, name: &str) -> Option<Pin<'static>> {
    let table = match arch {
        Arch::X86_64 => os_table(name).map(str::to_owned),
        Arch::Arm64 => Some(format!("{name}_arm64")),
    };
    let value = |key| find(OS_PIN, table.as_deref(), key);
    Some(Pin {
        url: value("url")?,
        sha256: value("sha256")?,
    })
}

/// The version of the OS layer named `name` in `guest/os/pin.toml`, which is
/// the same for each architecture that the layer is built for.
pub fn os_version(name: &str) -> &'static str {
    value_in(OS_PIN, os_table(name), "version")
}

/// The table in `guest/os/pin.toml` of the x86_64 layer named `name`.
fn os_table(name: &str) -> Option<&str> {
    (name != "minimal").then_some(name)
}

/// The value of `key` in a `pin.toml`, at its top level for no `table`, or
/// in the table named `table`.
fn value_in(toml: &'static str, table: Option<&str>, key: &str) -> &'static str {
    find(toml, table, key).unwrap_or_else(|| panic!("pin.toml has no {key} in {table:?}"))
}

/// [`value_in`], or `None` when the `pin.toml` has no such key or table.
fn find(toml: &'static str, table: Option<&str>, key: &str) -> Option<&'static str> {
    let mut current = None;
    toml.lines().find_map(|line| {
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            current = Some(name);
            return None;
        }
        let (name, value) = line.split_once(" = ")?;
        (current == table && name == key).then(|| value.trim_matches('"'))
    })
}

/// An HTTPS client that trusts a fixed set of roots.
pub struct Client {
    config: Arc<ClientConfig>,
    /// How long a server may send nothing before the download fails.
    read_timeout: Duration,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    /// A client that trusts the web's roots, as compiled into `ap`.
    pub fn new() -> Self {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Self::with_roots(roots)
    }

    pub fn with_roots(roots: RootCertStore) -> Self {
        let provider = Arc::new(rustls_graviola::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("the provider supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Client {
            config: Arc::new(config),
            read_timeout: TIMEOUT,
        }
    }

    /// This client, but a server may send nothing for `read_timeout`.
    pub fn with_read_timeout(self, read_timeout: Duration) -> Self {
        Client {
            read_timeout,
            ..self
        }
    }

    /// The response at `url`, for a download that `ap` asked for at `first`.
    fn get(&self, url: &str, first: &str) -> io::Result<Response> {
        let url = Url::parse(url)?;
        let name = ServerName::try_from(url.host.to_owned()).map_err(|_| invalid(url.host))?;
        let connection =
            ClientConnection::new(self.config.clone(), name).map_err(io::Error::other)?;
        let socket = Socket {
            stream: connect(url.host, url.port, self.read_timeout)?,
            read_timeout: self.read_timeout,
            first: first.to_owned(),
        };
        let mut stream = StreamOwned::new(connection, socket);
        write!(
            stream,
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: ap/{}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
            url.target,
            url.authority,
            env!("CARGO_PKG_VERSION"),
        )?;
        stream.flush()?;
        Response::read(BufReader::new(stream))
    }
}

/// Returns the stored file for `pin`, downloading it only if it's missing.
pub fn fetch(store: &Store, client: &Client, pin: &Pin) -> io::Result<PathBuf> {
    let path = store.path(pin.sha256)?;
    if path.is_file() {
        return Ok(path);
    }
    again(|| store.put(pin.sha256, download(client, pin.url)?))
}

/// The text at `url`, which may hold at most `max` bytes.
pub fn text(client: &Client, url: &str, max: u64) -> io::Result<String> {
    again(|| {
        let body = download(client, url)?;
        if !body.chunked && body.remaining > max {
            return Err(bad_response("a body that is too large"));
        }
        let mut text = String::new();
        body.take(max + 1).read_to_string(&mut text)?;
        if text.len() as u64 > max {
            return Err(bad_response("a body that is too large"));
        }
        Ok(text)
    })
}

/// Puts the layer `pin` names in `layers` at a zstd level, downloading it
/// only if no layer has its digest yet, and returns whether it downloaded.
/// A download whose digest isn't the pin's is an error, and isn't stored.
pub fn layer(layers: &Layers, client: &Client, pin: &Pin, level: i8) -> io::Result<bool> {
    if layers.level(pin.sha256)?.is_some() {
        return Ok(false);
    }
    // Another fetch may be downloading the layer, so look again once it has
    // let go.
    let _lock = layers.lock(pin.sha256)?;
    if layers.level(pin.sha256)?.is_some() {
        return Ok(false);
    }
    // Each try writes to a file of its own, which a failed try removes.
    let writer = again(|| {
        let mut body = download(client, pin.url)?;
        let mut writer = layers.writer(level)?;
        io::copy(&mut body, &mut writer)?;
        Ok(writer)
    })?;
    let written = writer.finish()?;
    if written.digest() != pin.sha256 {
        return Err(wrong_digest(written.digest(), pin.sha256));
    }
    written.keep()?;
    Ok(true)
}

/// The body at `url`, through at most one redirect.
fn download(client: &Client, url: &str) -> io::Result<Body> {
    let mut response = client.get(url, url)?;
    if let Some(location) = response.redirect() {
        response = client.get(&location?, url)?;
        if response.redirect().is_some() {
            return Err(bad_response("more than one redirect"));
        }
    }
    response.body()
}

/// What `attempt` returns, after starting it over up to [`TRIES_AGAIN`]
/// times while the connection ends before the download is complete, or the
/// download link expired. A read that ends early, and a TLS connection
/// closed without `close_notify`, both fail with `UnexpectedEof`, a reset
/// fails with `ConnectionReset`, and an expired link with [`Expired`].
fn again<T>(mut attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut left = TRIES_AGAIN;
    loop {
        match attempt() {
            Err(error)
                if (matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                ) || error.get_ref().is_some_and(|inner| inner.is::<Expired>()))
                    && left > 0 =>
            {
                left -= 1
            }
            result => return result,
        }
    }
}

/// A response with the status [`EXPIRED`].
#[derive(Debug)]
struct Expired;

impl std::fmt::Display for Expired {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "the server sent status {EXPIRED}, for a download link that expired"
        )
    }
}

impl std::error::Error for Expired {}

pub(crate) fn wrong_digest(actual: &str, pinned: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the download has digest {actual}, not the pinned {pinned}"),
    )
}

type Tls = BufReader<StreamOwned<ClientConnection, Socket>>;

/// A connection to a server, whose read fails with an error that says so when
/// the server sends nothing for `read_timeout`.
struct Socket {
    stream: TcpStream,
    read_timeout: Duration,
    /// The URL that the download started from, for the error. The one that it
    /// was redirected to can hold a signature.
    first: String,
}

impl Read for Socket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buffer).map_err(|error| {
            // How Unix reports that a socket's read timeout ran out.
            if error.kind() != io::ErrorKind::WouldBlock {
                return error;
            }
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "the server for {} sent nothing for {:?}",
                    self.first, self.read_timeout
                ),
            )
        })
    }
}

impl Write for Socket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    stream: Tls,
}

impl Response {
    fn read(stream: Tls) -> io::Result<Self> {
        let mut head = stream.take(MAX_HEAD_BYTES);
        let status_line = read_line(&mut head)?;
        let status = status_line
            .strip_prefix("HTTP/1.")
            .and_then(|rest| rest.split(' ').nth(1))
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| bad_response("a malformed status line"))?;
        let mut headers = Vec::new();
        loop {
            let line = read_line(&mut head)?;
            if line.is_empty() {
                break;
            }
            let (name, value) = line
                .split_once(':')
                .ok_or_else(|| bad_response("a malformed header"))?;
            headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
        }
        Ok(Response {
            status,
            headers,
            stream: head.into_inner(),
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        let (_, value) = self.headers.iter().find(|(key, _)| key == name)?;
        Some(value)
    }

    /// The target of a redirect, if this is one.
    fn redirect(&self) -> Option<io::Result<String>> {
        matches!(self.status, 301 | 302 | 303 | 307 | 308).then(|| {
            self.header("location")
                .map(str::to_owned)
                .ok_or_else(|| bad_response("a redirect with no Location"))
        })
    }

    /// The body, which errors if the connection ends before its full length
    /// or, when it is chunked, before its last chunk. Only a server that says
    /// it has no such file gives a `NotFound` error.
    fn body(self) -> io::Result<Body> {
        if self.status == EXPIRED {
            return Err(io::Error::new(io::ErrorKind::InvalidData, Expired));
        }
        if self.status == 404 {
            let missing = bad_response("status 404");
            return Err(io::Error::new(io::ErrorKind::NotFound, missing));
        }
        if self.status != 200 {
            return Err(bad_response(&format!("status {}", self.status)));
        }
        if let Some(encoding) = self.header("transfer-encoding") {
            if !encoding.eq_ignore_ascii_case("chunked") {
                return Err(bad_response("a Transfer-Encoding, which ap doesn't read"));
            }
            return Ok(Body {
                stream: self.stream,
                remaining: 0,
                chunked: true,
                total: 0,
                done: false,
            });
        }
        let remaining: u64 = self
            .header("content-length")
            .and_then(|length| length.parse().ok())
            .ok_or_else(|| bad_response("no valid Content-Length"))?;
        if remaining > MAX_BODY_BYTES {
            return Err(bad_response("a body that is too large"));
        }
        Ok(Body {
            stream: self.stream,
            remaining,
            chunked: false,
            total: remaining,
            done: true,
        })
    }
}

/// A response's body: `remaining` bytes, or chunks of them.
struct Body {
    stream: Tls,
    /// What is left of the body, or of the chunk being read.
    remaining: u64,
    chunked: bool,
    /// How many bytes the chunks have held so far.
    total: u64,
    /// Whether the last chunk has been read.
    done: bool,
}

impl Body {
    /// Starts the next chunk, after the end of the one before it, if there
    /// was one. The last chunk is empty, and its trailers are skipped.
    fn next_chunk(&mut self) -> io::Result<()> {
        let mut line = || read_line(&mut (&mut self.stream).take(MAX_HEAD_BYTES));
        if self.total > 0 && !line()?.is_empty() {
            return Err(bad_response("a chunk longer than its size"));
        }
        let size = line()?;
        let size = size.split(';').next().unwrap_or_default().trim();
        let size = u64::from_str_radix(size, 16)
            .ok()
            .filter(|_| !size.starts_with('+'))
            .ok_or_else(|| bad_response("a malformed chunk size"))?;
        if size == 0 {
            while !line()?.is_empty() {}
            self.done = true;
            return Ok(());
        }
        self.total = (self.total.checked_add(size))
            .filter(|total| *total <= MAX_BODY_BYTES)
            .ok_or_else(|| bad_response("a body that is too large"))?;
        self.remaining = size;
        Ok(())
    }
}

impl Read for Body {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 && !self.done {
            self.next_chunk()?;
        }
        if self.remaining == 0 || buffer.is_empty() {
            return Ok(0);
        }
        let limit = buffer
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let read = self.stream.read(&mut buffer[..limit])?;
        if read == 0 {
            return Err(ended_early());
        }
        self.remaining -= read as u64;
        Ok(read)
    }
}

/// One line of the response head, without its line ending. A line cut off
/// by the end of the connection, and not by the limit, ends the download
/// early.
fn read_line<R: BufRead>(head: &mut io::Take<R>) -> io::Result<String> {
    let mut line = Vec::new();
    head.read_until(b'\n', &mut line)?;
    if !line.ends_with(b"\n") && head.limit() > 0 {
        return Err(ended_early());
    }
    if !line.ends_with(b"\r\n") {
        return Err(bad_response("a truncated head"));
    }
    line.truncate(line.len() - 2);
    String::from_utf8(line).map_err(|_| bad_response("a head that isn't UTF-8"))
}

fn ended_early() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "the download ended early")
}

fn connect(host: &str, port: u16, read_timeout: Duration) -> io::Result<TcpStream> {
    let mut last = io::Error::other(format!("{host} has no address"));
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, TIMEOUT) {
            Ok(stream) => {
                stream.set_read_timeout(Some(read_timeout))?;
                stream.set_write_timeout(Some(TIMEOUT))?;
                return Ok(stream);
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

struct Url<'a> {
    authority: &'a str,
    host: &'a str,
    port: u16,
    /// The path and query.
    target: &'a str,
}

impl<'a> Url<'a> {
    fn parse(url: &'a str) -> io::Result<Self> {
        let rest = url.strip_prefix("https://").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{url} doesn't use https"),
            )
        })?;
        let slash = rest.find('/').ok_or_else(|| invalid(url))?;
        let (authority, target) = rest.split_at(slash);
        let target = target.split('#').next().unwrap_or(target);
        if !target.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(invalid(url));
        }
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, port.parse().map_err(|_| invalid(url))?),
            None => (authority, 443),
        };
        Ok(Url {
            authority,
            host,
            port,
            target,
        })
    }
}

fn invalid(url: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{url} isn't a valid URL"),
    )
}

fn bad_response(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the server sent {what}"),
    )
}

#[cfg(test)]
mod tests {
    use super::{Arch, OS_PIN, find, os_on, os_version};

    /// Each layer that is built for arm64 has a release of its own there, with
    /// the version that x86_64's has, because one line of a lockfile names the
    /// version for both.
    #[test]
    fn an_arm64_guest_gets_each_layer_that_is_built_for_it() {
        for name in ["minimal", "standard", "desktop", "compositor"] {
            let x86_64 = os_on(Arch::X86_64, name).unwrap();
            let table = format!("{name}_arm64");
            let Some(arm64) = os_on(Arch::Arm64, name) else {
                assert_eq!(name, "compositor", "only that isn't built for arm64");
                assert!(!OS_PIN.contains(&format!("\n[{table}]\n")), "{name}");
                continue;
            };
            let version = os_version(name);
            assert_eq!(find(OS_PIN, Some(&table), "version"), Some(version));
            assert_eq!(
                arm64.url,
                format!(
                    "https://github.com/jgabor/agent-plus-guest/releases/download/\
                     os-{name}-arm64-{version}/{name}.erofs"
                )
            );
            assert_eq!(arm64.sha256.len(), 64, "{name}");
            assert_ne!(arm64.sha256, x86_64.sha256, "{name}");
        }
    }
}
