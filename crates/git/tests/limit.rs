//! What a repository can make `crates/git` allocate under a limit. Zlib
//! inflates about 1000 to 1, so each test plants a small object that
//! declares, and inflates to, far more than the limit, and counts what the
//! read allocates on its thread. A sparse file costs almost nothing on disk,
//! so others plant a file whose length is far more than the limit.

use std::fs;
use std::path::{Path, PathBuf};

use counting_alloc::{Counting, peak};
use git::{Error, Id, Kind, Object, Repository, Target};

mod plant;

use plant::reftable::{plant_reftable, reftable};
use plant::{
    delta_header, entry_header, plant_pack, ref_delta, ref_record, symbolic_record, whole,
};

#[global_allocator]
static COUNTING: Counting = Counting;

const LIMIT: usize = 1 << 20;
const LARGE: usize = 64 << 20;

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("git-limit")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(".git")).unwrap();
    dir
}

fn id(byte: u8) -> Id {
    Id([byte; 20])
}

/// The read must fail as corrupt, and print no contents if it doesn't.
fn assert_corrupt(result: Result<Option<Object>, Error>) {
    let read = result.map(|object| object.map(|object| object.data.len()));
    assert!(matches!(read, Err(Error::Corrupt(_))), "{read:?}");
}

fn assert_refused(result: Result<Option<Object>, Error>, held: usize) {
    assert_corrupt(result);
    assert!(held < LIMIT, "held {held} bytes");
}

#[test]
fn a_loose_object_larger_than_the_limit_is_refused_before_it_inflates() {
    let root = scratch("loose");
    let git = root.join(".git");
    let large = Repository::at(&git)
        .write(&Object {
            kind: Kind::Blob,
            data: vec![0; LARGE],
        })
        .unwrap();
    let (result, held) = peak(|| Repository::at(&git).with_limit(LIMIT).object(&large));
    assert_refused(result, held);
    // The limit is the size of the contents, without the header.
    let data = vec![7; LIMIT];
    let fits = Repository::at(&git)
        .write(&Object {
            kind: Kind::Blob,
            data: data.clone(),
        })
        .unwrap();
    let read = Repository::at(&git).with_limit(LIMIT).object(&fits);
    assert_eq!(read.unwrap().unwrap().data, data);
    let over = Repository::at(&git).with_limit(LIMIT - 1).object(&fits);
    assert_corrupt(over);
}

#[test]
fn a_packed_object_larger_than_the_limit_is_refused_before_it_inflates() {
    let root = scratch("packed");
    plant_pack(
        &root,
        &[
            (id(1), whole(3, &vec![0; LARGE])),
            (id(2), whole(3, &vec![7; LIMIT])),
        ],
    );
    let git = root.join(".git");
    let (result, held) = peak(|| Repository::at(&git).with_limit(LIMIT).object(&id(1)));
    assert_refused(result, held);
    let read = Repository::at(&git).with_limit(LIMIT).object(&id(2));
    assert_eq!(read.unwrap().unwrap().data, vec![7; LIMIT]);
    let over = Repository::at(&git).with_limit(LIMIT - 1).object(&id(2));
    assert_corrupt(over);
}

#[test]
fn a_packed_entry_longer_than_its_header_says_is_refused_before_it_grows() {
    let root = scratch("longer");
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&vec![0; LARGE], 6);
    plant_pack(
        &root,
        &[(id(1), [entry_header(3, LIMIT), compressed].concat())],
    );
    let git = root.join(".git");
    let (result, held) = peak(|| Repository::at(&git).with_limit(LIMIT).object(&id(1)));
    assert_corrupt(result);
    // The entry's own size, and buffers to inflate it, but never more.
    assert!(held < LIMIT * 3 / 2, "held {held} bytes");
}

#[test]
fn a_delta_whose_result_is_larger_than_the_limit_is_refused_before_it_applies() {
    let root = scratch("delta");
    // Each copy of 0x10000 bytes takes one byte of the delta.
    let copies = vec![0x80; LARGE / 0x10000];
    let delta = [delta_header(0x10000, LARGE), copies].concat();
    plant_pack(
        &root,
        &[
            (id(1), whole(3, &vec![0; 0x10000])),
            (id(2), ref_delta(&id(1), &delta)),
        ],
    );
    let git = root.join(".git");
    let (result, held) = peak(|| Repository::at(&git).with_limit(LIMIT).object(&id(2)));
    assert_refused(result, held);
    let read = Repository::at(&git).with_limit(LARGE).object(&id(2));
    assert_eq!(read.unwrap().unwrap().data.len(), LARGE);
}

#[test]
fn a_chain_of_deltas_is_applied_one_delta_at_a_time() {
    let root = scratch("chain");
    let size = LIMIT / 8;
    // Each delta inserts the whole result, 127 bytes at a time.
    let mut inserts = Vec::new();
    for piece in vec![9; size].chunks(127) {
        inserts.push(piece.len() as u8);
        inserts.extend(piece);
    }
    let delta = [delta_header(size, size), inserts].concat();
    let mut entries = vec![(id(0), whole(3, &vec![0; size]))];
    for n in 1..=64 {
        entries.push((id(n), ref_delta(&id(n - 1), &delta)));
    }
    plant_pack(&root, &entries);
    let git = root.join(".git");
    let (result, held) = peak(|| Repository::at(&git).with_limit(LIMIT).object(&id(64)));
    assert_eq!(result.unwrap().unwrap().data, vec![9; size]);
    // The base, one delta, and the result, where holding the whole chain
    // would be 64 deltas.
    assert!(held < LIMIT, "held {held} bytes");
}

/// The base of a chain is 64 KiB, the first delta makes `LIMIT` bytes of it,
/// and each one after that makes `LIMIT` bytes of those, in 64 KiB copies of
/// one byte each.
#[test]
fn a_chain_of_deltas_that_makes_more_than_the_total_is_refused_before_it_applies() {
    const BASE: usize = 0x10000;
    const DELTAS: usize = 10;
    let root = scratch("long-chain");
    let delta = |from| [delta_header(from, LIMIT), vec![0x80; LIMIT / BASE]].concat();
    let mut entries = vec![(id(0), whole(3, &[7; BASE]))];
    let mut all = BASE as u64;
    for n in 1..=DELTAS as u8 {
        let delta = delta(if n == 1 { BASE } else { LIMIT });
        all += (delta.len() + LIMIT) as u64;
        entries.push((id(n), ref_delta(&id(n - 1), &delta)));
    }
    plant_pack(&root, &entries);
    let git = root.join(".git");
    let tip = id(DELTAS as u8);
    let repo = |total| (Repository::at(&git).with_limit(LIMIT)).with_total(total);
    // It makes each result and drops the one before, so what it holds says
    // only whether it made one.
    let (result, held) = peak(|| repo(all - 1).object(&tip));
    assert_refused(result, held);
    let read = repo(all).object(&tip).unwrap().unwrap();
    assert!(read.data == vec![7; LIMIT]);
}

/// Each read counts, so a chain counts again for each object in it, and an
/// entry that makes less than 16 KiB counts as 16 KiB.
// spec(SHARE): An object that a pack holds as a delta counts with that delta and every object and delta beneath it, each time it is read.
// spec(SHARE): Each object, with its delta, counts as at least 16 KiB.
#[test]
fn each_read_counts_toward_the_total_with_the_chain_beneath_it() {
    const LEAST: u64 = 16 << 10;
    let root = scratch("total");
    let delta = [delta_header(4, 4), vec![0x90, 4]].concat();
    plant_pack(
        &root,
        &[
            (id(1), whole(3, b"four")),
            (id(2), ref_delta(&id(1), &delta)),
            (id(3), ref_delta(&id(2), &delta)),
            (id(4), whole(3, &[7; 20_000])),
        ],
    );
    let git = root.join(".git");
    let loose = Repository::at(&git)
        .write(&Object {
            kind: Kind::Blob,
            data: vec![7; 20_001],
        })
        .unwrap();
    let reads = [
        (id(1), LEAST),
        (id(2), 2 * LEAST),
        (id(3), 3 * LEAST),
        (id(3), 3 * LEAST),
        (id(4), 20_000),
        (loose, 20_001),
    ];
    let mut all = 0;
    for (n, (last, counts)) in reads.iter().enumerate() {
        all += counts;
        for (total, fits) in [(all, true), (all - 1, false)] {
            let repo = Repository::at(&git).with_total(total);
            for (id, _) in &reads[..n] {
                repo.object(id).unwrap().unwrap();
            }
            match fits {
                true => drop(repo.object(last).unwrap().unwrap()),
                false => assert_corrupt(repo.object(last)),
            }
        }
    }
}

/// A zlib stream of a stored block for each of `blocks`, and then `end`.
fn stored(blocks: &[&[u8]], end: &[u8]) -> Vec<u8> {
    let mut stream = vec![0x78, 0x9c];
    for block in blocks {
        let len = block.len() as u16;
        stream.push(0);
        stream.extend(len.to_le_bytes());
        stream.extend((!len).to_le_bytes());
        stream.extend(*block);
    }
    stream.extend(end);
    stream
}

/// A block that holds nothing takes time to inflate, so a few bytes behind
/// many of them would cost more to read than they count for.
// spec(SHARE): Each block of compressed data after the first in an object or a delta counts as 4 KiB more, each time it is read.
#[test]
fn each_block_of_compressed_data_counts_toward_the_total() {
    const LEAST: u64 = 16 << 10;
    const BLOCK: u64 = 4 << 10;
    let root = scratch("blocks");
    // The last block holds nothing, and the checksum of `four` follows it.
    let end = [&[1, 0, 0, 0xff, 0xff][..], &[0x04, 0x45, 0x01, 0xbd]].concat();
    let padded = |data| stored(&[&[&b""[..]; 100][..], &[data]].concat(), &end);
    let git = root.join(".git");
    // A delta that inserts all it makes, whose sizes are past the blocks.
    let delta = [delta_header(4, 2), vec![2, b'o', b'k']].concat();
    let sum = [0x01, 0x70, 0x00, 0xe3];
    let delta_end = [&[1, 0, 0, 0xff, 0xff][..], &sum].concat();
    let delta = stored(&[&[&b""[..]; 100][..], &[&delta]].concat(), &delta_end);
    plant_pack(
        &root,
        &[
            (id(1), [entry_header(3, 4), padded(b"four")].concat()),
            (id(3), whole(3, b"four")),
            (
                id(4),
                [entry_header(7, 5), id(3).0.to_vec(), delta].concat(),
            ),
        ],
    );
    let loose = loose_path(&git, &id(2));
    fs::create_dir_all(loose.parent().unwrap()).unwrap();
    let end = [&[1, 0, 0, 0xff, 0xff][..], &[0x15, 0xc9, 0x03, 0xb0]].concat();
    let blocks = [&[&b""[..]; 100][..], &[&b"blob 4\0four"[..]]].concat();
    fs::write(&loose, stored(&blocks, &end)).unwrap();
    for (id, data, all) in [
        (id(1), &b"four"[..], LEAST + 101 * BLOCK),
        (id(2), b"four", LEAST + 101 * BLOCK),
        // The blocks up to a delta's sizes are read once to find those, and
        // again to inflate it.
        (id(4), b"ok", 2 * LEAST + 2 * 101 * BLOCK),
    ] {
        let read = |total| Repository::at(&git).with_total(total).object(&id);
        assert_eq!(read(all).unwrap().unwrap().data, data);
        assert_corrupt(read(all - 1));
    }
}

/// The sizes that start a delta can be in as many bytes as the delta has,
/// and no more of it is inflated to read them than its header says it has.
#[test]
fn the_sizes_of_a_delta_are_read_no_further_than_its_header_says() {
    let root = scratch("sizes");
    // The stream stops being zlib past 44 bytes, where the header says 4.
    let sizes = stored(&[&[0x80; 4], &[0x80; 40]], &[0xff]);
    let delta = [entry_header(7, 4), id(1).0.to_vec(), sizes].concat();
    plant_pack(&root, &[(id(1), whole(3, b"four")), (id(2), delta)]);
    match Repository::at(root.join(".git")).object(&id(2)) {
        Err(Error::Corrupt(why)) => {
            assert!(
                why.ends_with("has an entry longer than its header says"),
                "{why}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// The length of a sparse file, far more than the limit.
const SPARSE: u64 = 1 << 30;

/// Writes `start` to `path`, and makes the file `SPARSE` bytes long.
fn sparse(path: &Path, start: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, start).unwrap();
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_len(SPARSE).unwrap();
}

fn loose_path(git: &Path, id: &Id) -> PathBuf {
    let hex = id.to_string();
    git.join("objects").join(&hex[..2]).join(&hex[2..])
}

#[test]
fn a_sparse_loose_object_is_read_a_piece_at_a_time() {
    let root = scratch("sparse-loose");
    let git = root.join(".git");
    let repo = || Repository::at(&git).with_limit(LIMIT);
    // Git reads the object, and ignores what follows its zlib stream.
    let raw = miniz_oxide::deflate::compress_to_vec_zlib(b"blob 4\0four", 6);
    sparse(&loose_path(&git, &id(1)), &raw);
    let (result, held) = peak(|| repo().object(&id(1)));
    assert_eq!(result.unwrap().unwrap().data, b"four");
    assert!(held < LIMIT, "held {held} bytes");
    let (result, held) = peak(|| repo().kind(&id(1)));
    assert_eq!(result.unwrap(), Some(Kind::Blob));
    assert!(held < LIMIT, "held {held} bytes");
    // A file of nothing isn't zlib.
    sparse(&loose_path(&git, &id(2)), b"");
    let (result, held) = peak(|| repo().object(&id(2)));
    assert_refused(result, held);
    let (result, held) = peak(|| repo().kind(&id(2)));
    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    assert!(held < LIMIT, "held {held} bytes");
}

#[test]
fn a_sparse_pack_index_is_refused_before_it_is_read() {
    let root = scratch("sparse-index");
    plant_pack(&root, &[(id(1), whole(3, b"four"))]);
    let git = root.join(".git");
    let index = git.join("objects/pack/pack-planted.idx");
    let planted = fs::read(&index).unwrap();
    sparse(&index, &planted);
    let (result, held) = peak(|| Repository::at(&git).with_limit(LIMIT).object(&id(1)));
    assert_refused(result, held);
}

#[test]
fn sparse_refs_are_refused_before_they_are_read() {
    let root = scratch("sparse-refs");
    let git = root.join(".git");
    let repo = || Repository::at(&git).with_limit(LIMIT);
    let line = format!("{} refs/heads/packed\n", id(1));
    sparse(&git.join("packed-refs"), line.as_bytes());
    let (result, held) = peak(|| repo().find_ref("refs/heads/packed"));
    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    assert!(held < LIMIT, "held {held} bytes");
    let (result, held) = peak(|| repo().refs());
    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    assert!(held < LIMIT, "held {held} bytes");
    fs::remove_file(git.join("packed-refs")).unwrap();
    // Git would read this ref: it ends at the first NUL.
    let loose = git.join("refs/heads/loose");
    sparse(&loose, format!("{}\n", id(1)).as_bytes());
    let (result, held) = peak(|| repo().find_ref("refs/heads/loose"));
    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    assert!(held < LIMIT, "held {held} bytes");
    // A ref as long as the limit reads, and holds about that much.
    let file = fs::OpenOptions::new().write(true).open(&loose).unwrap();
    file.set_len(LIMIT as u64).unwrap();
    let (result, held) = peak(|| repo().find_ref("refs/heads/loose"));
    assert_eq!(result.unwrap(), Some(Target::Object(id(1))));
    assert!(held < LIMIT * 3 / 2, "held {held} bytes");
    // One byte longer is refused, and reads without a limit.
    file.set_len(LIMIT as u64 + 1).unwrap();
    let result = repo().find_ref("refs/heads/loose");
    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    let read = Repository::at(&git).find_ref("refs/heads/loose").unwrap();
    assert_eq!(read, Some(Target::Object(id(1))));
}

#[test]
fn pack_indexes_larger_than_the_limit_in_all_are_refused_before_one_is_read() {
    let root = scratch("indexes");
    plant_pack(&root, &[(id(1), whole(3, b"four"))]);
    let git = root.join(".git");
    let dir = git.join("objects/pack");
    let planted = dir.join("pack-planted");
    let indexes: Vec<PathBuf> = (0..20)
        .map(|n| {
            let pack = dir.join(format!("pack-{n:02}"));
            fs::copy(planted.with_extension("pack"), pack.with_extension("pack")).unwrap();
            fs::copy(planted.with_extension("idx"), pack.with_extension("idx")).unwrap();
            pack.with_extension("idx")
        })
        .collect();
    fs::remove_file(planted.with_extension("pack")).unwrap();
    fs::remove_file(planted.with_extension("idx")).unwrap();
    // An index with no pack, or with a directory for one, is left out.
    sparse(&dir.join("pack-zz.idx"), b"");
    sparse(&dir.join("pack-zy.idx"), b"");
    fs::create_dir(dir.join("pack-zy.pack")).unwrap();
    let each = fs::metadata(&indexes[0]).unwrap().len() as usize;
    // Each index is within the limit, and together they are as long as it.
    let all = each * indexes.len();
    let read = Repository::at(&git).with_limit(all).object(&id(1));
    assert_eq!(read.unwrap().unwrap().data, b"four");
    // A byte less, and the reader holds less than the limit.
    let (result, held) = peak(|| Repository::at(&git).with_limit(all - 1).object(&id(1)));
    assert_corrupt(result);
    assert!(held < all - 1, "held {held} bytes");
    // Sparse, each is half the limit long, and none is read.
    for index in &indexes {
        let file = fs::OpenOptions::new().write(true).open(index).unwrap();
        file.set_len(LIMIT as u64 / 2).unwrap();
    }
    let (result, held) = peak(|| Repository::at(&git).with_limit(LIMIT).object(&id(1)));
    assert_corrupt(result);
    assert!(held < LIMIT / 2, "held {held} bytes");
}

/// A name shares its start with the one before it, so a table of a few KiB
/// can hold names far longer in all than the limit. The names count in
/// full, whichever table holds them.
// spec(SHARE): They do the same when those tables are larger than that in all, or when the ref names in them are, each counted in full.
#[test]
fn names_in_reftable_larger_than_the_limit_in_all_are_refused() {
    let root = scratch("reftable-names");
    let repo = |limit| Repository::at(root.join(".git")).with_limit(limit);
    let first = format!("refs/heads/{}", "a".repeat(5000));
    // Each name is one byte longer than the last, but for the first.
    let mut records = ref_record(0, &first, 1, &id(1).0);
    let mut names = first.len();
    for n in 1..200 {
        records.extend(ref_record(first.len() + n - 1, "a", 0, &[]));
        names += first.len() + n;
    }
    let head = symbolic_record("HEAD", &first);
    let tables = [reftable(0, false, &[head]), reftable(0, false, &[records])];
    names += "HEAD".len();
    plant_reftable(&root, &tables);
    assert!(tables[1].len() < 10_000 && names > 1_000_000);
    let read = repo(names).resolve("HEAD").unwrap();
    assert_eq!(read, Some(id(1)));
    let (result, held) = peak(|| repo(names - 1).resolve("HEAD"));
    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    assert!(held < 100_000, "held {held} bytes");
    let (result, held) = peak(|| repo(names - 1).refs());
    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    assert!(held < 2 * names, "held {held} bytes");
}

#[test]
fn reftables_larger_than_the_limit_are_refused() {
    let root = scratch("reftable-tables");
    let dir = root.join(".git/reftable");
    let repo = |limit| Repository::at(root.join(".git")).with_limit(limit);
    let table = |n: u8| {
        let name = format!("refs/heads/{n}");
        reftable(0, false, &[ref_record(0, &name, 1, &id(n).0)])
    };
    let tables: Vec<_> = (1..=20).map(table).collect();
    plant_reftable(&root, &tables);
    // Each table is within the limit, and together they are as long as it.
    let all = tables.iter().map(Vec::len).sum();
    let read = repo(all).resolve("refs/heads/7").unwrap();
    assert_eq!(read, Some(id(7)));
    let result = repo(all - 1).resolve("refs/heads/7");
    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    // Sparse, each is most of the limit long, and no more than two are held.
    for n in 0..tables.len() {
        let path = dir.join(format!("{n}.ref"));
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(LIMIT as u64 * 3 / 4).unwrap();
    }
    let (result, held) = peak(|| repo(LIMIT).resolve("refs/heads/7"));
    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    assert!(held < 2 * LIMIT, "held {held} bytes");
    // A table, or the list, longer than the limit is refused unread.
    for file in ["0.ref", "tables.list"] {
        sparse(&dir.join(file), b"0.ref\n");
        let (result, held) = peak(|| repo(LIMIT).resolve("refs/heads/7"));
        assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
        assert!(held < LIMIT, "held {held} bytes");
    }
}
