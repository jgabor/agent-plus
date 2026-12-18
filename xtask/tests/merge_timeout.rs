//! The merge's timeout, and a proof's ask for the activity lock. What the
//! programs of the merge tests share is in merge/shared.rs.
//!
//! Its tests read the whole tree, because they run `xtask`, cargo, and git
//! on it.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that use them need Linux")
)]

#[path = "merge/shared.rs"]
mod shared;

use shared::*;

#[path = "merge/asking.rs"]
mod asking;

#[path = "merge/timeout.rs"]
mod timeout;

/// `cat` reads its open stdin until it's killed, so it can't end on its own.
#[test]
fn running_sees_a_live_process_and_counts_a_zombie_as_stopped() {
    let cat = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
    let mut cat = common::Ends(cat);
    let pid = cat.0.id().to_string();
    assert!(
        common::running(&pid),
        "process {pid} runs, but reads as stopped"
    );
    cat.0.kill().unwrap();
    // Nothing reaps the process until `Ends` drops, so it stays a zombie.
    common::wait_until("a zombie reads as running", || !common::running(&pid));
}
