//! Exported agents, from SPEC.md's `ap build`: `ap build --exe` writes one
//! file that holds `ap` and all that a run of the agent needs, and that `ap`
//! runs it.
//!
//! The file is a copy of `ap`, then the index, the kernel, and each layer's
//! zstd frame as the store keeps it, with nothing between them. The index is
//! lines of text in this order:
//!
//! ```text
//! AP 0b1f63c4…
//! KERNEL 15655304
//! FRAME 9829b1f2… 55196055
//! EDITION 1
//! ```
//!
//! `AP` holds the SHA-256 of the `ap`, and `KERNEL` the size of the kernel.
//! Each `FRAME` holds the digest of a layer and the size of its frame. The
//! rest is the agent's record, as the store writes it, without what only its
//! builder's machine gave it, as [`handed_on`] says. Only the `ap` at the
//! start of a file reads its index, so a later `ap` can change all of this.
//!
//! [`MARK`] in the copy says where the index is, and holds its digest. So an
//! `ap` knows from its own memory whether it starts an export, and no other
//! `ap` reads its file to find out. What comes after the mark is checked
//! against it: the file's size, the index, and the `ap` as an export starts,
//! the kernel as its VM boots, and a layer as the store copies it, before the
//! first run that needs it.
//!
//! The guest's init is the `ap` alone, with its mark as it was, so that a guest
//! gets the very `ap` that it gets from an installed one.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::RawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use ::store::{Agent, Agents, Layers};
use graviola::hashing::sha2::Sha256Context;
use vmm::block::Disk;

use crate::paths::NewFile;
use crate::{fetch, store};

/// The file that this process runs.
const SELF: &str = "/proc/self/exe";

/// What a mark starts with, in every version of `ap`, because `ap build --exe`
/// replaces what an earlier version exported.
const MAGIC: [u8; 16] = *b"\x7fap build --exe\n";
/// A mark holds the magic, its own offset in the file, the sizes of the `ap`
/// and of the index, and the SHA-256 of the index.
const MARK_LEN: usize = 16 + 3 * 8 + 32;
/// What every mark's offset is a multiple of.
const ALIGN: usize = 16;

/// An `ap`'s mark, with nothing after the magic but in an export.
#[repr(align(16))]
struct Marked([u8; MARK_LEN]);

static MARK: Marked = Marked(unmarked());

/// The mark of an `ap` that is no export.
const fn unmarked() -> [u8; MARK_LEN] {
    let mut mark = [0; MARK_LEN];
    let mut at = 0;
    while at < MAGIC.len() {
        mark[at] = MAGIC[at];
        at += 1;
    }
    mark
}

/// What an export's mark says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mark {
    /// Where the mark is in the file.
    at: u64,
    /// The size of the `ap` that the file starts with.
    ap: u64,
    /// The size of the index, which follows the `ap`.
    index: u64,
    digest: [u8; 32],
}

impl Mark {
    /// Reads a mark, or `None` for what isn't an export's.
    fn read(mark: &[u8; MARK_LEN]) -> Option<Mark> {
        if !mark.starts_with(&MAGIC) {
            return None;
        }
        let number = |at: usize| mark[at..at + 8].try_into().map(u64::from_le_bytes);
        let mark = Mark {
            at: number(16).ok()?,
            ap: number(24).ok()?,
            index: number(32).ok()?,
            digest: mark[40..].try_into().ok()?,
        };
        (mark.index > 0).then_some(mark)
    }

    fn bytes(&self) -> [u8; MARK_LEN] {
        let mut mark = unmarked();
        mark[16..24].copy_from_slice(&self.at.to_le_bytes());
        mark[24..32].copy_from_slice(&self.ap.to_le_bytes());
        mark[32..40].copy_from_slice(&self.index.to_le_bytes());
        mark[40..].copy_from_slice(&self.digest);
        mark
    }
}

/// The offset of each mark in `file`, with the mark.
fn marks(file: &[u8]) -> impl Iterator<Item = (usize, &[u8; MARK_LEN])> {
    (file.as_chunks::<ALIGN>().0.iter().enumerate())
        .filter(|(_, chunk)| **chunk == MAGIC)
        .filter_map(|(index, _)| {
            let at = index * ALIGN;
            Some((at, file.get(at..at + MARK_LEN)?.try_into().ok()?))
        })
}

/// The export that this process runs, or `None` if it runs any other `ap`. It
/// fails if the file was cut short, or its index changed.
pub fn running() -> io::Result<Option<Export>> {
    // The file's bytes, and not what the compiler knows that `MARK` held when
    // it built this, which an export has changed.
    // SAFETY: `MARK` is a static, so it is valid and aligned, and nothing
    // writes to it.
    let mark = unsafe { std::ptr::read_volatile(&raw const MARK.0) };
    match marked(&mark)? {
        Some(mark) => File::open(SELF)
            .and_then(|file| Export::read(file, mark))
            .map(Some)
            .map_err(|error| unread("can't read this export", error)),
        None => Ok(None),
    }
}

/// As [`running`], but `None` for a process that an export started as a part
/// of its run, such as the run process. Those start from [`SELF`], and nothing
/// else does, so an export can have the name that one of them goes by.
pub fn started() -> io::Result<Option<Export>> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: the kernel gives every process this entry, the path that it
        // was started from, as a C string that stays for the process's life.
        let path = unsafe {
            let path = libc::getauxval(libc::AT_EXECFN) as *const libc::c_char;
            (!path.is_null()).then(|| std::ffi::CStr::from_ptr(path))
        };
        if path.is_some_and(|path| path.to_bytes() == SELF.as_bytes()) {
            return Ok(None);
        }
    }
    running()
}

/// What the mark of a running `ap` says, or `None` if it is no export's. Any
/// other mark than the one that an `ap` is built with is an export's.
fn marked(mark: &[u8; MARK_LEN]) -> io::Result<Option<Mark>> {
    match *mark == unmarked() {
        true => Ok(None),
        false => Mark::read(mark).ok_or_else(damaged).map(Some),
    }
}

/// An exported agent, from the file that holds it.
pub struct Export {
    file: File,
    mark: Mark,
    /// The SHA-256 of the `ap`, as it was before it was marked.
    ap: String,
    kernel: Part,
    /// Each layer's digest, with its frame.
    frames: Vec<(String, Part)>,
    /// The agent's record, with a name that means nothing.
    pub agent: Agent,
}

/// Where a part of the file is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Part {
    at: u64,
    size: u64,
}

impl Export {
    fn read(file: File, mark: Mark) -> io::Result<Export> {
        let size = file.metadata()?.len();
        let after = (mark.ap.checked_add(mark.index))
            .filter(|after| *after <= size)
            .ok_or_else(damaged)?;
        let mut index = vec![0; mark.index as usize];
        file.read_exact_at(&mut index, mark.ap)?;
        if ::store::sha256(&index) != ::store::hex(mark.digest) {
            return Err(damaged());
        }
        let index = String::from_utf8(index).map_err(|_| damaged())?;
        let (ap, rest) = line(&index, "AP ").ok_or_else(damaged)?;
        let mut end = after;
        let mut part = |size: &str| -> io::Result<Part> {
            let size = size.parse().map_err(|_| damaged())?;
            let at = end;
            end = at.checked_add(size).ok_or_else(damaged)?;
            Ok(Part { at, size })
        };
        let (kernel, mut rest) = line(rest, "KERNEL ").ok_or_else(damaged)?;
        let kernel = part(kernel)?;
        let mut frames = Vec::new();
        while let Some((frame, after)) = line(rest, "FRAME ") {
            let (digest, size) = frame.split_once(' ').ok_or_else(damaged)?;
            frames.push((digest.to_owned(), part(size)?));
            rest = after;
        }
        let agent = ::store::read_record("export", rest).map_err(|_| damaged())?;
        // A run brings its layers until the store has each of them.
        let whole = (agent.layers.iter())
            .all(|layer| frames.iter().any(|(digest, _)| *digest == layer.digest));
        if end != size || !whole {
            return Err(damaged());
        }
        Ok(Export {
            ap: ap.to_owned(),
            file,
            mark,
            kernel,
            frames,
            agent,
        })
    }

    /// Fails unless the `ap` at the start of the file is the one that wrote it.
    pub fn check(&self) -> io::Result<()> {
        let ap = self.ap()?;
        let mut hash = Sha256Context::new();
        let mut piece = vec![0; 64 << 10];
        let mut at = 0;
        while at < ap.size {
            let len = (ap.size - at).min(piece.len() as u64) as usize;
            ap.read_at(&mut piece[..len], at)?;
            hash.update(&piece[..len]);
            at += len as u64;
        }
        match ::store::hex(hash.finish()) == self.ap {
            true => Ok(()),
            false => Err(damaged()),
        }
    }

    /// The `ap` that the file starts with, as it was before it was marked.
    pub fn ap(&self) -> io::Result<Ap> {
        Ok(Ap {
            file: self.file.try_clone()?,
            size: self.mark.ap,
            mark: self.mark.at,
        })
    }

    /// The kernel, which is the one that its `ap` pins.
    pub fn kernel(&self) -> io::Result<Vec<u8>> {
        let mut kernel = vec![0; self.kernel.size as usize];
        self.file.read_exact_at(&mut kernel, self.kernel.at)?;
        match ::store::sha256(&kernel) == fetch::kernel().sha256 {
            true => Ok(kernel),
            false => Err(damaged()),
        }
    }

    /// Puts each layer that `layers` lacks there, as [`Layers::bring`] does.
    pub fn bring(&self, layers: &Layers) -> io::Result<()> {
        for (digest, part) in &self.frames {
            let frame = Frame {
                file: &self.file,
                part: *part,
            };
            layers
                .bring(digest, frame)
                .map_err(|error| unread("can't copy the agent's layers", error))?;
        }
        Ok(())
    }
}

/// The value of the line that `text` starts with, if that starts with `name`,
/// and what follows the line.
fn line<'t>(text: &'t str, name: &str) -> Option<(&'t str, &'t str)> {
    text.strip_prefix(name)?.split_once('\n')
}

/// What is wrong with an export that isn't as it was written.
fn damaged() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "this export is damaged, because its file was cut short or changed. Copy it again, or build it again with `ap build --exe`",
    )
}

/// The error of a read of an export: [`damaged`] if its bytes are wrong, and
/// otherwise `error`, after the `context` it happened in.
fn unread(context: &str, error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::InvalidData => damaged(),
        kind => io::Error::new(kind, format!("{context}: {error}")),
    }
}

/// A layer's frame, read from its part of the file.
struct Frame<'f> {
    file: &'f File,
    part: Part,
}

impl Read for Frame<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let len = self.part.size.min(buffer.len() as u64) as usize;
        let read = FileExt::read_at(self.file, &mut buffer[..len], self.part.at)?;
        self.part.at += read as u64;
        self.part.size -= read as u64;
        Ok(read)
    }
}

/// The `ap` that an export starts with, without the mark that makes it one.
pub struct Ap {
    file: File,
    size: u64,
    mark: u64,
}

impl Disk for Ap {
    fn size(&self) -> io::Result<u64> {
        Ok(self.size)
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.read_exact_at(buffer, offset)?;
        let start = self.mark.max(offset);
        let end = (self.mark + MARK_LEN as u64).min(offset + buffer.len() as u64);
        if start < end {
            let unmarked = unmarked();
            let from = &unmarked[(start - self.mark) as usize..(end - self.mark) as usize];
            buffer[(start - offset) as usize..(end - offset) as usize].copy_from_slice(from);
        }
        Ok(())
    }

    fn descriptor(&self) -> Option<RawFd> {
        self.file.descriptor()
    }
}

/// Fails unless an export can go to `path`, where there must be nothing, or a
/// file that an earlier `ap build --exe` wrote.
pub fn check_path(path: &Path) -> io::Result<()> {
    match is_taken(path)? {
        true => Ok(()),
        false => NewFile::check(path).map(drop),
    }
}

/// Whether an export is at `path`. It fails if anything else is.
fn is_taken(path: &Path) -> io::Result<bool> {
    let other = || {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "something is there that `ap build --exe` didn't write, so it stays. Move it, or write the executable elsewhere with `--exe=<path>`",
        )
    };
    match fs::symlink_metadata(path) {
        Ok(found) if !found.is_file() => return Err(other()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        found => found?,
    };
    // Something else may take the path meanwhile, and a FIFO would block.
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    match holds_mark(&mut file)? {
        true => Ok(true),
        false => Err(other()),
    }
}

/// Whether `file` is a program with an export's mark, which an `ap` of any
/// version put there.
fn holds_mark(file: &mut File) -> io::Result<bool> {
    const PIECE: usize = 1 << 20;
    let mut start = [0; 4];
    match file.read_exact(&mut start) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
        read => read?,
    }
    if start != *b"\x7fELF" {
        return Ok(false);
    }
    let mut piece = Vec::with_capacity(PIECE + MARK_LEN);
    let mut at = 0;
    loop {
        // Each piece goes on into the next one by a mark's length, so that no
        // mark is cut in two.
        file.seek(SeekFrom::Start(at))?;
        piece.clear();
        file.take((PIECE + MARK_LEN) as u64)
            .read_to_end(&mut piece)?;
        let found = marks(&piece).any(|(offset, mark)| {
            Mark::read(mark).is_some_and(|mark| mark.at == at + offset as u64)
        });
        if found || piece.len() < PIECE + MARK_LEN {
            return Ok(found);
        }
        at += PIECE as u64;
    }
}

/// Exports `agent`, whose layers the store at `root` has, to `path`, with the
/// kernel in the file `kernel`. What is at `path` stays until the whole export
/// is written, and then only if [`check_path`] still allows it there.
pub fn write(root: &Path, agent: &Agent, kernel: &Path, path: &Path) -> io::Result<()> {
    let digests: Vec<&str> = (agent.layers.iter())
        .map(|layer| layer.digest.as_str())
        .collect();
    let _held = (Agents::new(root).hold_layers(&agent.name, &digests)?)
        .ok_or_else(|| io::Error::other("the agent was removed or built again meanwhile"))?;
    let layers = Layers::new(root);
    let mut frames: Vec<(&str, File)> = Vec::new();
    for digest in digests {
        if !frames.iter().any(|(known, _)| *known == digest) {
            frames.push((digest, layers.frame(digest)?));
        }
    }
    let record = ::store::record_text(&handed_on(agent))?;
    ::store::replace(path, 0o777, |file| {
        write_to(
            file,
            fs::read(SELF)?,
            File::open(kernel)?,
            &mut frames,
            &record,
        )?;
        // Before the last look, because this can take seconds.
        file.sync_all()?;
        is_taken(path).map(drop)
    })?;
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty());
    File::open(dir.unwrap_or(Path::new(".")))?.sync_all()
}

/// Writes the export of `ap`, `kernel`, each of `frames`, and `record`.
fn write_to(
    file: &mut File,
    mut ap: Vec<u8>,
    mut kernel: File,
    frames: &mut [(&str, File)],
    record: &str,
) -> io::Result<()> {
    let places: Vec<usize> = (marks(&ap))
        .filter(|(_, mark)| **mark == unmarked())
        .map(|(at, _)| at)
        .collect();
    let [at] = places[..] else {
        return Err(io::Error::other("this `ap` has no one place for its mark"));
    };
    let mut index = format!(
        "AP {}\nKERNEL {}\n",
        ::store::sha256(&ap),
        kernel.metadata()?.len()
    );
    for (digest, frame) in &*frames {
        index.push_str(&format!("FRAME {digest} {}\n", frame.metadata()?.len()));
    }
    index.push_str(record);
    let mut hash = Sha256Context::new();
    hash.update(index.as_bytes());
    let mark = Mark {
        at: at as u64,
        ap: ap.len() as u64,
        index: index.len() as u64,
        digest: (hash.finish().as_ref().try_into()).map_err(io::Error::other)?,
    };
    ap[at..at + MARK_LEN].copy_from_slice(&mark.bytes());
    file.write_all(&ap)?;
    file.write_all(index.as_bytes())?;
    io::copy(&mut kernel, file)?;
    for (_, frame) in frames {
        io::copy(frame, file)?;
    }
    Ok(())
}

/// `agent`'s record without what only its builder's machine gave it: the path
/// of its directory but for the last name, which a guest path can have, the
/// Agentfile's path, and what each layer was built from. Its image has the
/// same digest.
fn handed_on(agent: &Agent) -> Agent {
    let mut handed_on = Agent {
        directory: format!("/{}", store::directory_name(agent)),
        directory_id: None,
        agentfile: "/Agentfile".to_owned(),
        ..agent.clone()
    };
    for layer in &mut handed_on.layers {
        layer.key.clone_from(&layer.digest);
    }
    handed_on
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    const LAYER: &[u8] = b"a layer, more or less";

    /// Something like an `ap`: a program with one mark, and its magic where no
    /// mark starts too.
    fn program() -> Vec<u8> {
        let mut ap = b"\x7fELF".to_vec();
        ap.extend((0..997_u32).map(|at| at as u8));
        ap.extend(MAGIC);
        ap.resize(2000, 7);
        ap.extend(unmarked());
        ap.extend((0..501_u32).map(|at| at as u8));
        ap
    }

    fn record() -> Agent {
        let layer = |key: &str| ::store::Layer {
            key: key.to_owned(),
            digest: ::store::sha256(LAYER),
            instruction: "ADD ./notes /srv/notes".to_owned(),
        };
        Agent {
            name: "notes".to_owned(),
            edition: 1,
            directory: "/home/builder/work/notes".to_owned(),
            directory_id: None,
            agentfile: "/home/builder/work/notes/Agentfile".to_owned(),
            layers: vec![layer("/home/builder/one"), layer("/home/builder/two")],
            sealed: Vec::new(),
            kinds: Vec::new(),
            declared: Vec::new(),
        }
    }

    /// A file that holds `bytes`, and that nothing names once this returns.
    fn file(bytes: &[u8]) -> File {
        static MADE: AtomicU32 = AtomicU32::new(0);
        let id = MADE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ap-export-{}-{id}", std::process::id()));
        fs::write(&path, bytes).unwrap();
        let file = File::options().read(true).write(true).open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        file
    }

    /// An export of [`program`], whose kernel is `kernel`.
    fn export(kernel: &[u8]) -> Vec<u8> {
        let mut out = file(b"");
        let text = ::store::record_text(&handed_on(&record())).unwrap();
        let digest = ::store::sha256(LAYER);
        let mut frames = [(&*digest, file(&::store::compress(LAYER, 3)))];
        write_to(&mut out, program(), file(kernel), &mut frames, &text).unwrap();
        out.rewind().unwrap();
        let mut bytes = Vec::new();
        out.read_to_end(&mut bytes).unwrap();
        bytes
    }

    /// Reads an export as its process does, which has its mark in memory.
    fn open(bytes: &[u8]) -> io::Result<Export> {
        let mark = marks(bytes).find_map(|(_, mark)| Mark::read(mark));
        Export::read(file(bytes), mark.unwrap())
    }

    #[test]
    fn an_export_reads_back_as_what_was_written() {
        let bytes = export(b"the kernel");
        let export = open(&bytes).unwrap();

        export.check().unwrap();
        assert_eq!(::store::sha256(&program()), export.ap);
        // Read in pieces that start and end at each place in and around the
        // mark, the `ap` has the mark that it had.
        let ap = export.ap().unwrap();
        assert_eq!(ap.size().unwrap(), program().len() as u64);
        for start in 1980..2120 {
            for len in [1, 15, 72, 200] {
                let mut piece = vec![0; len];
                ap.read_at(&mut piece, start as u64).unwrap();
                assert_eq!(piece, program()[start..start + len], "{len} at {start}");
            }
        }
        // Two layers with one digest have one frame.
        let [(digest, part)] = &export.frames[..] else {
            panic!("{:?}", export.frames)
        };
        assert_eq!(*digest, ::store::sha256(LAYER));
        let mut frame = Vec::new();
        let file = &export.file;
        let mut part = Frame { file, part: *part };
        part.read_to_end(&mut frame).unwrap();
        assert_eq!(::store::decompress(&frame).unwrap(), LAYER);
    }

    #[test]
    fn an_export_holds_nothing_of_where_it_was_built_but_a_name() {
        let bytes = export(b"the kernel");
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("/home/builder"), "{text}");

        let agent = open(&bytes).unwrap().agent;
        assert_eq!(agent.directory, "/notes");
        assert_eq!(
            store::image_digest(&agent).unwrap(),
            store::image_digest(&record()).unwrap()
        );
    }

    #[test]
    fn an_export_that_was_cut_short_or_grew_is_damaged() {
        let whole = export(b"the kernel");
        for len in program().len()..whole.len() {
            let error = open(&whole[..len]).err().expect("a cut export opened");
            assert!(error.to_string().contains("damaged"), "{len}: {error}");
        }
        let grown = [&whole[..], b"x"].concat();
        assert!(open(&grown).is_err());
    }

    #[test]
    fn a_changed_byte_is_damage_wherever_it_is() {
        let whole = export(b"the kernel");
        let index = open(&whole).unwrap().mark.index as usize;
        let ap = program().len();
        let change = |at: usize| {
            let mut changed = whole.clone();
            changed[at] ^= 1;
            changed
        };
        for at in ap..ap + index {
            assert!(open(&change(at)).is_err(), "at {at}");
        }
        for at in 2000..2000 + MARK_LEN {
            let changed = change(at);
            let mark = changed[2000..2000 + MARK_LEN].try_into().unwrap();
            let started = marked(mark)
                .and_then(|mark| Export::read(file(&changed), mark.expect("a plain `ap`")))
                .and_then(|export| export.check());
            assert!(started.is_err(), "at {at}");
        }
        for at in [0, 1000, 1999, 2000 + MARK_LEN, ap - 1] {
            let error = open(&change(at)).unwrap().check().unwrap_err();
            assert!(error.to_string().contains("damaged"), "{at}: {error}");
        }
        // Only the pinned kernel boots.
        let error = open(&whole).unwrap().kernel().unwrap_err();
        assert!(error.to_string().contains("damaged"), "{error}");
    }

    #[test]
    fn an_index_that_leaves_a_layer_out_is_damaged() {
        let mut out = file(b"");
        let text = ::store::record_text(&handed_on(&record())).unwrap();
        write_to(&mut out, program(), file(b"the kernel"), &mut [], &text).unwrap();
        out.rewind().unwrap();
        let mut bytes = Vec::new();
        out.read_to_end(&mut bytes).unwrap();
        let error = open(&bytes).err().expect("an export with no layer opened");
        assert!(error.to_string().contains("damaged"), "{error}");
    }

    #[test]
    fn only_an_export_holds_a_filled_mark() {
        let holds = |bytes: &[u8]| holds_mark(&mut file(bytes)).unwrap();
        let export = export(b"the kernel");
        assert!(holds(&export));
        assert!(!holds(&program()));
        assert!(!holds(b""));
        assert!(!holds(b"\x7fEL"));
        // What only quotes an export isn't one.
        let quoted = [b"\x7fELF0123456789ab", &export[..]].concat();
        assert!(!holds(&quoted));
        assert!(!holds(&export[16..]));
        // A mark on both sides of where one piece of the file ends.
        for at in [(1 << 20) - 16, 1 << 20, (1 << 20) + 16] {
            let mut large = b"\x7fELF".to_vec();
            large.resize(at, 0);
            let mark = Mark {
                at: at as u64,
                ap: 1,
                index: 1,
                digest: [1; 32],
            };
            large.extend(mark.bytes());
            assert!(holds(&large), "at {at}");
        }
    }
}
