//! Asks you to approve an Agentfile's grants, by "How approval works" under
//! SPEC.md's Grants section. The approval is kept in the store with the
//! Agentfile's canonical path, or with an image's digest if it has no local
//! Agentfile.
//!
//! A build asks for every grant. A run asks again only for its shares, which
//! resolve again at every run, as [`Shares`] checks them. The first run of an
//! image with no local Agentfile asks for every grant, because no build here
//! did. With `--approve=<file>`, on either, the file approves instead, and
//! nothing asks. A session's client is asked about them instead of you, once
//! its run has a name, by SPEC.md's Questions section.
//!
//! A run also asks you before it opens a URL that the guest asks it to, by
//! **Sign-in** under SPEC.md's Run section. [`Opening`] decides what to ask,
//! and [`open`] opens what you said yes to, and binds the callback it names.
//! A chain's first run asks you a called run's questions too, as SPEC.md's
//! `Agents calling agents` says, one open at a time with a URL's.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::net::TcpListener;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use acp::Outcome;
use agentfile::printable;
use agentfile::{Error, Grants, Instruction, Location, print_argument, split_authority};
use control::calls::Question;
use store::{Approvals, Subject};

use crate::output;
use crate::paths::HostPath;
use crate::session::YES;

/// Lists what the instructions ask of the host. `resolve` resolves a host
/// path, as [`HostPath::resolve`] does.
pub fn grants(
    instructions: &[Instruction],
    mut resolve: impl FnMut(&str) -> io::Result<HostPath>,
) -> Result<Grants, Vec<Error>> {
    Grants::read(instructions, |text| {
        let host = resolve(text).map_err(|error| error.to_string())?;
        let path = host.path().to_str().ok_or_else(|| {
            printable(&format!(
                "{} isn't UTF-8, so it can't be approved",
                host.path().display()
            ))
        })?;
        Ok(Location {
            path: path.to_string(),
            outside: host.outside(),
        })
    })
}

/// Where an approval comes from.
#[derive(Clone, Copy)]
pub enum Approver<'a> {
    /// `--approve=<file>`, which approves exactly the grants it lists.
    File(&'a Path),
    /// You, on the terminal that standard input is, if it is one.
    Terminal,
}

impl<'a> From<Option<&'a Path>> for Approver<'a> {
    /// The file from `--approve=<file>`, if one was given, or else you.
    fn from(file: Option<&'a Path>) -> Self {
        file.map_or(Approver::Terminal, Approver::File)
    }
}

/// The file that `arg` names, when it is `--approve=<file>` with a file.
pub fn file_flag(arg: &OsStr) -> Option<&Path> {
    let file = arg.as_bytes().strip_prefix(b"--approve=")?;
    (!file.is_empty()).then(|| Path::new(OsStr::from_bytes(file)))
}

/// Makes sure you approved `grants` for the Agentfile at the canonical path
/// `agentfile`, which errors call `shown`. A first build lists every grant,
/// and a later one only what widened. It returns an error message when the
/// grants aren't approved.
pub fn approve(
    approvals: &Approvals,
    agentfile: &Path,
    shown: &str,
    grants: &Grants,
    approver: Approver,
) -> Result<(), String> {
    // You may not have chosen the names either, so they show as they are.
    let shown = print_argument(shown);
    let store = |error: io::Error| format!("ap: {}", stored(error));
    let approved = approvals.get(agentfile).map_err(store)?;
    let keep = || match approved.as_ref() == Some(grants) {
        true => Ok(()),
        false => approvals.put(agentfile, grants).map_err(store),
    };
    if let Approver::File(file) = approver {
        covered(file, &shown, grants)?;
        return keep();
    }
    let wider = wider(grants, approved.as_ref());
    if wider.is_empty() {
        return Ok(());
    }
    let asking = asking(&shown, approved.is_none(), &wider);
    ask(&asking, "nothing was built").map_err(|message| format!("ap: {message}"))?;
    keep()
}

/// What the store says when it can't read or keep an approval, which can name
/// the Agentfile by its path, escaped.
fn stored(error: io::Error) -> String {
    printable(&error.to_string())
}

/// Fails unless the grants that `file` lists cover `grants`, which the
/// escaped `shown` asks for.
fn covered(file: &Path, shown: &str, grants: &Grants) -> Result<(), String> {
    let wider = wider(grants, Some(&listed(file)?));
    if wider.is_empty() {
        return Ok(());
    }
    Err(format!(
        "ap: {shown} asks for more than {} approves:\n{}",
        print_argument(&file.display().to_string()),
        indented(&wider)
    ))
}

/// What a run asks for, with its shares as they resolve now, beyond what you
/// approved for its Agentfile, or for its image if that has none.
pub struct Shares {
    subject: Subject,
    /// The Agentfile or the image, as errors and questions call it, escaped.
    shown: String,
    /// Every grant of the run. For an Agentfile, they are the approved ones,
    /// with the shares' paths in place of the approved paths.
    now: Grants,
    /// Whether nothing is approved yet, so that you are asked for every grant.
    first: bool,
    /// What `now` asks for that you haven't approved, a line each.
    wider: Vec<String>,
}

impl Shares {
    /// Checks `grants`, what a run asks for with its shares as they resolve
    /// now, against what you approved for `subject`. A build approved an
    /// Agentfile's other grants, so only the paths in `grants` count then.
    /// Nothing did for an image with no local Agentfile, so its first run
    /// asks for each of them.
    pub fn check(
        approvals: &Approvals,
        subject: Subject,
        grants: Grants,
    ) -> Result<Shares, String> {
        let shown = match &subject {
            Subject::Agentfile(path) => print_argument(&path.display().to_string()),
            Subject::Image(digest) => crate::store::called(digest),
        };
        let approved = approvals.get(subject.clone()).map_err(stored)?;
        let now = match (&subject, &approved) {
            (Subject::Image(_), _) => grants,
            (Subject::Agentfile(_), Some(approved)) => Grants {
                paths: grants.paths,
                ..approved.clone()
            },
            (Subject::Agentfile(_), None) => {
                return Err(format!("nothing is approved for {shown}. Build it again"));
            }
        };
        Ok(Shares {
            first: approved.is_none(),
            wider: wider(&now, approved.as_ref()),
            subject,
            shown,
            now,
        })
    }

    /// Whether you approved each of them already.
    pub fn approved(&self) -> bool {
        self.wider.is_empty()
    }

    /// Makes sure `approver` approves them. On a terminal, you are asked
    /// only for what you haven't approved. A file must list every grant of
    /// the run. It returns an error message when they aren't approved.
    pub fn approve(self, approvals: &Approvals, approver: Approver) -> Result<(), String> {
        if let Approver::File(file) = approver {
            covered(file, &self.shown, &self.now)?;
        } else if !self.approved() {
            ask(&self.asking(), "the run didn't start")?;
        }
        self.keep(approvals)
    }

    /// The question about what you haven't approved, as a terminal asks it,
    /// without the keys that answer it.
    pub fn question(&self) -> String {
        format!("{}\n{APPROVE}", self.asking())
    }

    /// Why the run didn't start when its question was answered no, on one
    /// line, which names each grant you didn't approve.
    pub fn refused(&self) -> String {
        format!(
            "you didn't approve {}, so the run didn't start",
            self.wider.join("; ")
        )
    }

    /// Adds what you hadn't approved to the approval as it is now, so that
    /// the next run doesn't ask, and what was approved since the check stays.
    pub fn keep(self, approvals: &Approvals) -> Result<(), String> {
        if self.approved() {
            return Ok(());
        }
        let mut kept = approvals
            .get(self.subject.clone())
            .map_err(stored)?
            .unwrap_or_else(|| self.now.clone());
        for path in self.now.paths {
            match kept.paths.iter_mut().find(|old| old.path == path.path) {
                Some(old) => old.write |= path.write,
                None => kept.paths.push(path),
            }
        }
        kept.paths.sort_by(|a, b| a.path.cmp(&b.path));
        approvals.put(self.subject, &kept).map_err(stored)
    }

    /// What the run asks for that you haven't approved, a line each.
    fn asking(&self) -> String {
        asking(&self.shown, self.first, &self.wider)
    }
}

/// What `now` asks for beyond `approved`, a line each, which is every grant
/// when nothing is approved yet.
fn wider(now: &Grants, approved: Option<&Grants>) -> Vec<String> {
    match approved {
        None => now.to_string().lines().map(str::to_string).collect(),
        Some(approved) => (now.widening(approved, crate::adapter::reserved).iter())
            .map(ToString::to_string)
            .collect(),
    }
}

/// Says that the escaped `shown` asks for `wider`, from [`wider`], which is
/// every grant if this is the `first` time.
fn asking(shown: &str, first: bool, wider: &[String]) -> String {
    let what = match first {
        true => "these grants",
        false => "more than you approved",
    };
    format!("{shown} asks for {what}:\n{}", indented(wider))
}

/// What a question about grants asks, after the grants it lists.
const APPROVE: &str = "Approve them?";

/// Asks you, on the terminal that standard input is, to approve what
/// `asking` lists. Without a terminal it fails, and says how else to approve
/// them. A refusal says `refused`.
fn ask(asking: &str, refused: &str) -> Result<(), String> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(format!(
            "{asking}\nap: approve them on a terminal, or with `--approve=<file>`"
        ));
    }
    let mut stderr = output::stderr();
    let _ = write!(stderr, "{asking}\n{APPROVE} [y/N] ");
    let _ = stderr.flush();
    let mut answer = String::new();
    stdin
        .lock()
        .read_line(&mut answer)
        .map_err(|error| error.to_string())?;
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(()),
        _ => Err(format!("you didn't approve the grants, so {refused}")),
    }
}

/// Reads the grants that `--approve=<file>` lists.
fn listed(file: &Path) -> Result<Grants, String> {
    let shown = file.display();
    let text = fs::read_to_string(file).map_err(|error| format!("ap: {shown}: {error}"))?;
    text.parse().map_err(|errors: Vec<Error>| {
        let lines: Vec<String> = errors
            .iter()
            .map(|error| format!("{shown}:{}: {}", error.line, error.message))
            .collect();
        lines.join("\n")
    })
}

/// The program that opens a URL on your host.
#[cfg(target_os = "macos")]
const OPENER: &str = "open";
#[cfg(not(target_os = "macos"))]
const OPENER: &str = "xdg-open";

/// What a question about a URL asks, before the URL.
pub const OPEN: &str = "ap: open in your browser?";

/// What a called run's question asks, before what the run asks: which
/// agent's run asks it.
pub fn called(agent: &str, run: &str) -> String {
    format!(
        "ap: approve for agent {}, run {}?",
        printable(agent),
        printable(run)
    )
}

/// What `ap` warns of once it denied a called run's question because your
/// terminal has no room for all of it: how to approve what it asked.
pub fn too_long(agent: &str, run: &str) -> String {
    format!(
        "denied what agent {agent} asked in run {run}, because the question doesn't fit your terminal. To approve it, use a larger terminal, or start the agent yourself with `ap run {agent}`"
    )
}

/// The question that `ap` asks you, of which one is open at a time: about a
/// URL that the guest asked to open, or a called run's question.
#[derive(Default)]
pub struct Opening {
    asked: Option<Asked>,
}

enum Asked {
    Url(String),
    Called(Question),
}

impl Opening {
    /// Takes the guest's request to open `url`. Returns the URL to show you,
    /// escaped, after [`OPEN`], or `None` when the URL is refused, or when a
    /// question is open, which drops the request.
    pub fn ask(&mut self, url: &[u8]) -> Option<String> {
        if self.asked.is_some() {
            return None;
        }
        let url = openable(url)?;
        self.asked = Some(Asked::Url(url.to_owned()));
        Some(print_argument(url))
    }

    /// Takes a called run's question. Returns what it asks, as [`called`]
    /// says it, and what the run asks, escaped, or `None` when a question is
    /// open, which drops the question, so it says no.
    pub fn ask_called(&mut self, question: Question) -> Option<(String, String)> {
        if self.asked.is_some() {
            return None;
        }
        let asks = called(&question.agent, &question.run);
        let what = printable(question.title.as_deref().unwrap_or_default());
        self.asked = Some(Asked::Called(question));
        Some((asks, what))
    }

    pub fn is_open(&self) -> bool {
        self.asked.is_some()
    }

    /// Whether the open question is a called run's whose run has ended, so
    /// that no answer reaches it.
    pub fn is_gone(&self) -> bool {
        matches!(&self.asked, Some(Asked::Called(question)) if question.is_gone())
    }

    /// Closes the question with your answer, the first key you typed: `y` or
    /// `Y` is yes, and any other no. Returns the URL to open on yes.
    pub fn answer(&mut self, key: u8) -> Option<String> {
        self.close(matches!(key, b'y' | b'Y'))
    }

    /// Closes the question with your answer. Returns the URL to open on yes.
    /// A called run's question is answered with the option that yes or no
    /// picks.
    pub fn close(&mut self, yes: bool) -> Option<String> {
        match self.asked.take()? {
            Asked::Url(url) => yes.then_some(url),
            Asked::Called(question) => {
                question.answer_yes(yes);
                None
            }
        }
    }

    /// Closes the question with what a session's client chose. Returns the
    /// URL to open when it chose yes. A called run's question is answered
    /// with what the client chose of its own options.
    pub fn choose(&mut self, chosen: Outcome) -> Option<String> {
        match self.asked.take()? {
            Asked::Url(url) => (chosen == Outcome::Selected(YES.to_owned())).then_some(url),
            Asked::Called(question) => {
                question.answer(chosen);
                None
            }
        }
    }
}

/// `url`, if it has only the characters RFC 3986 allows, and starts with
/// `https://` and a host, with no user before it. The rest of RFC 3986's
/// syntax isn't checked, because a browser reads a URL by other rules, and
/// one it can't read opens nothing.
fn openable(url: &[u8]) -> Option<&str> {
    let allowed =
        |byte: &u8| byte.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(byte);
    if !url.iter().all(allowed) {
        return None;
    }
    let url = std::str::from_utf8(url).ok()?;
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (None, host, _) = split_authority(authority) else {
        return None;
    };
    let host = match host.strip_prefix('[') {
        Some(literal) => literal.strip_suffix(']')?,
        None => host,
    };
    (!host.is_empty()).then_some(url)
}

/// The port of the local callback that `url` names as its `redirect_uri`,
/// by **Sign-in** under SPEC.md's Run section: `http://localhost:<port>` or
/// `http://127.0.0.1:<port>`, with any path, query, or fragment after it.
/// The parameter's name and value are read with their escapes decoded,
/// once, and the first `redirect_uri` in the query counts, even one with no
/// `=`, which has an empty value. The scheme and the host name are read in
/// any case, as a browser reads them.
pub fn callback(url: &str) -> Option<u16> {
    let before_fragment = url.split('#').next().unwrap_or_default();
    let (_, query) = before_fragment.split_once('?')?;
    let value = query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        (agentfile::unescape(name) == b"redirect_uri").then_some(value)
    })?;
    let redirect = agentfile::unescape(value);
    let (scheme, rest) = redirect.split_at_checked(7)?;
    if !scheme.eq_ignore_ascii_case(b"http://") {
        return None;
    }
    let authority = rest.split(|byte| b"/?#".contains(byte)).next()?;
    let at = authority.iter().rposition(|byte| *byte == b':')?;
    let (host, port) = (&authority[..at], &authority[at + 1..]);
    if !(host.eq_ignore_ascii_case(b"localhost") || host == b"127.0.0.1")
        || port.is_empty()
        || !port.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let port: u16 = std::str::from_utf8(port).ok()?.parse().ok()?;
    (port != 0).then_some(port)
}

/// Opens `url`, which you said yes to. When it names a local callback, as
/// [`callback`] reads it, that port is bound on your host's `127.0.0.1`
/// first, so that your browser finds it, and is returned with the port, for
/// `ap run` to forward. A port that can't be bound is left alone, and the
/// URL opens all the same.
pub fn open(url: &str) -> io::Result<Option<(TcpListener, u16)>> {
    open_with(OPENER, url)
}

/// [`open`], with `opener` as your host's opener.
fn open_with(opener: &str, url: &str) -> io::Result<Option<(TcpListener, u16)>> {
    let bound = callback(url).and_then(|port| {
        let listener = crate::listen_on_loopback(port).ok()?;
        Some((listener, port))
    });
    start_opener(opener, url)?;
    Ok(bound)
}

/// Starts `opener` with `url` as its one argument, and no shell. It gets
/// none of your terminal, so it can't draw over the harness, and a thread
/// waits for it, so that it leaves nothing behind. It blocks no signal, and
/// is a job of its own.
fn start_opener(opener: &str, url: &str) -> io::Result<()> {
    let mut command = Command::new(opener);
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Out of `ap run`'s job, so that closing your terminal leaves the
        // browser it may start.
        .process_group(0);
    // The opener starts in the job, and `ap run` waits until its program
    // begins. A stop that came first and took effect once the opener had left
    // would hold both, and `fg` wouldn't resume it. So the stops are held back
    // until it has left, and then dropped, as ignoring a signal does.
    // SAFETY: `signal` is async-signal-safe, and puts back the action that it
    // returned.
    unsafe {
        command.pre_exec(|| {
            for signal in [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU] {
                let action = libc::signal(signal, libc::SIG_IGN);
                libc::signal(signal, action);
            }
            Ok(())
        })
    };
    let mut opener = crate::runs::spawn_past_stops(crate::unblock_signals(&mut command))?;
    thread::spawn(move || opener.wait());
    Ok(())
}

/// Each line, indented by two spaces.
fn indented(lines: &[String]) -> String {
    lines
        .iter()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    /// Starts itself again, with a stand-in for `open` first on its `PATH`,
    /// and that process opens a URL.
    // spec(Run): On macOS, the opener is `open`.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_opens_a_url_with_open() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};

        const OPENS: &str = "AP_TEST_OPENS";
        const URL: &str = "https://sign-in.example/?a=$HOME&b=c d";
        if std::env::var_os(OPENS).is_some() {
            open(URL).unwrap();
            return;
        }
        let bin = std::env::temp_dir().join(format!("ap-opener-{}", std::process::id()));
        std::fs::create_dir(&bin).unwrap();
        let opener = bin.join("open");
        let script =
            "#!/bin/sh\ncd \"${0%/*}\"\nprintf '%s\\n' \"$#\" \"$@\" >part\nmv part opened\n";
        std::fs::write(&opener, script).unwrap();
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "approval::tests::a_mac_opens_a_url_with_open"])
            .env(OPENS, "")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .status()
            .unwrap();
        // The opener is a job of its own, so it can still be at work. A
        // guard against a hang, far past the slowest run.
        let guard = Instant::now() + Duration::from_secs(60);
        let opened = loop {
            match std::fs::read_to_string(bin.join("opened")) {
                Err(_) if status.success() && Instant::now() < guard => thread::yield_now(),
                opened => break opened,
            }
        };
        std::fs::remove_dir_all(&bin).unwrap();
        assert!(status.success(), "{status}");
        assert_eq!(opened.unwrap(), format!("1\n{URL}\n"));
    }

    // spec(Run): When another program on your host holds that port, `ap` forwards nothing, and opens the page all the same.
    #[test]
    fn a_callback_port_held_on_every_address_forwards_nothing() {
        let every = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = every.local_addr().unwrap().port();
        let url = format!("https://sign-in.example/?redirect_uri=http://localhost:{port}/");
        assert_eq!(callback(&url), Some(port));
        // The opener starts, and nothing is bound for `ap run` to forward.
        assert!(open_with("true", &url).unwrap().is_none());
    }

    // spec(Run): `ap run` asks only for a URL that starts with `https://` and a host, names no user before the host, and has no character that RFC 3986 doesn't allow, such as a space, a control character, or a backslash.
    // spec(Run): It refuses any other URL without asking.
    #[test]
    fn only_a_url_that_starts_with_https_and_a_host_is_asked_about() {
        for url in [
            "https://example.com",
            "https://example.com/sign-in?code=1#done",
            "https://example.com:8443/a;b=c&d='e'(f)*+,!$~",
            "https://[::1]:8443/",
            "https://example.com?x",
        ] {
            assert!(Opening::default().ask(url.as_bytes()).is_some(), "{url}");
        }
        for url in [
            &b"http://example.com"[..],
            b"HTTPS://example.com",
            b"file:///etc/passwd",
            b"javascript:alert(1)",
            b"-https://example.com",
            b"--help",
            b"https://",
            b"https:///path",
            b"https://user@/",
            b"https://user@example.com/",
            b"https://accounts.example.com@evil.example/",
            br"https://evil.example\@accounts.example.com/",
            br"https://example.com/\",
            b"https://example.com/\"",
            b"https://example.com/<a>",
            b"https://example.com/{a}|^`",
            b"https://:443/",
            b"https://[]/",
            b"https://example.com/\x1b[2J",
            b"https://example.com/\n",
            b"https://example.com/a b",
            b"https://example.com/\x7f",
            "https://example.com/\u{202e}".as_bytes(),
            b"https://example.com/\xff",
            b"",
        ] {
            let mut opening = Opening::default();
            assert_eq!(opening.ask(url), None, "{url:?}");
            assert!(!opening.is_open());
        }
    }

    // spec(Run): The question shows the URL escaped as approval prompts are (see [Grants](#grants)), on one line at the bottom of your terminal, and no is the default.
    #[test]
    fn the_question_shows_the_url_escaped_and_no_is_the_default() {
        let url = "https://example.com/a'b;c";
        let shown = Opening::default().ask(url.as_bytes()).unwrap();
        assert_eq!(shown, print_argument(url));
        assert_eq!(shown, url);
        for key in *b"\r\nnN\x1b \0q" {
            let mut opening = Opening::default();
            opening.ask(b"https://example.com").unwrap();
            assert_eq!(opening.answer(key), None, "{key}");
            assert!(!opening.is_open());
        }
        for key in *b"yY" {
            let mut opening = Opening::default();
            opening.ask(b"https://example.com").unwrap();
            assert_eq!(opening.answer(key).as_deref(), Some("https://example.com"));
            assert!(!opening.is_open());
        }
        // With no question open, a key answers nothing.
        assert_eq!(Opening::default().answer(b'y'), None);
    }

    #[test]
    fn a_callback_is_a_local_port_named_as_the_redirect_uri() {
        for (url, port) in [
            (
                "https://a.example/?redirect_uri=http://localhost:54545/callback",
                54545,
            ),
            ("https://a.example/?redirect_uri=http://127.0.0.1:1/", 1),
            (
                "https://a.example/?redirect_uri=http://localhost:65535",
                65535,
            ),
            // Encoded, as a sign-in page's own URL has it.
            (
                "https://a.example/oauth/authorize?client_id=x&response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A54545%2Fcallback&state=s",
                54545,
            ),
            (
                "https://a.example/?redirect_uri=http%3a%2f%2f127.0.0.1%3a8080",
                8080,
            ),
            ("https://a.example/?redirect%5Furi=http://localhost:2/", 2),
            // A browser reads the scheme and the name in any case.
            ("https://a.example/?redirect_uri=HTTP://LocalHost:3/", 3),
            (
                "https://a.example/?redirect_uri=http://localhost:4?code#x",
                4,
            ),
            // The first one counts.
            (
                "https://a.example/?redirect_uri=http://localhost:5/&redirect_uri=http://localhost:6/",
                5,
            ),
            (
                "https://a.example/?a=b&&redirect_uri=http://localhost:7/#f",
                7,
            ),
        ] {
            assert_eq!(callback(url), Some(port), "{url}");
        }
        for url in [
            "https://a.example/",
            "https://a.example/?",
            "https://a.example/redirect_uri=http://localhost:1/",
            "https://a.example/#?redirect_uri=http://localhost:1/",
            "https://a.example/?x=1#redirect_uri=http://localhost:1/",
            "https://a.example/?next=http://localhost:1/",
            "https://a.example/?xredirect_uri=http://localhost:1/",
            "https://a.example/?redirect_uri",
            "https://a.example/?redirect_uri=",
            "https://a.example/?redirect_uri=https://localhost:1/",
            "https://a.example/?redirect_uri=http://localhost/",
            "https://a.example/?redirect_uri=http://localhost:/",
            "https://a.example/?redirect_uri=http://localhost:0/",
            "https://a.example/?redirect_uri=http://localhost:65536/",
            "https://a.example/?redirect_uri=http://localhost:+1/",
            "https://a.example/?redirect_uri=http://localhost:1x/",
            "https://a.example/?redirect_uri=http://127.0.0.2:1/",
            "https://a.example/?redirect_uri=http://[::1]:1/",
            "https://a.example/?redirect_uri=http://localhost.example:1/",
            "https://a.example/?redirect_uri=http://evil@localhost:1/",
            "https://a.example/?redirect_uri=http://localhost:1@evil.example/",
            "https://a.example/?redirect_uri=http%3A%2F%2Fevil.example%2F%3Flocalhost%3A1",
            "https://a.example/?redirect_uri=http%253A%252F%252Flocalhost%253A1",
            "https://a.example/?redirect_uri=%ff",
            // The first one has an empty value.
            "https://a.example/?redirect_uri&redirect_uri=http://localhost:1/",
        ] {
            assert_eq!(callback(url), None, "{url}");
        }
    }

    // spec(Run): One question is open at a time, and a request that arrives while one is open is dropped.
    #[test]
    fn a_request_while_a_question_is_open_is_dropped() {
        let mut opening = Opening::default();
        opening.ask(b"https://first.example").unwrap();
        for _ in 0..1000 {
            assert_eq!(opening.ask(b"https://second.example"), None);
        }
        assert_eq!(
            opening.answer(b'y').as_deref(),
            Some("https://first.example")
        );
        // Once it is answered, the next request is asked about.
        assert!(opening.ask(b"https://second.example").is_some());
    }
}
