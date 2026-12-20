use std::env;
use std::fs::{self, File};
use std::hint::black_box;
use std::path::Path;

fn touch_vm(test: &str) {
    let sync = env::var_os("T2_SYNC_DIR").unwrap();
    let sync = Path::new(&sync);
    let worktree = env::var("T2_WORKTREE").unwrap();
    let program = Path::new(file!()).file_stem().unwrap().to_str().unwrap();
    let id = format!("{worktree}-{program}-{test}");
    fs::write(sync.join("started").join(&id), "started\n").unwrap();
    let mut pages = vec![1u8; 512 << 20];
    black_box(&mut pages);
    fs::write(sync.join("live").join(&id), "live\n").unwrap();
    File::open(sync.join("release.lock"))
        .unwrap()
        .lock_shared()
        .unwrap();
    assert_eq!(pages[0], 1);
    assert_eq!(pages[pages.len() - 1], 1);
}

#[test]
fn vm_one() {
    touch_vm("one");
}

#[test]
fn vm_two() {
    touch_vm("two");
}
