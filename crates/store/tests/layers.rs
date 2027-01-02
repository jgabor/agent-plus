//! The store keeps each layer once, as zstd frames, under the SHA-256 of its
//! uncompressed bytes.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use common::wait_until;
#[cfg(target_os = "linux")]
use common::waits_for_a_lock_on;
use store::{
    Agent, Agents, Approvals, DEFAULT_EDITION, FileLock, Layer, Layers, Runs, TranscriptMark,
    remove_unfinished, replace_locked,
};

mod common;

// `printf 'a layer, more or less' | sha256sum`
const DATA: &[u8] = b"a layer, more or less";
const DATA_SHA256: &str = "9829b1f290c032dec81bbccca3afe4287aa636485c0382bb1b877417681e3d03";

/// A fresh directory for one test, with `HOME` and the store root inside it.
fn empty_root(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("layers")
        .join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("home")).unwrap();
    dir
}

fn store_root(dir: &Path) -> PathBuf {
    dir.join("home/.local/share/ap")
}

fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn putting_a_layer_returns_the_sha256_of_its_bytes() {
    let dir = empty_root("digest");
    let layers = Layers::new(store_root(&dir));

    let digest = layers.put(DATA, 3).unwrap();

    assert_eq!(digest, sha256_of(DATA));
    assert_eq!(digest.len(), 64);
}

#[test]
fn a_layer_lives_in_its_own_directory_under_the_store_root() {
    let dir = empty_root("directory");
    let root = store_root(&dir);
    let layers = Layers::new(&root);

    let digest = layers.put(DATA, 3).unwrap();

    let stored = root.join("zstd-layers").join(&digest);
    let frame = fs::read(&stored).unwrap();
    assert_eq!(frame[..4], [0x28, 0xB5, 0x2F, 0xFD], "zstd frame magic");
    assert_eq!(store::decompress(&frame).unwrap(), DATA);
    // The kernel store keeps its downloads in `layers`, as plain files.
    assert!(!root.join("layers").exists());
}

// spec(Build): Only you can read a store that `ap` makes, because its directory has mode `0700`.
#[test]
fn a_store_is_made_for_only_you_to_read() {
    let dir = empty_root("private");
    let root = store_root(&dir);
    let layers = Layers::new(&root);

    let digest = layers.put(DATA, 3).unwrap();
    layers.open(&digest).unwrap();
    let _unfinished = layers.writer(3).unwrap();
    let _lock = layers.lock(&digest).unwrap();
    record(&root, "notes", std::slice::from_ref(&digest));
    Approvals::new(&root)
        .put(
            Path::new("/work/Agentfile"),
            &"NETWORK -\nPOLICY -\n".parse().unwrap(),
        )
        .unwrap();
    let runs = Runs::new(&root);
    let run = runs.create("notes", 7).unwrap().name;
    runs.create_log(&run).unwrap();
    runs.create_transcript(&run).unwrap();
    runs.mark_transcript(&run, TranscriptMark::Limited).unwrap();
    runs.create_pending(&run).unwrap();
    runs.create_pending_share(&run, Path::new("/work")).unwrap();

    assert_eq!(mode(&root), 0o700);
    let mut open_to_others = Vec::new();
    let mut unread = vec![root];
    while let Some(dir) = unread.pop() {
        for name in files(&dir) {
            let path = dir.join(name);
            if mode(&path) & 0o077 != 0 {
                open_to_others.push(format!("{:o} {}", mode(&path), path.display()));
            }
            if path.is_dir() {
                unread.push(path);
            }
        }
    }
    assert_eq!(open_to_others, Vec::<String>::new());
}

// spec(Build): `ap` makes each missing directory above it with that mode too, and a directory that is already there keeps its mode.
#[test]
fn a_store_changes_no_directory_that_is_already_there() {
    let dir = empty_root("already-there");
    let root = store_root(&dir);
    let local = dir.join("home/.local");
    fs::create_dir(&local).unwrap();
    fs::set_permissions(&local, fs::Permissions::from_mode(0o755)).unwrap();

    Layers::new(&root).put(DATA, 3).unwrap();

    assert_eq!(mode(&local), 0o755);
    assert_eq!(mode(&local.join("share")), 0o700);

    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    Layers::new(&root).put(b"another layer", 3).unwrap();
    assert_eq!(mode(&root), 0o755);
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn putting_the_same_bytes_again_stores_nothing_new() {
    let dir = empty_root("again");
    let root = store_root(&dir);
    let layers = Layers::new(&root);
    let digest = layers.put(DATA, 3).unwrap();
    let stored = root.join("zstd-layers").join(&digest);
    let before = fs::metadata(&stored).unwrap();

    assert_eq!(layers.put(DATA, 3).unwrap(), digest);

    let after = fs::metadata(&stored).unwrap();
    assert_eq!(files(&root.join("zstd-layers")), [digest]);
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    use std::os::unix::fs::MetadataExt;
    assert_eq!(after.ino(), before.ino(), "the file wasn't replaced");
}

// spec(COMPRESSION): Layers are addressed by their uncompressed content, so changing the level recompresses layers without changing what is inside them.
#[test]
fn putting_the_same_bytes_at_another_level_recompresses_them() {
    let dir = empty_root("level");
    let root = store_root(&dir);
    let layers = Layers::new(&root);
    let data = sample();
    let digest = layers.put(&data, 3).unwrap();
    let stored = root.join("zstd-layers").join(&digest);
    let at_3 = fs::read(&stored).unwrap();

    assert_eq!(layers.put(&data, 19).unwrap(), digest);

    let at_19 = fs::read(&stored).unwrap();
    assert_eq!(
        files(&root.join("zstd-layers")),
        std::slice::from_ref(&digest)
    );
    assert!(at_3.starts_with(&store::compress(&data, 3)));
    assert!(at_19.starts_with(&store::compress(&data, 19)));
    assert_ne!(at_3, at_19);
    assert_eq!(layers.get(&digest).unwrap(), data);
}

#[test]
fn a_layer_written_in_pieces_is_kept_under_its_digest() {
    let dir = empty_root("writer");
    let root = store_root(&dir);
    let layers = Layers::new(&root);
    let data = sample();
    let mut writer = layers.writer(3).unwrap();
    for piece in data.chunks(1000) {
        writer.write_all(piece).unwrap();
    }
    let written = writer.finish().unwrap();
    let stored = root.join("zstd-layers");
    assert!(files(&stored).iter().all(|name| name.starts_with('.')));

    let digest = written.keep().unwrap();

    assert_eq!(digest, sha256_of(&data));
    assert_eq!(files(&stored), std::slice::from_ref(&digest));
    // The frame is the one the whole of it makes at once.
    let file = fs::read(stored.join(&digest)).unwrap();
    assert!(file.starts_with(&store::compress(&data, 3)));
    assert_eq!(layers.level(&digest).unwrap(), Some(3));
    assert_eq!(layers.get(&digest).unwrap(), data);
}

#[test]
fn a_layer_that_is_never_kept_leaves_the_store_as_it_was() {
    let dir = empty_root("never-kept");
    let root = store_root(&dir);
    let layers = Layers::new(&root);

    let mut writer = layers.writer(3).unwrap();
    writer.write_all(DATA).unwrap();
    drop(writer);
    let mut writer = layers.writer(3).unwrap();
    writer.write_all(DATA).unwrap();
    drop(writer.finish().unwrap());

    assert_eq!(files(&root.join("zstd-layers")), Vec::<String>::new());
}

#[test]
fn a_layer_reads_back_as_the_same_bytes() {
    let dir = empty_root("read");
    let layers = Layers::new(store_root(&dir));
    let data = sample();

    let digest = layers.put(&data, 3).unwrap();

    assert_eq!(layers.get(&digest).unwrap(), data);
}

#[test]
fn an_empty_layer_reads_back() {
    let dir = empty_root("empty");
    let layers = Layers::new(store_root(&dir));

    let digest = layers.put(&[], 3).unwrap();

    assert_eq!(layers.get(&digest).unwrap(), Vec::<u8>::new());
}

#[test]
fn a_stored_file_that_no_longer_matches_its_digest_is_an_error() {
    let dir = empty_root("mismatch");
    let root = store_root(&dir);
    let layers = Layers::new(&root);
    let digest = layers.put(DATA, 3).unwrap();
    // A valid frame, with other content, under the same name.
    fs::write(
        root.join("zstd-layers").join(&digest),
        store::compress(b"other bytes", 3),
    )
    .unwrap();

    let error = layers.get(&digest).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains(&digest), "{error}");
}

#[test]
fn a_stored_file_that_isnt_a_frame_is_an_error() {
    let dir = empty_root("garbage");
    let root = store_root(&dir);
    let layers = Layers::new(&root);
    let digest = layers.put(DATA, 3).unwrap();
    fs::write(root.join("zstd-layers").join(&digest), b"not zstd").unwrap();

    assert!(layers.get(&digest).is_err());
}

#[test]
fn a_missing_layer_is_not_found() {
    let dir = empty_root("missing");
    let layers = Layers::new(store_root(&dir));

    let error = layers.get(DATA_SHA256).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn a_name_that_isnt_a_digest_is_refused() {
    let dir = empty_root("name");
    let layers = Layers::new(store_root(&dir));

    for name in [
        "",
        "../layers",
        &DATA_SHA256.to_uppercase(),
        &DATA_SHA256[1..],
    ] {
        let error = layers.get(name).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{name:?}");
        let Err(error) = layers.lock(name) else {
            panic!("{name:?} was locked");
        };
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{name:?}");
    }
}

#[test]
fn an_unfinished_file_is_never_taken_for_a_layer() {
    let dir = empty_root("unfinished");
    let root = store_root(&dir);
    let layers = Layers::new(&root);
    let digest = sha256_of(DATA);
    let stored = root.join("zstd-layers");
    fs::create_dir_all(&stored).unwrap();
    // Every name this process could pick next, as a writer with the same
    // process id would have left them when it was killed.
    let stale: Vec<PathBuf> = (0..1000)
        .map(|id| stored.join(format!(".layer.{}.{id}", std::process::id())))
        .collect();
    for path in &stale {
        fs::write(path, &store::compress(DATA, 3)[..8]).unwrap();
    }

    assert_eq!(
        layers.get(&digest).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(layers.put(DATA, 3).unwrap(), digest);
    assert_eq!(layers.get(&digest).unwrap(), DATA);
    assert!(stale.iter().all(|path| path.exists()));
}

#[test]
fn two_writers_of_the_same_layer_both_succeed() {
    let dir = empty_root("concurrent");
    let root = store_root(&dir);
    let data = sample();
    let digest = sha256_of(&data);

    let writers: Vec<_> = (0..8)
        .map(|_| {
            let root = root.clone();
            let data = data.clone();
            thread::spawn(move || Layers::new(root).put(&data, 3))
        })
        .collect();
    for writer in writers {
        assert_eq!(writer.join().unwrap().unwrap(), digest);
    }

    assert_eq!(
        files(&root.join("zstd-layers")),
        std::slice::from_ref(&digest)
    );
    assert_eq!(Layers::new(&root).get(&digest).unwrap(), data);
}

/// A holder lets go of the lock on a layer by removing its file. One that
/// waited takes the lock on a file that the next one finds, so the next
/// waits too, and the last to let go leaves no file.
#[cfg(target_os = "linux")]
#[test]
fn the_lock_on_a_layer_passes_from_holder_to_holder() {
    let dir = empty_root("lock");
    let stored = store_root(&dir).join("zstd-layers");
    let layers = Layers::new(store_root(&dir));
    let file = stored.join(format!(".{DATA_SHA256}.lock"));
    let lock = || layers.lock(DATA_SHA256).unwrap();
    let waits = || waits_for_a_lock_on(&file);

    let first = lock();
    thread::scope(|scope| {
        let second = scope.spawn(lock);
        wait_until("the second lock", waits);
        drop(first);
        let second = second.join().unwrap();
        let third = scope.spawn(lock);
        wait_until("the third lock", || third.is_finished() || waits());
        assert!(
            !third.is_finished(),
            "the third lock must wait for the second"
        );
        drop(second);
        drop(third.join().unwrap());
    });

    assert_eq!(
        files(&stored),
        Vec::<String>::new(),
        "no lock file may remain"
    );
}

/// The store that a helper below works in, in a child process.
fn helper_root() -> PathBuf {
    PathBuf::from(std::env::var_os("LAYERS_TEST_ROOT").expect("LAYERS_TEST_ROOT"))
}

/// Writes distinct layers until it's killed.
#[test]
#[ignore = "a helper that a kill test runs in a child process"]
fn write_layers_until_killed() {
    let layers = Layers::new(helper_root());
    let base = sample();
    let mut i = 0u64;
    loop {
        let mut data = base.clone();
        data.extend_from_slice(&i.to_le_bytes());
        layers.put(&data, 3).unwrap();
        i += 1;
    }
}

#[test]
#[ignore = "a helper that a kill test runs in a child process"]
fn open_a_layer() {
    Layers::new(helper_root()).open(DATA_SHA256).unwrap();
}

#[test]
#[ignore = "a helper that a kill test runs in a child process"]
fn remove_an_agent() {
    Agents::new(helper_root()).remove("notes").unwrap();
}

/// Runs `helper` in a child process after `prepare`, and kills it once
/// `midway` is true. The helper goes on until the kill lands, so this starts
/// over until a kill leaves the store midway.
fn kill_midway(dir: &Path, helper: &str, prepare: impl Fn(), midway: impl Fn() -> bool) {
    for _ in 0..1000 {
        prepare();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", helper, "--ignored"])
            .args(["--test-threads", "1", "--quiet"])
            .env("HOME", dir.join("home"))
            .env("LAYERS_TEST_ROOT", store_root(dir))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_until(helper, || {
            let ended = child.try_wait().unwrap();
            assert!(
                ended.is_none_or(|status| status.success()),
                "{helper} failed"
            );
            midway() || ended.is_some()
        });
        child.kill().unwrap();
        child.wait().unwrap();
        if midway() {
            return;
        }
    }
    panic!("{helper} was never killed midway");
}

/// Whether `dir` holds an unfinished file, and not only a lock.
fn has_unfinished(dir: &Path) -> bool {
    let unfinished = |name: &String| name.starts_with('.') && !name.ends_with(".lock");
    dir.exists() && files(dir).iter().any(unfinished)
}

/// Records an agent with these layers in the store at `root`.
fn record(root: &Path, name: &str, digests: &[String]) {
    let layer = |digest: &String| Layer {
        key: format!("key {digest}"),
        digest: digest.clone(),
        instruction: "ADD ./src".to_string(),
    };
    let agent = Agent {
        name: name.to_string(),
        edition: DEFAULT_EDITION,
        directory: "/work".to_string(),
        directory_id: None,
        agentfile: "/work/Agentfile".to_string(),
        layers: digests.iter().map(layer).collect(),
        sealed: Vec::new(),
        kinds: Vec::new(),
        declared: Vec::new(),
    };
    Agents::new(root).record(&agent, false).unwrap();
}

/// Puts a pipe in place of the layer with `DATA`, so that opening the layer
/// waits midway for its frame, and returns the pipe's other end.
fn hold_back_frame(root: &Path) -> File {
    let layer = root.join("zstd-layers").join(DATA_SHA256);
    fs::remove_file(&layer).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&layer)
            .status()
            .unwrap()
            .success()
    );
    // Open for both, so that neither end waits for the other to open.
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(&layer)
        .unwrap()
}

// spec(Build): `ap rm`, and a rebuild that changes the agent, also remove each agent's layer, or copy of one, that a killed `ap` left unfinished in the store.
#[test]
fn a_writer_killed_midway_leaves_no_partial_layer() {
    let dir = empty_root("killed");
    let root = store_root(&dir);
    let stored = root.join("zstd-layers");
    // Kill it after it has finished a layer, while it's writing another.
    let midway =
        || has_unfinished(&stored) && files(&stored).iter().any(|name| !name.starts_with('.'));
    kill_midway(&dir, "write_layers_until_killed", || {}, midway);

    let layers = Layers::new(&root);
    let finished: Vec<String> = (files(&stored).into_iter())
        .filter(|name| !name.starts_with('.'))
        .collect();
    for name in &finished {
        assert_eq!(&sha256_of(&layers.get(name).unwrap()), name);
    }

    // The lock of a killed download, which nothing holds.
    fs::write(stored.join(format!(".{DATA_SHA256}.lock")), b"").unwrap();
    record(&root, "notes", &finished);

    // A rebuild of the agent.
    record(&root, "notes", &finished);

    assert_eq!(files(&stored), finished);
}

// spec(Build): `ap rm`, and a rebuild that changes the agent, also remove each agent's layer, or copy of one, that a killed `ap` left unfinished in the store.
#[test]
fn a_copy_that_a_killed_run_left_unfinished_is_freed() {
    let dir = empty_root("killed-open");
    let root = store_root(&dir);
    let copies = root.join("plain-layers");
    let layers = Layers::new(&root);
    let digest = layers.put(DATA, 3).unwrap();
    let pipe = hold_back_frame(&root);
    kill_midway(&dir, "open_a_layer", || {}, || has_unfinished(&copies));
    drop(pipe);
    // The next run makes the copy.
    fs::remove_file(root.join("zstd-layers").join(&digest)).unwrap();
    layers.put(DATA, 3).unwrap();
    layers.open(&digest).unwrap();
    record(&root, "kept", std::slice::from_ref(&digest));
    let other = layers.put(b"another layer", 3).unwrap();
    layers.open(&other).unwrap();
    record(&root, "notes", &[other]);

    assert!(Agents::new(&root).remove("notes").unwrap());

    assert_eq!(files(&copies), [digest]);
}

#[test]
fn an_unfinished_kernel_is_freed_and_a_finished_one_stays() {
    let dir = empty_root("kernels");
    let root = store_root(&dir);
    let kernels = store::kernels(&root);
    // The kernels that an earlier `ap` downloaded are there.
    assert_eq!(kernels, root.join("layers"));
    fs::create_dir_all(&kernels).unwrap();
    fs::write(kernels.join(DATA_SHA256), DATA).unwrap();
    fs::write(kernels.join(format!(".{DATA_SHA256}.1.0")), b"the start").unwrap();

    Agents::new(&root).remove("notes").unwrap();

    assert_eq!(files(&kernels), [DATA_SHA256]);
}

#[test]
fn a_copy_that_a_killed_removal_left_without_its_layer_is_freed() {
    let dir = empty_root("killed-free");
    let root = store_root(&dir);
    let stored = root.join("zstd-layers");
    let copies = root.join("plain-layers");
    // Enough layers that a kill often lands between the removal of one and
    // the removal of its copy.
    let digests: Vec<String> = (0..1000u32)
        .map(|i| store::sha256(&i.to_le_bytes()))
        .collect();
    let prepare = || {
        for dir in [&stored, &copies] {
            fs::create_dir_all(dir).unwrap();
            for digest in &digests {
                fs::write(dir.join(digest), b"").unwrap();
            }
        }
        record(&root, "notes", &digests);
    };
    let midway = || (files(&copies).iter()).any(|digest| !stored.join(digest).exists());
    kill_midway(&dir, "remove_an_agent", prepare, midway);
    // Another agent uses the layers that the killed removal didn't reach.
    let left = files(&stored);
    record(&root, "kept", &left);

    Agents::new(&root).remove("notes").unwrap();

    assert_eq!(files(&copies), left);
}

/// An image that isn't from the store, as an exported agent, brings its own
/// layers, and the store keeps only the copy that runs read.
#[test]
fn a_layer_that_an_image_brings_is_copied_once() {
    let dir = empty_root("bring");
    let root = store_root(&dir);
    let layers = Layers::new(&root);
    let copies = root.join("plain-layers");
    let frame = store::compress(DATA, 3);

    layers.bring(DATA_SHA256, &*frame).unwrap();
    // With the copy there, nothing reads the frame.
    layers.bring(DATA_SHA256, &b"no frame"[..]).unwrap();

    let mut read = Vec::new();
    let mut copy = layers.open(DATA_SHA256).unwrap();
    copy.read_to_end(&mut read).unwrap();
    assert_eq!(read, DATA);
    assert_eq!(files(&copies), [DATA_SHA256]);
    assert_eq!(files(&root.join("zstd-layers")), Vec::<String>::new());
    let agents = Agents::new(&root);
    let image = store::sha256(b"image");
    let held = agents.hold_layers(&image, &[DATA_SHA256]).unwrap();
    drop(held.expect("the store has the layer"));

    // No record names it, so the next free takes it.
    record(&root, "notes", &[]);
    agents.remove("notes").unwrap();
    assert_eq!(files(&copies), Vec::<String>::new());
    assert!(
        agents
            .hold_layers(&image, &[DATA_SHA256])
            .unwrap()
            .is_none()
    );
    layers.bring(DATA_SHA256, &*frame).unwrap();
    assert_eq!(files(&copies), [DATA_SHA256]);
}

/// Job control can suspend a run while it makes a copy, and a build that
/// downloads the same layer doesn't wait for it.
#[test]
fn a_copy_being_made_leaves_the_layer_s_lock_free() {
    struct Looking<'a>(&'a [u8], &'a Path, bool);
    impl Read for Looking<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.2 |= FileLock::try_take(self.1.to_owned())?.is_none();
            self.0.read(buffer)
        }
    }
    let dir = empty_root("bring-lock");
    let root = store_root(&dir);
    let stored = root.join("zstd-layers");
    fs::create_dir_all(&stored).unwrap();
    let lock = stored.join(format!(".{DATA_SHA256}.lock"));
    let frame = store::compress(DATA, 3);

    let mut frame = Looking(&frame, &lock, false);
    Layers::new(&root).bring(DATA_SHA256, &mut frame).unwrap();

    assert!(!frame.2, "a build would wait for the copy");
}

#[test]
fn a_frame_that_doesnt_hold_its_layer_leaves_no_copy() {
    let dir = empty_root("bring-bad");
    let root = store_root(&dir);
    let layers = Layers::new(&root);
    let frame = store::compress(DATA, 3);
    let other = store::compress(b"other bytes", 3);

    for bad in [&frame[..frame.len() / 2], &other, b""] {
        let error = layers.bring(DATA_SHA256, bad).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{error}");
        assert_eq!(files(&root.join("plain-layers")), Vec::<String>::new());
    }
}

#[test]
fn freeing_keeps_what_a_live_writer_holds() {
    let dir = empty_root("live");
    let root = store_root(&dir);
    let copies = root.join("plain-layers");
    let layers = Layers::new(&root);
    let free = || Agents::new(&root).remove("notes").unwrap();
    let mut writer = layers.writer(3).unwrap();
    writer.write_all(DATA).unwrap();
    free();
    let written = writer.finish().unwrap();
    free();
    // No agent records the layer, so only a build's hold keeps it.
    let _held = layers.hold().unwrap();
    assert_eq!(written.keep().unwrap(), DATA_SHA256);

    let lock = layers.lock(DATA_SHA256).unwrap();
    free();
    let file = root
        .join("zstd-layers")
        .join(format!(".{DATA_SHA256}.lock"));
    assert!(file.exists(), "the lock on a layer was freed");
    drop(lock);

    let frame = fs::read(root.join("zstd-layers").join(DATA_SHA256)).unwrap();
    thread::scope(|scope| {
        // Closed if this fails, so that the opener ends.
        let mut pipe = hold_back_frame(&root);
        let opener = scope.spawn(|| layers.open(DATA_SHA256));
        wait_until("the copy's lock", || {
            has_unfinished(&copies)
                && files(&copies).iter().all(|name| {
                    let file = File::open(copies.join(name)).unwrap();
                    matches!(file.try_lock(), Err(TryLockError::WouldBlock))
                })
        });
        free();
        pipe.write_all(&frame).unwrap();
        opener.join().unwrap().unwrap();
    });
    assert_eq!(fs::read(copies.join(DATA_SHA256)).unwrap(), DATA);
}

/// Bytes with enough repetition for the encoder to find matches.
fn sample() -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..20_000u32 {
        data.extend_from_slice(format!("line {} of a layer\n", i % 97).as_bytes());
    }
    data
}

fn sha256_of(data: &[u8]) -> String {
    let output = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            child.stdin.take().unwrap().write_all(data)?;
            child.wait_with_output()
        })
        .unwrap();
    String::from_utf8(output.stdout).unwrap()[..64].to_string()
}

#[test]
fn a_layer_knows_its_level() {
    let dir = empty_root("knows-level");
    let root = store_root(&dir);
    let layers = Layers::new(&root);

    assert_eq!(layers.level(DATA_SHA256).unwrap(), None);
    for level in [3, -7, 22] {
        let digest = layers.put(DATA, level).unwrap();
        assert_eq!(layers.level(&digest).unwrap(), Some(level));
    }
    // A file kept without its level, as an older `ap` kept it.
    fs::write(
        root.join("zstd-layers").join(DATA_SHA256),
        store::compress(DATA, 3),
    )
    .unwrap();
    assert_eq!(layers.level(DATA_SHA256).unwrap(), None);
    assert_eq!(layers.get(DATA_SHA256).unwrap(), DATA);
}

#[test]
fn a_layer_opens_as_an_uncompressed_copy() {
    let dir = empty_root("open");
    let root = store_root(&dir);
    let layers = Layers::new(&root);
    let data = sample();
    let digest = layers.put(&data, 3).unwrap();

    let mut opened = Vec::new();
    layers
        .open(&digest)
        .unwrap()
        .read_to_end(&mut opened)
        .unwrap();

    assert_eq!(opened, data);
    let copy = root.join("plain-layers").join(&digest);
    assert_eq!(fs::read(&copy).unwrap(), data);
    assert_eq!(
        files(&root.join("plain-layers")),
        std::slice::from_ref(&digest)
    );
}

// spec(Build): `ap` checks a layer against its digest before the first run that needs it, and later runs don't check it again.
#[test]
fn a_later_open_reads_the_copy_as_it_is() {
    let dir = empty_root("open-again");
    let root = store_root(&dir);
    let layers = Layers::new(&root);
    let digest = layers.put(&sample(), 3).unwrap();
    layers.open(&digest).unwrap();
    fs::write(root.join("plain-layers").join(&digest), b"the copy").unwrap();

    let mut again = Vec::new();
    layers
        .open(&digest)
        .unwrap()
        .read_to_end(&mut again)
        .unwrap();

    assert_eq!(again, b"the copy");
}

// spec(Build): `ap` checks a layer against its digest before the first run that needs it, and later runs don't check it again.
#[test]
fn a_frame_that_no_longer_matches_its_digest_leaves_no_copy() {
    let dir = empty_root("open-mismatch");
    let root = store_root(&dir);
    let layers = Layers::new(&root);
    let digest = layers.put(DATA, 3).unwrap();
    fs::write(
        root.join("zstd-layers").join(&digest),
        store::compress(b"other bytes", 3),
    )
    .unwrap();

    let error = layers.open(&digest).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains(&digest), "{error}");
    assert_eq!(files(&root.join("plain-layers")), Vec::<String>::new());
}

#[test]
fn opening_a_missing_layer_is_not_found() {
    let dir = empty_root("open-missing");
    let layers = Layers::new(store_root(&dir));

    let error = layers.open(DATA_SHA256).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert!(layers.open("../escape").is_err());
}

#[test]
fn a_file_stays_while_replace_locked_writes_it() {
    let dir = empty_root("replace-locked");
    let path = dir.join(DATA_SHA256);

    replace_locked(&path, 0o600, |file| {
        remove_unfinished(&dir)?;
        file.write_all(DATA)
    })
    .unwrap();

    assert_eq!(fs::read(&path).unwrap(), DATA);
    assert!(!has_unfinished(&dir));
}

/// A directory can't be opened to write, as a file is before it is removed.
/// Some are made before the file and some after, so that one is listed first
/// in the order they were made in, and in the reverse.
#[test]
fn what_cannot_be_removed_leaves_the_rest_to_be_freed() {
    let dir = empty_root("unremovable");
    let name = |id: u32| format!(".{DATA_SHA256}.1.{id}");
    for id in 0..65 {
        match id {
            32 => fs::write(dir.join(name(id)), "left behind").unwrap(),
            _ => fs::create_dir(dir.join(name(id))).unwrap(),
        }
    }

    let error = remove_unfinished(&dir).unwrap_err();

    assert!(error.to_string().contains(DATA_SHA256), "{error}");
    let mut left = files(&dir);
    left.retain(|name| name.starts_with('.'));
    assert_eq!(left.len(), 64);
    assert!(!left.contains(&name(32)), "{left:?}");
}
