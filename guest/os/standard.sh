#!/bin/sh
# Installs the toolchains that Debian doesn't ship into the root given as $1,
# for the standard tier. debian.sh runs it in the build container, with
# SOURCE_DATE_EPOCH set, once the root has its Debian packages.
#
# Each download is checked against the SHA-256 pinned here, or in rust.sh
# beside this script, or against digests that come from what is pinned:
# rustup checks each component against the channel's manifest, which rust.sh
# checks, uv checks Python against the digests built into uv, and vp checks
# its own packages against the lockfile that comes with it. The Node.js that
# vp installs must match the release that is checked here. Each is the
# publisher's download for the architecture that the container runs, at the
# same version for each.
#
# The notices of the crates in uv and rustup come from xtask, which is built
# from the Agent+ checkout at /src. It reads their source, and the crates that
# Cargo.lock there names, which Cargo checks against the digests in it.
#
# rustup, uv, and vp install where their own installers put them, in the home
# of `agent`, so that a run can install other versions. Go goes where its own
# instructions put it. A run finds them with this PATH:
#
#   /home/agent/.cargo/bin:/home/agent/.local/bin:
#   /home/agent/.local/share/vite-plus/bin:/usr/local/go/bin
set -eu

rustup_source_sha256=e830fb32300e2bb69068321e701a328a5ebbfe86ec468dbda82f4fc3f6d3f276
go=1.27.4
uv=0.13.9
uv_source_sha256=9ff3b8467058929c25c6be93805dd14f1ba7f35013edc8146643af0b015231c5
python=3.14.10
vp=1.7.0
node=26.13.1

root=$1
# The installers run here, with the home they will have in the guest, and the
# home is copied into the root at the end.
export HOME=/home/agent
# A fixed path, because vp keeps the path it was set up from.
work=/tmp/standard
mkdir "$work"
mkdir -p "$HOME"

# Runs a command in the Agent+ checkout, with the toolchain itself, because
# rustup's own `cargo` would also install the targets that a checkout names.
# What Cargo writes stays out of the home that the root gets.
in_checkout() (
  cd /src
  toolchain=$(echo "$HOME"/.rustup/toolchains/*)
  export PATH="$toolchain/bin:$PATH" CARGO_HOME=/cargo CARGO_TARGET_DIR=/target
  "$@"
)

# Puts the license files of $1, and the notices of the crates in it, where
# Debian has a package's copyright. They come from its source, at $2 and with
# the SHA-256 $3, because its download holds only programs. The rest are the
# features that its own release build turns on, so look there again when you pin
# another version. The standard library's notices are those of the Rust
# installed here, and the program can be built with another.
licenses() {
  program=$1
  source=$work/$1-source
  documents=$root/usr/share/doc/$1
  fetch "$2" "$3" "$1-source.tar.gz"
  shift 3
  mkdir "$source"
  mkdir -p "$documents"
  tar -xzf "$source.tar.gz" -C "$source" --strip-components=1
  install -m 644 "$source/LICENSE-APACHE" "$source/LICENSE-MIT" "$documents"
  in_checkout /target/debug/xtask notices "$source" "$program" "$@" \
    > "$documents/NOTICES"
  chmod 644 "$documents/NOTICES"
}

# Rust, and `fetch` and `machine`, which the rest uses.
# shellcheck source=SCRIPTDIR/rust.sh
. "$(dirname "$0")/rust.sh"

# What Go, and Node.js and vp, call the architecture, and the SHA-256 of each
# download for it.
case $machine in
  x86_64)
    go_arch=amd64
    node_arch=x64
    go_sha256=7226736c2339719cda28fbf3a54d71aa63bcefe376e98cef00034268dab24840
    uv_sha256=a7fbaff2b9a271d85c1bdb540941090fd1ce011797b4abeb48e4dcd39c2471d5
    vp_sha256=04c79b282ad65782cc47f19e57ccecc06f8f730b03747a4340b09031786da2da
    node_sha256=518674de2b621728a5e4486f5fb3b7d2900bb3cc4aa97969edaa463db99f9778
    ;;
  aarch64)
    go_arch=arm64
    node_arch=arm64
    go_sha256=3392582988a273a87ab5043ee1b2c9c17a2c3c00580bf9326c47a2e0aaaeac92
    uv_sha256=0797542018e541a9288855df555c8077eed06f7a47d206362030480e8ecc9f3d
    vp_sha256=bb90778b97ac14ddd39b29fa2b27b941f4536870da6101c1e081fd88b8031ae7
    node_sha256=80a330b35415382878df18d41afbd106ea89bfb3be0087d6608e289a14c5cc7d
    ;;
esac

# Not `cargo run`, which a worker's worktree gives a runner on the host.
apt-get -qq -y --no-install-recommends install gcc libc6-dev > /dev/null
in_checkout cargo build --quiet --locked --package xtask >&2
licenses rustup \
  "https://github.com/rust-lang/rustup/archive/refs/tags/$rustup.tar.gz" \
  "$rustup_source_sha256" --no-default-features \
  --features curl-backend,reqwest-native-tls,vendored-openssl,reqwest-rustls-tls

# Go.
fetch "https://go.dev/dl/go$go.linux-$go_arch.tar.gz" "$go_sha256" go.tar.gz
tar -xzf "$work/go.tar.gz" -C "$root/usr/local"

# uv, and Python as `python` and `python3`.
fetch "https://github.com/astral-sh/uv/releases/download/$uv/uv-$machine-unknown-linux-gnu.tar.gz" \
  "$uv_sha256" uv.tar.gz
mkdir -p "$HOME/.local/bin"
tar -xzf "$work/uv.tar.gz" -C "$HOME/.local/bin" --strip-components=1
"$HOME/.local/bin/uv" python install --quiet --default "$python" >&2
licenses uv \
  "https://github.com/astral-sh/uv/releases/download/$uv/source.tar.gz" \
  "$uv_source_sha256" --features self-update

# vp, with Node.js, and npm and pnpm through its shims.
fetch "https://registry.npmjs.org/@voidzero-dev/vite-plus-cli-linux-$node_arch-gnu/-/vite-plus-cli-linux-$node_arch-gnu-$vp.tgz" \
  "$vp_sha256" vp.tgz
tar -xzf "$work/vp.tgz" -C "$work"
CI=1 VP_NODE_MANAGER=yes VP_PM_MANAGER=yes VP_SETUP_NODE_VERSION=$node \
  VP_SELF_SETUP_SHELL=sh "$work/package/vp" > /dev/null
"$HOME/.local/share/vite-plus/bin/vp" env default "$node" > /dev/null
fetch "https://nodejs.org/dist/v$node/node-v$node-linux-$node_arch.tar.gz" \
  "$node_sha256" node.tar.gz
mkdir "$work/node"
tar -xzf "$work/node.tar.gz" -C "$work/node" --strip-components=1
installed=$HOME/.local/share/vite-plus/js_runtime/node/$node
list() { (cd "$1" && find . -printf '%p %y %m\n' | sort); }
if ! diff -r --no-dereference "$work/node" "$installed" > /dev/null ||
  [ "$(list "$work/node")" != "$(list "$installed")" ]; then
  echo "build.sh: the Node.js that vp installed isn't Node.js $node" >&2
  exit 1
fi
# pnpm keeps a copy of every package in its store, and two times of its own.
rm -rf "$HOME/.local/share/pnpm"
modules=$HOME/.local/share/vite-plus/$vp/node_modules
when=$(LC_ALL=C date -u -d "@$SOURCE_DATE_EPOCH" '+%a, %d %b %Y %H:%M:%S GMT')
sed -i "s/\"prunedAt\": \"[^\"]*\"/\"prunedAt\": \"$when\"/" \
  "$modules/.modules.yaml"
milliseconds=${SOURCE_DATE_EPOCH}000
sed -i "s/\"lastValidatedTimestamp\": [0-9]*/\"lastValidatedTimestamp\": $milliseconds/" \
  "$modules/.pnpm-workspace-state-v1.json"

# Caches stay out, because a run fills its own.
rm -rf "$HOME/.cache"
mkdir -p "$root/home"
cp -a "$HOME" "$root/home/"
rm -rf "$work"
