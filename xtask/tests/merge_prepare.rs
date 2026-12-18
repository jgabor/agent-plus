//! A merge's steps, the counts it compares, the score it writes, the
//! compositor's layer, and `prepare`. What the programs of the merge tests
//! share is in merge/shared.rs.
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

#[path = "merge/basics.rs"]
mod basics;

#[path = "merge/counts.rs"]
mod counts;

#[path = "merge/layer.rs"]
mod layer;

#[path = "merge/score.rs"]
mod score;

#[path = "merge/prepare.rs"]
mod prepare;
