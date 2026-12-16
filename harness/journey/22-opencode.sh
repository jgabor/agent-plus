#!/bin/sh
set -eu

# Builds OpenCode with no credentials, lets `ap build` resolve, download, and
# lock it, then starts `opencode` interactively, checks where it runs, and has
# `opencode acp` in that run answer ACP's `initialize`. The journey keeps
# downloads in `$XDG_CACHE_HOME/ap` across steps, so the archive is downloaded
# once.
#
# The agent has a `MODEL`, because without one and without a sign-in, OpenCode
# uses a free model, and tries a turn that can't reach it again for an hour.
#
# By default it builds the version that `crates/t2/harnesses.lock` pins, and
# its lockfile's harness line has to be that pin's line. With `channel`,
# which is the nightly job's check, it builds `opencode:latest` instead.

HARNESS_HELPERS_ONLY=1
# shellcheck source=harness/journey/08-harnesses.sh
. "$(dirname "$0")/08-harnesses.sh"

# `build` writes its second argument after `AGENT`, so this line follows it.
model='
MODEL anthropic/claude-haiku-5-5'
case ${1-} in
  channel)
    build opencode "opencode:latest$model"
    ;;
  '')
    pin=$(pinned opencode)
    build opencode "opencode:$(echo "$pin" | cut -d' ' -f3)$model" "$pin"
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

# `opencode acp` ends with its input, so that stays open until the answer
# arrives.
: >opencode.acp
# The input side reads the output file that `opencode acp` writes, on purpose.
# shellcheck disable=SC2094
{
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}'
  tries=0
  while [ "$tries" -lt 600 ] && ! grep -q '"id":1' opencode.acp; do
    sleep 1
    tries=$((tries + 1))
  done
} | timeout -k 10 620 ap exec "$run" opencode acp >opencode.acp 2>opencode.err ||
  true
if ! grep '"id":1' opencode.acp | grep -q '"protocolVersion":1[,}]'; then
  echo "opencode acp didn't answer initialize with protocol version 1:" >&2
  cat opencode.acp opencode.err >&2
  exit 1
fi
timeout -k 5 30 ap stop "$run"

# The step also says that a session reaches OpenCode, which the nightly job
# doesn't check. Nothing checks it yet, so the step can't pass.
if [ "${1-}" != channel ]; then
  echo "no check opens a session of opencode through ap acp yet" >&2
  exit 1
fi
