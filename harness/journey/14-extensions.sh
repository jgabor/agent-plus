#!/bin/sh
set -eu

# Builds one agent for Claude Code and one for Codex, each with a local
# `PLUGIN` written for the other harness, a `PLUGIN` from GitHub, a local
# `SKILL`, and a local `MCP` source. Each server is a shell script, because
# `OS minimal` has no Node.
# Then it starts each harness with no credentials, as step 8 does, and reads
# what the harness lists before sign-in. Each harness is built at the version
# that `crates/t2/harnesses.lock` pins, which step 8 downloaded already.
# Step 20 sources it with EXTENSIONS_HELPERS_ONLY=1 for its fixtures and
# helpers.

pins="$(dirname "$0")/../../crates/t2/harnesses.lock"

# The lines of each agent's Agentfile between `OS` and its sources, and the
# grants that they ask for besides `AGENT`, `NETWORK -`, and `POLICY -`, each
# ending in a line break. A step that sources this one may set its own.
agent_lines=${agent_lines-NETWORK -}
agent_grants=${agent_grants-}

# Writes the skill `$2` into the directory `$1`.
skill() {
  mkdir -p "$1"
  printf -- '---\nname: %s\ndescription: Tidies things.\n---\nTidy them.\n' \
    "$2" >"$1/SKILL.md"
}

# Writes to `$1` an MCP server that answers `initialize`, lists one tool,
# `$2`, and answers every other request with an empty result.
server() {
  sed "s/@TOOL@/$2/" >"$1" <<'EOF'
#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -nE 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  [ -n "$id" ] || continue
  case $line in
    *'"method":"initialize"'*)
      version=$(printf '%s' "$line" | sed -nE 's/.*"protocolVersion":"([^"]*)".*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"notes","version":"0"}}}\n' "$id" "$version" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"@TOOL@","description":"Takes a note.","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
EOF
  chmod 755 "$1"
}

# Puts in the directory of the agent `$1` the skill `tidy-notes` at
# `./skills/tidy-notes`, the server `notes` at `./mcp`, and the plugin
# `tools` at `./plugin`, written for the harness `$2`. The plugin has the
# skill `tidy-plugin` and the server `jot`, and when written for Claude
# Code, the command `hello`. The server `notes` lists the tool `note`, and
# `jot` lists `memo`, so each one's tool shows that it ran.
sources() {
  skill "$1/skills/tidy-notes" tidy-notes
  mkdir -p "$1/mcp"
  printf '{"mcpServers":{"notes":{"command":"./server.sh"}}}\n' \
    >"$1/mcp/.mcp.json"
  server "$1/mcp/server.sh" note
  skill "$1/plugin/skills/tidy-plugin" tidy-plugin
  server "$1/plugin/server.sh" memo
  case $2 in
    claude)
      mkdir -p "$1/plugin/.claude-plugin" "$1/plugin/commands"
      printf '{"name":"tools"}\n' >"$1/plugin/.claude-plugin/plugin.json"
      echo "Say hello." >"$1/plugin/commands/hello.md"
      cat >"$1/plugin/.mcp.json" <<'EOF'
{"mcpServers":{"jot":{"command":"${CLAUDE_PLUGIN_ROOT}/server.sh"}}}
EOF
      ;;
    *)
      cat >"$1/plugin/plugin.json" <<'EOF'
{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"tools"}
EOF
      cat >"$1/plugin/mcp.json" <<'EOF'
{"$schema":"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json","mcpServers":{"jot":{"type":"stdio","command":"./server.sh"}}}
EOF
      ;;
  esac
}

# Builds the agent `$1`, for the harness `$1` at its pinned version, with
# the pin as its lockfile, so a download that step 8 cached needs no
# network, and with `agent_lines`. The plugin is written for the harness
# `$2`. A first build that warns fails the step unless its warning has `$3`,
# and a first build that doesn't warn fails it when `$3` is given. With
# `$3`, `ap build --strict` has to fail first, name it, and store no agent.
# A second build has to be a hit.
build() {
  sources "$1" "$2"
  if ! grep "^HARNESS $1 " "$pins" >"$1/Agentfile.lock"; then
    echo "$pins pins no $1" >&2
    exit 1
  fi
  version=$(cut -d' ' -f3 "$1/Agentfile.lock")
  printf 'AGENT %s\n%sNETWORK -\nPOLICY -\n' "$1" "$agent_grants" >"$1.grants"
  printf 'AGENT %s:%s\nOS minimal\n%s\nPLUGIN ./plugin\nSKILL ./skills/tidy-notes\nMCP ./mcp\n' \
    "$1" "$version" "$agent_lines" >"$1/Agentfile"
  if [ $# -gt 2 ]; then
    if ap build --strict --approve="$1.grants" "$1" </dev/null >/dev/null \
      2>"$1.strict"; then
      echo "ap build --strict $1 passed, but should fail on $3" >&2
      exit 1
    fi
    if ! grep -qF -- "$3" "$1.strict"; then
      echo "ap build --strict $1 failed, but didn't name $3:" >&2
      cat "$1.strict" >&2
      exit 1
    fi
    if ap ls </dev/null | awk -v agent="$1" '$1 == agent { found = 1 } END { exit !found }'; then
      echo "ap build --strict $1 failed, but stored the agent" >&2
      exit 1
    fi
  fi
  if ! ap build --approve="$1.grants" "$1" </dev/null >"$1.first" \
    2>"$1.warned"; then
    echo "ap build $1 failed:" >&2
    cat "$1.warned" >&2
    exit 1
  fi
  if [ $# -gt 2 ]; then
    if ! grep -q 'warning: ' "$1.warned" || ! grep -qF -- "$3" "$1.warned"; then
      echo "ap build $1 didn't warn about $3:" >&2
      cat "$1.warned" >&2
      exit 1
    fi
  elif grep -q 'warning: ' "$1.warned"; then
    echo "ap build $1 warned, and shouldn't:" >&2
    cat "$1.warned" >&2
    exit 1
  fi
  if ! ap build --approve="$1.grants" "$1" </dev/null >"$1.second" 2>&1 ||
    ! grep -q '^hit ' "$1.second" || grep -Eq '^(built|fetched) ' "$1.second"; then
    echo "a rebuild of $1 with nothing changed wasn't a hit:" >&2
    cat "$1.second" >&2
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

# Starts the agent `$1` interactively, as step 8 does, and sets `run` to the
# new run's name. With no credentials, the harness waits at its sign-in
# screen, which keeps the run open for `ap exec`.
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

# Fails unless the report in `$1` has `$2`, and shows the report and the
# whole output it came from, if any, when it doesn't. A third argument, if
# given, says how the command that wrote the report ended.
says() {
  if ! grep -qF -- "$2" "$1"; then
    echo "the harness didn't list $2${3:+, and $3}:" >&2
    cat "$1" >&2
    if [ -f "${1%.*}.out" ]; then cat "${1%.*}.out" >&2; fi
    exit 1
  fi
}

# When sourced by another step, stop after defining the helpers.
if [ "${EXTENSIONS_HELPERS_ONLY-}" = 1 ]; then
  return 0
fi

# A real plugin for Claude Code, in a subdirectory of its repository, at a
# commit that stays the same. It has one skill, `frontend-design`.
agent_lines="$agent_lines
PLUGIN https://github.com/anthropics/claude-plugins-official/tree/c9308d8f85c0dd11919e9c9620743e5246980241/plugins/frontend-design"

# Claude Code gets a plugin written for Codex, which has no commands, so
# nothing is left out, and the build doesn't warn.
build claude codex
# Codex lists no commands, so the command of a plugin written for Claude
# Code is left out, and the build warns.
# shellcheck disable=SC2016
build codex claude 'command `hello`'

# Claude Code reads the servers and plugins from the files that the run's
# own arguments name. The probe is a second Claude Code, started by `ap
# exec`, which gets none of them, so it takes those flags from the run's
# Claude Code, which is waiting at its sign-in screen. It may take a moment
# to start.
start claude
tries=0
pointer=""
while [ -z "$pointer" ]; do
  if [ "$tries" -ge 120 ]; then
    echo "the run's Claude Code didn't start with --mcp-config and --plugin-dir:" >&2
    cat claude.screen >&2
    exit 1
  fi
  sleep 1
  tries=$((tries + 1))
  # shellcheck disable=SC2016
  pointer=$(timeout -k 5 30 ap exec "$run" sh -c '
    for cmdline in /proc/[0-9]*/cmdline; do
      if tr "\0" "\n" <"$cmdline" 2>/dev/null | grep -qx -- --mcp-config; then
        tr "\0" "\n" <"$cmdline"
        exit 0
      fi
    done' </dev/null 2>/dev/null |
    awk '$0 == "--mcp-config" || $0 == "--plugin-dir" { flag = $0; next }
      flag { printf "%s %s ", flag, $0; flag = "" }') || true
done
case $pointer in
  *--mcp-config*--plugin-dir* | *--plugin-dir*--mcp-config*) ;;
  *)
    echo "the run's Claude Code has no --plugin-dir and --mcp-config: $pointer" >&2
    exit 1
    ;;
esac

# Claude Code reports its `init` event before it needs a sign-in, once it
# has connected to its servers, then exits 1, as in step 8.
begun=$(date +%s)
status=0
# The flags are words with no spaces, so they split as they should.
# shellcheck disable=SC2086
timeout -k 10 600 ap exec "$run" claude -p "Say what you can see." \
  --output-format stream-json --verbose $pointer </dev/null >claude.out 2>&1 ||
  status=$?
took=$(($(date +%s) - begun))
case $status in
  124) ended="the probe timed out after $took seconds" ;;
  *) ended="the probe exited $status after $took seconds" ;;
esac
grep '"subtype":"init"' claude.out >claude.init || true
says claude.init '"subtype":"init"' "$ended"
# The skill from `SKILL`.
says claude.init '"tidy-notes"' "$ended"
# The server from `MCP` ran in the guest, and listed its tool.
says claude.init '{"name":"notes","status":"connected"' "$ended"
says claude.init '"mcp__notes__note"' "$ended"
# The plugin's skill is a command the user can run, under the plugin's name.
says claude.init '"tools:tidy-plugin"' "$ended"
says claude.init '"frontend-design:frontend-design"' "$ended"
# The plugin's server ran in the guest, in the plugin, and listed its tool.
says claude.init '{"name":"plugin:tools:jot","status":"connected"' "$ended"
says claude.init 'jot__memo' "$ended"
if [ "$status" -ne 1 ]; then
  echo "Claude Code exits 1 with no credentials, but $ended:" >&2
  cat claude.out >&2
  exit 1
fi
timeout -k 5 30 ap stop "$run"

# Codex reports through its app-server, as in step 8. Its configuration
# names the servers and plugins, so the probe needs no flags.
start codex
: >codex.rpc
# The input side reads the output file the app-server writes, on purpose.
# shellcheck disable=SC2094
{
  printf '%s\n' \
    '{"id":1,"method":"initialize","params":{"clientInfo":{"name":"journey","version":"0"}}}' \
    '{"method":"initialized"}' \
    '{"id":2,"method":"skills/list","params":{}}' \
    '{"id":3,"method":"mcpServerStatus/list","params":{}}'
  tries=0
  while [ "$tries" -lt 120 ] &&
    ! { grep -q '^{"id":2,' codex.rpc && grep -q '^{"id":3,' codex.rpc; }; do
    sleep 1
    tries=$((tries + 1))
  done
} | timeout -k 10 150 ap exec "$run" codex app-server >codex.rpc 2>codex.err ||
  true
grep '^{"id":2,' codex.rpc >codex.skills || true
grep '^{"id":3,' codex.rpc >codex.servers || true
if ! grep -q '"result"' codex.skills || ! grep -q '"result"' codex.servers; then
  echo "codex app-server didn't answer skills/list and mcpServerStatus/list:" >&2
  cat codex.rpc codex.err >&2
  exit 1
fi
says codex.skills '"name":"tidy-notes"'
says codex.skills '"name":"tools:tidy-plugin"'
says codex.skills '"name":"frontend-design:frontend-design"'
says codex.servers '"name":"notes"'
says codex.servers '"name":"jot"'
# Each server ran in the guest, and listed its tool.
says codex.servers '"name":"note"'
says codex.servers '"name":"memo"'
timeout -k 5 30 ap stop "$run"
