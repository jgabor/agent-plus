//! Asks you to approve an Agentfile's grants, by "How approval works" under
//! SPEC.md's Grants section. The approval is kept in the store with the
//! Agentfile's canonical path.
//!
//! A build asks for every grant. A run asks again only for its shares, which
//! resolve again at every run. The promises that need a pulled image, or
//! another agent, aren't kept yet.
//!
//! A run also asks you before it opens a URL that the guest asks it to, by
//! **Sign-in** under SPEC.md's Run section. [`Opening`] decides what to ask,
//! and [`open`] opens what you said yes to.

use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::mem::MaybeUninit;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::{ptr, thread};

use agentfile::{Error, Grants, Instruction, Location, PathGrant, print_argument};
use store::Approvals;

use crate::paths::HostPath;

/// Lists what the instructions ask of the host. `resolve` resolves a host
/// path, as [`HostPath::resolve`] does.
pub fn grants(
    instructions: &[Instruction],
    mut resolve: impl FnMut(&str) -> io::Result<HostPath>,
) -> Result<Grants, Vec<Error>> {
    Grants::read(instructions, |text| {
        let host = resolve(text).map_err(|error| error.to_string())?;
        let path = host.path().to_str().ok_or_else(|| {
            format!(
                "{} isn't UTF-8, so it can't be approved",
                host.path().display()
            )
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
    let store = |error: io::Error| format!("ap: {error}");
    let approved = approvals.get(agentfile).map_err(store)?;
    let keep = || match approved.as_ref() == Some(grants) {
        true => Ok(()),
        false => approvals.put(agentfile, grants).map_err(store),
    };
    if let Approver::File(file) = approver {
        let listed = listed(file)?;
        let wider = grants.widening(&listed, crate::adapter::reserved);
        if !wider.is_empty() {
            return Err(format!(
                "ap: {shown} asks for more than {} approves:\n{}",
                print_argument(&file.display().to_string()),
                indented(wider.iter().map(ToString::to_string))
            ));
        }
        return keep();
    }
    let asking = match &approved {
        None => format!(
            "{shown} asks for these grants:\n{}",
            indented(grants.to_string().lines().map(str::to_string))
        ),
        Some(old) => {
            let wider = grants.widening(old, crate::adapter::reserved);
            if wider.is_empty() {
                return Ok(());
            }
            format!(
                "{shown} asks for more than you approved:\n{}",
                indented(wider.iter().map(ToString::to_string))
            )
        }
    };
    ask(
        &asking,
        "on a terminal, or with `--approve=<file>`",
        "nothing was built",
    )
    .map_err(|message| format!("ap: {message}"))?;
    keep()
}

/// Makes sure you approved `paths`, the grants of a run's shares as they
/// resolve now, for the Agentfile at the canonical path `agentfile`, which
/// errors call `shown`. It asks only for what you haven't approved, and adds
/// that to the approval. It returns an error message when the paths aren't
/// approved.
pub fn approve_shares(
    approvals: &Approvals,
    agentfile: &Path,
    shown: &str,
    paths: Vec<PathGrant>,
) -> Result<(), String> {
    let shown = print_argument(shown);
    let approved = approvals
        .get(agentfile)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("nothing is approved for {shown}. Build it again"))?;
    // Only the paths differ, so only they can widen.
    let now = Grants {
        paths,
        ..approved.clone()
    };
    let wider = now.widening(&approved, crate::adapter::reserved);
    if wider.is_empty() {
        return Ok(());
    }
    let asking = format!(
        "{shown} asks for more than you approved:\n{}",
        indented(wider.iter().map(ToString::to_string))
    );
    ask(&asking, "on a terminal", "the run didn't start")?;
    let mut kept = approved;
    for path in now.paths {
        match kept.paths.iter_mut().find(|old| old.path == path.path) {
            Some(old) => old.write |= path.write,
            None => kept.paths.push(path),
        }
    }
    kept.paths.sort_by(|a, b| a.path.cmp(&b.path));
    approvals
        .put(agentfile, &kept)
        .map_err(|error| error.to_string())
}

/// Asks you, on the terminal that standard input is, to approve what
/// `asking` lists. Without a terminal it fails, and says to approve them
/// `elsewhere`. A refusal says `refused`.
fn ask(asking: &str, elsewhere: &str, refused: &str) -> Result<(), String> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(format!("{asking}\nap: approve them {elsewhere}"));
    }
    let mut stderr = io::stderr();
    let _ = write!(stderr, "{asking}\nApprove them? [y/N] ");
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

/// The question about a URL that the guest asked to open, of which one is
/// open at a time.
#[derive(Default)]
pub struct Opening {
    /// The URL the open question is about.
    asked: Option<String>,
}

impl Opening {
    /// Takes the guest's request to open `url`. Returns the question to show
    /// you, or `None` when the URL is refused, or when a question is open,
    /// which drops the request.
    pub fn ask(&mut self, url: &[u8]) -> Option<String> {
        if self.asked.is_some() {
            return None;
        }
        let url = openable(url)?;
        self.asked = Some(url.to_owned());
        Some(format!(
            "ap: open in your browser? [y/N] {}",
            print_argument(url)
        ))
    }

    pub fn is_open(&self) -> bool {
        self.asked.is_some()
    }

    /// Closes the question with your answer, the first key you typed: `y` or
    /// `Y` is yes, and any other no. Returns the URL to open on yes.
    pub fn answer(&mut self, key: u8) -> Option<String> {
        let url = self.asked.take()?;
        matches!(key, b'y' | b'Y').then_some(url)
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
    if authority.contains('@') {
        return None;
    }
    let host = match authority.strip_prefix('[') {
        Some(literal) => literal.split_once(']')?.0,
        None => authority.split(':').next().unwrap_or_default(),
    };
    (!host.is_empty()).then_some(url)
}

/// Starts your host's opener with `url` as its one argument, and no shell.
/// It gets none of your terminal, so it can't draw over the harness, and a
/// thread waits for it, so that it leaves nothing behind. It blocks none of
/// the signals that `ap run` blocks for itself, and is a job of its own.
pub fn open(url: &str) -> io::Result<()> {
    let mut command = Command::new(OPENER);
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Out of `ap run`'s job, so that closing your terminal leaves the
        // browser it may start.
        .process_group(0);
    // SAFETY: both calls are async-signal-safe, and take only a set that
    // `sigemptyset` initialized.
    unsafe {
        command.pre_exec(|| {
            let mut none = MaybeUninit::uninit();
            libc::sigemptyset(none.as_mut_ptr());
            match libc::pthread_sigmask(libc::SIG_SETMASK, none.as_ptr(), ptr::null_mut()) {
                0 => Ok(()),
                error => Err(io::Error::from_raw_os_error(error)),
            }
        })
    };
    let mut opener = command.spawn()?;
    thread::spawn(move || opener.wait());
    Ok(())
}

/// Each line, indented by two spaces.
fn indented(lines: impl Iterator<Item = String>) -> String {
    lines
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec(Run): It asks only for a URL that starts with `https://` and a host, and refuses any other URL without asking.
    // spec(Run): A URL with a character that RFC 3986 doesn't allow, such as a space, a control character, or a backslash, is refused too, and so is one that names a user before its host.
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
        let question = Opening::default().ask(url.as_bytes()).unwrap();
        assert_eq!(
            question,
            format!("ap: open in your browser? [y/N] {}", print_argument(url))
        );
        assert!(question.ends_with(&format!(" {url}")));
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
