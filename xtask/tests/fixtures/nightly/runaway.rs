#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Command;

// The child is meant to outlive this test, unless the job takes it too.
#[allow(clippy::zombie_processes)]
#[test]
fn runaway() {
    let Some(d) = std::env::var_os("RUNAWAY") else {
        return;
    };
    Command::new("sh")
        .arg("-c")
        .arg(CHILD)
        .arg("sh")
        .arg(&d)
        .spawn()
        .unwrap();
    while !Path::new(&d).join("child").exists() {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let mut blocks = Vec::new();
    for _ in 0..2048 {
        blocks.push(vec![1u8; 1 << 20]);
    }
    assert_eq!(blocks.len(), 2048);
}

const CHILD: &str = r"echo $$ $(cut -d')' -f2 /proc/$$/stat | cut -d' ' -f21) > $1/child.new
mv $1/child.new $1/child
exec sleep 3608";
