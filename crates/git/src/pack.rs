//! Reads objects from a pack and its version 2 index, as git's `packfile.c`
//! does, resolving both kinds of delta.

use std::cell::RefCell;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::fs::File;
use std::io::ErrorKind;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::stream::{Bytes, Stream, Total, Why, piece};
use crate::{Error, Id, Kind, Object, Reader, corrupt};

/// The start of a version 2 index: a magic number, then the version.
pub(crate) const INDEX_MAGIC: &[u8] = b"\xfftOc\0\0\0\x02";

/// Where the ids start in an index, after the magic and 256 counts.
const IDS: usize = 8 + 256 * 4;

/// The two checksums that end an index: the pack's, then its own.
const TRAILER: usize = 40;

/// The length of a pack's header: `PACK`, a version, and a count.
const PACK_HEADER: u64 = 12;

/// The shortest delta git applies, as `DELTA_SIZE_MIN`.
const MIN_DELTA: usize = 4;

/// How much of a table in an index is read at a time.
const PIECE: usize = 4 << 10;

/// A pack, with the counts that start its index. Its own file and its index
/// are open only while an object is looked for or read, so a repository can
/// have more packs than a process can have files open.
pub(crate) struct Pack {
    /// How many ids start with each byte, or with a lower one.
    counts: Vec<u32>,
    /// The length of the index, and the pack's checksum that it names, by
    /// which it is known again.
    pub(crate) len: u64,
    checksum: [u8; 20],
    pub(crate) path: PathBuf,
    idx: PathBuf,
    reader: Arc<dyn Reader>,
}

/// A pack's index with its file open.
pub(crate) struct Index<'a> {
    pack: &'a Pack,
    file: File,
    ids: Table<20>,
    offsets: Table<4>,
    /// The 64-bit offsets.
    large: Table<8>,
}

/// A table in an index, of entries that take `N` bytes each.
struct Table<const N: usize> {
    /// Where it starts in the index, and how many entries it has.
    start: u64,
    count: usize,
    /// The entries read last, and which of them is the first.
    piece: Vec<u8>,
    first: usize,
}

impl<const N: usize> Table<N> {
    fn new(start: usize, count: usize) -> Table<N> {
        Table {
            start: start as u64,
            count,
            piece: Vec::new(),
            first: 0,
        }
    }

    /// The `n`th entry, which the table must have, from the index in `file`,
    /// which `pack` has.
    fn get(&mut self, pack: &Pack, file: &File, n: usize) -> Result<[u8; N], Error> {
        let each = PIECE / N;
        let first = n - n % each;
        if self.piece.is_empty() || self.first != first {
            let mut piece = std::mem::take(&mut self.piece);
            piece.resize((self.count - first).min(each) * N, 0);
            let at = self.start + (first * N) as u64;
            read_index(file, &pack.idx, &mut piece, at)?;
            (self.piece, self.first) = (piece, first);
        }
        let entry = &self.piece[(n - first) * N..][..N];
        Ok(entry.try_into().expect("N bytes"))
    }
}

/// A pack with its file and its index open.
pub(crate) struct Opened<'a> {
    pack: &'a Pack,
    index: RefCell<Index<'a>>,
    file: File,
    /// Where the pack's checksum starts, after its last entry.
    end: u64,
}

/// A delta as a pack holds it.
pub(crate) struct Delta {
    /// Where the entry of its base starts.
    pub(crate) base: u64,
    /// How many bytes `data` inflates to.
    pub(crate) size: usize,
    /// Its zlib stream, byte for byte.
    pub(crate) data: Vec<u8>,
}

/// An entry in a pack: an object whole, or a delta against another entry.
enum Entry {
    Whole(Kind),
    Delta { base: u64 },
}

/// The parts of an entry that are still to be read, the first one first: where
/// each is in what the entry makes, where it goes, and how long it is.
type Wanted = BinaryHeap<Reverse<(usize, usize, usize)>>;

/// The most parts that [`Opened::start`] looks for, over all the entries of a
/// chain. The deltas of a small pack can cut what it reads into single bytes,
/// and then each entry beneath them takes as long as one of 64 KiB. Git makes a
/// chain of at most 50 deltas unless it is told to, so this is enough for any
/// 64 KiB in one, even cut like that.
const MAX_PARTS: usize = 1 << 22;

/// Gives `found` each part of `wanted` that is in the `len` bytes from `at`,
/// and leaves the rest: where it is in them, where it goes, and how long it
/// is. No part may start before `at`.
fn each_within(
    wanted: &mut Wanted,
    at: usize,
    len: usize,
    mut found: impl FnMut(usize, usize, usize),
) {
    let end = at + len;
    while let Some(&Reverse((from, to, whole))) = wanted.peek()
        && from < end
    {
        wanted.pop();
        let part = whole.min(end - from);
        found(from - at, to, part);
        if part < whole {
            wanted.push(Reverse((end, to + part, whole - part)));
        }
    }
}

/// Where an object is: the address of its [`Pack`], which stays where it is
/// for as long as its repository, and where its entry starts.
type Place = (usize, u64);

/// What a held object counts for besides its contents: about the most that it
/// takes in the two maps and on its own.
const HELD_MORE: usize = 256;

/// The objects that were read last from packs, so that a delta against one
/// of them is applied without reading the chain beneath it again. Together
/// they take at most `most` bytes, which is 0 to hold none.
#[derive(Default)]
pub(crate) struct Held {
    most: usize,
    recent: Mutex<Recent>,
}

#[derive(Default)]
struct Recent {
    /// Each object, and when it was last used, by a count of the uses.
    objects: HashMap<Place, (Arc<Object>, u64)>,
    /// Where each is, by when it was last used.
    order: BTreeMap<u64, Place>,
    uses: u64,
    size: usize,
}

impl Held {
    pub(crate) fn new(most: usize) -> Held {
        Held {
            most,
            ..Held::default()
        }
    }

    fn get(&self, place: Place) -> Option<Arc<Object>> {
        let recent = &mut *self.recent.lock().expect("no holder panics");
        let (object, used) = recent.objects.get_mut(&place)?;
        recent.order.remove(used);
        recent.uses += 1;
        *used = recent.uses;
        recent.order.insert(*used, place);
        Some(object.clone())
    }

    /// Holds `object`, in place of what was there, and of those used longest
    /// ago. One that is larger than all it may hold isn't held.
    fn put(&self, place: Place, object: &Arc<Object>) {
        let size = |object: &Object| object.data.capacity() + HELD_MORE;
        let recent = &mut *self.recent.lock().expect("no holder panics");
        if let Some((before, used)) = recent.objects.remove(&place) {
            recent.order.remove(&used);
            recent.size -= size(&before);
        }
        if size(object) > self.most {
            return;
        }
        while recent.size + size(object) > self.most
            && let Some((_, oldest)) = recent.order.pop_first()
            && let Some((oldest, _)) = recent.objects.remove(&oldest)
        {
            recent.size -= size(&oldest);
        }
        recent.size += size(object);
        recent.uses += 1;
        recent.order.insert(recent.uses, place);
        recent.objects.insert(place, (object.clone(), recent.uses));
    }
}

impl Pack {
    /// The pack beside the index at `idx`, or `None` if there is no pack. An
    /// index longer than `limit` is refused. Only its ends are read.
    pub(crate) fn open(
        idx: &Path,
        limit: usize,
        reader: &Arc<dyn Reader>,
    ) -> Result<Option<Pack>, Error> {
        let Some((file, len)) = crate::open(&**reader, idx)? else {
            return Ok(None);
        };
        if len > limit as u64 {
            return Err(crate::larger(idx));
        }
        let bad = |why: &str| corrupt(format!("{} {why}", idx.display()));
        let mut head = [0; IDS];
        if len >= (IDS + TRAILER) as u64 {
            read_index(&file, idx, &mut head, 0)?;
        }
        if !head.starts_with(INDEX_MAGIC) {
            return Err(bad("isn't a version 2 pack index"));
        }
        let counts: Vec<u32> = (0..256).map(|n| be32(&head, 8 + n * 4)).collect();
        if !counts.is_sorted() {
            return Err(bad("has counts that go down"));
        }
        // Each object has an id, a checksum, and an offset, and as in git's
        // `check_packed_git_idx`, all but one may have a 64-bit offset too.
        let count = u64::from(counts[255]);
        let least = count * 28 + (IDS + TRAILER) as u64;
        let most = least + count.saturating_sub(1) * 8;
        if len < least || len > most || !(len - least).is_multiple_of(8) {
            return Err(bad("has the wrong length"));
        }
        let pack = Pack {
            counts,
            len,
            checksum: named_checksum(&file, idx, len)?,
            path: idx.with_extension("pack"),
            idx: idx.to_path_buf(),
            reader: reader.clone(),
        };
        Ok(pack.file()?.is_some().then_some(pack))
    }

    /// How many objects its index names.
    fn count(&self) -> usize {
        self.counts[255] as usize
    }

    /// Where the ids that start as `id` does are in the index.
    fn starting(&self, id: &Id) -> Range<usize> {
        let first = usize::from(id.0[0]);
        let start = first.checked_sub(1).map_or(0, |n| self.counts[n]);
        start as usize..self.counts[first] as usize
    }

    /// Whether its index has an id that starts as `id` does.
    pub(crate) fn may_hold(&self, id: &Id) -> bool {
        !self.starting(id).is_empty()
    }

    /// The index with its file open, or `None` if it is gone. It must be the
    /// one that was there when the pack was found.
    pub(crate) fn index(&self) -> Result<Option<Index<'_>>, Error> {
        let Some((file, len)) = crate::open(&*self.reader, &self.idx)? else {
            return Ok(None);
        };
        if len != self.len || named_checksum(&file, &self.idx, len)? != self.checksum {
            return Err(changed(&self.idx));
        }
        let count = self.count();
        let large = IDS + count * 28;
        Ok(Some(Index {
            pack: self,
            file,
            ids: Table::new(IDS, count),
            // The checksums come between them.
            offsets: Table::new(IDS + count * 24, count),
            large: Table::new(large, (len as usize - TRAILER - large) / 8),
        }))
    }

    /// The pack with its file and its index open, or `None` if either is
    /// gone.
    pub(crate) fn opened(&self) -> Result<Option<Opened<'_>>, Error> {
        match self.index()? {
            Some(index) => index.opened(),
            None => Ok(None),
        }
    }

    /// The pack's own file, and where its checksum starts, or `None` if it is
    /// gone. The file must be the one the index is of, each time it is
    /// opened.
    fn file(&self) -> Result<Option<(File, u64)>, Error> {
        let Some((file, len)) = crate::open(&*self.reader, &self.path)? else {
            return Ok(None);
        };
        let bad = |why: &str| corrupt(format!("{} {why}", self.path.display()));
        if len < PACK_HEADER + 20 {
            return Err(bad("is too short"));
        }
        let mut header = [0; PACK_HEADER as usize];
        file.read_exact_at(&mut header, 0)?;
        let version = be32(&header, 4);
        if &header[..4] != b"PACK" || !(version == 2 || version == 3) {
            return Err(bad("isn't a pack"));
        }
        if be32(&header, 8) as usize != self.count() {
            return Err(bad("holds a different number of objects than its index"));
        }
        // As git does, the pack's checksum must be the one its index names.
        // Neither is computed.
        let mut checksum = [0; 20];
        file.read_exact_at(&mut checksum, len - 20)?;
        if checksum != self.checksum {
            return Err(bad("doesn't match its index"));
        }
        Ok(Some((file, len - 20)))
    }

    fn bad(&self, why: impl std::fmt::Display) -> Error {
        corrupt(format!("{} {why}", self.idx.display()))
    }
}

/// The checksum of its pack that the index at `idx`, open in `file` and `len`
/// bytes long, names.
fn named_checksum(file: &File, idx: &Path, len: u64) -> Result<[u8; 20], Error> {
    let mut checksum = [0; 20];
    read_index(file, idx, &mut checksum, len - TRAILER as u64)?;
    Ok(checksum)
}

/// Fills `bytes` from `at` in the index at `idx`, open in `file`. It was long
/// enough when it was opened, so one that ends sooner was cut short since.
fn read_index(file: &File, idx: &Path, bytes: &mut [u8], at: u64) -> Result<(), Error> {
    (file.read_exact_at(bytes, at)).map_err(|error| match error.kind() {
        ErrorKind::UnexpectedEof => changed(idx),
        _ => error.into(),
    })
}

fn changed(idx: &Path) -> Error {
    corrupt(format!("{} changed while it was read", idx.display()))
}

impl<'a> Index<'a> {
    /// The pack with its own file open too, or `None` if that is gone.
    pub(crate) fn opened(self) -> Result<Option<Opened<'a>>, Error> {
        let file = self.pack.file()?;
        Ok(file.map(|(file, end)| Opened {
            pack: self.pack,
            index: RefCell::new(self),
            file,
            end,
        }))
    }

    /// The offset of the object named `id`, or `None` if it isn't here.
    pub(crate) fn find(&mut self, id: &Id) -> Result<Option<u64>, Error> {
        let Range {
            start: mut low,
            end: mut high,
        } = self.pack.starting(id);
        while low < high {
            let mid = low + (high - low) / 2;
            match self.id(mid)?.cmp(id) {
                Ordering::Less => low = mid + 1,
                Ordering::Greater => high = mid,
                Ordering::Equal => return self.offset(mid).map(Some),
            }
        }
        Ok(None)
    }

    /// The name of the `n`th object in the index.
    fn id(&mut self, n: usize) -> Result<Id, Error> {
        self.ids.get(self.pack, &self.file, n).map(Id)
    }

    /// The offset of the `n`th object in the index.
    fn offset(&mut self, n: usize) -> Result<u64, Error> {
        let small = u32::from_be_bytes(self.offsets.get(self.pack, &self.file, n)?);
        if small & 0x8000_0000 == 0 {
            return Ok(u64::from(small));
        }
        let n = (small & 0x7fff_ffff) as usize;
        if n >= self.large.count {
            return Err(self.pack.bad("has a 64-bit offset past its table"));
        }
        (self.large.get(self.pack, &self.file, n)).map(u64::from_be_bytes)
    }
}

impl Opened<'_> {
    fn bad(&self, why: impl std::fmt::Display) -> Error {
        self.pack.bad(why)
    }

    /// The object whose entry starts at `offset`, with its deltas applied.
    /// An entry or a result larger than `limit`, or past what is left of
    /// `total`, is refused before any is applied, or inflated past the start
    /// of a delta, which holds its sizes. The deltas are inflated and applied
    /// one at a time, from the base, so a long chain holds only one of them.
    /// The base is the first object beneath it that is in `held`, which counts
    /// for its size alone. Its own entry is always read again, because the
    /// pack may have been written again since. Then `held` has it, and each
    /// object that was made on the way.
    pub(crate) fn read(
        &self,
        offset: u64,
        limit: usize,
        total: &Total,
        held: &Held,
    ) -> Result<Object, Error> {
        let (object, _) = self.read_through(offset, limit, total, held)?;
        Ok(Arc::unwrap_or_clone(object))
    }

    /// The object that [`Opened::read`] reads at `offset`, and the delta that
    /// its entry is, if it is one.
    pub(crate) fn read_stored(
        &self,
        offset: u64,
        limit: usize,
        total: &Total,
        held: &Held,
    ) -> Result<(Arc<Object>, Option<Delta>), Error> {
        let (object, end) = self.read_through(offset, limit, total, held)?;
        let (Entry::Delta { base }, size, at) = self.entry(offset)? else {
            return Ok((object, None));
        };
        let len = end.checked_sub(at).filter(|len| *len <= limit as u64);
        let len =
            len.ok_or_else(|| self.bad(format!("has an entry at {offset} larger than the limit")))?;
        let mut data = vec![0; len as usize];
        self.file.read_exact_at(&mut data, at)?;
        Ok((object, Some(Delta { base, size, data })))
    }

    /// The object that [`Opened::read`] reads at `offset`, and where the zlib
    /// data of its own entry ends.
    fn read_through(
        &self,
        mut offset: u64,
        limit: usize,
        total: &Total,
        held: &Held,
    ) -> Result<(Arc<Object>, u64), Error> {
        let pack = std::ptr::from_ref(self.pack).addr();
        let hold = |offset, kind, data| {
            let object = Arc::new(Object { kind, data });
            held.put((pack, offset), &object);
            object
        };
        let mut deltas = Vec::new();
        let (mut object, mut end) = loop {
            // An offset delta's base comes before it, but a delta by id can
            // name any entry, so a longer chain than there are entries loops.
            if deltas.len() > self.pack.count() {
                return Err(self.bad("has a delta chain that loops"));
            }
            if !deltas.is_empty()
                && let Some(object) = held.get((pack, offset))
            {
                total.take(object.data.len())?;
                break (object, 0);
            }
            let (entry, size, data) = self.entry(offset)?;
            if size > limit {
                return Err(self.bad(format!("has an entry at {offset} larger than the limit")));
            }
            match entry {
                Entry::Whole(kind) => {
                    total.take(size)?;
                    let (data, end) = self.inflate(data, size, total)?;
                    break (hold(offset, kind, data), end);
                }
                Entry::Delta { base } => {
                    let result = self.result_size(data, size, total)?;
                    if result > limit {
                        return Err(self.bad("has a delta whose result is larger than the limit"));
                    }
                    total.take(size.saturating_add(result))?;
                    deltas.push((offset, size, data, result));
                    offset = base;
                }
            }
        };
        while let Some((offset, size, at, result)) = deltas.pop() {
            let delta;
            (delta, end) = self.inflate(at, size, total)?;
            let data = self.apply(&object.data, &delta, result)?;
            object = hold(offset, object.kind, data);
        }
        Ok((object, end))
    }

    /// The object whose entry starts at `offset`, cut to its first `len`
    /// bytes, however large it is. Each entry of its chain is inflated a piece
    /// at a time, and no further than those bytes need, so no base and no
    /// delta is held.
    pub(crate) fn start(
        &self,
        mut offset: u64,
        len: usize,
        total: &Total,
    ) -> Result<Object, Error> {
        let kind = self.kind(offset)?;
        let (entry, size, at) = self.entry(offset)?;
        let mut made = match entry {
            Entry::Whole(_) => size,
            Entry::Delta { .. } => self.result_size(at, size, total)?,
        };
        let mut data = vec![0; made.min(len)];
        let mut wanted = Wanted::new();
        if !data.is_empty() {
            wanted.push(Reverse((0, 0, data.len())));
        }
        let mut parts = 0;
        // It ends sooner, unless the pack was written again since its kind was
        // read.
        for _ in 0..=self.pack.count() {
            if wanted.is_empty() {
                return Ok(Object { kind, data });
            }
            parts += wanted.len();
            if parts > MAX_PARTS {
                let why = "has a delta chain whose count of parts is larger than the limit";
                return Err(self.bad(why));
            }
            let (entry, size, at) = self.entry(offset)?;
            total.take(size)?;
            match entry {
                Entry::Whole(_) if size != made => return Err(self.bad("has a bad delta")),
                Entry::Whole(_) => self.fill(at, size, total, &mut wanted, &mut data)?,
                Entry::Delta { base } => {
                    made = self.fill_from_delta(at, size, made, total, &mut wanted, &mut data)?;
                    offset = base;
                }
            }
        }
        Err(self.bad("has a delta chain that loops"))
    }

    /// Fills `data` with all of `wanted`, from the zlib stream at `at`, which
    /// must hold `size` bytes.
    fn fill(
        &self,
        at: u64,
        size: usize,
        total: &Total,
        wanted: &mut Wanted,
        data: &mut [u8],
    ) -> Result<(), Error> {
        let mut output = vec![0; piece(size)];
        let mut stream = Stream::new(&self.file, at, self.end, output.len(), total);
        let (mut read, mut ended) = (0, false);
        while !wanted.is_empty() {
            if ended {
                return Err(self.bad("has an entry shorter than its header says"));
            }
            let written;
            (written, ended) = stream.next(&mut output).map_err(|why| self.why(why))?;
            each_within(wanted, read, written, |from, to, len| {
                data[to..to + len].copy_from_slice(&output[from..from + len]);
            });
            read += written;
        }
        Ok(())
    }

    /// Fills `data` with what of `wanted` the delta whose zlib data starts at
    /// `at` inserts, and leaves in `wanted` what it copies from its base,
    /// whose size it returns. The delta must hold `size` bytes, and make
    /// `made`.
    fn fill_from_delta(
        &self,
        at: u64,
        size: usize,
        made: usize,
        total: &Total,
        wanted: &mut Wanted,
        data: &mut [u8],
    ) -> Result<usize, Error> {
        let piece = piece(size);
        let mut inflated = Bytes::new(Stream::new(&self.file, at, self.end, piece, total), piece);
        let mut bytes = inflated.by_ref().take(size);
        let mut copied = Wanted::new();
        let mut read = || {
            let base = usize::try_from(delta_size(&mut bytes)?).ok()?;
            if delta_size(&mut bytes)? != made as u64 {
                return None;
            }
            let mut at = 0;
            while !wanted.is_empty() {
                let len;
                match bytes.next()? {
                    0 => return None,
                    op if op & 0x80 != 0 => {
                        let Range { start, end } = copy(op, &mut bytes)?;
                        if end > base {
                            return None;
                        }
                        len = end - start;
                        each_within(wanted, at, len, |from, to, len| {
                            copied.push(Reverse((start + from, to, len)));
                        });
                    }
                    op => {
                        let mut insert = [0; 0x7f];
                        len = usize::from(op);
                        for byte in &mut insert[..len] {
                            *byte = bytes.next()?;
                        }
                        each_within(wanted, at, len, |from, to, len| {
                            data[to..to + len].copy_from_slice(&insert[from..from + len]);
                        });
                    }
                }
                at += len;
            }
            Some(base)
        };
        let base = read();
        if let Some(why) = inflated.failed {
            return Err(self.why(why));
        }
        *wanted = copied;
        base.ok_or_else(|| self.bad("has a bad delta"))
    }

    /// The type of the object whose entry starts at `offset`: its own, or
    /// that of the base its chain of deltas ends in. It inflates nothing.
    pub(crate) fn kind(&self, mut offset: u64) -> Result<Kind, Error> {
        for _ in 0..=self.pack.count() {
            match self.entry(offset)?.0 {
                Entry::Whole(kind) => return Ok(kind),
                Entry::Delta { base } => offset = base,
            }
        }
        Err(self.bad("has a delta chain that loops"))
    }

    /// The name of each commit in the pack. It inflates nothing, and reads
    /// each entry's header once, however long the chains of deltas are. A
    /// pack with more entries than its index names is refused, because only
    /// the index's length is bounded.
    pub(crate) fn commits(&self) -> Result<Vec<Id>, Error> {
        let mut commits = Vec::new();
        let mut kinds: HashMap<u64, Kind> = HashMap::new();
        for n in 0..self.pack.count() {
            let mut offset = self.index.borrow_mut().offset(n)?;
            let mut chain = Vec::new();
            let kind = loop {
                if let Some(&kind) = kinds.get(&offset) {
                    break kind;
                }
                if kinds.len() + chain.len() >= self.pack.count() {
                    let why = "has a delta chain that loops, or leaves its index";
                    return Err(self.bad(why));
                }
                chain.push(offset);
                match self.entry(offset)?.0 {
                    Entry::Whole(kind) => break kind,
                    Entry::Delta { base } => offset = base,
                }
            };
            kinds.extend(chain.into_iter().map(|offset| (offset, kind)));
            if kind == Kind::Commit {
                commits.push(self.index.borrow_mut().id(n)?);
            }
        }
        Ok(commits)
    }

    /// The entry at `offset`, its size, and where its zlib data starts.
    fn entry(&self, offset: u64) -> Result<(Entry, usize, u64), Error> {
        if offset < PACK_HEADER || offset >= self.end {
            return Err(self.bad(format!("has no entry at {offset}")));
        }
        // A header is at most 10 bytes for the size, and 20 for a base.
        let mut head = [0; 32];
        let len = (self.end - offset).min(head.len() as u64) as usize;
        let head = &mut head[..len];
        self.file.read_exact_at(head, offset)?;
        let short = || self.bad(format!("has a short entry at {offset}"));
        let mut bytes = head.iter().copied();
        let mut byte = bytes.next().ok_or_else(short)?;
        let kind = (byte >> 4) & 7;
        let mut size = u64::from(byte & 15);
        let mut shift = 4;
        while byte & 0x80 != 0 {
            // As git's `unpack_object_header_buffer`, which stops before a
            // group that might not fit.
            if shift > 64 - 7 {
                return Err(self.bad(format!("has too large an entry at {offset}")));
            }
            byte = bytes.next().ok_or_else(short)?;
            size |= u64::from(byte & 0x7f) << shift;
            shift += 7;
        }
        let size = usize::try_from(size).map_err(|_| self.bad("has too large an entry"))?;
        let entry = match kind {
            1 => Entry::Whole(Kind::Commit),
            2 => Entry::Whole(Kind::Tree),
            3 => Entry::Whole(Kind::Blob),
            4 => Entry::Whole(Kind::Tag),
            6 => {
                let back = varint(&mut bytes)
                    .ok_or_else(|| self.bad(format!("has a bad base at {offset}")))?;
                if back == 0 || back >= offset {
                    return Err(self.bad(format!("has a bad base at {offset}")));
                }
                Entry::Delta {
                    base: offset - back,
                }
            }
            7 => {
                let mut id = [0; 20];
                for byte in &mut id {
                    *byte = bytes.next().ok_or_else(short)?;
                }
                // As git does, the base must be in the same pack.
                let base = self.index.borrow_mut().find(&Id(id))?;
                let base = base.ok_or_else(|| {
                    self.bad(format!("has a delta whose base {} isn't in it", Id(id)))
                })?;
                Entry::Delta { base }
            }
            _ => return Err(self.bad(format!("has an entry of type {kind} at {offset}"))),
        };
        let used = len - bytes.len();
        Ok((entry, size, offset + used as u64))
    }

    /// Inflates the zlib stream at `at`, which must hold `size` bytes, and
    /// returns where it ends too.
    fn inflate(&self, at: u64, size: usize, total: &Total) -> Result<(Vec<u8>, u64), Error> {
        // The size bounds the output, but isn't trusted with an allocation.
        let mut out = Vec::with_capacity(size.min(1 << 20));
        let mut output = vec![0; piece(size)];
        let mut stream = Stream::new(&self.file, at, self.end, output.len(), total);
        loop {
            let (written, ended) = stream.next(&mut output).map_err(|why| self.why(why))?;
            // Checked before the output grows, so it never holds more.
            if written > size - out.len() {
                return Err(self.bad("has an entry longer than its header says"));
            }
            out.extend_from_slice(&output[..written]);
            if ended && out.len() == size {
                return Ok((out, stream.end()));
            }
            if ended {
                return Err(self.bad("has an entry shorter than its header says"));
            }
        }
    }

    fn why(&self, why: Why) -> Error {
        match why {
            Why::Other(error) => error,
            Why::Short => self.bad("ends inside an entry"),
            Why::NotZlib => self.bad("has an entry that isn't zlib"),
        }
    }

    /// The size of the result of the delta whose zlib data starts at `at`,
    /// which must hold `size` bytes. It inflates 32 KiB at a time, and
    /// looks no further than `size` bytes for the two sizes that start the
    /// delta.
    fn result_size(&self, at: u64, size: usize, total: &Total) -> Result<usize, Error> {
        // As git writes them, the sizes take at most 20 bytes.
        let mut inflated = Bytes::new(Stream::new(&self.file, at, self.end, 512, total), 32);
        let mut bytes = inflated.by_ref().take(size);
        let result = delta_size(&mut bytes).and_then(|_| delta_size(&mut bytes));
        if let Some(why) = inflated.failed {
            return Err(self.why(why));
        }
        (result.and_then(|result| usize::try_from(result).ok()))
            .ok_or_else(|| self.bad("has a bad delta"))
    }

    /// Applies `delta` to `base`, as git's `patch_delta` does. Its result
    /// must be `size` bytes long.
    fn apply(&self, base: &[u8], delta: &[u8], size: usize) -> Result<Vec<u8>, Error> {
        let bad = || self.bad("has a bad delta");
        if delta.len() < MIN_DELTA {
            return Err(bad());
        }
        let mut bytes = delta.iter().copied();
        let from = delta_size(&mut bytes).ok_or_else(bad)?;
        if from != base.len() as u64 {
            return Err(bad());
        }
        // The size was read before, and the agent may have written the pack
        // again since.
        if delta_size(&mut bytes) != Some(size as u64) {
            return Err(bad());
        }
        let mut out = Vec::with_capacity(size.min(1 << 24));
        while let Some(op) = bytes.next() {
            let piece = if op & 0x80 != 0 {
                base.get(copy(op, &mut bytes).ok_or_else(bad)?)
                    .ok_or_else(bad)?
            } else if op != 0 {
                let at = delta.len() - bytes.len();
                let piece = delta.get(at..at + usize::from(op)).ok_or_else(bad)?;
                bytes.nth(piece.len() - 1);
                piece
            } else {
                return Err(bad());
            };
            if piece.len() > size - out.len() {
                return Err(bad());
            }
            out.extend_from_slice(piece);
        }
        if out.len() != size {
            return Err(bad());
        }
        Ok(out)
    }
}

/// The part of its base that the instruction `op` of a delta copies, whose
/// operands are next in `bytes`, or `None` if they are cut short.
fn copy(op: u8, bytes: &mut impl Iterator<Item = u8>) -> Option<Range<usize>> {
    let mut start = 0;
    for n in 0..4 {
        if op & (1 << n) != 0 {
            start |= usize::from(bytes.next()?) << (8 * n);
        }
    }
    let mut len = 0;
    for n in 0..3 {
        if op & (0x10 << n) != 0 {
            len |= usize::from(bytes.next()?) << (8 * n);
        }
    }
    if len == 0 {
        len = 0x10000;
    }
    Some(start..start + len)
}

/// A number as git's `get_delta_base` and `get_var_int` read it: big-endian,
/// with one added for each byte after the first, so each number has one
/// encoding. `None` if it is cut short, or doesn't fit.
pub(crate) fn varint(bytes: &mut impl Iterator<Item = u8>) -> Option<u64> {
    let mut byte = bytes.next()?;
    let mut value = u64::from(byte & 0x7f);
    while byte & 0x80 != 0 {
        byte = bytes.next()?;
        value = value.checked_add(1).filter(|value| value >> 57 == 0)?;
        value = value << 7 | u64::from(byte & 0x7f);
    }
    Some(value)
}

/// A size in a delta's header, as git's `get_delta_hdr_size` reads it: it
/// stops at the end of the delta, even in the middle of a size.
fn delta_size(bytes: &mut impl Iterator<Item = u8>) -> Option<u64> {
    let mut size = 0;
    let mut shift: u32 = 0;
    for byte in bytes {
        let part = u64::from(byte & 0x7f);
        if part != 0 && (shift >= 64 || (part << shift) >> shift != part) {
            return None;
        }
        if shift < 64 {
            size |= part << shift;
        }
        shift = shift.saturating_add(7);
        if byte & 0x80 == 0 {
            break;
        }
    }
    Some(size)
}

/// The big-endian number at `at` in `bytes`, which are long enough.
pub(crate) fn be32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_cut_short_while_it_is_open_is_refused() {
        // The test's own program stands in for the index.
        let file = File::open(std::env::current_exe().unwrap()).unwrap();
        let end = file.metadata().unwrap().len();
        let mut bytes = [0; 4];
        let idx = Path::new("a.idx");
        read_index(&file, idx, &mut bytes, end - 4).unwrap();
        match read_index(&file, idx, &mut bytes, end - 3) {
            Err(Error::Corrupt(why)) => assert_eq!(why, "a.idx changed while it was read"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_delta_size_of_many_empty_groups_is_zero() {
        // More groups than a 32-bit count of shifts can hold.
        let mut bytes = std::iter::repeat_n(0x80, 310_000_000).chain([0]);
        assert_eq!(delta_size(&mut bytes), Some(0));
    }
}
