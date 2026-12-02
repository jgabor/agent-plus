//! A refresh, and the PRs that wait for the owner. What the programs of the
//! merge tests share is in merge/shared.rs.

#![allow(
    dead_code,
    reason = "each program of the merge tests uses only some of what they share"
)]
#![cfg_attr(
    not(target_os = "linux"),
    allow(unused_imports, reason = "the tests that use them need Linux")
)]

include!("merge/shared.rs");

#[path = "merge/refresh.rs"]
mod refresh;

#[path = "merge/waits.rs"]
mod waits;
