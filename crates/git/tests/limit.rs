//! What a repository can make `crates/git` allocate under a limit. Zlib
//! inflates about 1000 to 1, so each test plants a small object that
//! declares, and inflates to, far more than the limit, and counts what the
//! read allocates on its thread. A sparse file costs almost nothing on disk,
//! so others plant a file whose length is far more than the limit.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use counting_alloc::{Counting, peak};
use git::{Error, Id, Kind, Object, Repository, Target};

mod plant;

use plant::reftable::{plant_reftable, reftable};
use plant::{
    delta_header, entry_header, holding, plant_pack, ref_delta, ref_record, symbolic_record, whole,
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

/// That `result` is refused as corrupt, with an error that ends in `why`.
fn assert_corrupt_as(result: Result<Option<Object>, Error>, why: &str) {
    match result {
        Err(Error::Corrupt(error)) => assert!(error.ends_with(why), "{error}"),
        other => panic!("{:?}", other.map(|object| object.is_some())),
    }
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

/// The start of an object past the limit, loose, packed whole, and at the end of
/// a chain whose first bytes are the last of a base past the limit.
#[test]
fn the_start_of_an_object_holds_little_more_than_itself() {
    const START: usize = 0x10000;
    let root = scratch("start");
    let git = root.join(".git");
    let mut data = vec![0; LARGE];
    data[LARGE - START..].fill(7);
    let last = [
        &delta_header(LARGE, LARGE)[..],
        // The last 64 KiB, and then the first of them until it is as large.
        &[0x8f],
        &((LARGE - START) as u32).to_le_bytes(),
        &vec![0x80; LARGE / START - 1],
    ]
    .concat();
    let mut entries = vec![(id(1), whole(3, &data)), (id(2), ref_delta(&id(1), &last))];
    for n in 3..=20 {
        let same = [delta_header(LARGE, LARGE), vec![0x80; LARGE / START]].concat();
        entries.push((id(n), ref_delta(&id(n - 1), &same)));
    }
    plant_pack(&root, &entries);
    let kind = Kind::Blob;
    let loose = Repository::at(&git).write(&Object { kind, data }).unwrap();
    for (id, byte) in [(loose, 0), (id(1), 0), (id(2), 7), (id(20), 7)] {
        let repo = Repository::at(&git).with_limit(LIMIT);
        assert_corrupt(repo.object(&id));
        let (start, held) = peak(|| repo.object_start(&id, START));
        assert!(start.unwrap().unwrap().data == vec![byte; START], "{id}");
        // Itself, a piece of the file, and what that inflates to.
        assert!(held < LIMIT / 2, "held {held} bytes for {id}");
    }
}

/// The last delta copies one byte 65,536 times, and each one beneath it copies
/// that byte, so a small pack could take minutes to read.
#[test]
fn the_start_of_a_chain_that_copies_too_many_parts_is_refused() {
    const START: usize = 0x10000;
    let root = scratch("parts");
    let one = [delta_header(1, 1), vec![0x90, 1]].concat();
    let many = [delta_header(1, START), [0x90, 1].repeat(START)].concat();
    let mut entries = vec![(id(0), whole(3, b"a"))];
    for n in 1..=100 {
        entries.push((id(n), ref_delta(&id(n - 1), &one)));
    }
    // The longest chain that Git makes by default has 50 deltas.
    entries.push((id(101), ref_delta(&id(49), &many)));
    entries.push((id(102), ref_delta(&id(100), &many)));
    plant_pack(&root, &entries);
    let repo = Repository::at(root.join(".git"));
    let start = repo.object_start(&id(101), START).unwrap().unwrap();
    assert!(start.data == vec![b'a'; START]);
    let why = "has a delta chain whose count of parts is larger than the limit";
    assert_corrupt_as(repo.object_start(&id(102), START), why);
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
// spec(SHARE): Toward the 64 GiB, an object that a pack holds as a delta counts with that delta and every object and delta beneath it, each time it is read.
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
    // The start of one counts each entry that it reads, and here that is all
    // that the whole of it counts.
    for (id, counts) in reads {
        let start = |total| (Repository::at(&git).with_total(total)).object_start(&id, 4);
        assert_eq!(start(counts).unwrap().unwrap().data.len(), 4);
        assert_corrupt(start(counts - 1));
    }
}

/// The entries of a pack of `count` blobs of `size` bytes, which end in
/// `first`, the number after it, and so on, and are all `first` before that.
/// Each but the first is a delta against the one before.
fn blobs(first: u8, count: u8, size: usize) -> Vec<(Id, Vec<u8>)> {
    let mut data = vec![first; size];
    let mut entries: Vec<(Id, Vec<u8>)> = Vec::new();
    for last in first..first + count {
        data[size - 1] = last;
        let entry = match entries.last() {
            None => whole(3, &data),
            Some((base, _)) => ref_delta(base, &ending(size, last)),
        };
        let kind = Kind::Blob;
        let data = data.clone();
        entries.push((Object { kind, data }.id(), entry));
    }
    entries
}

/// A delta that copies all but the last of `size` bytes, 64 KiB at a time,
/// and then inserts `last`.
fn ending(size: usize, last: u8) -> Vec<u8> {
    let mut delta = delta_header(size, size);
    for at in (0..size - 1).step_by(0x10000) {
        let len = (size - 1 - at).min(0x10000) as u32;
        delta.push(0xff);
        delta.extend((at as u32).to_le_bytes());
        delta.extend(&len.to_le_bytes()[..3]);
    }
    delta.extend([1, last]);
    delta
}

/// The least total with which `fits` is true.
fn least(fits: impl Fn(u64) -> bool) -> u64 {
    let (mut low, mut high) = (0, 1 << 40);
    while low < high {
        let mid = low + (high - low) / 2;
        match fits(mid) {
            true => high = mid,
            false => low = mid + 1,
        }
    }
    low
}

/// A repository that holds the objects it read last applies a delta to the
/// first beneath it that it holds. A pack is made in the order that its
/// objects are stored in, so each of these is read right after its base.
// spec(REPO): Beneath a delta, one that it still keeps counts without its own delta and what is beneath that.
#[test]
fn an_object_that_is_held_counts_without_what_is_beneath_it() {
    const LEAST: u64 = 16 << 10;
    const SIZE: usize = 20_000;
    let root = scratch("held-total");
    let entries = blobs(0, 4, SIZE);
    plant_pack(&root, &entries);
    let ids: Vec<Id> = entries.iter().map(|(id, _)| *id).collect();
    let git = root.join(".git");
    let size = SIZE as u64;
    assert!(size > LEAST);
    // A delta counts with what it makes.
    let delta = (ending(SIZE, 0).len() + SIZE) as u64;
    let taken = |repo: &dyn Fn() -> Repository, reads: &[usize]| {
        least(|total| {
            let repo = repo().with_total(total);
            reads.iter().all(|&n| repo.object(&ids[n]).is_ok())
        })
    };
    for (reads, held, unheld) in [
        (&[3][..], size + 3 * delta, size + 3 * delta),
        (&[3, 3], 2 * size + 4 * delta, 2 * size + 6 * delta),
        (&[3, 2], 2 * size + 4 * delta, 2 * size + 5 * delta),
        (&[0, 1, 2, 3], 4 * size + 3 * delta, 4 * size + 6 * delta),
    ] {
        assert_eq!(taken(&|| holding(&git), reads), held, "{reads:?}");
        let repo = || Repository::at(&git);
        assert_eq!(taken(&repo, reads), unheld, "{reads:?}");
    }
    assert!(!ids.is_sorted());
    let all: BTreeSet<Id> = ids.iter().copied().collect();
    let packed = least(|total| holding(&git).with_total(total).pack(&all, u64::MAX).is_ok());
    assert_eq!(packed, 4 * size + 3 * delta);
    // One that is held counts as 16 KiB at least, as any other does.
    let root = scratch("held-least");
    let entries = blobs(0, 3, 100);
    plant_pack(&root, &entries);
    let small = least(|total| {
        let repo = holding(root.join(".git")).with_total(total);
        entries.iter().all(|(id, _)| repo.object(id).is_ok())
    });
    assert_eq!(small, 5 * LEAST);
}

/// The objects are 128 MiB in all, and the repository holds 11 of them, those
/// it used last. The pack is then written again with one entry and no other,
/// so that is read only if its base is held.
// spec(REPO): It keeps the objects that it read last from the repository's packs in memory, at most 96 MiB of them.
#[test]
fn the_objects_that_are_held_take_a_bounded_amount_of_memory() {
    const HELD: usize = 96 << 20;
    const SIZE: usize = 8 << 20;
    let root = scratch("held");
    let entries = blobs(0, 16, SIZE);
    plant_pack(&root, &entries);
    let git = root.join(".git");
    let read = |repo: &Repository, n: usize| repo.object(&entries[n].0);
    let (repo, most) = peak(|| {
        let repo = holding(&git);
        // Once it holds as many as it can, it uses the first two again.
        for n in (0..11).chain([1]).chain(11..16) {
            assert_eq!(read(&repo, n).unwrap().unwrap().data.len(), SIZE);
        }
        repo
    });
    // An object is read beside those that are held, and is made twice, once
    // to hold and once to give.
    assert!(most > HELD - SIZE, "held {most} bytes");
    assert!(most < HELD + 3 * SIZE, "held {most} bytes");

    let pack = git.join("objects/pack/pack-planted.pack");
    let bytes = fs::read(&pack).unwrap();
    let keep = |n: usize| {
        let start = 12 + (entries[..n].iter().map(|(_, entry)| entry.len())).sum::<usize>();
        let mut kept = bytes.clone();
        kept[12..start].fill(0);
        kept[start + entries[n].1.len()..bytes.len() - 20].fill(0);
        fs::write(&pack, kept).unwrap();
    };
    for n in 3..=7 {
        keep(n);
        assert_corrupt(read(&repo, n));
    }
    // The last of these isn't held itself, so it takes the place of another.
    for n in (8..16).chain([1, 2]) {
        keep(n);
        assert_eq!(read(&repo, n).unwrap().unwrap().id(), entries[n].0);
    }

    // An object larger than all that may be held isn't held.
    let root = scratch("held-large");
    let large = blobs(0, 1, HELD + 1);
    plant_pack(&root, &large);
    let repo = holding(root.join(".git"));
    let (read, most) = peak(|| repo.object(&large[0].0).unwrap().unwrap().data.len());
    assert_eq!(read, HELD + 1);
    assert!(most < 2 * HELD, "held {most} bytes");
}

/// Two packs have an object at the same offset, and a delta is applied to the
/// one in its own pack.
#[test]
fn an_object_is_held_apart_from_those_in_other_packs() {
    let root = scratch("held-packs");
    let git = root.join(".git");
    let planted = git.join("objects/pack/pack-planted");
    let packs = [blobs(0, 2, 100), blobs(2, 2, 100)];
    for (name, entries) in ["pack-a", "pack-b"].iter().zip(&packs) {
        plant_pack(&root, entries);
        for extension in ["pack", "idx"] {
            let to = planted.with_file_name(name).with_extension(extension);
            fs::rename(planted.with_extension(extension), to).unwrap();
        }
    }
    let repo = holding(&git);
    // Each reads its base, and the second must not find the first one's.
    for entries in &packs {
        let id = entries[1].0;
        assert_eq!(repo.object(&id).unwrap().unwrap().id(), id);
    }
    // A new pack has each object from the pack that holds it, and refuses one
    // whose contents don't have its name.
    let ids: BTreeSet<Id> = packs.iter().flatten().map(|(id, _)| *id).collect();
    assert_eq!(ids.len(), 4);
    assert!(repo.pack(&ids, u64::MAX).unwrap().is_some());
}

/// A pack that is written again while it is read can change a delta whose
/// result is held, and the delta is what a new pack would copy.
#[test]
fn a_delta_that_changed_since_its_object_was_held_is_refused() {
    let root = scratch("held-changed");
    let mut entries = blobs(0, 3, 100);
    plant_pack(&root, &entries);
    let repo = holding(root.join(".git"));
    let last = entries[2].0;
    repo.object(&last).unwrap().unwrap();
    let ids = BTreeSet::from([entries[1].0, last]);
    assert!(repo.pack(&ids, u64::MAX).unwrap().is_some());
    entries[2].1 = ref_delta(&entries[1].0, &ending(100, 9));
    plant_pack(&root, &entries);
    match repo.pack(&ids, u64::MAX) {
        Err(Error::Corrupt(why)) => assert!(why.contains(&last.to_string()), "{why}"),
        other => panic!("{:?}", other.map(|packed| packed.is_some())),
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
    let padded = |data| stored(&[&[&b""[..]; 50][..], &[data]].concat(), &end);
    let git = root.join(".git");
    // A delta that inserts all it makes, whose sizes are past the blocks.
    let delta = [delta_header(4, 2), vec![2, b'o', b'k']].concat();
    let sum = [0x01, 0x70, 0x00, 0xe3];
    let delta_end = [&[1, 0, 0, 0xff, 0xff][..], &sum].concat();
    let delta = stored(&[&[&b""[..]; 50][..], &[&delta]].concat(), &delta_end);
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
    let blocks = [&[&b""[..]; 50][..], &[&b"blob 4\0four"[..]]].concat();
    fs::write(&loose, stored(&blocks, &end)).unwrap();
    for (id, data, all) in [
        (id(1), &b"four"[..], LEAST + 51 * BLOCK),
        (id(2), b"four", LEAST + 51 * BLOCK),
        // The blocks up to a delta's sizes are read once to find those, and
        // again to inflate it.
        (id(4), b"ok", 2 * LEAST + 2 * 51 * BLOCK),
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

/// The sizes of the delta are in its first block, and what comes after what
/// that inserts isn't zlib.
#[test]
fn the_start_of_an_object_that_stops_being_zlib_is_refused_for_that() {
    let root = scratch("start-zlib");
    let sizes = [&delta_header(4, 2)[..], &[2, b'x']].concat();
    let header = entry_header(7, sizes.len() + 1);
    let delta = [header, id(1).0.to_vec(), stored(&[&sizes], &[0xff])].concat();
    plant_pack(&root, &[(id(1), whole(3, b"four")), (id(2), delta)]);
    let start = Repository::at(root.join(".git")).object_start(&id(2), 2);
    assert_corrupt_as(start, "has an entry that isn't zlib");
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
    assert!(held < LIMIT, "held {held} bytes");
    assert_corrupt_as(result, "is larger than the limit");
}

/// From #1912: an index takes 28 bytes for each object, and git reads only the
/// pages that its search for one touches.
#[test]
fn an_object_in_a_large_pack_is_found_without_holding_its_index() {
    const COUNT: u32 = 50_000;
    const HELD: usize = 256 << 10;
    // An odd factor gives each its own name, spread over all of them.
    let name = |n: u32| {
        let mut name = [0; 20];
        name[..4].copy_from_slice(&n.wrapping_mul(0x9e37_79b9).to_be_bytes());
        Id(name)
    };
    let same = whole(3, b"four");
    let entries: Vec<_> = (0..COUNT)
        .map(|n| match n % 1000 {
            0 => (name(n), whole(3, &n.to_be_bytes())),
            _ => (name(n), same.clone()),
        })
        .collect();
    let root = scratch("large-index");
    plant_pack(&root, &entries);
    let git = root.join(".git");
    let index = fs::metadata(git.join("objects/pack/pack-planted.idx")).unwrap();
    assert!(index.len() > 1_400_000);
    for n in (0..COUNT).step_by(1000) {
        let (kind, held) = peak(|| Repository::at(&git).kind(&name(n)));
        assert_eq!(kind.unwrap(), Some(Kind::Blob));
        assert!(held < HELD, "held {held} bytes");
        let (object, held) = peak(|| Repository::at(&git).object(&name(n)));
        assert_eq!(object.unwrap().unwrap().data, n.to_be_bytes());
        assert!(held < HELD, "held {held} bytes");
    }
    // One that no pack has, beside one that this has.
    let mut absent = name(1000);
    absent.0[19] = 1;
    let (object, held) = peak(|| Repository::at(&git).object(&absent));
    assert!(object.unwrap().is_none());
    assert!(held < HELD, "held {held} bytes");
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
    assert_corrupt_as(result, "are larger than the limit in all");
    assert!(held < all - 1, "held {held} bytes");
    // Sparse, each is half the limit long, and none is read.
    for index in &indexes {
        let file = fs::OpenOptions::new().write(true).open(index).unwrap();
        file.set_len(LIMIT as u64 / 2).unwrap();
    }
    let (result, held) = peak(|| Repository::at(&git).with_limit(LIMIT).object(&id(1)));
    assert_corrupt_as(result, "are larger than the limit in all");
    assert!(held < LIMIT / 2, "held {held} bytes");
}

/// A name shares its start with the one before it, so a table of a few KiB
/// can hold names far longer in all than the limit. The names count in
/// full, whichever table holds them.
// spec(SHARE): | All the pack indexes, all the tables in the reftable, and all the ref names in those tables, with each name counted in full | 512 MiB for each of the three; none of the pack indexes when they are larger than that in all |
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
