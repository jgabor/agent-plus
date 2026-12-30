#!/bin/sh
set -eu

# Runs the `cargo install` command that the README's Install section gives,
# with this tree in place of the repository's URL, and boots a guest with the
# `ap` that it installs. Cargo builds the commit that the tree is at.
#
# Cargo reads the configuration in each directory above `CARGO_HOME`. A user's
# isn't in this tree, so the new one is outside it, and no setting of the
# tree's or the caller's can hide what the command lacks. rustup still takes
# the toolchain from the tree, which has the target.

url=https://github.com/jgabor/agent-plus
tree=$(cd "$(dirname "$0")/.." && pwd)

# The command's lines, from the one fence that starts one.
if ! command=$(awk '
  /^```/ { fenced = !fenced; open = 0; next }
  !fenced && /^#/ { install = $0 == "### Install" }
  install && fenced && /^cargo install / { found++; open = 1 }
  open { print; open = /\\$/ }
  END { exit found != 1 }
' "$tree/README.md"); then
  echo "README.md's Install section doesn't have one \`cargo install\` command" >&2
  exit 1
fi
case $command in
  *" --git $url "*) ;;
  *)
    echo "the README's command doesn't install from $url: $command" >&2
    exit 1
    ;;
esac
case $command in
  *" --locked "*) ;;
  *)
    echo "the README's command doesn't have --locked: $command" >&2
    exit 1
    ;;
esac

# A killed run can't delete its directory, with all that Cargo built there, so
# its name has the run's process ID, and the next run deletes it. A test, whose
# Cargo is a fake, gives a directory of its own in place of `/tmp`.
scratch=$(cd "${1:-/tmp}" && pwd)
for left in "$scratch"/cargo-install.[0-9]*.*; do
  pid=${left#"$scratch"/cargo-install.}
  pid=${pid%%.*}
  case $pid in *[!0-9]*) continue ;; esac
  kill -0 "$pid" 2>/dev/null || rm -rf "$left" || :
done

work=$(mktemp -d "$scratch/cargo-install.$$.XXXXXX")
trap 'rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM
mkdir "$work/home" "$work/steps"

cd "$tree"
env -i \
  HOME="$work/home" \
  PATH="$PATH" \
  CARGO_HOME="$work/cargo" \
  CARGO_TARGET_DIR="$work/target" \
  RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
  tree="$tree" \
  sh -euc "${command%%"$url"*}\"file://\$tree\"${command#*"$url"}"

# The journey's steps that boot a guest, and that run a command in it.
cd "$work/steps"
for step in 03-boot 04-exec; do
  env -i HOME="$work/home" PATH="$work/cargo/bin:/usr/bin:/bin" \
    sh "$tree/harness/journey/$step.sh"
done
