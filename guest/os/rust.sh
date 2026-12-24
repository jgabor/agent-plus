# Installs Rust, with rustfmt and clippy, and none of its documentation, in
# $HOME. standard.sh and compositor.sh source it in the build container, which
# has curl, once they set HOME and `work`, a directory for downloads. It
# defines `fetch`, which standard.sh uses too.
#
# rustup fetches the channel's manifest from the mirror made here, and checks
# each component against it.
# shellcheck shell=sh disable=SC2154

rustup=1.29.3
rustup_sha256=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
rust=1.100.0
rust_manifest_sha256=3051e859570f64a8c5acb9d09e87425db52c7d97287c67e8f6d57d7d34ef9258

# Downloads $1 to $work/$3, and checks it against the SHA-256 $2.
fetch() {
  curl -fsSL --proto =https -o "$work/$3" "$1"
  if ! echo "$2  $work/$3" | sha256sum -c --status; then
    echo "build.sh: $1 doesn't match its SHA-256" >&2
    exit 1
  fi
}

fetch "https://static.rust-lang.org/rustup/archive/$rustup/x86_64-unknown-linux-gnu/rustup-init" \
  "$rustup_sha256" rustup-init
chmod +x "$work/rustup-init"
mirror=$work/rust
mkdir -p "$mirror/dist"
fetch "https://static.rust-lang.org/dist/channel-rust-$rust.toml" \
  "$rust_manifest_sha256" "rust/dist/channel-rust-$rust.toml"
(cd "$mirror/dist" && sha256sum "channel-rust-$rust.toml" > "channel-rust-$rust.toml.sha256")
grep -o "https://static.rust-lang.org/dist/[^\"]*-$rust-x86_64-unknown-linux-gnu.tar.xz" \
  "$mirror/dist/channel-rust-$rust.toml" |
  grep -E "/(cargo|clippy|rust-std|rustc|rustfmt)-$rust-" |
  while read -r url; do
    path=$mirror/${url#https://static.rust-lang.org/}
    mkdir -p "$(dirname "$path")"
    curl -fsSL --proto =https -o "$path" "$url"
  done
RUSTUP_DIST_SERVER=file://$mirror "$work/rustup-init" -y --quiet \
  --no-modify-path --profile minimal --component rustfmt,clippy --default-toolchain "$rust" >&2
