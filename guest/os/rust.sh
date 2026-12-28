# Installs Rust, with rustfmt and clippy, and none of its documentation, in
# $HOME. standard.sh and compositor.sh source it in the build container, which
# has curl, once they set HOME and `work`, a directory for downloads. It
# defines `fetch`, `rustup`, and `machine`, which standard.sh uses too. The
# toolchain is the one for the architecture that the container runs.
#
# rustup fetches the channel's manifest from the mirror made here, and checks
# each component against it.
# shellcheck shell=sh disable=SC2154

rustup=1.29.3
machine=$(uname -m)
case $machine in
  x86_64)
    rustup_sha256=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
    ;;
  aarch64)
    rustup_sha256=9f608c142e0e38a78957d0661ba1dfaf0b6fb37184cfaa4b9a0aa57af6184282
    ;;
  *)
    echo "build.sh: no toolchains for $machine, only x86_64 and aarch64" >&2
    exit 1
    ;;
esac
rust=1.100.0
rust_manifest_sha256=3051e859570f64a8c5acb9d09e87425db52c7d97287c67e8f6d57d7d34ef9258

# Downloads $1 to $2. After a 5xx answer or a lost connection it asks again, up
# to 7 times in all over 5 minutes, because raw.githubusercontent.com has
# answered a build with 503 for more than half a minute. A 4xx fails at once.
# curl's own --retry leaves out a connection lost in the middle of a file, and
# with --retry-all-errors it also asks again after a 404.
download() {
  for delay in 5 10 20 40 80 160 0; do
    status=0
    answer=$(curl -fsSL --proto =https -w '%{http_code}' -o "$2" "$1") ||
      status=$?
    case $status/$answer in
      0/* | 22/4*) return "$status" ;;
    esac
    sleep "$delay"
  done
  return "$status"
}

# Downloads $1 to $work/$3, and checks it against the SHA-256 $2.
fetch() {
  download "$1" "$work/$3"
  if ! echo "$2  $work/$3" | sha256sum -c --status; then
    echo "build.sh: $1 doesn't match its SHA-256" >&2
    exit 1
  fi
}

fetch "https://static.rust-lang.org/rustup/archive/$rustup/$machine-unknown-linux-gnu/rustup-init" \
  "$rustup_sha256" rustup-init
chmod +x "$work/rustup-init"
mirror=$work/rust
mkdir -p "$mirror/dist"
fetch "https://static.rust-lang.org/dist/channel-rust-$rust.toml" \
  "$rust_manifest_sha256" "rust/dist/channel-rust-$rust.toml"
(cd "$mirror/dist" && sha256sum "channel-rust-$rust.toml" > "channel-rust-$rust.toml.sha256")
grep -o "https://static.rust-lang.org/dist/[^\"]*-$rust-$machine-unknown-linux-gnu.tar.xz" \
  "$mirror/dist/channel-rust-$rust.toml" |
  grep -E "/(cargo|clippy|rust-std|rustc|rustfmt)-$rust-" |
  while read -r url; do
    path=$mirror/${url#https://static.rust-lang.org/}
    mkdir -p "$(dirname "$path")"
    download "$url" "$path"
  done
RUSTUP_DIST_SERVER=file://$mirror "$work/rustup-init" -y --quiet \
  --no-modify-path --profile minimal --component rustfmt,clippy --default-toolchain "$rust" >&2
