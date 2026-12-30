#!/bin/sh
set -eu

# Runs the `cargo install` commands that the README's Install section gives
# for this host, with this tree in place of GitHub, and boots a guest with the
# `ap` that they install. Cargo builds the commit that the tree is at.
#
# Cargo reads the configuration in each directory above `CARGO_HOME`. A user's
# isn't in this tree, so the new one is outside it, and no setting of the
# caller's can hide what the commands lack. On macOS, the commands run in a
# fresh copy of the tree at HEAD, so `.cargo/config.toml` and
# `rust-toolchain.toml` come only from the commit under test.

url=https://github.com/jgabor/agent-plus
tree=$(cd "$(dirname "$0")/.." && pwd)
host=$(uname -s)

case $host in
  Linux)
    # The command's lines, from the one fence that starts a `--git` install.
    if ! command=$(awk '
      /^```/ { fenced = !fenced; open = 0; next }
      !fenced && /^#/ { install = $0 == "### Install" }
      install && fenced && /^cargo install --git / { found++; open = 1 }
      open { print; open = /\\$/ }
      END { exit found != 1 }
    ' "$tree/README.md"); then
      echo "README.md's Install section doesn't have one Linux \`cargo install\` command" >&2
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
    ;;
  Darwin)
    # The three macOS commands, from the one fence that installs from a clone.
    if ! commands=$(awk '
      /^```/ {
        if (fenced && block != "" && block ~ /^cargo install --path /) {
          found++
          out = block
        }
        fenced = !fenced
        block = ""
        next
      }
      !fenced && /^#/ { install = $0 == "### Install" }
      install && fenced { block = block (block == "" ? "" : "\n") $0 }
      END {
        if (found != 1) exit 1
        print out
      }
    ' "$tree/README.md"); then
      echo "README.md's Install section doesn't have one macOS install block" >&2
      exit 1
    fi
    if ! printf '%s\n' "$commands" | awk '
      { line = line $0 }
      /\\$/ { sub(/\\$/, "", line); next }
      line != "" { cmd[++n] = line; line = "" }
      END {
        if (line != "") cmd[++n] = line
        if (n != 3) {
          print "the README'\''s macOS install block has " n " commands, not 3" > "/dev/stderr"
          exit 1
        }
        if (cmd[1] !~ /^cargo install / || cmd[1] !~ /--locked/ ||
            cmd[1] !~ /--target aarch64-unknown-linux-musl/) {
          print "the README'\''s first macOS command doesn'\''t install aarch64-unknown-linux-musl with --locked" > "/dev/stderr"
          exit 1
        }
        if (cmd[2] !~ /AP_GUEST=/ || cmd[2] !~ /cargo install / ||
            cmd[2] !~ /--locked/) {
          print "the README'\''s second macOS command doesn'\''t install ap with AP_GUEST and --locked" > "/dev/stderr"
          exit 1
        }
        if (cmd[3] !~ /^codesign / || cmd[3] !~ /crates\/ap\/ap\.entitlements/) {
          print "the README'\''s third macOS command doesn'\''t sign with crates/ap/ap.entitlements" > "/dev/stderr"
          exit 1
        }
      }
    '; then
      exit 1
    fi
    ;;
  *)
    echo "unsupported host: $host" >&2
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

case $host in
  Linux)
    cd "$tree"
    env -i \
      HOME="$work/home" \
      PATH="$PATH" \
      CARGO_HOME="$work/cargo" \
      CARGO_TARGET_DIR="$work/target" \
      RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
      tree="$tree" \
      sh -euc "${command%%"$url"*}\"file://\$tree\"${command#*"$url"}"
    ;;
  Darwin)
    mkdir "$work/tree"
    git -C "$tree" archive --format=tar HEAD -o "$work/tree.tar"
    tar -xf "$work/tree.tar" -C "$work/tree"
    rm -f "$work/tree.tar"
    cd "$work/tree"
    env -i \
      HOME="$work/home" \
      PATH="$PATH" \
      CARGO_HOME="$work/cargo" \
      CARGO_TARGET_DIR="$work/target" \
      RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
      sh -euc "$commands"
    ;;
esac

# The journey's steps that boot a guest, and that run a command in it.
cd "$work/steps"
for step in 03-boot 04-exec; do
  env -i HOME="$work/home" PATH="$work/cargo/bin:/usr/bin:/bin" \
    sh "$tree/harness/journey/$step.sh"
done
