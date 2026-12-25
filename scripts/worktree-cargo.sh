#!/bin/bash
# Cargo starts each compiler, and each program that it built, through this in a
# worker's worktree, as setup-worktree.sh has it do. Under `cargo xtask`, which
# takes a place or the activity lock for what it builds, this runs them.
# Otherwise it refuses, so that no build or test runs uncounted.
#
# It can't wait for a place instead, because it ends with each compiler, and a
# place is held for Cargo's whole run. It needs bash, because dash drops a
# variable whose name has a hyphen, such as CARGO_BIN_EXE_fake-harness.
set -eu

# Everything that xtask starts inherits this.
if [ "${1##*/}" = xtask ]; then
  export XTASK_STARTED=1
fi
if [ -n "${XTASK_STARTED-}" ]; then
  exec "$@"
fi

# Cargo can join the runners of two nested worktrees, and then it starts one
# guard through the other. The last one sees the program, so it decides.
if [ "${1##*/}" = worktree-cargo.sh ]; then
  exec "$@"
fi

# What Cargo asks the compiler before it builds anything, and the build of
# xtask itself, which comes before xtask can take a lock.
case "$* " in
  *" -vV " | *" - --crate-name ___ "*) exec "$@" ;;
esac
if [ "${2-} ${3-}" = "--crate-name xtask" ]; then
  case "$* " in
    *" --test "*) ;;
    *" --emit=dep-info,link "*) exec "$@" ;;
  esac
fi

echo "error: a build or a test in this worktree has to take a place, so start it with \`cargo xtask run\`, as in \`cargo xtask run cargo test\`. To test a pushed commit without a place, use \`cargo xtask run --sandbox\`" >&2
exit 1
