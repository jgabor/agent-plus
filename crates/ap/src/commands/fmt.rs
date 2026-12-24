//! `ap fmt [--check] [dir]`, from SPEC.md's `ap fmt` section. The rules are
//! [`agentfile::format`]'s. This reads the file, and replaces it.

use std::ffi::OsString;
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use ap::output;

/// The arguments of `ap fmt`.
pub struct Args {
    check: bool,
    /// The directory, or `None` for the current one.
    dir: Option<PathBuf>,
}

/// Reads `ap fmt`'s arguments: `--check` and a directory, each at most once,
/// in any order. Any other flag is bad usage.
pub fn parse(args: &[OsString]) -> Option<Args> {
    let mut check = false;
    let mut dir = None;
    for arg in args {
        if arg == "--check" && !check {
            check = true;
        } else if arg.as_encoded_bytes().starts_with(b"-") || dir.is_some() {
            return None;
        } else {
            dir = Some(PathBuf::from(arg));
        }
    }
    Some(Args { check, dir })
}

/// Formats the Agentfile, and returns the exit status. Messages go to
/// standard error.
pub fn run(args: &Args) -> u8 {
    match format(args) {
        Ok(()) => 0,
        Err(message) => {
            output::eprintln(message);
            1
        }
    }
}

/// The path that `ap fmt` shows for the Agentfile in `dir`, or in the
/// current directory.
pub fn shown(dir: Option<&Path>) -> PathBuf {
    dir.map_or_else(|| PathBuf::from("Agentfile"), |dir| dir.join("Agentfile"))
}

/// `source`, the text of an Agentfile in the canonical directory `context`,
/// formatted. It fails with what `ap fmt` prints for the errors in it, where
/// `shown` is the Agentfile's path.
pub fn formatted(source: &str, context: &Path, shown: &impl Display) -> Result<String, String> {
    let errors = super::build::text_errors(source, context);
    let formatted = match errors.is_empty() {
        true => agentfile::format(source, ap::adapter::reserved),
        false => Err(errors),
    };
    formatted.map_err(|errors| {
        let lines: Vec<String> = (errors.iter())
            .map(|error| ap::format_agentfile_error(shown, error))
            .collect();
        lines.join("\n")
    })
}

fn format(args: &Args) -> Result<(), String> {
    if let Some(dir) = &args.dir
        && !fs::metadata(dir).is_ok_and(|metadata| metadata.is_dir())
    {
        return Err(format!("ap: {} isn't a directory", dir.display()));
    }
    let path = shown(args.dir.as_deref());
    let shown = path.display();
    let failed = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound => match &args.dir {
            Some(dir) => format!("ap: no Agentfile in {}", dir.display()),
            None => "ap: no Agentfile in the current directory".to_string(),
        },
        _ => format!("ap: {shown}: {error}"),
    };
    // A symlink stays, and its target is read and replaced.
    let target = fs::canonicalize(&path).map_err(failed)?;
    let bytes = fs::read(&target).map_err(failed)?;
    let source = String::from_utf8(bytes).map_err(|_| format!("ap: {shown} isn't UTF-8 text"))?;
    let context = target.parent().unwrap_or(Path::new("/"));
    let formatted = formatted(&source, context, &shown)?;
    if formatted == source {
        return Ok(());
    }
    if args.check {
        return Err(format!("ap: {shown} isn't formatted"));
    }
    replace(&target, formatted.as_bytes()).map_err(|error| format!("ap: {shown}: {error}"))
}

/// Replaces `target`, a file at its canonical path, with new contents in one
/// rename, so a reader sees the old file or the new one, and never part of
/// either. The new file keeps the old one's mode.
fn replace(target: &Path, contents: &[u8]) -> io::Result<()> {
    let permissions = fs::metadata(target)?.permissions();
    // A killed `ap fmt` can leave a name behind, and its process id can come
    // round again.
    let mut id = std::process::id();
    let (temporary, mut file) = loop {
        let mut name = OsString::from(".");
        name.push(target.file_name().unwrap_or_default());
        name.push(format!(".ap-fmt-{id}"));
        let temporary = target.with_file_name(name);
        let created = File::options()
            .write(true)
            .create_new(true)
            .open(&temporary);
        match created {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => id += 1,
            Err(error) => return Err(error),
        }
    };
    let written = (|| {
        file.write_all(contents)?;
        // After the write, which can clear setuid and setgid bits.
        file.set_permissions(permissions)?;
        file.sync_all()?;
        fs::rename(&temporary, target)
    })();
    // Only a file this run created is removed.
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_temporary_file_that_a_killed_fmt_left_does_not_stop_the_next() {
        let id = std::process::id();
        let dir = std::env::temp_dir().join(format!("ap-fmt-left-{id}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("Agentfile");
        let left = dir.join(format!(".Agentfile.ap-fmt-{id}"));
        fs::write(&target, "agent claude\n").unwrap();
        fs::write(&left, "AGE").unwrap();

        replace(&target, b"AGENT claude\n").unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"AGENT claude\n");
        // It can be the file of an `ap fmt` in another container, whose
        // process id is the same, so it stays as it was.
        assert_eq!(fs::read(&left).unwrap(), b"AGE");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }
}
