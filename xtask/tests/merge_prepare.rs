//! A merge's steps, the counts it compares, and `prepare`. What the programs
//! of the merge tests share is in merge/shared.rs.

#![cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        unused_imports,
        reason = "the tests that use them need Linux"
    )
)]

#[path = "merge/shared.rs"]
mod shared;

use shared::*;

#[path = "merge/basics.rs"]
mod basics;

#[path = "merge/counts.rs"]
mod counts;

#[path = "merge/prepare.rs"]
mod prepare;
