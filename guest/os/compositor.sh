#!/bin/sh
# Runs in the container that build.sh starts, once debian.sh has set up apt
# at the snapshot, and writes the compositor's layer to stdout as a tar: the
# compositor at /usr/lib/ap/compositor, and the directories above it.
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
chmod 755 /layer/usr /layer/usr/lib /layer/usr/lib/ap
tar -C /layer -c --sort=name --numeric-owner --owner=0 --group=0 \
  --mtime="@$SOURCE_DATE_EPOCH" .
