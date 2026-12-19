//! The merge slot, batches, the fake tools, and what a merge keeps. What the
//! programs of the merge tests share is in merge/shared.rs.
//!
//! Its tests read the whole tree, because they run `xtask`, cargo, and git
//! on it.

#![cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        unused_imports,
        reason = "the tests that use them need Linux"
    )
)]

#[path = "merge/shared.rs"]
mod shared;

use shared::*;

#[path = "merge/batch.rs"]
mod batch;

#[path = "merge/kept.rs"]
mod kept;

#[path = "merge/slot.rs"]
mod slot;

#[path = "merge/tools.rs"]
mod tools;
