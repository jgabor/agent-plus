//! `devpts` on `/dev/pts` at guest boot: non-interactive runs and sessions can
//! open `/dev/ptmx` and allocate PTYs as user `agent` without ever calling
//! `open_terminal()`.

#![cfg(target_os = "linux")]

use std::fs;
use std::process::Output;
use std::time::Duration;

use t1::client::{Client, editor};
use t1::os;
use t1::scratch::{Run, Scratch};

/// A guard against a hang, far past the seconds a minimal `ap run` or `ap acp`
/// session takes.
const TIMEOUT: Duration = Duration::from_secs(120);

struct PtyCheck {
    user: Output,
    mounts: Output,
    ptmx: Output,
    pty: Output,
}

impl PtyCheck {
    fn run(scratch: &Scratch, run: &str) -> PtyCheck {
        let user = scratch.ap(&["exec", run, "id", "-un"]);
        let mounts = scratch.ap(&["exec", run, "cat", "/proc/mounts"]);
        let ptmx = scratch.ap(&["exec", run, "sh", "-c", "exec 3<>/dev/ptmx"]);
        let pty = scratch.ap(&[
            "exec",
            run,
            "script",
            "-q",
            "-e",
            "-c",
            "tty",
            "/dev/null",
        ]);
        PtyCheck {
            user,
            mounts,
            ptmx,
            pty,
        }
    }

    fn assert_ok(&self) {
        assert_eq!(self.user.status.code(), Some(0), "{:?}", self.user);
        assert_eq!(String::from_utf8_lossy(&self.user.stdout), "agent\n");

        assert_eq!(self.mounts.status.code(), Some(0), "{:?}", self.mounts);
        let mounts = String::from_utf8_lossy(&self.mounts.stdout);
        let pts_mounts: Vec<&str> = mounts
            .lines()
            .filter(|line| line.split(' ').nth(1) == Some("/dev/pts"))
            .collect();
        assert_eq!(
            pts_mounts.len(),
            1,
            "expected one /dev/pts mount in:\n{mounts}"
        );
        let fields: Vec<&str> = pts_mounts[0].split(' ').collect();
        assert_eq!(fields.get(2), Some(&"devpts"), "{}", pts_mounts[0]);
        let options: Vec<&str> = fields.get(3).unwrap_or(&"").split(',').collect();
        for required in ["nosuid", "noexec", "mode=620", "ptmxmode=666"] {
            assert!(
                options.contains(&required),
                "missing {required} in {}",
                pts_mounts[0]
            );
        }

        assert_eq!(
            self.ptmx.status.code(),
            Some(0),
            "opening /dev/ptmx failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&self.ptmx.stdout),
            String::from_utf8_lossy(&self.ptmx.stderr),
        );

        assert_eq!(
            self.pty.status.code(),
            Some(0),
            "allocating a PTY failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&self.pty.stdout),
            String::from_utf8_lossy(&self.pty.stderr),
        );
        let tty = String::from_utf8_lossy(&self.pty.stdout);
        let tty = tty.trim();
        let index = tty
            .strip_prefix("/dev/pts/")
            .unwrap_or_else(|| panic!("expected /dev/pts/<n>, got {tty:?}"));
        assert!(
            !index.is_empty() && index.chars().all(|c| c.is_ascii_digit()),
            "expected numeric PTY slave index, got {tty:?}"
        );
    }
}

#[test]
fn headless_run_mounts_devpts_and_allocates_a_pty_as_agent() {
    let scratch = Scratch::new(
        env!("CARGO_TARGET_TMPDIR"),
        "devpts-headless",
        os::put,
        TIMEOUT,
    );
    scratch.build(
        "devpts",
        "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n",
    );

    let mut command = scratch.command(&["run", "devpts", "-p", "Check devpts."]);
    let Run {
        process: mut run,
        name,
        ..
    } = Run::start(&scratch, &mut command);

    let check = PtyCheck::run(&scratch, &name);

    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    let _ = run.0.wait();

    check.assert_ok();
}

#[test]
fn session_mounts_devpts_and_allocates_a_pty_as_agent() {
    let scratch = Scratch::new(
        env!("CARGO_TARGET_TMPDIR"),
        "devpts-session",
        os::put,
        TIMEOUT,
    );
    scratch.build("devpts", "AGENT claude:0.0.0\nOS minimal\nNETWORK -\n");
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    let mut editor = editor(&scratch.command(&["acp", "devpts"]));
    let mut client = Client::start(&mut editor);
    let session = client.new_session("devpts", &project);

    let check = PtyCheck::run(&scratch, &session);

    client.hang_up();

    check.assert_ok();
}
