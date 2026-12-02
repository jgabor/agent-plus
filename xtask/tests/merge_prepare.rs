//! A merge's steps, the counts it compares, and `prepare`. What the programs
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

#[path = "merge/basics.rs"]
mod basics;

#[path = "merge/counts.rs"]
mod counts;

#[path = "merge/prepare.rs"]
mod prepare;
