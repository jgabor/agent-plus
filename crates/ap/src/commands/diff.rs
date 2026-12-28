//! `ap diff <agent | run>`, from SPEC.md's `SHARE` section. It reads the
//! run's pending directory itself, during the run or after it, and never
//! asks the run. [`ap::pending`] says how it reads each share.

use std::ffi::OsString;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;

use ap::filter::Filter;
use ap::output;
use ap::pending::{self, Held, Share};
use store::Runs;

/// Reads the arguments of `ap diff`, `ap apply`, and `ap discard`: one
/// agent's or run's name. Anything else is bad usage.
pub fn parse(args: &[OsString]) -> Option<String> {
    match args {
        [name] if !name.as_encoded_bytes().starts_with(b"-") => Some(name.to_str()?.to_owned()),
        _ => None,
    }
}

/// Prints the run's changes, and returns the exit status.
pub fn run(name: &str) -> u8 {
    match diff(name) {
        Ok(()) => 0,
        Err(message) => {
            output::eprintln(format_args!("ap: {message}"));
            1
        }
    }
}

fn diff(name: &str) -> Result<(), String> {
    let (root, run) = resolve(name)?;
    let Some(run) = run else {
        return Ok(());
    };
    let mut out = Filtered::new(BufWriter::new(output::stdout().lock()));
    let mut held = Held::new(&mut out);
    let read = read(&Runs::new(&root), &run, &mut held);
    // What a failed diff holds stays held, unless it follows what is out.
    if read.is_ok() || held.printed() {
        let _ = held.flush();
    }
    match out.failed {
        Some(error) => output::written(Err(error)),
        None => read,
    }
}

/// Writes the changes of each of the run's shares to `out`.
fn read(runs: &Runs, run: &str, out: &mut Held) -> Result<(), String> {
    let shares = (runs.pending_shares(run)).map_err(|error| format!("run {run}: {error}"))?;
    let record = runs.get(run).unwrap_or_else(|error| {
        warn(&error);
        None
    });
    let agent = record.as_ref().map(|record| record.agent.as_str());
    let mut ignored = 0;
    for share in &shares {
        let title = match shares.len() {
            1 => Vec::new(),
            _ => pending::root_line(&share.root),
        };
        ignored += Share {
            root: &share.root,
            dir: &share.dir,
        }
        .diff(out, &title, agent, run)
        .map_err(|error| format!("run {run}: {}: {error}", share.root.display()))?;
    }
    if let Some(line) = pending::ignored_line(ignored) {
        // `out` keeps why it can't.
        let _ = out.write_all(line.as_bytes());
    }
    Ok(())
}

/// Says on standard error why a run's record can't be read.
fn warn(error: &io::Error) {
    output::eprintln(format_args!("ap: {}", ap::store::warning(error)));
}

/// The store's root, and the run that `name` means: an agent's single run
/// with pending changes, if it has one, or else the run with that name. An
/// agent with several fails, and lists them. A run whose record can't be
/// read is no agent's, and is named on standard error if it has pending
/// changes, because they may be this agent's.
pub fn resolve(name: &str) -> Result<(PathBuf, Option<String>), String> {
    let root = ap::store::default_root(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .ok_or("HOME isn't an absolute path, so there's no place for the store")?;
    let runs = Runs::new(&root);
    let failed = |error: io::Error| error.to_string();
    let is_agent =
        store::valid_name(name) && (store::Agents::new(&root).get(name).map_err(failed)?).is_some();
    if !is_agent {
        let known = store::valid_run_name(name)
            && (!matches!(runs.get(name), Ok(None))
                || runs
                    .list_pending()
                    .map_err(failed)?
                    .iter()
                    .any(|run| run == name));
        return match known {
            false => Err(format!("no agent or run is named {name}")),
            true => Ok((root, Some(name.to_owned()))),
        };
    }
    let mut pending = Vec::new();
    for run in runs.list_pending().map_err(failed)? {
        match runs.get(&run) {
            Ok(Some(record)) if record.agent == name => {
                if runs.has_pending(&run).map_err(failed)? {
                    pending.push(record);
                }
            }
            Ok(_) => {}
            // Changes that can't be looked for may be there.
            Err(error) if runs.has_pending(&run).unwrap_or(true) => warn(&error),
            Err(_) => {}
        }
    }
    match pending.len() {
        0 => Ok((root, None)),
        1 => Ok((root, pending.pop().map(|run| run.name))),
        count => {
            pending.sort_by(|a, b| b.started.cmp(&a.started).then(a.name.cmp(&b.name)));
            let names: Vec<String> = pending.into_iter().map(|run| run.name).collect();
            Err(format!(
                "agent {name} has pending changes in {count} runs, so name one of them:\n{}",
                names.join("\n")
            ))
        }
    }
}

/// How much of a line is filtered at a time, in bytes, so that filtering a
/// long one takes no second copy of it.
const CHUNK: usize = 64 << 10;

/// Filters each line on its own on its way to `out`, so an unfinished or
/// removed sequence in one file can't swallow the lines or files that follow.
struct Filtered<W> {
    out: W,
    /// The filter of the line that hasn't ended yet.
    line: Filter,
    /// Why `out` took no more, which is no fault of what was read.
    failed: Option<io::Error>,
}

impl<W: Write> Filtered<W> {
    fn new(out: W) -> Filtered<W> {
        Filtered {
            out,
            line: Filter::default(),
            failed: None,
        }
    }

    fn filter(&mut self, bytes: &[u8]) -> io::Result<()> {
        for part in (bytes.chunks(CHUNK)).flat_map(|c| c.split_inclusive(|&byte| byte == b'\n')) {
            let filtered = self.line.push(part);
            self.out.write_all(&filtered)?;
            if part.ends_with(b"\n") {
                if !filtered.ends_with(b"\n") {
                    self.out.write_all(b"\n")?;
                }
                self.line = Filter::default();
            }
        }
        Ok(())
    }

    /// Writes with `write`, unless an earlier write failed, because `out` may
    /// have taken part of that one. Keeps why the first one failed.
    fn unless_failed(&mut self, write: impl FnOnce(&mut Self) -> io::Result<()>) -> io::Result<()> {
        if self.failed.is_none() {
            self.failed = write(self).err();
        }
        match &self.failed {
            Some(error) => Err(error.kind().into()),
            None => Ok(()),
        }
    }
}

impl<W: Write> Write for Filtered<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.unless_failed(|filtered| filtered.filter(bytes))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.unless_failed(|filtered| filtered.out.flush())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is left of `bytes`, however they are split into writes.
    fn filter(bytes: &[u8]) -> Vec<u8> {
        let [whole, split] = [bytes.len(), 1].map(|len| {
            let mut out = Filtered::new(Vec::new());
            for part in bytes.chunks(len) {
                out.write_all(part).unwrap();
            }
            out.out
        });
        assert_eq!(whole, split);
        whole
    }

    /// Takes no first write, and says why only then.
    #[derive(Default)]
    struct Full {
        writes: usize,
        text: Vec<u8>,
    }

    impl Write for Full {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            match self.writes {
                1 => Err(io::ErrorKind::StorageFull.into()),
                _ => self.text.write(bytes),
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn a_failed_write_is_the_last_and_the_one_reported() {
        let mut out = Filtered::new(Full::default());
        let mut held = Held::new(&mut out);
        held.write_all(b"a\n").unwrap();
        assert!(held.flush().is_err());
        assert!(held.flush().is_err());
        let failed = out.failed.unwrap();
        assert_eq!(failed.kind(), io::ErrorKind::StorageFull);
        assert_eq!(out.out.text, b"");
    }

    #[test]
    fn filter_removes_sequences_per_line_and_keeps_line_breaks() {
        assert_eq!(
            filter(b"+before\x1b]52;c;aGk=\x07after\n+ask\x1bP$qm\x1b\\done\n"),
            b"+beforeafter\n+askdone\n"
        );
        // An unterminated sequence or unfinished introducer drops its own
        // trailing bytes without swallowing the next line.
        assert_eq!(
            filter(b"+cut\x1b]52;c;aGk=\n+esc\x1b\n+next\n"),
            b"+cut\n+esc\n+next\n"
        );
        // A truncated UTF-8 character before a newline still becomes U+FFFD.
        assert_eq!(filter(b"+hi\xc3\n"), "+hi\u{fffd}\n".as_bytes());
        // A final line without a newline gets none added.
        assert_eq!(filter(b"+tail\x1b"), b"+tail");
    }
}
