#!/bin/sh
set -eu

# Builds Claude Code and Codex with no credentials, lets `ap build` resolve,
# download, and lock each harness, then reads what each one reports before
# sign-in. The journey keeps downloads in `$XDG_CACHE_HOME/ap` across steps,
# so each harness is downloaded once.
#
# Each harness is built at the version that `crates/t2/harnesses.lock` pins,
# and its lockfile's harness line has to be that pin's line. With
# `channel`, which is the nightly job's check, each comes from its channel
# instead, `claude:stable` and `codex:latest`, and its lockfile is what that
# channel gave.
#
# `ap build` asks GitHub's API for a pin's release, which GitHub limits by
# address. When the API refuses a pin, the build says so and starts from the
# pin's line instead. A channel has no line to start from, so the nightly job
# still fails unless `ap build` resolves every harness.

pins="$(dirname "$0")/../../crates/t2/harnesses.lock"

# Prints the line that pins the harness `$1`.
pinned() {
  if ! grep "^HARNESS $1 " "$pins"; then
    echo "$pins pins no $1" >&2
    exit 1
  fi
}

# Builds the agent `$1`, and writes what the build says to `$1.build`.
attempt() {
  ap build --approve="$1.grants" "$1" </dev/null >/dev/null 2>"$1.build"
}

# Whether that build failed because GitHub's API refused to say what the agent
# `$1` pins. Past its limit, the API answers with status 403 or 429. Claude
# Code isn't published there.
refused() {
  [ "$1" != claude ] &&
    grep -Eq "resolving \`AGENT $1:[^\`]*\`: the server sent status (403|429)\$" \
      "$1.build"
}

# Builds the agent `$1` with its pin's line `$2` as its lockfile, so that the
# build doesn't ask GitHub's API, and says what that leaves unchecked.
from_pin() {
  echo "note: GitHub's API refused this address, as it does past its limit," \
    "so $1 is built from its pin, and how ap resolves it isn't checked here:" >&2
  cat "$1.build" >&2
  echo "$2" >"$1/Agentfile.lock"
  attempt "$1"
}

# Builds the agent `$1` from the harness and channel or version `$2`, and
# fails unless the lockfile pins that harness by an exact version and a
# digest, which for Codex the digests of the code-mode host and of
# bubblewrap, each or `-`, follow. When a third argument is given, the
# lockfile's harness line has to be that line, which is also the lockfile that
# the build starts from if GitHub's API refuses it. Each agent is named for its
# harness, which its grants name under `NETWORK -`, with `provider` after it
# when a script that sources this one sets that. More lines of the Agentfile
# can follow the version in `$2`, and the grants have each of them that asks
# for a key, a host, or a secret.
build() {
  mkdir -p "$1"
  printf 'AGENT %s\nOS minimal\nNETWORK -\n' "$2" >"$1/Agentfile"
  {
    echo "AGENT $1${provider:+ $provider}"
    grep -E '^(AUTH key$|NETWORK |SECRET )' "$1/Agentfile"
    echo 'POLICY -'
  } >"$1.grants"
  if ! attempt "$1" &&
    { [ $# -lt 3 ] || ! refused "$1" || ! from_pin "$1" "$3"; }; then
    echo "ap build $1 failed for AGENT $2:" >&2
    cat "$1.build" >&2
    exit 1
  fi
  if [ ! -f "$1/Agentfile.lock" ]; then
    echo "ap build didn't download $2 or write $1/Agentfile.lock" >&2
    exit 1
  fi
  case $1 in
    codex) files='[0-9a-f]{64} ([0-9a-f]{64}|-) ([0-9a-f]{64}|-)' ;;
    *) files='[0-9a-f]{64}' ;;
  esac
  if ! grep -Eq "^HARNESS $1 [^ :]+ x86_64 $files arm64 $files\$" "$1/Agentfile.lock" ||
    grep -Eq "^HARNESS $1 (stable|latest) " "$1/Agentfile.lock"; then
    echo "ap build didn't lock $2 to an exact version and its digests:" >&2
    cat "$1/Agentfile.lock" >&2
    exit 1
  fi
  if [ $# -gt 2 ] && [ "$(grep '^HARNESS ' "$1/Agentfile.lock")" != "$3" ]; then
    echo "ap build didn't lock $2 to the pin, $3:" >&2
    cat "$1/Agentfile.lock" >&2
    exit 1
  fi
}

# The runs this script started, and the processes that hold them, so that
# none outlasts it.
runs=""
holders=""
cleanup() {
  for run in $runs; do
    timeout -k 5 30 ap stop "$run" >/dev/null 2>&1 || true
  done
  for pid in $holders; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# Starts the agent `$1` interactively, in a terminal that `script` gives it,
# and sets `run` to the new run's name. With no credentials, the harness
# waits at its sign-in screen, which keeps the run open for `ap exec`. The
# terminal's input stays open until this script exits, and the run outlasts
# the slowest probe below.
start() {
  mkfifo "$1.keys"
  timeout -k 10 900 script -qec "ap run $1" /dev/null <"$1.keys" \
    >"$1.screen" 2>&1 &
  holders="$holders $!"
  case $1 in
    claude) exec 3>"$1.keys" ;;
    *) exec 4>"$1.keys" ;;
  esac
  run=""
  tries=0
  while [ -z "$run" ]; do
    if [ "$tries" -ge 60 ]; then
      echo "ap run $1 didn't show up in ap ps within 60 seconds:" >&2
      cat "$1.screen" >&2
      ap ps >&2 || true
      exit 1
    fi
    sleep 1
    tries=$((tries + 1))
    run=$(ap ps 2>/dev/null | awk -v agent="$1" '$2 == agent { print $1; exit }')
  done
  runs="$runs $run"
}

# Fails unless `ap exec` of `$3...` in the run `$1` prints exactly `$2`.
expect() {
  target=$1
  expected=$2
  shift 2
  got=$(timeout -k 10 60 ap exec "$target" "$@" </dev/null) || {
    echo "ap exec $target $* exited $?" >&2
    exit 1
  }
  if [ "$got" != "$expected" ]; then
    echo "ap exec $target $* printed \"$got\", not \"$expected\"" >&2
    exit 1
  fi
}

# Fails unless the harness's report in `$1` has `$2`. A third argument, if
# given, says how the command that wrote the report ended.
says() {
  if ! grep -qF -- "$2" "$1"; then
    echo "the harness didn't report $2${3:+, and $3}:" >&2
    cat "$1" >&2
    exit 1
  fi
}

# Fails unless the harness in the run `$1` runs as `agent` in `/home/agent`.
in_home() {
  expect "$1" agent id -un
  expect "$1" /home/agent printenv HOME
  expect "$1" /home/agent pwd
}

# Opens a session of the agent `$1` through `ap acp` with no credentials and
# sends a prompt, and fails unless `session/prompt` answers with the error that
# says `$1` isn't signed in and names `AUTH login`, because `$1` has no `AUTH`.
acp_signed_out() {
  mkdir -p project
  if ! timeout -k 10 180 fake-client -- ap acp "$1" >acp.out 2>acp.err <<EOF
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"$PWD/project","mcpServers":[]}}
{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"{session}","prompt":[{"type":"text","text":"Say hi."}]}}
EOF
  then
    echo "fake-client -- ap acp $1 failed:" >&2
    cat acp.out acp.err >&2
    exit 1
  fi
  if ! grep '"id":2' acp.out | grep -q '"sessionId"'; then
    echo "ap acp didn't open a session for $1:" >&2
    cat acp.out acp.err >&2
    exit 1
  fi
  if ! grep '"id":3' acp.out | grep -q '"error"'; then
    echo "ap acp didn't answer session/prompt with an error when signed out:" >&2
    cat acp.out acp.err >&2
    exit 1
  fi
  says acp.out "$1 isn't signed in."
  says acp.out "Add \`AUTH login\` to its Agentfile"
}

# When sourced by another harness step, stop after defining the helpers.
if [ "${HARNESS_HELPERS_ONLY-}" = 1 ]; then
  return 0
fi

case ${1-} in
  channel)
    build claude claude:stable
    build codex codex:latest
    ;;
  '')
    for harness in claude codex; do
      pin=$(pinned "$harness")
      build "$harness" "$harness:$(echo "$pin" | cut -d' ' -f3)" "$pin"
    done
    ;;
  *)
    echo "usage: $0 [channel]" >&2
    exit 2
    ;;
esac

# Claude Code reports its `init` event before it needs a sign-in. With no
# credentials, it exits 1 after that, so the probe needs no input. Any other
# status fails the step, such as the 125 of an `ap exec` whose run ended
# before the command did. Claude Code prints the event only once its start
# is done, which took 38 to 132 seconds on a loaded machine. A traced start
# kept making progress the whole time, with no wait on the network. The
# deadline is far past that, because Claude Code exits as soon as it has
# reported, so a slow start costs only its own time. Claude Code prints
# nothing before its `init` event, so a probe that times out leaves an empty
# report. A failed check says how the probe ended, and after how long.
start claude
in_home "$run"
begun=$(date +%s)
status=0
timeout -k 10 600 ap exec "$run" claude -p "Say what you can see." \
  --output-format stream-json --verbose </dev/null >claude.init 2>&1 ||
  status=$?
took=$(($(date +%s) - begun))
case $status in
  124) ended="the probe timed out after $took seconds" ;;
  *) ended="the probe exited $status after $took seconds" ;;
esac
says claude.init '"subtype":"init"' "$ended"
says claude.init '"cwd":"/home/agent"' "$ended"
says claude.init '"mcp_servers":' "$ended"
says claude.init '"slash_commands":' "$ended"
if [ "$status" -ne 1 ]; then
  echo "Claude Code exits 1 with no credentials, but $ended:" >&2
  cat claude.init >&2
  exit 1
fi
timeout -k 5 30 ap stop "$run"

# Codex reports through its app-server. The probe starts it in the run with
# `ap exec`, sends `initialize`, `initialized`, and `thread/start` as JSON-RPC
# lines, and keeps its input open until the `thread/start` result arrives.
start codex
in_home "$run"
: >codex.rpc
# The input side reads the output file the app-server writes, on purpose.
# shellcheck disable=SC2094
{
  printf '%s\n' \
    '{"id":1,"method":"initialize","params":{"clientInfo":{"name":"journey","version":"0"}}}' \
    '{"method":"initialized"}' \
    '{"id":2,"method":"thread/start","params":{}}'
  tries=0
  while [ "$tries" -lt 60 ] && ! grep -q '"id":2' codex.rpc; do
    sleep 1
    tries=$((tries + 1))
  done
} | timeout -k 10 90 ap exec "$run" codex app-server >codex.rpc 2>codex.err ||
  true
if ! grep '"id":2' codex.rpc | grep -q '"result"'; then
  echo "codex app-server gave no thread/start result:" >&2
  cat codex.rpc codex.err >&2
  exit 1
fi
says codex.rpc '"cwd":"/home/agent"'
says codex.rpc '"approvalPolicy":'
says codex.rpc '"sandbox":'
