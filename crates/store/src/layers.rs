//! Layers, each stored once as zstd frames under the SHA-256 of its
//! uncompressed bytes.
//!
//! A layer's file is its zstd frame, then a skippable frame that holds the
//! level it was compressed at. Any zstd decoder skips that frame.
//!
//! A run reads a layer from an uncompressed copy, so that the host keeps only
//! the blocks its guest reads, in its page cache, rather than the whole layer
//! in the run's memory. An image that brings its own layers, as an exported
//! agent does, puts only that copy in the store.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use graviola::hashing::sha2::Sha256Context;
use structured_zstd::encoding::StreamingEncoder;

/// The layers in a store. Creating one touches nothing.
pub struct Layers {
    dir: PathBuf,
    /// The uncompressed copies that runs read.
    plain: PathBuf,
    /// The kernels, from [`kernels`].
    kernels: PathBuf,
}

impl Layers {
    /// The layers under the store root. They have a directory of their own,
    /// because the one named `layers` is for [`kernels`].
    pub fn new(root: impl AsRef<Path>) -> Self {
        Layers {
            dir: root.as_ref().join("zstd-layers"),
            plain: root.as_ref().join("plain-layers"),
            kernels: kernels(root),
        }
    }

    /// Stores `data` at a zstd level, unless a layer with its digest is
    /// already there at that level, and returns the digest. A layer at
    /// another level is compressed again.
    pub fn put(&self, data: &[u8], level: i8) -> io::Result<String> {
        let digest = sha256(data);
        if stored_level(&self.dir.join(&digest))? == Some(level) {
            // Another writer may have renamed it, or made a directory above
            // it, and been killed before syncing.
            sync_up_from(&self.dir)?;
            return Ok(digest);
        }
        self.write(data, level)?.keep()
    }

    /// Writes `data` at a zstd level, as [`Layers::writer`] does.
    pub fn write(&self, data: &[u8], level: i8) -> io::Result<WrittenLayer> {
        let mut writer = self.writer(level)?;
        writer.write_all(data)?;
        writer.finish()
    }

    /// A layer to write at a zstd level, which is compressed into a file of
    /// its own as it is written, so that no copy of it or of its frame is
    /// held. It isn't in the store until it is finished and kept, and
    /// dropping it first leaves the store as it was.
    pub fn writer(&self, level: i8) -> io::Result<LayerWriter> {
        create_private_dir(&self.dir)?;
        let partial = Partial::locked(&self.dir.join(UNNAMED), 0o600)?;
        Ok(LayerWriter {
            dir: self.dir.clone(),
            level,
            encoder: crate::encoder(partial, level),
            hash: Sha256Context::new(),
        })
    }

    /// The level that the layer with this digest is kept at, or `None` if
    /// there is no such layer, or it was kept without its level.
    pub fn level(&self, digest: &str) -> io::Result<Option<i8>> {
        check_digest(digest)?;
        stored_level(&self.dir.join(digest))
    }

    /// Takes the lock on the layer with this digest, which lasts until the
    /// returned value drops. A caller that would download the layer holds it
    /// from looking for the layer until it has put it, so that callers that
    /// miss the layer at once download it once between them.
    pub fn lock(&self, digest: &str) -> io::Result<FileLock> {
        check_digest(digest)?;
        create_private_dir(&self.dir)?;
        FileLock::take(self.dir.join(format!(".{digest}.lock")), File::lock)
    }

    /// Takes the lock on the uncompressed copy of the layer with this digest,
    /// for the run that makes it. It isn't the one from [`Layers::lock`], so
    /// while job control suspends that run, a download of the layer goes on.
    fn lock_copy(&self, digest: &str) -> io::Result<FileLock> {
        create_private_dir(&self.plain)?;
        FileLock::take(self.plain.join(format!(".{digest}.lock")), File::lock)
    }

    /// Takes a build's hold on the store's layers, which lasts until the
    /// returned file closes. While a build has it, only the layers that a
    /// record named are freed. So a build that takes it before it puts its
    /// first layer, and keeps it until its agent is recorded, loses none that
    /// only it knows of.
    pub fn hold(&self) -> io::Result<File> {
        create_private_dir(&self.dir)?;
        let dir = File::open(&self.dir)?;
        dir.lock_shared()?;
        Ok(dir)
    }

    /// The digest of every layer in the store, with a lock that keeps builds
    /// from taking a hold until it closes, or `None` while one has it, as
    /// [`Layers::hold`] says, or if the store has no directory for them yet.
    pub(crate) fn unheld(&self) -> io::Result<Option<(File, Vec<String>)>> {
        let dir = match File::open(&self.dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            dir => dir?,
        };
        if !try_lock(&dir)? {
            return Ok(None);
        }
        let mut digests = entries(&self.dir)?;
        digests.retain(|name| is_digest(name));
        Ok(Some((dir, digests)))
    }

    /// The uncompressed bytes of the layer with this digest. A stored file
    /// whose bytes no longer hash to its name is an error.
    pub fn get(&self, digest: &str) -> io::Result<Vec<u8>> {
        check_digest(digest)?;
        let path = self.dir.join(digest);
        let frame = fs::read(&path)?;
        let data = crate::decompress(&frame).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("layer {digest} isn't a zstd frame: {error}"),
            )
        })?;
        let actual = sha256(&data);
        if actual != digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("layer {digest} holds bytes with digest {actual}"),
            ));
        }
        Ok(data)
    }

    /// The layer with this digest, as an open file of its uncompressed bytes.
    /// The first open makes that copy from the layer's frame, and checks it
    /// against the digest. Later opens read the copy as it is.
    pub fn open(&self, digest: &str) -> io::Result<File> {
        check_digest(digest)?;
        let path = self.plain.join(digest);
        match File::open(&path) {
            Ok(file) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let frame = self.frame(digest)?;
        // So that what this removes below is never what `bring` copied.
        let _lock = self.lock_copy(digest)?;
        match File::open(&path) {
            Ok(file) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let copy = self.copy(digest, frame)?;
        // Freeing removes the layer, then its copy. A layer freed while this
        // made the copy is gone by now, so the copy goes too, and this run
        // keeps reading what it opened.
        if !self.path(digest).try_exists()? {
            self.remove_copy(digest)?;
            return Ok(copy);
        }
        sync_up_from(&self.plain)?;
        Ok(copy)
    }

    /// The file of the layer with this digest: its zstd frame, and its level.
    pub fn frame(&self, digest: &str) -> io::Result<File> {
        check_digest(digest)?;
        File::open(self.path(digest))
    }

    /// Whether a run can open the layer with this digest.
    pub(crate) fn has(&self, digest: &str) -> io::Result<bool> {
        check_digest(digest)?;
        Ok(self.path(digest).try_exists()? || self.plain.join(digest).try_exists()?)
    }

    /// Makes the uncompressed copy of the layer with this digest from the
    /// `frame` that an image brought, unless the store has the layer. A frame
    /// that doesn't hold the layer is an `InvalidData` error, and leaves no
    /// copy. Callers that miss the layer at once copy it once between them. A
    /// free takes the copy, unless a persisted home needs it, so a run that
    /// finds it gone by the time it holds its layers brings it again.
    pub fn bring(&self, digest: &str, frame: impl Read) -> io::Result<()> {
        if self.has(digest)? {
            return Ok(());
        }
        let _lock = self.lock_copy(digest)?;
        if self.has(digest)? {
            return Ok(());
        }
        self.copy(digest, frame)?;
        sync_up_from(&self.plain)
    }

    /// Makes the uncompressed copy of the layer with this digest from its
    /// `frame`, checks it against the digest, and returns it, open.
    fn copy(&self, digest: &str, frame: impl Read) -> io::Result<File> {
        let path = self.plain.join(digest);
        create_private_dir(&self.plain)?;
        let mut partial = Partial::locked(&path, 0o600)?;
        let mut hash = Sha256Context::new();
        let mut writing_failed = false;
        let decoded = crate::decompress_to(BufReader::new(frame), |piece| {
            hash.update(piece);
            (partial.file.write_all(piece)).inspect_err(|_| writing_failed = true)
        });
        match decoded {
            Err(error) if !writing_failed => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("layer {digest} isn't a zstd frame: {error}"),
                ));
            }
            decoded => decoded?,
        }
        let actual = hex(hash.finish());
        if actual != digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("layer {digest} holds bytes with digest {actual}"),
            ));
        }
        partial.file.sync_all()?;
        // Opened before it has its name, which another run's cleanup may
        // remove as soon as it does.
        let copy = File::open(&partial.path)?;
        // Another run may have finished first. Its copy holds the same
        // bytes, so replacing it is harmless.
        partial.rename(&path)?;
        Ok(copy)
    }

    /// Removes the uncompressed copy of the layer with this digest, if there
    /// is one. A run that has it open keeps reading it.
    pub(crate) fn remove_copy(&self, digest: &str) -> io::Result<()> {
        remove_if_there(&self.plain.join(digest))
    }

    /// Removes what killed writers left: each unfinished file and lock that no
    /// live writer holds, and each copy whose layer is gone, which a kill
    /// between the two removals of a free leaves, or which an image brought.
    /// A copy of a layer in `used` stays, and so does every copy when that is
    /// unknown, as while a run is about to open one that no record names.
    pub(crate) fn remove_leftovers(&self, used: Option<&HashSet<String>>) -> io::Result<()> {
        remove_unfinished(&self.dir)?;
        remove_unfinished(&self.plain)?;
        remove_unfinished(&self.kernels)?;
        let Some(used) = used else {
            return Ok(());
        };
        for name in entries(&self.plain)? {
            if is_digest(&name) && !used.contains(&name) && !self.path(&name).try_exists()? {
                self.remove_copy(&name)?;
            }
        }
        Ok(())
    }

    /// Syncs the directory that holds the layers, and every directory above
    /// it, so that every layer in it survives a power loss. Another writer
    /// may have made the directory or renamed a layer into it, and been killed
    /// before syncing.
    pub(crate) fn sync(&self) -> io::Result<()> {
        sync_up_from(&self.dir)
    }

    /// The file that holds the layer with this digest, which may not exist.
    pub(crate) fn path(&self, digest: &str) -> PathBuf {
        self.dir.join(digest)
    }
}

/// Where the store at `root` keeps each kernel that `ap` downloads, as a plain
/// file.
pub fn kernels(root: impl AsRef<Path>) -> PathBuf {
    root.as_ref().join("layers")
}

/// A layer being written, which [`Layers::writer`] makes.
pub struct LayerWriter {
    dir: PathBuf,
    level: i8,
    encoder: StreamingEncoder<Partial>,
    hash: Sha256Context,
}

impl LayerWriter {
    /// Ends the layer's frame, records its level, syncs its file, and checks
    /// that the frame reads back as the bytes that were written.
    pub fn finish(self) -> io::Result<WrittenLayer> {
        let LayerWriter {
            dir,
            level,
            encoder,
            hash,
        } = self;
        let mut partial = encoder.finish()?;
        partial.file.write_all(&level_frame(level))?;
        partial.file.sync_all()?;
        let digest = hex(hash.finish());
        // The encoder and the decoder are different crates. A frame that
        // doesn't read back never reaches the store. Its bytes are hashed as
        // they are read, so that no copy of the layer is held.
        let mut hash = Sha256Context::new();
        crate::decompress_to(BufReader::new(File::open(&partial.path)?), |piece| {
            hash.update(piece);
            Ok(())
        })?;
        if hex(hash.finish()) != digest {
            return Err(io::Error::other(format!(
                "layer {digest} doesn't read back after compressing it at level {level}"
            )));
        }
        Ok(WrittenLayer {
            dir,
            level,
            partial,
            digest,
        })
    }
}

impl Write for LayerWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.encoder.write(buf)?;
        self.hash.update(&buf[..written]);
        Ok(written)
    }

    /// Does nothing, because the layer is written out when it is finished.
    /// The encoder would end a block early, so the frame would depend on
    /// when the writer was flushed.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A layer that [`LayerWriter::finish`] wrote and checked, which isn't in
/// the store until it is kept. Dropping it removes its file.
pub struct WrittenLayer {
    dir: PathBuf,
    level: i8,
    /// Its open file holds the lock until the layer has its name.
    partial: Partial,
    digest: String,
}

impl WrittenLayer {
    /// The SHA-256 of the layer's uncompressed bytes, in lowercase hex.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Puts the layer in the store under its digest, unless a layer with its
    /// digest is already there at its level, and returns the digest. A layer
    /// at another level is replaced. The layer appears under its final name
    /// complete and synced, or not at all.
    pub fn keep(self) -> io::Result<String> {
        let path = self.dir.join(&self.digest);
        // Another writer may finish between the look and the rename. Its
        // file holds the same bytes, so replacing it is harmless.
        if stored_level(&path)? != Some(self.level) {
            self.partial.rename(&path)?;
        }
        // Another writer may have renamed it, or made a directory above it,
        // and been killed before syncing.
        sync_up_from(&self.dir)?;
        Ok(self.digest)
    }
}

/// Whether `text` is a SHA-256 digest in lowercase hex.
pub fn is_digest(text: &str) -> bool {
    let lowercase_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    text.len() == 64 && text.bytes().all(lowercase_hex)
}

/// Fails unless `digest` is a SHA-256 digest in lowercase hex.
fn check_digest(digest: &str) -> io::Result<()> {
    match is_digest(digest) {
        true => Ok(()),
        false => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{digest:?} isn't a SHA-256 digest"),
        )),
    }
}

/// The exclusive lock on a file made for it, such as the one on a layer that
/// [`Layers::lock`] takes. Dropping it removes the file. Only a lock that was
/// last held shared leaves its file, until the next exclusive one.
pub struct FileLock {
    path: PathBuf,
    _file: File,
}

impl FileLock {
    /// Takes the lock on the file at `path` with `lock`, which locks it
    /// exclusively.
    pub(crate) fn take(
        path: PathBuf,
        lock: impl Fn(&File) -> io::Result<()>,
    ) -> io::Result<FileLock> {
        let _file = lock_named(&path, lock)?;
        Ok(FileLock { path, _file })
    }

    /// Takes the lock on the file at `path`, made if it is missing, or returns
    /// `None` if another holds it.
    pub fn try_take(path: PathBuf) -> io::Result<Option<FileLock>> {
        match FileLock::take(path, |file| Ok(file.try_lock()?)) {
            Ok(lock) => Ok(Some(lock)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Opens the file at `path`, made if it is missing, and locks it with `lock`.
pub(crate) fn lock_named(path: &Path, lock: impl Fn(&File) -> io::Result<()>) -> io::Result<File> {
    loop {
        let file = open_lock(path)?;
        lock(&file)?;
        // Dropping a `FileLock` removes the file before it lets go, so a lock
        // on a file that has lost its name keeps no one out.
        if names(path, &file)? {
            return Ok(file);
        }
    }
}

/// Opens the file at `path` to lock it, made if it is missing. It is open to
/// read and to write, because NFSv4 refuses a shared lock on a file that
/// isn't open to read, and an exclusive one on a file that isn't open to
/// write.
pub fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // While the lock is still held. The file closes after this, which
        // lets go.
        let _ = fs::remove_file(&self.path);
    }
}

/// Makes `dir`, and each directory above it that is missing, yours alone. A
/// directory that is there keeps its mode.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Replaces the file at `path`, or makes it, with what `write` puts in a new
/// file beside it, which is synced and then renamed. So a reader sees the old
/// file or the whole new one, and a symlink at `path` is replaced, not
/// followed. The new file has `mode` less the umask, from before `write`. The
/// caller syncs the directory if the rename has to survive a power loss.
pub fn replace(
    path: &Path,
    mode: u32,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    Partial::beside(path, mode)?.replace(path, write)
}

/// Replaces the file at `path`, whose name is a digest, as [`replace`] does,
/// with a lock on the new file until it is renamed, so that
/// [`remove_unfinished`] removes it only if this is killed.
pub fn replace_locked(
    path: &Path,
    mode: u32,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    Partial::locked(path, mode)?.replace(path, write)
}

/// An unfinished file, whose name starts with a dot. Dropping it removes the
/// name, whichever way its writer returns, unless the file was renamed.
pub(crate) struct Partial {
    pub(crate) path: PathBuf,
    /// Closes after the name is removed, so that a lock on it lasts until
    /// then.
    pub(crate) file: File,
    /// Whether `path` still names `file`. Once it doesn't, the name can be
    /// another writer's.
    named: bool,
}

impl Partial {
    /// Creates a file beside `path`, with `mode` less the umask, and a name
    /// that no other writer holds.
    pub(crate) fn beside(path: &Path, mode: u32) -> io::Result<Partial> {
        let mut id = 0;
        loop {
            let mut name = OsString::from(".");
            name.push(path.file_name().unwrap_or_default());
            name.push(format!(".{}.{id}", std::process::id()));
            let path = path.with_file_name(name);
            let created = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&path);
            match created {
                Ok(file) => {
                    return Ok(Partial {
                        path,
                        file,
                        named: true,
                    });
                }
                // Another writer holds the name, or a killed process left it,
                // whose process id came round again or is the same in another
                // container.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => id += 1,
                Err(error) => return Err(error),
            }
        }
    }

    /// Creates a file as [`Partial::beside`] does, with a lock that lasts
    /// until it closes, so that [`remove_unfinished`] keeps it that long.
    fn locked(path: &Path, mode: u32) -> io::Result<Partial> {
        loop {
            let mut partial = Partial::beside(path, mode)?;
            partial.file.lock()?;
            // It may have been taken for a killed writer's before it was
            // locked.
            partial.named = names(&partial.path, &partial.file)?;
            if partial.named {
                return Ok(partial);
            }
        }
    }

    /// Fills the file with `write`, syncs it, and renames it to `path`.
    fn replace(
        mut self,
        path: &Path,
        write: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<()> {
        write(&mut self.file)?;
        self.file.sync_all()?;
        self.rename(path)
    }

    /// Renames the file to `path`, in place of any file there.
    pub(crate) fn rename(mut self, path: &Path) -> io::Result<()> {
        fs::rename(&self.path, path)?;
        self.named = false;
        Ok(())
    }
}

impl Write for Partial {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        if self.named {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The stem of a layer's file until its digest is known.
const UNNAMED: &str = "layer";

/// Whether `name` is one that [`Partial::locked`], [`Layers::lock`], or
/// [`Layers::lock_copy`] gives.
fn is_unfinished(name: &str) -> bool {
    (name.strip_prefix('.'))
        .and_then(|name| name.split_once('.'))
        .is_some_and(|(stem, _)| stem == UNNAMED || is_digest(stem))
}

/// Removes each file that a killed [`LayerWriter`], [`Layers::open`], or
/// [`replace_locked`] left unfinished in `dir`, which may not exist, and each
/// lock on a layer or its copy that a killed process left. One that a live
/// writer holds stays. The error is the first one, and what comes after it is
/// removed too.
pub fn remove_unfinished(dir: &Path) -> io::Result<()> {
    let mut removed = Ok(());
    for name in entries(dir)? {
        if is_unfinished(&name) {
            let path = dir.join(name);
            removed = removed.and(remove_unheld(&path).map_err(|error| {
                io::Error::new(error.kind(), format!("{}: {error}", path.display()))
            }));
        }
    }
    removed
}

/// Removes the file at `path` unless its writer still holds its lock.
fn remove_unheld(path: &Path) -> io::Result<()> {
    let file = match OpenOptions::new().write(true).open(path) {
        // Its writer finished.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        file => file?,
    };
    match try_lock(&file)? && names(path, &file)? {
        true => remove_if_there(path),
        false => Ok(()),
    }
}

/// Locks `file`, unless another holds its lock, and returns whether it did.
pub(crate) fn try_lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Removes the file at `path`, unless it is gone already.
pub(crate) fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Whether `path` still names the open file `file`.
pub fn names(path: &Path, file: &File) -> io::Result<bool> {
    let held = file.metadata()?;
    match fs::metadata(path) {
        Ok(named) => Ok((named.dev(), named.ino()) == (held.dev(), held.ino())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The name of each entry in `dir`, which may not exist.
fn entries(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut names = Vec::new();
    for entry in entries {
        names.extend(entry?.file_name().into_string());
    }
    Ok(names)
}

/// The magic number of the skippable frame that records a layer's level.
const LEVEL_MAGIC: [u8; 4] = 0x184D_2A5A_u32.to_le_bytes();

/// A skippable frame that holds `level`.
fn level_frame(level: i8) -> [u8; 9] {
    let mut frame = [0; 9];
    frame[..4].copy_from_slice(&LEVEL_MAGIC);
    frame[4..8].copy_from_slice(&1u32.to_le_bytes());
    frame[8] = level as u8;
    frame
}

/// The level that the layer at `path` was compressed at, or `None` if there
/// is no layer there, or it doesn't end in a level frame.
fn stored_level(path: &Path) -> io::Result<Option<i8>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut tail = [0; 9];
    if file.metadata()?.len() < tail.len() as u64 {
        return Ok(None);
    }
    file.seek(SeekFrom::End(-(tail.len() as i64)))?;
    file.read_exact(&mut tail)?;
    let level = tail[8] as i8;
    Ok((tail == level_frame(level)).then_some(level))
}

/// Syncs `dir` and every directory above it, so that an entry's name and
/// each directory on its path survive a power loss. A directory that existed
/// may have been made by a writer that was killed before syncing it. A
/// directory above `dir` that can be passed through but not read is skipped,
/// and so is one that can't be synced, such as an autofs mount.
pub(crate) fn sync_up_from(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()?;
    for dir in dir.ancestors().skip(1) {
        // A relative path's last ancestor is empty, and means the current
        // directory.
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        match File::open(dir) {
            Ok(file) => match file.sync_all() {
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
                synced => synced?,
            },
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// The SHA-256 of `data`, in lowercase hex.
pub fn sha256(data: &[u8]) -> String {
    let mut hash = Sha256Context::new();
    hash.update(data);
    hex(hash.finish())
}

/// A SHA-256 digest in lowercase hex.
pub fn hex(digest: impl AsRef<[u8]>) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// Another writer can take the temporary name as soon as the rename frees
    /// it. A rename between two names of one file leaves both, so the name is
    /// taken with nothing in between.
    #[test]
    fn a_file_that_takes_the_temporary_name_after_the_rename_stays() {
        let dir = std::env::temp_dir().join(format!("ap-replace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("record");
        let mut temporary = None;

        replace(&path, 0o600, |file| {
            let name = entries(&dir)?.pop().expect("the unfinished file");
            let name = temporary.insert(dir.join(name));
            fs::hard_link(name, &path)?;
            file.write_all(b"new")
        })
        .unwrap();

        let replaced = fs::read(&path).unwrap();
        let taken = fs::read(temporary.unwrap());
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(replaced, b"new");
        assert_eq!(taken.unwrap(), b"new");
    }

    #[test]
    fn a_directory_above_that_can_t_be_read_is_skipped() {
        let above = std::env::temp_dir().join(format!("ap-unread-{}", std::process::id()));
        let dir = above.join("store");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&above, fs::Permissions::from_mode(0o311)).unwrap();
        let opened = File::open(&above);
        let synced = sync_up_from(&dir);
        fs::set_permissions(&above, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_dir_all(&above).unwrap();
        // Root can read it, and would prove nothing here.
        let error = opened.expect_err("this test can't run as root");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        synced.unwrap();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use std::process::Command;

    use super::*;

    const EIO: i32 = 5;
    const EINVAL: i32 = 22;

    /// `/proc/self/root` is `/`, which can be synced, below two directories
    /// that can't be, as a home directory is below an autofs `/home`.
    #[test]
    fn a_directory_above_that_can_t_be_synced_is_skipped() {
        for above in ["/proc/self", "/proc"] {
            let error = File::open(above).unwrap().sync_all().unwrap_err();
            assert_eq!(error.raw_os_error(), Some(EINVAL), "{above}");
        }
        sync_up_from(Path::new("/proc/self/root")).unwrap();
    }

    #[test]
    fn a_directory_that_can_t_be_synced_itself_is_an_error() {
        let error = sync_up_from(Path::new("/proc")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(EINVAL));
    }

    #[test]
    fn a_directory_above_that_fails_to_open_or_sync_is_an_error() {
        let above = std::env::temp_dir().join(format!("ap-sync-{}", std::process::id()));
        let dir = above.join("store");
        fs::create_dir_all(&dir).unwrap();
        let outputs = ["openat", "fsync"].map(|call| {
            let output = Command::new("strace")
                .args(["-f", "-qq", "-e", &format!("inject={call}:error=EIO"), "-P"])
                .arg(&above)
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "layers::linux_tests::fail_to_sync_up"])
                .args(["--ignored", "--test-threads", "1"])
                .env("SYNC_TEST_DIR", &dir)
                .output();
            (call, output)
        });
        fs::remove_dir_all(&above).unwrap();
        for (call, output) in outputs {
            let output = output.expect("this test runs itself under strace, which must be on PATH");
            let passed = String::from_utf8_lossy(&output.stdout).contains("1 passed");
            assert!(output.status.success() && passed, "{call}: {output:?}");
        }
    }

    #[test]
    #[ignore = "a helper that a sync test runs under strace"]
    fn fail_to_sync_up() {
        let dir = std::env::var_os("SYNC_TEST_DIR").expect("SYNC_TEST_DIR");
        let error = sync_up_from(Path::new(&dir)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(EIO));
    }
}
