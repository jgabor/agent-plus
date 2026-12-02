//! The xtask of `main`, the floor on checks, and `land`. What the programs
//! of the merge tests share is in merge/shared.rs.

#![allow(
    dead_code,
    reason = "each program of the merge tests uses only some of what they share"
)]
#![cfg_attr(
    not(target_os = "linux"),
    allow(unused_imports, reason = "the tests that use them need Linux")
)]

include!("merge/shared.rs");

#[path = "merge/floor.rs"]
mod floor;

#[path = "merge/land.rs"]
mod land;

#[path = "merge/mains_xtask.rs"]
mod mains_xtask;
