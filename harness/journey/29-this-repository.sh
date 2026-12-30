#!/bin/sh
set -eu

# Runs real Claude Code headless on Haiku on this repository, as you would on
# a Rust project of yours. The agent's share is a clone of the commit that the
# journey tests, with one bug planted in the `agentfile` package, so that a
# test fails. The prompt asks for a `cargo test` in the guest, with the Rust
# of `OS standard`, and for a fix. Your clone must stay as it was until `ap
# apply`, and the host's `cargo test` must pass on the branch that it makes.
# The journey gives this step the path of a toolchain's cargo as `CARGO`.

# shellcheck source=harness/journey/paid.sh
. "$(dirname "$0")/paid.sh"

if [ -z "${CARGO:-}" ]; then
  echo "CARGO is empty, so the step can't run cargo test on the host" >&2
  exit 1
fi

# The clone has the history of the one commit, and no other branch.
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
mkdir -p repo/share
git -C repo/share init -q -b main
git -C repo/share fetch -q "$root" HEAD
git -C repo/share reset -q --hard FETCH_HEAD

# The bug: `ap fmt` leaves an instruction's name in the case that you wrote.
source=crates/agentfile/src/format.rs
right='word.to_ascii_uppercase()'
wrong='word.to_string()'
broken=instruction_names_become_uppercase
if [ "$(grep -cF "$right" "repo/share/$source")" != 1 ]; then
  echo "$source no longer has one line with $right, so this step can't plant" \
    "its bug there. Give the step another bug" >&2
  exit 1
fi
sed "s/$right/$wrong/" "repo/share/$source" >planted.rs
cat planted.rs >"repo/share/$source"

# `MODE edit` asks before a command such as `cargo test`, which a headless run
# can't do, so the project's own settings allow it, as yours can.
mkdir -p repo/share/.claude
echo '{"permissions": {"allow": ["Bash(cargo test:*)"]}}' \
  >repo/share/.claude/settings.json
git -C repo/share add .
git -C repo/share commit -qm "Plant a bug"

# Runs the tests of `agentfile` in a clone beside yours on the host, at the
# commit `$1` of yours, with cargo's arguments after it. The code is the
# agent's, so it doesn't get the key. `XTASK_STARTED` tells the guard of a
# worker's worktree, which this clone is in, that `xtask` started the build.
host_test() {
  commit=$1
  shift
  git -C check fetch -q ../repo/share "$commit" &&
    git -C check reset -q --hard FETCH_HEAD &&
    (
      unset ANTHROPIC_API_KEY
      cd check
      PATH="${CARGO%/*}:$PATH" XTASK_STARTED=1 \
        timeout -k 10 300 cargo test --locked -p agentfile "$@"
    ) >check.out 2>&1
}

# The bug has to break its test before a model is asked to fix it.
git init -q -b main check
if host_test main --test fmt ||
  ! grep -qx "test $broken \.\.\. FAILED" check.out; then
  fail "the planted bug doesn't make $broken fail. Give the step another bug" \
    check.out
fi

# The rules allow only crates.io, for the one crate that the tests of
# `agentfile` add. `RUSTUP_TOOLCHAIN` names this repository's Rust, which `OS
# standard` comes with, so rustup doesn't fetch the other targets in
# `rust-toolchain.toml`. Claude Code stops a command after 2 minutes unless it
# is told to wait.
rust=$(sed -n 's/^channel = "\(.*\)"$/\1/p' repo/share/rust-toolchain.toml)
cat >repo/Agentfile <<EOF
AGENT claude
OS standard
MODEL claude-haiku-5-5
MODE edit
AUTH key
ENV RUSTUP_TOOLCHAIN $rust
ENV BASH_DEFAULT_TIMEOUT_MS 600000
NETWORK -
NETWORK +index.crates.io
NETWORK +static.crates.io
SHARE ./share
EOF
cat >grants <<'EOF'
AGENT claude
AUTH key
NETWORK -
NETWORK +index.crates.io
NETWORK +static.crates.io
POLICY -
EOF
build

prompt 900 "Run cargo test -p agentfile. One of its tests fails, because of a \
bug in the code. Fix the code, not the test, and run cargo test -p agentfile \
again to see it pass. Run no other cargo command, and don't run git."

diff_run
sed -n 's|^diff --git a/.* b/||p' repo.diff | LC_ALL=C sort >changed
if [ ! -s changed ] || grep -qv '^crates/agentfile/src/' changed; then
  fail "ap diff doesn't show changes under crates/agentfile/src/ only" repo.diff
fi

apply_run
# `ap diff` shows a symlink, a binary file, or a mode in a line of its own, so
# `git` is the oracle for which files changed.
git -C repo/share diff --name-only --no-renames "$start" "$branch" >unsorted
LC_ALL=C sort unsorted >applied
if ! cmp -s changed applied; then
  fail "$branch changes other files than ap diff's text changes" applied \
    repo.diff
fi
if ! host_test "$branch"; then
  fail "cargo test -p agentfile fails on $branch" repo.diff check.out
fi
holds_no_key
