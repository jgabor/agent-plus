//! `confine <tree> [<path>...] -- <program> [<argument>...]` runs a program
//! that may read any file outside `tree`, and inside it only the paths
//! given, and the files beneath them. It may still list any directory, and
//! change anything its user may. The gate runs each test program that
//! declares what it reads this way, so a test that reads a file it didn't
//! declare fails.

#[cfg(target_os = "linux")]
fn main() {
    if let Err(message) = linux::confine(std::env::args_os().skip(1).collect()) {
        eprintln!("confine: {message}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("confine: only Linux has Landlock");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsString;
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// `O_PATH`, which opens a name without reading it, so a FIFO doesn't
    /// block, and a file its user can't read still opens. It is the same on
    /// every architecture Agent+ runs on.
    const PATH_ONLY: i32 = 0o10000000;

    pub fn confine(arguments: Vec<OsString>) -> Result<(), String> {
        let usage = "usage: confine <tree> [<path>...] -- <program> [<argument>...]";
        let split = (arguments.iter().position(|each| each == "--")).ok_or(usage)?;
        let (paths, command) = (&arguments[..split], &arguments[split + 1..]);
        let [tree, paths @ ..] = paths else {
            return Err(usage.to_string());
        };
        let [program, command_arguments @ ..] = command else {
            return Err(usage.to_string());
        };
        let tree = fs::canonicalize(tree)
            .map_err(|e| format!("couldn't find {}: {e}", Path::new(tree).display()))?;
        let mut roots = outside(&tree)?;
        for path in paths {
            if let Some(root) = open(Path::new(path))? {
                roots.push(root);
            }
        }
        let fds: Vec<BorrowedFd> = roots.iter().map(AsFd::as_fd).collect();
        match landlock::restrict_reading(&fds) {
            Ok(true) => {}
            Ok(false) => return Err("this kernel has no Landlock".to_string()),
            Err(e) => return Err(format!("Landlock refused the rules: {e}")),
        }
        drop(roots);
        let error = Command::new(program).args(command_arguments).exec();
        Err(format!(
            "couldn't run {}: {error}",
            Path::new(program).display()
        ))
    }

    /// Every entry beside `tree` and beside each directory above it, which
    /// is everything outside it but those directories themselves. A symlink
    /// is left out, because an open through it meets the rules of what it
    /// names.
    fn outside(tree: &Path) -> Result<Vec<File>, String> {
        let mut roots = Vec::new();
        let mut below = tree;
        while let Some(above) = below.parent() {
            let entries = fs::read_dir(above)
                .map_err(|e| format!("couldn't list {}: {e}", above.display()))?;
            for entry in entries {
                let entry = entry.map_err(|e| format!("couldn't list {}: {e}", above.display()))?;
                let path: PathBuf = entry.path();
                if path == below || entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                    continue;
                }
                roots.extend(open(&path)?);
            }
            below = above;
        }
        Ok(roots)
    }

    /// Opens `path` without reading it, or nothing if it is gone.
    fn open(path: &Path) -> Result<Option<File>, String> {
        match OpenOptions::new()
            .read(true)
            .custom_flags(PATH_ONLY)
            .open(path)
        {
            Ok(file) => Ok(Some(file)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("couldn't open {}: {e}", path.display())),
        }
    }
}
