#!/bin/sh
# Builds the minimal and standard OS layers, and the two layers of the
# desktop tier, Debian's and the compositor's, from Debian 13 at one
# snapshot.debian.org timestamp, and prints the SHA-256 of each image. Its
# first argument is the guest's architecture, `x86_64` or `arm64`, and x86_64
# without one. arm64 has no compositor's layer yet. Run it through `cargo
# xtask run`, on a host of that architecture, because it runs the guest's own
# programs.
#
# `build.sh x86_64 compositor` builds only the compositor's layer, which needs
# none of the others. Each of the others holds what differs from the one below
# it, so they are built together.
#
# Debian's tools run in a container, so nothing is installed on this machine,
# and our EROFS writer makes the image, so no C tool does. The container
# reads this checkout at /src, where the compositor is built from.
set -eu

snapshot=20261110T000000Z
# debian:trixie, which runs debian.sh.
image=debian@sha256:9c6e381421d0f48d1b8133e573f33c185ee16cbf505eda9c4a8a4791b25ea8a6
releases="0584fba32e13e0ab8285fb16c27adea1ec03a73669c18702821094fd6ca86675 debian trixie
f2295bafcea87b568e471c54ae551232b84c37f0e6f2e300801e1703b1595ed8 debian trixie-updates
8cfb86ff1190b904539e1c8c2069e9b373ec8add28f59cdab7f4839edb0cb5b6 debian-security trixie-security"

here=$(cd "$(dirname "$0")" && pwd -P)
out=$here/../../target/guest-os
arch=${1-x86_64}
only=${2-}
case $arch in
  x86_64) platform=linux/amd64 ;;
  arm64)
    platform=linux/arm64
    out=$out/arm64
    ;;
  *)
    echo "build.sh: no OS layers for $arch, only x86_64 and arm64" >&2
    exit 2
    ;;
esac
case $arch/$only in
  x86_64/ | arm64/ | x86_64/compositor) ;;
  *)
    echo "build.sh: can't build $only alone for $arch, only compositor for x86_64" >&2
    exit 2
    ;;
esac
mkdir -p "$out"

# Every time in the root is clamped to the snapshot's.
epoch=$(echo "$snapshot" | sed -E 's/(....)(..)(..)T(..)(..)(..)Z/\1-\2-\3 \4:\5:\6Z/')
epoch=$(date -u -d "$epoch" +%s)

# Builds the root of the tier $1 into $out/$1. The tar comes back on stdout,
# so the container writes nothing here. The image names several platforms,
# and the root is for the one picked here. An empty RUSTC_WRAPPER leaves out
# the one that a worker's worktree sets, whose path isn't in the container.
root() {
  docker run --rm -i --platform "$platform" --env SOURCE_DATE_EPOCH="$epoch" \
    --env DEBIAN_FRONTEND=noninteractive --env RUSTC_WRAPPER= \
    --volume "$here:/os:ro" --volume "$here/../..:/src:ro" "$image" \
    sh /os/debian.sh "$1" "$snapshot" "$releases" > "$out/$1.tar.part"
  mv "$out/$1.tar.part" "$out/$1.tar"
  # Always a fresh tree, so that nothing from an earlier build reaches this
  # one. The guest mounts a devtmpfs on /dev, so its device nodes stay out.
  if [ -d "$out/$1" ]; then
    chmod -R u+w "$out/$1"
    rm -rf "${out:?}/${1:?}"
  fi
  mkdir "$out/$1"
  tar -xpf "$out/$1.tar" -C "$out/$1" --exclude='./dev/*'
}

# Writes the image of the tier $1, which holds only what differs from the
# last of the tiers $2, if any are named, and checks it with the tests $3. The
# tests read it above the images of the tiers $2, lowest first. Any more
# arguments go to mkerofs. Each test holds the whole layer in memory, so they
# take turns.
image() {
  tier=$1 lower=$2 test=$3
  shift 3
  rm -f "$out/$tier.erofs"
  cargo run --quiet --release -p erofs --bin mkerofs -- \
    ${lower:+--lower "$out/${lower##* }"} "$@" "$out/$tier" "$out/$tier.erofs.part"
  images=
  for below in $lower; do
    images=$images${images:+:}$out/$below.erofs
  done
  # $test holds zero or more space-separated test names; POSIX sh has no arrays.
  # shellcheck disable=SC2086
  AP_OS_TREE=$out/$tier AP_OS_IMAGE=$out/$tier.erofs.part AP_OS_LOWER=$images \
    AP_OS_ARCH=$arch \
    cargo test --quiet --release -p erofs --test round_trip -- \
    --ignored --test-threads 1 --exact the_os_layer_holds_its_tree $test \
    > /dev/null
  mv "$out/$tier.erofs.part" "$out/$tier.erofs"
}

# Each package and its version.
packages() {
  awk '/^Package:/ { name = $2 } /^Version:/ { print name, $2 }' \
    "$out/$1/var/lib/dpkg/status"
}

# The compositor's layer holds only the compositor, and goes above the
# desktop tier's Debian layer, which holds the libraries it links.
compositor() {
  root compositor
  image compositor "" the_compositor_layer_holds_only_the_compositor
}

if [ "$only" = compositor ]; then
  compositor
  sha256sum "$out/compositor.erofs"
  exit
fi

root minimal
image minimal "" the_os_layer_holds_programs_of_its_architecture
packages minimal > "$out/packages.txt"

# The standard layer holds what differs from minimal. Everything in the home
# of `agent` is its own, as in the layers that `ap build` writes.
root standard
image standard minimal \
  "the_os_layer_holds_programs_of_its_architecture the_standard_layer_holds_each_toolchain the_standard_layer_gives_agent_its_home" \
  --owner home/agent=1000:1000
packages standard | grep -vxFf "$out/packages.txt" \
  > "$out/standard-packages.txt"

# The desktop tier's Debian layer holds what differs from standard.
root desktop
image desktop "minimal standard" \
  "the_os_layer_holds_programs_of_its_architecture the_desktop_layer_holds_chromium_xwayland_keymaps_and_fonts" \
  --owner home/agent=1000:1000
packages desktop | grep -vxFf "$out/packages.txt" |
  grep -vxFf "$out/standard-packages.txt" > "$out/desktop-packages.txt"

set -- "$out/minimal.erofs" "$out/standard.erofs" "$out/desktop.erofs"
if [ "$arch" = x86_64 ]; then
  compositor
  set -- "$@" "$out/compositor.erofs"
fi
sha256sum "$@"
