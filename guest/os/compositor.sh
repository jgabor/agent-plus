#!/bin/sh
# Runs in the container that build.sh starts, once debian.sh has set up apt
# at the snapshot, and writes the compositor's layer to stdout as a tar: the
# compositor at /usr/lib/ap/compositor, its license and the notices of what is
# in it at /usr/share/doc/ap-compositor, and the directories above them.
#
# It builds the compositor from the Agent+ checkout at /src, which it only
# reads, with the Rust toolchain that rust.sh, beside this script, installs
# here and in the standard tier. It links the libxkbcommon of the same
# snapshot, which the desktop tier holds. Every path the build sees is the
# same on every machine, so two builds give the same binary.
set -eu

apt-get -qq -y --no-install-recommends \
  install ca-certificates curl gcc libc6-dev libxkbcommon-dev > /dev/null

export HOME=/home/agent
work=/tmp/compositor
mkdir -p "$HOME" "$work"
# shellcheck source=SCRIPTDIR/rust.sh
. "$(dirname "$0")/rust.sh"

# The toolchain itself, because rustup's own `cargo` would also install the
# targets that the checkout's rust-toolchain.toml names.
toolchain=$(echo "$HOME"/.rustup/toolchains/*)
export PATH="$toolchain/bin:$PATH" CARGO_HOME=/cargo CARGO_TARGET_DIR=/target
cd /src
cargo build --quiet --locked --release --package compositor --bin compositor >&2

mkdir -p /layer/usr/lib/ap
install -m 755 /target/release/compositor /layer/usr/lib/ap/compositor
# A merge builds the layer from its own commit with the newest scripts, and a
# commit from before xtask had `notices` can't write them.
if grep -q '"notices"' xtask/src/main.rs; then
  documents=/layer/usr/share/doc/ap-compositor
  mkdir -p "$documents"
  install -m 644 LICENSE "$documents/LICENSE"
  # Not `cargo run`, which a worker's worktree gives a runner on the host.
  cargo build --quiet --locked --package xtask >&2
  /target/debug/xtask notices > "$documents/NOTICES"
  chmod 644 "$documents/NOTICES"
fi
find /layer -type d -exec chmod 755 {} +
tar -C /layer -c --sort=name --numeric-owner --owner=0 --group=0 \
  --mtime="@$SOURCE_DATE_EPOCH" .
