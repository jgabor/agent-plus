#!/bin/sh
set -eu

# Runs Claude Code, Codex, Antigravity, and OpenCode headless for one turn
# each, and fails unless `ap trace` shows the four runs as the same transcript.
# Each harness is the version that `crates/t2/harnesses.lock` pins, which steps
# 8, 19, and 22 downloaded already. The model is the one in `fake-upstream`,
# which has a harness run a command and then says "done", so the step spends
# nothing. No run has a real credential.
#
# What points a harness at the fake model is all in its Agentfile, or in a file
# that the Agentfile adds. Each network is closed, and opens to the fake
# model's host alone.

HARNESS_HELPERS_ONLY=1
# shellcheck source=harness/journey/08-harnesses.sh
. "$(dirname "$0")/08-harnesses.sh"

# Fails with `$1`, and shows each file after it.
fail() {
  echo "$1" >&2
  shift
  for shown in "$@"; do
    echo "--- $shown" >&2
    cat "$shown" >&2
  done
  exit 1
}

# The upstream says where it listens on its first line. The helpers stop it
# when this script ends, and the timeout does if the script dies first.
mkdir upstream
mkfifo upstream.out
timeout -k 5 900 fake-upstream upstream >upstream.out &
holders=$!
read -r _ _ _ tls _ address port <upstream.out || true
if [ -z "${port:-}" ]; then
  fail "fake-upstream didn't say where it listens"
fi

# `AUTH key` reads each of these when a run starts. None is a real key, and
# the fake model takes any.
export ANTHROPIC_API_KEY=sk-ant-not-a-real-key
export CODEX_API_KEY=sk-not-a-real-key
export GEMINI_API_KEY=AIzaSyNotARealKeyForTheJourney000000000

# The lines that let an agent reach the fake model as `host.ap.internal`. The
# secret has `ap`'s proxy decrypt the connection, so the guest gets a
# certificate that the run's own authority signed, which it trusts. The proxy
# trusts the upstream's authority, which `SSL_CERT_FILE` names.
reach='NETWORK +host.ap.internal
SECRET UPSTREAM @host.ap.internal'
model="https://host.ap.internal:$tls"
export SSL_CERT_FILE="$PWD/upstream/ca.pem"
export UPSTREAM=unused

# Reads a transcript, and prints an entry for each part of its turns, in order:
#
#   prompt <text>             a `session/prompt`
#   tool <status>             a tool call, with the last status it was given
#   text <text>               what the agent said, in one update or several
#   answer <reason>           the answer to the prompt
#   usage <member> <count>    a member of the answer's `ap/usage`
#
# Each text is as JSON writes it. It fails on a line that isn't one JSON-RPC
# message of the run `run`, and on an update of a kind that isn't named here.
# Only some harnesses keep these kinds, so it leaves them out:
#
#   usage_update              what the run cost
#   agent_thought_chunk       the agent's reasoning
# shellcheck disable=SC2016
entries='
function wrong(why) {
  print "line " NR ": " why >"/dev/stderr"
  failed = 1
  exit 1
}
# Takes the next token of JSON from `rest`. It is empty when there is none.
function advance() {
  sub(/^[ \t]+/, "", rest)
  if (!match(rest, /^([][{}:,]|"([^"\\\001-\037]|\\["\\\/bfnrtu])*"|-?[0-9]+(\.[0-9]+)?([eE][-+]?[0-9]+)?|true|false|null)/))
    RLENGTH = 0
  token = substr(rest, 1, RLENGTH)
  rest = substr(rest, RLENGTH + 1)
}
# Reads the value that starts at `token`. Keeps each string, number, literal,
# and empty value in it as JSON writes it, in `at`, by the names that lead to it.
function value(path,    first, last, name, n) {
  if (token == "{" || token == "[") {
    first = token
    last = first == "{" ? "}" : "]"
    advance()
    while (token != last) {
      name = n++
      if (last == "}") {
        if (token !~ /^"/) wrong("not JSON")
        name = substr(token, 2, length(token) - 2)
        advance()
        if (token != ":") wrong("not JSON")
        advance()
      }
      value(path "." name)
      if (token == ",") {
        advance()
        if (token == last) wrong("not JSON")
      } else if (token != last) wrong("not JSON")
    }
    if (!n) at[path] = first last
  } else if (token !~ /^["0-9tfn-]/) wrong("not JSON")
  else at[path] = token
  advance()
}
function entry(kind, what) {
  kinds[++count] = kind
  whats[count] = what
}
{
  split("", at)
  rest = $0
  advance()
  value("")
  if (token != "" || rest != "" || at[".jsonrpc"] != "\"2.0\"")
    wrong("not one JSON-RPC message")
  method = at[".method"]
  if (method != "" && at[".params.sessionId"] != "\"" run "\"")
    wrong("not a message of the run " run)
  kind = at[".params.update.sessionUpdate"]
  if (method == "\"session/prompt\"") {
    prompt = at[".id"]
    if (prompt == "" || ".params.prompt.1.type" in at)
      wrong("a prompt with no ID, or with more than a text")
    entry("prompt", at[".params.prompt.0.text"])
  } else if (method == "" && at[".id"] == prompt && ".result.stopReason" in at) {
    entry("answer", at[".result.stopReason"])
    for (path in at)
      if (index(path, ".result._meta.ap/usage") == 1)
        entry("usage", substr(path, 24) " " at[path])
  } else if (method != "\"session/update\"") wrong("not part of a turn")
  else if (kind == "\"tool_call\"" || kind == "\"tool_call_update\"") {
    call = at[".params.update.toolCallId"]
    if (kind == "\"tool_call\"") {
      entry("tool", "\"pending\"")
      called[call] = count
    } else if (!(call in called)) wrong("an update of no tool call")
    if (".params.update.status" in at)
      whats[called[call]] = at[".params.update.status"]
  } else if (kind == "\"agent_message_chunk\"") {
    if (kinds[count] != "text") entry("text", "\"\"")
    said = whats[count]
    whats[count] = substr(said, 1, length(said) - 1) \
      substr(at[".params.update.content.text"], 2)
  } else if (kind != "\"usage_update\"" && kind != "\"agent_thought_chunk\"")
    wrong("an update of the kind " kind)
}
END {
  if (failed) exit 1
  for (i = 1; i <= count; i++) print kinds[i], whats[i]
}
'

# Has the harness `$1` take one turn with the prompt `$2`, as an agent with the
# lines `$3` in its Agentfile. Sets `run` to the run's name. The pin is the
# agent's lockfile before the build too, so the build asks no server which
# file to fetch.
take_turn() {
  pin=$(pinned "$1")
  mkdir -p "$1"
  echo "$pin" >"$1/Agentfile.lock"
  build "$1" "$1:$(echo "$pin" | cut -d' ' -f3)
MODE full
$3" "$pin"
  if ! timeout -k 10 300 ap run "$1" -p "$2" </dev/null >"$1.out" \
    2>"$1.err"; then
    fail "ap run $1 failed:" "$1.out" "$1.err" upstream/seen
  fi
  ap ps -a >ps.out
  run=$(awk -v agent="$1" '$2 == agent { print $1 }' ps.out)
  case $run in
    '' | *[!0-9a-z]*) fail "ap ps -a doesn't list one run of $1:" ps.out ;;
  esac
}

# Runs `ap trace` with `$2...` into the file `$1`, and fails unless it exits 0
# and says nothing on standard error, where it says what it left out.
trace() {
  traced=$1
  shift
  if ! timeout -k 5 60 ap trace "$@" </dev/null >"$traced" 2>"$traced.err" ||
    [ -s "$traced.err" ]; then
    fail "ap trace $* failed, or left something out:" "$traced.err" "$traced"
  fi
}

# Fails unless the file `$1` holds exactly the lines `$2`, and shows each file
# after them.
holds() {
  held=$1
  printf '%s' "${2:+$2
}" >"$held.expected"
  shift 2
  if ! diff -u "$held.expected" "$held" >"$held.diff"; then
    fail "$held isn't what it should be:" "$held.diff" "$@"
  fi
}

# Fails unless the transcript in `$1.json` is the one that a turn with the
# prompt `$2` has to give under every harness: the prompt, one tool call that
# completed, "done", and the answer. The answer's usage has to be the lines
# `$3`, each a member and its count.
same_transcript() {
  if ! LC_ALL=C awk -v run="$run" "$entries" "$1.json" >"$1.entries" \
    2>"$1.wrong"; then
    fail "ap trace --json $run isn't the transcript of $1's turn:" \
      "$1.wrong" "$1.json"
  fi
  sed '/^usage /d' "$1.entries" >"$1.turn"
  holds "$1.turn" "prompt \"$(printf '%s\n' "$2" | sed 's/["\\]/\\&/g')\"
tool \"completed\"
text \"done\"
answer \"end_turn\"" "$1.json"
  sed -n 's/^usage //p' "$1.entries" | LC_ALL=C sort >"$1.usage"
  holds "$1.usage" "$3" "$1.json"
}

# Fails unless `ap trace` shows the run of `$1` as a turn with the prompt `$2`,
# one call of a tool, "done", and the lines `turn: $3` and `run: $4`. Each call
# has the command as its title. A cost in USD is `<cost>` in `$4`, because it
# comes from the harness's own prices.
shows() {
  trace "$1.trace" "$run"
  sed 's/, cost [0-9][0-9.]* USD$/, cost <cost> USD/' "$1.trace" >"$1.shown"
  holds "$1.shown" "> $2
tool: $command (completed)
done
turn: $3
run: $4" "$1.trace"
}

command='echo the tool ran > tool-ran'
prompt='Run the tool.'

# The turn takes two requests. For each, the fake model tells Claude Code 1
# token in and 3 out, and no other count.
take_turn claude "$prompt" "AUTH key
ENV ANTHROPIC_BASE_URL $model
$reach"
trace claude.json --json "$run"
same_transcript claude "$prompt" 'inputTokens 2
outputTokens 6
totalTokens 8'
shows claude "$prompt" '2 in, 6 out, 8 total, model fake' \
  '2 in, 6 out, 8 total, cost <cost> USD'

# No line of an Agentfile sets where Codex finds OpenAI's API, so Codex's proxy
# is the fake upstream, which answers as that API. For each of the two requests,
# the fake model tells it 17 tokens in, with 5 read from the cache and 3 written
# to it, and 11 out, with 2 of reasoning.
mkdir codex
cp upstream/ca.pem codex/ca.pem
take_turn codex "$prompt" "MODEL gpt-6.2-sol
AUTH key
NETWORK +$address
ADD ./ca.pem /opt/ca.pem
ENV HTTPS_PROXY http://$address:$port
ENV CODEX_CA_CERTIFICATE /opt/ca.pem"
trace codex.json --json "$run"
same_transcript codex "$prompt" 'cachedReadTokens 10
cachedWriteTokens 6
inputTokens 34
outputTokens 22
thoughtTokens 4
totalTokens 56'
shows codex "$prompt" '34 in, 22 out, 56 total, model gpt-6.2-sol' \
  '34 in, 22 out, 56 total, cost -'

# Antigravity's replay of its session gives no count, model, or cost.
take_turn antigravity "$prompt" "AUTH key
ENV GOOGLE_GEMINI_BASE_URL $model
$reach"
trace antigravity.json --json "$run"
same_transcript antigravity "$prompt" ''
shows antigravity "$prompt" '- in, - out, - total, model -' \
  '- in, - out, - total, cost -'

# OpenCode's replay gives no count or cost. The Agentfile adds its
# configuration, where the fake model is a provider's, with a key that is
# unused. The fake model calls Claude Code's `Bash` on this API unless the
# prompt names a call, so this one names OpenCode's `shell`.
mkdir opencode
cat >opencode/opencode.json <<EOF
{"provider":{"anthropic":{"npm":"@ai-sdk/anthropic","models":{"fake":{}},"options":{"baseURL":"$model/v1","apiKey":"unused"}}}}
EOF
prompt="calls: [{\"name\":\"shell\",\"input\":{\"command\":\"$command\"}}]"
provider=anthropic
take_turn opencode "$prompt" "MODEL $provider/fake
ADD ./opencode.json ~/opencode.json
$reach"
trace opencode.json --json "$run"
same_transcript opencode "$prompt" ''
shows opencode "$prompt" "- in, - out, - total, model $provider/fake" \
  '- in, - out, - total, cost -'
