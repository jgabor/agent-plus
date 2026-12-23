//! A refresh, and the PRs that wait for the owner. What the programs of the
//! merge tests share is in merge/shared.rs.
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

#[path = "merge/handed.rs"]
mod handed;

#[path = "merge/refresh.rs"]
mod refresh;

#[path = "merge/waits.rs"]
mod waits;
