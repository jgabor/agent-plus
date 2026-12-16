#!/bin/sh
set -eu

# Builds OpenCode with no credentials, lets `ap build` resolve, download, and
# lock it, then starts `opencode` interactively and checks where it runs. The
# journey keeps downloads in `$XDG_CACHE_HOME/ap` across steps, so the archive
# is downloaded once.
#
# By default it builds the version that `crates/t2/harnesses.lock` pins, and
# its lockfile's harness line has to be that pin's line. With `channel`,
# which is the nightly job's check, it builds `opencode:latest` instead.

HARNESS_HELPERS_ONLY=1
# shellcheck source=harness/journey/08-harnesses.sh
. "$(dirname "$0")/08-harnesses.sh"

case ${1-} in
  channel)
    build opencode opencode:latest
    ;;
  '')
    pin=$(pinned opencode)
    build opencode "opencode:$(echo "$pin" | cut -d' ' -f3)" "$pin"
    ;;
  *)
    echo "usage: $0 [channel]" >&2
    exit 2
    ;;
esac

# Start `opencode` in a terminal with no credentials. It waits at its first
# screen, which keeps the run open for `ap exec`.
start opencode
in_home "$run"
timeout -k 5 30 ap stop "$run"

# The step also says that a session reaches OpenCode, which the nightly job
# doesn't check. Nothing checks it yet, so the step can't pass.
if [ "${1-}" != channel ]; then
  echo "no check opens a session of opencode through ap acp yet" >&2
  exit 1
fi
