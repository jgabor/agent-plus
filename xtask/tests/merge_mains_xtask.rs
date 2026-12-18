//! The xtask of `main`, the floor on checks, and `land`. What the programs
//! of the merge tests share is in merge/shared.rs.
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

#[path = "merge/floor.rs"]
mod floor;

#[path = "merge/land.rs"]
mod land;

#[path = "merge/mains_xtask.rs"]
mod mains_xtask;
