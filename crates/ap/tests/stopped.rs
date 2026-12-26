//! `ap diff` and `ap apply` after the share server stopped part way through
//! a rename, as a kill of `ap run` stops it. The server runs in this
//! process, which runs this one test, so that the process it forks holds no
//! other test's descriptors.

#![cfg(target_os = "linux")]

use std::cell::Cell;
use std::fs::{self, File};
use std::os::fd::OwnedFd;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::rc::Rc;

use ap::pending::{Held, Share};

const ROOT: u64 = 1;
const RENAME: u32 = 12;
const WRITE: u32 = 16;
const CREATE: u32 = 35;
const O_RDWR: u32 = 2;
const YOURS: &str = "yours\n";
const THEIRS: &str = "the agent's\n";

/// A request to the share server: the header, then `body`.
fn request(opcode: u32, node: u64, body: &[u8]) -> Vec<u8> {
    let mut request = ((40 + body.len()) as u32).to_le_bytes().to_vec();
    request.extend(opcode.to_le_bytes());
    request.extend(2_u64.to_le_bytes());
    request.extend(node.to_le_bytes());
    request.extend([0; 16]);
    request.extend(body);
    request
}

/// The error in the server's answer, and what follows it.
fn answered(answer: &[u8]) -> (i32, &[u8]) {
    let error = i32::from_le_bytes(answer[4..8].try_into().unwrap());
    (-error, &answer[16..])
}

/// A file's text, or `None` if it is missing.
fn text(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

// An editor saves by writing a new file and renaming it over yours. A
// server that stops anywhere in that rename leaves your file where it is,
// unless `ap apply` lands the agent's there, and the agent's file at one of
// its names.
// spec(SHARE): If a run is killed while the agent renames a file or directory in a copy-on-write share, `ap diff` and `ap apply` still read the run, and find the rename either made or not made.
#[test]
fn a_rename_stopped_part_way_lands_the_agent_s_file_at_one_of_its_names() {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ap-stopped-rename-{}", std::process::id()));
    let (root, pending) = (base.join("root"), base.join("pending"));
    let (notes, new) = (root.join("notes.md"), root.join("notes.md.new"));
    for step in 1..=64 {
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir(&pending).unwrap();
        fs::write(&notes, YOURS).unwrap();
        let left = Rc::new(Cell::new(0));
        share::when_a_move_steps(Some(Box::new({
            let left = left.clone();
            move || match left.get() {
                0 => {}
                1 => panic!("the share server stops here"),
                more => left.set(more - 1),
            }
        })));
        let mut server = share::Server::new(vec![share::Root::new(
            OwnedFd::from(File::open(&root).unwrap()),
            share::Mode::CopyOnWrite(OwnedFd::from(File::open(&pending).unwrap())),
        )])
        .unwrap();
        let mut create = Vec::new();
        for value in [O_RDWR, 0o644, 0o022, 0] {
            create.extend(value.to_le_bytes());
        }
        create.extend(b"notes.md.new\0");
        let created = server.answer(0, &request(CREATE, ROOT, &create));
        let (error, entry) = answered(&created);
        assert_eq!(error, 0);
        let mut write = entry[128..136].to_vec();
        write.extend(0_u64.to_le_bytes());
        write.extend((THEIRS.len() as u32).to_le_bytes());
        write.extend([0; 20]);
        write.extend(THEIRS.as_bytes());
        assert_eq!(answered(&server.answer(0, &request(WRITE, 0, &write))).0, 0);

        left.set(step);
        let mut rename = ROOT.to_le_bytes().to_vec();
        rename.extend(b"notes.md.new\0notes.md\0");
        let renamed = panic::catch_unwind(AssertUnwindSafe(|| {
            server.answer(0, &request(RENAME, ROOT, &rename))
        }));
        drop(server);
        share::when_a_move_steps(None);

        let share = Share {
            root: &root,
            dir: &pending,
        };
        let mut out = std::io::sink();
        share
            .diff(&mut Held::new(&mut out), b"", None, "notes-1")
            .unwrap();
        share.apply().unwrap();
        let landed = (text(&notes), text(&new));
        if let Ok(answer) = renamed {
            assert_eq!(answered(&answer).0, 0);
            assert_eq!(landed, (Some(THEIRS.to_owned()), None));
            let _ = fs::remove_dir_all(&base);
            return;
        }
        let at_one = [
            (Some(YOURS.to_owned()), Some(THEIRS.to_owned())),
            (Some(THEIRS.to_owned()), None),
        ];
        assert!(
            at_one.contains(&landed),
            "stopped at step {step}: {landed:?}"
        );
    }
    panic!("the rename never ended");
}
