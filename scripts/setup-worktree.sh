#!/bin/sh
# Set up a new worktree: link the gitignored notes/ from the main checkout,
# and on Linux, have Cargo refuse a build that `cargo xtask` didn't start.
# T3 Code runs this through t3.json, `cargo xtask claim` runs it too, and it
# also works by hand. It is safe to repeat.
set -eu

here=$(cd "$(dirname "$0")/.." && pwd -P)
common=$(git -C "$here" rev-parse --path-format=absolute --git-common-dir)
root=$(dirname "$common")
if [ "$root" = "$here" ]; then
  exit 0
fi

if [ -d "$root/notes" ] && [ ! -e "$here/notes" ] && [ ! -L "$here/notes" ]; then
  ln -s "$root/notes" "$here/notes"
fi

# .cargo/config.toml includes this file, which git ignores. The path is
# absolute, because `cargo mutants` builds in a copy of the tree, whose scripts
# can lack the permission to run. The runner is a list, because Cargo splits a
# string at its spaces.
if [ "$(uname)" = Linux ]; then
  cat > "$here/.cargo/worktree.toml" << END
[build]
rustc-wrapper = "$here/scripts/worktree-cargo.sh"

[target.'cfg(target_os = "linux")']
runner = ["$here/scripts/worktree-cargo.sh"]
END
fi
