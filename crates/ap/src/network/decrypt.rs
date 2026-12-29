//! A connection to a host with URL rules, whose every HTTP request the
//! proxy reads, as **Decryption** under NETWORK in SPEC.md says.
//!
//! The proxy has connected to the real destination, and the stack has
//! accepted the guest's end. The guest's first byte says what comes. TLS is
//! decrypted: the guest gets a certificate for the attributed name, which
//! the run's [`Authority`] signs, and the proxy opens TLS of its own to the
//! destination, which must show a certificate that the roots trust for that
//! name. Both offer `http/1.1`. When the guest offers `h2` too, and the
//! connection is decrypted for its URL rules alone, the destination is
//! offered both, and the guest's hello waits for its answer, so the guest
//! gets `h2` only where the destination chose it. Anything that isn't TLS
//! is read as plain HTTP. Either way, [`NameCheck::requests`] reads each
//! request, or [`NameCheck::http2`] each HTTP/2 request, and the rules
//! decide its target. A request they deny never reaches the destination,
//! and the connection ends with a reset. So does traffic that isn't HTTP.
//!
//! A hidden secret's bound host is decrypted too, to put the secret's value
//! in, as [`Reads::Injects`] says. On a TLS connection whose server name
//! names the attributed name, each request whose `Host` names it too gets
//! the value in the headers that [`Injection`] allows, by [`net::inject`].
//! On a host whose every request must carry a placeholder, as `AUTH key`'s
//! must, anything else is refused: TLS that names another host or none,
//! traffic that isn't TLS, a server that speaks first, and a request with
//! more than the placeholder in a header that [`Injection`] allows, with no
//! such header, with a query parameter, a path, a header, or a header's value
//! that it refuses, or with trailers.

use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use agentfile::Scheme;
use net::{NameCheck, Request};
use netstack::{ConnectionId, Stack};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::server::{Accepted, Acceptor};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};

use super::proxy::SILENT_WAIT;
use super::{Authority, Injection};

/// Bytes moved at once in each direction.
const BUFFER: usize = 16 * 1024;
/// The most bytes a client hello may take.
const HELLO_LIMIT: usize = 64 * 1024;
/// How long a client hello may take to come whole.
const HELLO_WAIT: Duration = Duration::from_secs(30);
/// The protocol either side is offered.
const HTTP1: &[u8] = b"http/1.1";
/// The protocol both sides are offered too, where the check reads it.
const H2: &[u8] = b"h2";
pub struct Decryption {
    authority: Authority,
    client: Arc<ClientConfig>,
}

impl Decryption {
    /// Decrypts with `authority`, and trusts the roots compiled into `ap`,
    /// and `roots`.
    pub fn new(
        authority: Authority,
        roots: Vec<CertificateDer<'static>>,
    ) -> io::Result<Decryption> {
        let mut store = RootCertStore::empty();
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        store.add_parsable_certificates(roots);
        let provider = Arc::new(rustls_graviola::default_provider());
        let mut client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(store)
            .with_no_client_auth();
        client.alpn_protocols = vec![HTTP1.to_vec()];
        Ok(Decryption {
            authority,
            client: Arc::new(client),
        })
    }

    /// The guest's side of a connection to `name`, which agrees `protocol`.
    fn server(&self, name: &str, protocol: &[u8]) -> io::Result<Arc<ServerConfig>> {
        let leaf = self.authority.issue(name, SystemTime::now())?;
        let provider = Arc::new(rustls_graviola::default_provider());
        let mut server = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(vec![leaf.certificate], leaf.key)
            .map_err(io::Error::other)?;
        server.alpn_protocols = vec![protocol.to_vec()];
        Ok(Arc::new(server))
    }
}

/// The certificates in the file at `path`, in PEM, which `SSL_CERT_FILE`
/// names. A file that can't be read, or isn't a regular file, gives none,
/// and a block that can't be read is left out.
pub fn roots(path: &Path) -> Vec<CertificateDer<'static>> {
    use std::os::unix::fs::OpenOptionsExt;

    // A pipe or a device could hold up the open or the read, so it opens
    // without waiting, and reads only a regular file.
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path);
    let mut pem = Vec::new();
    let read = file.and_then(|mut file| match file.metadata()?.is_file() {
        true => file.read_to_end(&mut pem),
        false => Err(io::ErrorKind::InvalidInput.into()),
    });
    if read.is_err() {
        return Vec::new();
    }
    CertificateDer::pem_slice_iter(&pem)
        .filter_map(Result::ok)
        .collect()
}

/// Decides a request on a connection: true allows it.
pub(super) type Decide<'a> = dyn FnMut(&net::Connection) -> bool + 'a;

/// Why a connection is decrypted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reads {
    /// Its host has URL rules, so the rules decide each request, and
    /// anything that isn't HTTP is refused.
    Requests,
    /// A `+` rule that allows its host has a narrower `-` rule beneath it,
    /// so every TLS connection is decrypted, and each request on it must
    /// name the host. A bound host's requests get its secrets too. Anything
    /// else gets the name check, which refuses TLS that starts after it.
    Hosts,
    /// Its host is a hidden secret's bound host, and nothing else. Only TLS
    /// whose server name names the host is decrypted, and each request on
    /// it passes, whatever its `Host`. Anything else is read as it would be
    /// without a secret: by the name check, if a name decided the
    /// connection, which `by_name` says, or else not at all.
    Injects { by_name: bool },
}

pub(super) struct Decrypted {
    id: ConnectionId,
    upstream: TcpStream,
    name: String,
    address: IpAddr,
    port: u16,
    check: NameCheck,
    reads: Reads,
    /// When the connection opened, for a guest that sends nothing first.
    since: Instant,
    /// The guest's TLS named the host, so its requests get the host's
    /// secrets.
    injects: bool,
    stage: Stage,
    /// What the guest had sent, and nothing had read, when its connection
    /// closed.
    left: VecDeque<u8>,
    /// Bytes for the guest that the stack has no room for yet.
    to_guest: Vec<u8>,
    /// Bytes for the destination that it hasn't taken yet.
    to_upstream: Vec<u8>,
    /// The guest closed its half.
    guest_closed: bool,
    /// The stream's write half is shut.
    shut: bool,
    /// The destination's side was told the guest ended: by TLS's
    /// `close_notify`, once the proxy's handshake is done, so what the rules
    /// allowed goes before it.
    notified: bool,
    /// The stream read to its end.
    upstream_closed: bool,
    /// The guest got its FIN.
    closed: bool,
    /// The rules allowed a request.
    allowed: bool,
    /// The connection ended because its host has URL rules, and what came
    /// wasn't HTTP that the rules could decide.
    not_http: bool,
}

enum Stage {
    /// Nothing has come from the guest.
    First,
    /// A TLS client hello is coming, and these bytes of it came.
    Hello(Box<Acceptor>, Vec<u8>),
    /// The guest's hello waits for the destination's handshake, which
    /// says whether the guest gets HTTP/2, and these bytes came after it.
    Upstream(Box<Accepted>, Box<ClientConnection>, Vec<u8>),
    /// TLS, decrypted: the guest's side, and the destination's.
    Tls(Box<ServerConnection>, Box<ClientConnection>),
    Plain,
    /// Not decrypted: the bytes pass both ways, through the name check if
    /// there is one.
    Passing(Option<Box<NameCheck>>),
}

impl Decrypted {
    /// The connection `id`, which the stack accepted, to `name`, whose
    /// destination is `upstream`, connected to `to` and non-blocking, which
    /// is read as `reads` says.
    pub(super) fn new(
        id: ConnectionId,
        upstream: TcpStream,
        name: &str,
        to: SocketAddr,
        reads: Reads,
    ) -> Decrypted {
        Decrypted {
            id,
            upstream,
            check: match reads {
                Reads::Requests | Reads::Hosts => NameCheck::requests(name),
                Reads::Injects { .. } => NameCheck::injecting(name),
            },
            reads,
            since: Instant::now(),
            injects: false,
            name: agentfile::normal_host(name),
            address: to.ip(),
            port: to.port(),
            stage: Stage::First,
            left: VecDeque::new(),
            to_guest: Vec::new(),
            to_upstream: Vec::new(),
            guest_closed: false,
            shut: false,
            notified: false,
            upstream_closed: false,
            closed: false,
            allowed: false,
            not_http: false,
        }
    }

    /// The stream, for the caller to wait on.
    pub(super) fn upstream(&self) -> &TcpStream {
        &self.upstream
    }

    /// Whether it waits to read the stream.
    pub(super) fn wants_to_read(&self) -> bool {
        // Nothing but its handshake comes from the destination until the
        // rules allow a request.
        let open = self.allowed;
        let reading = match &self.stage {
            Stage::Tls(guest, client) => {
                client.is_handshaking() || (open && !guest.is_handshaking())
            }
            Stage::Plain => open,
            Stage::Passing(_) | Stage::Upstream(..) => true,
            // Only a guest that sent nothing first hears the server first.
            Stage::First => open,
            Stage::Hello(..) => false,
        };
        reading && !self.upstream_closed && self.to_guest.is_empty()
    }

    /// Whether it waits to write to the stream.
    pub(super) fn wants_to_write(&self) -> bool {
        !self.to_upstream.is_empty()
            || matches!(
                &self.stage,
                Stage::Tls(_, client) | Stage::Upstream(_, client, _) if client.wants_write()
            )
    }

    /// Moves what it can both ways, decrypting with `decryption`, without
    /// which TLS is refused, and asks `decide` about each request. Requests
    /// get the secrets of `injection`. Returns whether the connection goes
    /// on, which it does until the destination's side has all that the guest
    /// sent. Once it doesn't, the stack has forgotten the connection.
    pub(super) fn pump(
        &mut self,
        stack: &mut Stack,
        decryption: Option<&Decryption>,
        injection: &Injection,
        decide: &mut Decide,
    ) -> bool {
        let denied = Cell::new(false);
        let mut deciding = |connection: &net::Connection| {
            let allows = decide(connection);
            denied.set(denied.get() || !allows);
            allows
        };
        match self.moved(stack, decryption, injection, &mut deciding) {
            Ok(()) if !stack.closed(self.id) || !self.shut => true,
            Ok(()) => {
                stack.forget(self.id);
                false
            }
            Err(error) => {
                // A request the rules denied was decided already.
                let unread = error.get_ref().is_some_and(|error| error.is::<NotHttp>());
                self.not_http = self.reads == Reads::Requests && unread && !denied.get();
                stack.abort(self.id);
                stack.forget(self.id);
                false
            }
        }
    }

    /// The name, address, and port of a connection that ended because its
    /// host has URL rules, and what came wasn't HTTP that they could decide,
    /// such as a protocol that isn't HTTP, or a head the check can't read.
    pub(super) fn not_http(&self) -> Option<(&str, IpAddr, u16)> {
        self.not_http
            .then_some((self.name.as_str(), self.address, self.port))
    }

    fn moved(
        &mut self,
        stack: &mut Stack,
        decryption: Option<&Decryption>,
        injection: &Injection,
        decide: &mut Decide,
    ) -> io::Result<()> {
        let mut buffer = [0; BUFFER];
        // A guest that sends nothing first may wait for the server, unless
        // every request must carry a placeholder. Its first byte still says
        // whether its TLS is decrypted.
        let silent = self.since.elapsed() >= SILENT_WAIT && !injection.requires(&self.name);
        let passes = matches!(self.reads, Reads::Hosts | Reads::Injects { .. });
        if let (Stage::First, true, true) = (&self.stage, passes, silent) {
            self.allowed = true;
        }
        if matches!(self.stage, Stage::Hello(..)) && self.since.elapsed() >= HELLO_WAIT {
            return Err(not_http("a client hello that doesn't end"));
        }
        // What the guest sent before its connection closed is taken at once,
        // because the stack keeps it only for a while.
        let closed = stack.closed(self.id);
        if closed {
            while let n @ 1.. = stack.recv(self.id, &mut buffer) {
                self.left.extend(&buffer[..n]);
            }
        }
        loop {
            let mut moved = false;
            // From the guest.
            if self.takes_from_guest() {
                // What the check held goes before more is read.
                let held = self.check.taken();
                let n = match closed {
                    _ if held => 0,
                    true => self.left.read(&mut buffer)?,
                    false => stack.recv(self.id, &mut buffer),
                };
                if n > 0 || held {
                    moved = true;
                    self.guest_sent(&buffer[..n], decryption, injection, decide)?;
                } else if stack.received_all(self.id) {
                    self.guest_ended()?;
                }
            }
            // To the destination.
            if self.guest_closed && !self.notified {
                match &mut self.stage {
                    Stage::Tls(_, client) if client.is_handshaking() => {}
                    Stage::Tls(_, client) => {
                        client.send_close_notify();
                        self.notified = true;
                    }
                    _ => self.notified = true,
                }
            }
            if let Stage::Tls(_, client) | Stage::Upstream(_, client, _) = &mut self.stage {
                while self.to_upstream.len() < BUFFER && client.wants_write() {
                    client.write_tls(&mut self.to_upstream)?;
                }
            }
            if !self.to_upstream.is_empty() {
                match (&self.upstream).write(&self.to_upstream) {
                    Ok(n) => {
                        self.to_upstream.drain(..n);
                        moved |= n > 0;
                    }
                    Err(error) if waited(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            let flushed = self.to_upstream.is_empty()
                && !matches!(
                    &self.stage,
                    Stage::Tls(_, client) | Stage::Upstream(_, client, _) if client.wants_write()
                );
            // A guest that ends before the rules allow a request gets nothing
            // from the destination, so the connection ends here.
            if self.guest_closed && !self.allowed {
                return Err(refused("the guest ended before any request"));
            }
            if self.guest_closed && self.notified && flushed && !self.shut {
                self.upstream.shutdown(Shutdown::Write)?;
                self.shut = true;
            }
            // From the destination.
            if self.wants_to_read() {
                match (&self.upstream).read(&mut buffer) {
                    // A destination that ends TLS sent its `close_notify`, which
                    // the guest got. One that only closes TCP cut the guest
                    // off, so the guest's side ends the same way.
                    Ok(0)
                        if matches!(
                            &self.stage,
                            Stage::Tls(_, client) | Stage::Upstream(_, client, _)
                                if client.is_handshaking()
                        ) =>
                    {
                        return Err(io::Error::other("the destination ended its handshake"));
                    }
                    Ok(0) => self.upstream_closed = true,
                    Ok(n) => {
                        moved = true;
                        self.upstream_sent(&buffer[..n])?;
                        self.answer_hello(decryption, injection, decide)?;
                    }
                    Err(error) if waited(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            // To the guest.
            if let Stage::Tls(guest, _) = &mut self.stage {
                while guest.wants_write() {
                    guest.write_tls(&mut self.to_guest)?;
                }
            }
            if !self.to_guest.is_empty() {
                let n = stack.send(self.id, &self.to_guest);
                self.to_guest.drain(..n);
                moved |= n > 0;
            }
            if self.upstream_closed && self.to_guest.is_empty() && !self.closed {
                stack.close(self.id);
                self.closed = true;
            }
            if !moved {
                // Nothing more reaches the guest, so what the destination
                // sent is dropped, and one that sends before it reads
                // doesn't wait for good.
                if closed {
                    self.to_guest.clear();
                }
                return Ok(());
            }
        }
    }

    /// Whether it reads more from the guest: only once what came before has
    /// gone on, and, once the rules allowed a request, only once the
    /// destination's handshake is done. Until then, the check holds at most
    /// a head, or as much of an HTTP/2 header block or frame, so a denied
    /// request or a close is seen however long the destination takes. After
    /// that, it can also hold the HTTP/2 frames of one read, once it is full.
    fn takes_from_guest(&self) -> bool {
        let waiting = match &self.stage {
            Stage::Tls(guest, client) => {
                client.wants_write()
                    || (client.is_handshaking() && !guest.is_handshaking() && self.allowed)
            }
            _ => false,
        };
        !self.guest_closed && self.to_upstream.is_empty() && !waiting
    }

    /// Passes the guest's bytes without decrypting, through the name check
    /// if `by_name`.
    fn passing(&mut self, by_name: bool) {
        let check = by_name.then(|| match self.reads {
            Reads::Hosts => Box::new(NameCheck::without_later_tls(&self.name)),
            _ => Box::new(NameCheck::new(&self.name)),
        });
        self.stage = Stage::Passing(check);
        self.allowed = true;
    }

    /// Takes `input`, which the guest sent next. It is empty only when what
    /// the check held may go on.
    fn guest_sent(
        &mut self,
        mut input: &[u8],
        decryption: Option<&Decryption>,
        injection: &Injection,
        decide: &mut Decide,
    ) -> io::Result<()> {
        // Every request to the host must carry a placeholder, which only
        // TLS that names the host can.
        let required = injection.requires(&self.name);
        if let Stage::First = self.stage {
            match (input[0], self.reads) {
                (0x16, _) => self.stage = Stage::Hello(Box::default(), Vec::new()),
                (_, _) if required => return Err(refused("a request without its key")),
                (_, Reads::Requests) => self.stage = Stage::Plain,
                (_, Reads::Hosts) => self.passing(true),
                (_, Reads::Injects { by_name }) => self.passing(by_name),
            }
        }
        let (name, address, port, reads) = (self.name.clone(), self.address, self.port, self.reads);
        let mut allows = |scheme, target: &str| match reads {
            Reads::Requests => decide(&net::Connection {
                name: Some(&name),
                address,
                port,
                request: Some(Request { scheme, target }),
                // `decide` knows your host's addresses.
                on_your_host: false,
            }),
            // The connection's own decision decides its requests, each of
            // which names its host.
            Reads::Hosts | Reads::Injects { .. } => true,
        };
        match &mut self.stage {
            Stage::First => unreachable!(),
            Stage::Passing(check) => {
                match check {
                    Some(check) => (check.feed(input, &mut self.to_upstream))
                        .map_err(|_| refused("a name that disagrees"))?,
                    None => self.to_upstream.extend_from_slice(input),
                }
                Ok(())
            }
            Stage::Plain => {
                let check = &mut self.check;
                let before = self.to_upstream.len();
                let fed = check.feed_deciding(input, &mut self.to_upstream, &mut |target| {
                    allows(Scheme::Http, target)
                });
                self.allowed |= self.to_upstream.len() > before;
                fed.map_err(|_| not_http("a request the check can't read, or the rules deny"))
            }
            Stage::Hello(acceptor, raw) => {
                raw.extend_from_slice(input);
                while !input.is_empty() {
                    if acceptor.read_tls(&mut input)? == 0 {
                        return Err(not_http("a client hello that doesn't end"));
                    }
                }
                let accepted = match acceptor.accept() {
                    Ok(None) if raw.len() > HELLO_LIMIT => {
                        return Err(not_http("a long client hello"));
                    }
                    Ok(None) => return Ok(()),
                    Ok(Some(accepted)) => accepted,
                    Err(_) => return Err(not_http("a client hello it can't read")),
                };
                let server = accepted.client_hello().server_name().map(str::to_owned);
                let agreed = server.as_deref().map(|server| agrees(server, &self.name));
                match (self.reads, agreed) {
                    (_, Some(true)) => self.injects = injection.binds(&self.name),
                    _ if required => return Err(refused("a request without its key")),
                    (Reads::Requests | Reads::Hosts, None) => {}
                    (Reads::Requests, Some(false)) => {
                        return Err(not_http("a server name that disagrees"));
                    }
                    (Reads::Hosts, Some(false)) => return Err(refused("a name that disagrees")),
                    // Not for the bound host, so it isn't decrypted.
                    (Reads::Injects { by_name }, _) => {
                        let raw = std::mem::take(raw);
                        self.passing(by_name);
                        return self.guest_sent(&raw, decryption, injection, decide);
                    }
                }
                if required {
                    self.check.refuse_trailers();
                }
                let decryption = decryption.ok_or_else(|| refused("TLS it can't decrypt"))?;
                let name = ServerName::try_from(self.name.clone()).map_err(io::Error::other)?;
                // The check reads HTTP/2 only where nothing is put in.
                let offers = accepted.client_hello().alpn();
                let h2 = offers.is_some_and(|mut offers| offers.any(|offer| offer == H2))
                    && self.reads == Reads::Requests
                    && !self.injects;
                let protocols = match h2 {
                    true => vec![H2.to_vec(), HTTP1.to_vec()],
                    false => vec![HTTP1.to_vec()],
                };
                let client = Arc::clone(&decryption.client);
                let mut client = (ClientConnection::new_with_alpn(client, name, protocols))
                    .map_err(io::Error::other)?;
                client.set_buffer_limit(None);
                if h2 {
                    let waiting = Box::new(accepted);
                    self.stage = Stage::Upstream(waiting, Box::new(client), Vec::new());
                    return Ok(());
                }
                let guest = self.guest_tls(accepted, decryption, HTTP1)?;
                self.stage = Stage::Tls(guest, Box::new(client));
                self.decrypted(false, injection, &mut allows)
            }
            Stage::Upstream(.., after) => {
                after.extend_from_slice(input);
                match after.len() > HELLO_LIMIT {
                    true => Err(not_http("a long client hello")),
                    false => Ok(()),
                }
            }
            Stage::Tls(..) if input.is_empty() => self.decrypted(true, injection, &mut allows),
            Stage::Tls(..) => {
                while !input.is_empty() {
                    let Stage::Tls(guest, _) = &mut self.stage else {
                        unreachable!()
                    };
                    // Nothing more is read once the guest has ended TLS.
                    if guest.read_tls(&mut input)? == 0 {
                        break;
                    }
                    guest.process_new_packets().map_err(io::Error::other)?;
                    self.decrypted(false, injection, &mut allows)?;
                }
                Ok(())
            }
        }
    }

    /// The guest's side of TLS, which answers its hello with `protocol`.
    fn guest_tls(
        &self,
        accepted: Accepted,
        decryption: &Decryption,
        protocol: &[u8],
    ) -> io::Result<Box<ServerConnection>> {
        let config = decryption.server(&self.name, protocol)?;
        let mut guest =
            (accepted.into_connection(config)).map_err(|(error, _)| io::Error::other(error))?;
        guest.set_buffer_limit(None);
        Ok(Box::new(guest))
    }

    /// Answers a guest's hello that waits, once the destination's handshake
    /// is done, with HTTP/2 if the destination chose it, or else HTTP/1.1,
    /// and reads what the guest sent after its hello.
    fn answer_hello(
        &mut self,
        decryption: Option<&Decryption>,
        injection: &Injection,
        decide: &mut Decide,
    ) -> io::Result<()> {
        let Stage::Upstream(_, client, _) = &self.stage else {
            return Ok(());
        };
        if client.is_handshaking() {
            return Ok(());
        }
        let Stage::Upstream(accepted, client, after) =
            std::mem::replace(&mut self.stage, Stage::First)
        else {
            unreachable!()
        };
        let decryption = decryption.ok_or_else(|| refused("TLS it can't decrypt"))?;
        let h2 = client.alpn_protocol() == Some(H2);
        let guest = self.guest_tls(*accepted, decryption, if h2 { H2 } else { HTTP1 })?;
        if h2 {
            self.check = NameCheck::http2(&self.name);
        }
        self.stage = Stage::Tls(guest, client);
        match after.is_empty() {
            true => Ok(()),
            false => self.guest_sent(&after, Some(decryption), injection, decide),
        }
    }

    /// Passes what the guest's side decrypted, as far as the rules allow,
    /// with the secrets of `injection` put in each head. If the check `held`
    /// frames, they go first.
    fn decrypted(
        &mut self,
        mut held: bool,
        injection: &Injection,
        allows: &mut dyn FnMut(Scheme, &str) -> bool,
    ) -> io::Result<()> {
        let Stage::Tls(guest, client) = &mut self.stage else {
            return Ok(());
        };
        let swaps = match self.injects {
            true => injection.swaps(&self.name),
            false => Vec::new(),
        };
        let headers = injection.header_names();
        let parameters = injection.parameter_names();
        let paths = injection.path_names();
        let refused_headers = injection.refused_header_names();
        let values = injection.value_texts();
        let name = &self.name;
        // Where `passed` ends at the first head that had to carry only the
        // placeholder in each header on the list, and didn't, or that has a
        // parameter, a path, a header, or a header's value for another
        // credential.
        let required = injection.requires(name);
        let refused_at = Cell::new(None);
        let mut rewrite = |head: &[u8], out: &mut Vec<u8>| {
            if refused_at.get().is_some() {
                return;
            }
            let start = out.len();
            let carried = match swaps.is_empty() {
                true => {
                    out.extend_from_slice(head);
                    false
                }
                false => net::inject(head, name, &headers, &swaps, out),
            };
            let other = || {
                net::has_parameter(head, &parameters)
                    || net::has_path(head, &paths)
                    || net::has_header(head, &refused_headers)
                    || net::has_value(head, &values)
            };
            if required && (!carried || other()) {
                out.truncate(start);
                refused_at.set(Some(start));
            }
        };
        let mut buffer = [0; BUFFER];
        let mut passed = Vec::new();
        // Whether the rules allowed a request, since HTTP/2 passes frames
        // before any.
        let granted = Cell::new(false);
        loop {
            let n = if std::mem::take(&mut held) {
                0
            } else {
                match guest.reader().read(&mut buffer) {
                    // The guest's end is read again once the check goes on.
                    Ok(0) if self.check.full() => break,
                    Ok(0) if self.check.holding() => {
                        return Err(refused("the guest closed before its check"));
                    }
                    Ok(0) => {
                        self.guest_closed = true;
                        break;
                    }
                    Ok(n) => n,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error),
                }
            };
            let mut decide = |target: &str| {
                let allowed = allows(Scheme::Https, target);
                granted.set(granted.get() || allowed);
                allowed
            };
            let fed =
                (self.check).feed_rewriting(&buffer[..n], &mut passed, &mut decide, &mut rewrite);
            // What came before the refused head still goes.
            let without = refused_at.get();
            if let Some(at) = without {
                passed.truncate(at);
            }
            client.writer().write_all(&passed)?;
            self.allowed |= granted.get();
            passed.clear();
            if without.is_some() {
                return Err(refused("a request without its key"));
            }
            fed.map_err(|_| not_http("a request the check can't read, or the rules deny"))?;
        }
        Ok(())
    }

    /// Passes what came from the destination to the guest.
    fn upstream_sent(&mut self, mut input: &[u8]) -> io::Result<()> {
        // The destination's handshake, while the guest's hello waits.
        if let Stage::Upstream(_, client, _) = &mut self.stage {
            while !input.is_empty() && client.read_tls(&mut input)? > 0 {
                client.process_new_packets().map_err(io::Error::other)?;
            }
            return Ok(());
        }
        let Stage::Tls(guest, client) = &mut self.stage else {
            self.to_guest.extend_from_slice(input);
            return Ok(());
        };
        let mut buffer = [0; BUFFER];
        while !input.is_empty() {
            // Nothing more is read once the destination has ended TLS.
            if client.read_tls(&mut input)? == 0 {
                self.upstream_closed = true;
                break;
            }
            client.process_new_packets().map_err(io::Error::other)?;
            loop {
                match client.reader().read(&mut buffer) {
                    Ok(0) => {
                        guest.send_close_notify();
                        break;
                    }
                    // A server that speaks before a request is allowed isn't
                    // HTTP.
                    Ok(_) if !self.allowed => return Err(not_http("a server that speaks first")),
                    Ok(n) => guest.writer().write_all(&buffer[..n])?,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    /// The guest closed its half.
    fn guest_ended(&mut self) -> io::Result<()> {
        let unchecked = match &self.stage {
            Stage::First | Stage::Hello(..) | Stage::Upstream(..) => true,
            Stage::Tls(guest, _) => guest.is_handshaking() || self.check.holding(),
            Stage::Plain => self.check.holding(),
            Stage::Passing(check) => check.as_ref().is_some_and(|check| check.holding()),
        };
        if unchecked {
            return Err(refused("the guest closed before its check"));
        }
        self.guest_closed = true;
        Ok(())
    }
}

fn refused(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, why.to_owned())
}

/// Why the proxy refused what came on a connection: it wasn't HTTP that the
/// request check could read, or the rules denied a request.
#[derive(Debug)]
struct NotHttp(&'static str);

impl fmt::Display for NotHttp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for NotHttp {}

fn not_http(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, NotHttp(why))
}

/// Whether a client hello's `server` names `name`, a connection's name in
/// the form [`agentfile::normal_host`] gives.
fn agrees(server: &str, name: &str) -> bool {
    agentfile::normal_host(server) == name
}

fn waited(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

#[cfg(test)]
mod tests {
    use super::agrees;

    #[test]
    fn a_server_name_agrees_only_as_the_one_host_name_function_reads_it() {
        assert!(agrees("host.ap.internal", "host.ap.internal"));
        assert!(agrees("Host.AP.internal.", "host.ap.internal"));
        assert!(!agrees("host.ap.internal..", "host.ap.internal"));
        assert!(agrees("host.ap.internal..", "host.ap.internal."));
    }
}
