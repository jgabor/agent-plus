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
# The grants name the provider in it, which `build` reads from `provider`.
provider=anthropic
model="
MODEL $provider/claude-haiku-5-5"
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

# The first OpenCode of a run creates its database. Of two that start at once,
# both try to, and one exits, so `opencode acp` waits for the first screen.
tries=0
until grep -aq 'Ask anything' opencode.screen; do
  if [ "$tries" -ge 300 ] || ! kill -0 "${holders##* }" 2>/dev/null; then
    echo "opencode didn't show its first screen within $tries seconds:" >&2
    cat opencode.screen >&2
    exit 1
  fi
  sleep 1
  tries=$((tries + 1))
done

# `opencode acp` ends with its input, so that stays open until the answer
# arrives, or until it ends without one.
: >opencode.acp
mkfifo opencode.in
timeout -k 10 300 ap exec "$run" opencode acp <opencode.in >opencode.acp \
  2>opencode.err &
acp=$!
holders="$holders $acp"
exec 5>opencode.in
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}' \
  >&5
while kill -0 "$acp" 2>/dev/null && ! grep -q '"id":1' opencode.acp; do
  sleep 1
done
exec 5>&-
wait "$acp" || true
if ! grep '"id":1' opencode.acp | grep -q '"protocolVersion":1[,}]'; then
  echo "opencode acp didn't answer initialize with protocol version 1:" >&2
  cat opencode.acp opencode.err >&2
  exit 1
fi
timeout -k 5 30 ap stop "$run"

# Open a session through `ap acp` with no credentials and send a prompt.
# With free models disabled and no credentials for any provider, `opencode acp`
# refuses `session/new` with `CatalogNotReady`, which the adapter treats as
# `auth_required`, so `session/prompt` answers with the not-signed-in error
# naming `ap run opencode -p ""`. Nightly `channel` runs without `fake-client`
# on PATH, so this check runs in the journey step.
if [ "${1-}" != channel ]; then
  acp_signed_out opencode
fi
