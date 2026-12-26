#!/bin/sh
# Installs `ap` in ~/.local/bin, from the release that this script is part of.
#
# It downloads one archive, and changes nothing until the archive's SHA-256 is
# the one below. It asks for no password, and edits no other file of yours.
set -eu

# `cargo xtask dist` writes these for each release.
tag=
version=
linux=
macos=

releases=https://github.com/jgabor/agent-plus/releases

fail() {
  echo "install.sh: $1" >&2
  exit 1
}

# The last line runs this, so a script that was cut short installs nothing.
main() {
  host=$(uname -sm)
  # In a shell under Rosetta, `uname` names an Intel processor.
  if [ "$host" = "Darwin x86_64" ] &&
    [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ]; then
    host="Darwin arm64"
  fi
  if [ "$host" = "Darwin arm64" ]; then
    host="$host $(sw_vers -productVersion)"
  fi
  case $host in
    "Linux x86_64") target=x86_64-unknown-linux-musl sum=$linux ;;
    "Darwin arm64 "1[5-9]* | "Darwin arm64 "[2-9]*)
      target=aarch64-apple-darwin sum=$macos
      ;;
    *) fail "\`ap\` runs on Linux x86_64, and on macOS 15 or newer on Apple \
Silicon, and this is $host" ;;
  esac
  [ -n "$sum" ] || fail "this copy has no archive for $target. Get the one at \
$releases/latest/download/install.sh"

  name=ap-$version-$target
  bin=$HOME/.local/bin
  new=$bin/.ap.$$
  [ ! -d "$bin/ap" ] || fail "nothing was installed, because $bin/ap is a \
directory"
  work=$(mktemp -d)
  trap 'rm -rf "$work" "$new"' EXIT
  trap 'exit 1' HUP INT PIPE TERM

  echo "Downloading ap $version for $target"
  curl -fsSL -o "$work/archive" "$releases/download/$tag/$name.tar.gz" ||
    fail "nothing was installed, because the download failed"
  if command -v sha256sum >/dev/null; then
    got=$(sha256sum <"$work/archive")
  else
    got=$(shasum -a 256 <"$work/archive")
  fi
  got=${got%% *}
  [ "$got" = "$sum" ] || fail "nothing was installed, because the archive's \
SHA-256 is $got, and not $sum"

  # A move within one directory replaces an older `ap` whole, or not at all.
  mkdir -p "$bin"
  tar -xzOf "$work/archive" "$name/ap" >"$new"
  chmod 755 "$new"
  mv -f "$new" "$bin/ap"
  echo "Installed ap $version in $bin/ap"

  case :$PATH: in
    *":$bin:"*) ;;
    *)
      echo
      echo "$bin isn't on your PATH."
      echo "Add this line to your shell's startup file, such as ~/.bashrc"
      echo "or ~/.zshrc, and open a new terminal:"
      echo
      echo "  export PATH=\"\$HOME/.local/bin:\$PATH\""
      ;;
  esac
}

main
