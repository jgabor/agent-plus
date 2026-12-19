#!/bin/sh
set -eu

# Builds Antigravity with no credentials, lets `ap build` resolve, download,
# and lock it, then starts `agy` interactively and checks what it reports
# before sign-in. The journey keeps downloads in `$XDG_CACHE_HOME/ap` across
# steps, so the archive is downloaded once.
#
# By default it builds the version that `crates/t2/harnesses.lock` pins, and
# its lockfile's harness line has to be that pin's line. With `channel`,
# which is the nightly job's check, it builds `antigravity:latest` instead.

HARNESS_HELPERS_ONLY=1
# shellcheck source=harness/journey/08-harnesses.sh
. "$(dirname "$0")/08-harnesses.sh"

case ${1-} in
  channel)
    build antigravity antigravity:latest
    ;;
  '')
    pin=$(pinned antigravity)
    build antigravity "antigravity:$(echo "$pin" | cut -d' ' -f3)" "$pin"
    ;;
  *)
    echo "usage: $0 [channel]" >&2
    exit 2
    ;;
esac

# Start `agy` in a terminal with no credentials. It waits at its sign-in
# screen, which keeps the run open for `ap exec`.
start antigravity
in_home "$run"

# Verify `agy acp` answers `initialize` with protocol version 1 and lists
# `gemini-api-key` as a sign-in method.
: >antigravity.rpc
# The input side reads the output file the ACP server writes, on purpose.
# shellcheck disable=SC2094
{
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientInfo":{"name":"journey","version":"0"}}}'
  tries=0
  while [ "$tries" -lt 60 ] && ! grep -q '"id":1' antigravity.rpc; do
    sleep 1
    tries=$((tries + 1))
  done
} | timeout -k 10 90 ap exec "$run" agy acp >antigravity.rpc 2>antigravity.err ||
  true
if ! grep '"id":1' antigravity.rpc | grep -q '"result"'; then
  echo "agy acp gave no initialize result:" >&2
  cat antigravity.rpc antigravity.err >&2
  exit 1
fi
says antigravity.rpc '"protocolVersion":1'
says antigravity.rpc '"id":"gemini-api-key"'
timeout -k 5 30 ap stop "$run"

# Open a session through `ap acp` with no credentials and send a prompt.
# `agy acp` refuses `session/new` with `AUTH_REQUIRED`, so `session/prompt`
# answers with the not-signed-in error naming `ap run antigravity -p ""`.
# Nightly `channel` runs without `fake-client` on PATH, so this check runs in
# the journey step.
if [ "${1-}" != channel ]; then
  acp_signed_out antigravity
fi
