#!/bin/sh
set -eu

# Proves `ap trace` and `ap trace --json` end to end with the fake harness and
# fake client, using an Agentfile with no `NETWORK` line and no `POLICY` line:
# 1. A headless turn with text, a tool call on a shared file (and one on a
#    guest-only path), tokens, a model, and a cost shows its prompt, text, tool
#    lines, turn tokens and model, and run totals and cost in `ap trace`, and
#    prints one ACP JSON-RPC message per line in `ap trace --json` with
#    `sessionId` equal to the run name and the shared file's host path.
# 2. A headless turn whose harness reports no tokens, no model, and no cost
#    prints `-` for each, and text containing a terminal escape sequence prints
#    escaped (and is JSON-escaped in `--json`).
# 3. A session through `ap api` with `fake-client` shows its turns so far while
#    active in `ap trace`, and `ap trace --json` holds the `session/update`
#    messages the client received in order, both while active and once finished.
# 4. An unknown run exits 1, `ap ps -a` lists the finished runs, and after
#    `ap rm <agent>`, the runs and transcripts are deleted and `ap trace`
#    reports on standard error that no run has that name and exits 1.

control=$(cd "$(dirname "$0")/17-control" && pwd)
# shellcheck source=SCRIPTDIR/17-control/lib.sh
. "$control/lib.sh"
work=$(pwd -P)
store=$HOME/.local/share/ap

put_fake
mkdir -p traced/shared project
printf 'shared notes\n' >traced/shared/notes.txt
printf 'project work\n' >project/work.txt
printf 'fake-session-model\n' >project/model.txt

cat >traced/Agentfile <<'EOF'
AGENT claude:0.0.0
OS minimal
SHARE ./shared notes
ENV FAKE_HARNESS_MODEL_FILE model.txt
EOF
echo "HARNESS claude 0.0.0 x86_64 $digest arm64 $digest" >traced/Agentfile.lock
printf 'AGENT claude\nNETWORK -\nPOLICY -\n' >grants

if ! ap build --approve=grants traced </dev/null >traced.build \
  2>traced.build.err; then
  fail "ap build traced failed:" traced.build traced.build.err
fi

# Run IDs already claimed by earlier steps in this script.
seen=""

# Finds the single new run of agent `$1` in `ap ps -a`, sets `new_run` to its
# name, and records it in `seen`.
next_run() {
  agent=$1
  list_runs -a
  found=$(awk -v agent="$agent" -v seen="$seen" '
    BEGIN {
      n = split(seen, items, " ")
      for (i = 1; i <= n; i++) {
        if (items[i] != "") known[items[i]] = 1
      }
    }
    NR > 1 && $2 == agent && !($1 in known) { print $1 }
  ' ps.out)
  if [ -z "$found" ] || [ "$(printf '%s\n' "$found" | wc -l)" -ne 1 ]; then
    fail "expected one new run of $agent in ap ps -a:" ps.out
  fi
  new_run=$found
  seen="$seen $new_run"
}

# Runs `ap trace` (or `ap trace --json` with `--json` first), saving stdout to
# `$1` and stderr to `$1.err`, and fails unless it exits 0 with empty stderr.
trace_ok() {
  out=$1
  shift
  if ! timeout -k 5 60 ap trace "$@" </dev/null >"$out" 2>"$out.err"; then
    fail "ap trace $* failed:" "$out" "$out.err"
  fi
  if [ -s "$out.err" ]; then
    fail "ap trace $* wrote unexpected standard error:" "$out.err" "$out"
  fi
}

# Runs `ap trace` with `$2...` into `$1` and `$1.err`, and fails unless it
# exits 1 with empty stdout and stderr saying no run has that name. The run
# name is the last argument.
trace_missing() {
  out=$1
  shift
  for last in "$@"; do
    run_name=$last
  done
  status=0
  timeout -k 5 60 ap trace "$@" </dev/null >"$out" 2>"$out.err" || status=$?
  if [ "$status" -ne 1 ]; then
    fail "ap trace $* exited $status, not 1:" "$out" "$out.err"
  fi
  if [ -s "$out" ]; then
    fail "ap trace $* wrote standard output on failure:" "$out" "$out.err"
  fi
  if ! grep -qF "no run is named $run_name" "$out.err"; then
    fail "ap trace $* didn't report missing run $run_name on standard error:" \
      "$out.err"
  fi
}

# Fails unless the file `$1` contains no raw control character other than LF.
no_raw_controls() {
  if ! LC_ALL=C awk '/[\001-\011\013-\037\177]/ { exit 1 }' "$1"; then
    fail "$1 contains a raw control character:" "$1"
  fi
}

# Fails unless `$1` is non-empty, has JSON-RPC 2.0 object lines with no raw
# control characters, has `sessionId` equal to `$2` wherever `sessionId`
# appears (and on every prompt and update), and carries `ap/time` on every
# prompt, update, and non-error answer.
check_json_transcript() {
  file=$1
  run_id=$2
  if [ ! -s "$file" ]; then
    fail "$file is empty:" "$file"
  fi
  no_raw_controls "$file"
  if ! awk -v run_id="$run_id" '
    !/^\{"jsonrpc":"2\.0",.*\}$/ { bad = 1; exit 1 }
    index($0, "\"sessionId\":\"") {
      rest = $0
      while ((at = index(rest, "\"sessionId\":\"")) > 0) {
        rest = substr(rest, at + 13)
        end = index(rest, "\"")
        if (end == 0 || substr(rest, 1, end - 1) != run_id) {
          bad = 1
          exit 1
        }
        rest = substr(rest, end + 1)
      }
    }
    index($0, "\"method\":\"session/prompt\"") ||
      index($0, "\"method\":\"session/update\"") {
      if (!index($0, "\"sessionId\":\"" run_id "\"")) { bad = 1; exit 1 }
      if (!index($0, "\"ap/time\":\"")) { bad = 1; exit 1 }
    }
    index($0, "\"result\":{") {
      if (!index($0, "\"ap/time\":\"")) { bad = 1; exit 1 }
    }
    END { if (bad) exit 1 }
  ' "$file"; then
    fail "$file failed ACP JSON-RPC line shape/metadata checks for run $run_id:" \
      "$file"
  fi
}

# Waits until `$1` has a line matching BRE `$2` written by PID `$3`.
await_line() {
  file=$1
  pattern=$2
  writer=$3
  shift 3
  tries=0
  until grep -q -- "$pattern" "$file"; do
    if ! kill -0 "$writer" 2>/dev/null && ! grep -q -- "$pattern" "$file"; then
      reap "$writer"
      fail "$file has no line like $pattern, and its writer exited $status:" \
        "$file" "$@"
    fi
    if [ "$tries" -ge 120 ]; then
      fail "$file has no line like $pattern after 120 seconds:" "$file" "$@"
    fi
    sleep 1
    tries=$((tries + 1))
  done
}

# 1. Headless run with text, tool call on a shared file, tokens, model, cost.
rich_prompt='text I checked the notes.
tool /home/agent/notes/notes.txt Read notes.txt
tool /etc/passwd Read passwd
tokens {"inputTokens":100,"cachedReadTokens":40,"outputTokens":25,"totalTokens":125}
tokens {"inputTokens":50,"outputTokens":10,"totalTokens":60}
cost 0.12 USD
model fake-headless-model'

if ! timeout -k 10 120 ap run traced -p "$rich_prompt" </dev/null >rich.out \
  2>rich.err; then
  fail "headless ap run traced (rich) failed:" rich.out rich.err
fi
next_run traced
rich=$new_run

trace_ok rich.trace "$rich"
cat >rich.expected <<'EOF'
> text I checked the notes.
> tool /home/agent/notes/notes.txt Read notes.txt
> tool /etc/passwd Read passwd
> tokens {"inputTokens":100,"cachedReadTokens":40,"outputTokens":25,"totalTokens":125}
> tokens {"inputTokens":50,"outputTokens":10,"totalTokens":60}
> cost 0.12 USD
> model fake-headless-model
I checked the notes.
tool: Read notes.txt (completed)
tool: Read passwd (completed)
turn: 150 in, 35 out, 185 total, model fake-headless-model
run: 150 in, 35 out, 185 total, cost 0.12 USD
EOF
if ! cmp -s rich.expected rich.trace; then
  diff -u rich.expected rich.trace >rich.diff || true
  fail "ap trace $rich didn't match expected transcript:" rich.diff rich.trace
fi

trace_ok rich.json --json "$rich"
check_json_transcript rich.json "$rich"
if ! grep -qF '"method":"session/prompt"' rich.json; then
  fail "ap trace --json $rich has no session/prompt line:" rich.json
fi
host_notes="$work/traced/shared/notes.txt"
if ! grep -F '"method":"session/update"' rich.json |
  grep -qF "\"path\":\"$host_notes\""; then
  fail "ap trace --json $rich doesn't show host path $host_notes:" rich.json
fi
if grep -qF '"path":"/etc/passwd"' rich.json; then
  fail "ap trace --json $rich leaked guest path outside share:" rich.json
fi
if ! grep -qF '"stopReason":"end_turn"' rich.json ||
  ! grep -qF '"ap/model":"fake-headless-model"' rich.json ||
  ! grep -qF '"inputTokens":150' rich.json ||
  ! grep -qF '"outputTokens":35' rich.json ||
  ! grep -qF '"totalTokens":185' rich.json ||
  ! grep -qF '"amount":0.12,"currency":"USD"' rich.json; then
  fail "ap trace --json $rich is missing turn metadata or cost:" rich.json
fi

# 2. Headless run with no tokens, no model, no cost, and an escape sequence.
esc=$(printf '\033')
bel=$(printf '\007')
plain_prompt=$(printf 'text safe %s[2Jafter%s' "$esc" "$bel")
if ! timeout -k 10 120 ap run traced -p "$plain_prompt" </dev/null >plain.out \
  2>plain.err; then
  fail "headless ap run traced (plain) failed:" plain.out plain.err
fi
next_run traced
plain=$new_run

trace_ok plain.trace "$plain"
no_raw_controls plain.trace
cat >plain.expected <<'EOF'
> text safe \u{1b}[2Jafter\u{7}
safe \u{1b}[2Jafter\u{7}
turn: - in, - out, - total, model -
run: - in, - out, - total, cost -
EOF
if ! cmp -s plain.expected plain.trace; then
  diff -u plain.expected plain.trace >plain.diff || true
  fail "ap trace $plain didn't match expected escaped/- transcript:" \
    plain.diff plain.trace
fi

trace_ok plain.json --json "$plain"
check_json_transcript plain.json "$plain"
if ! grep -qF '\u001b[2Jafter\u0007' plain.json; then
  fail "ap trace --json $plain didn't JSON-escape control chars:" plain.json
fi

# 3. Session through `ap api` with `fake-client`: active and finished traces.
timeout -k 10 300 ap api </dev/null >api.out 2>api.err &
api=$!
started="$started $api"
await_line api.out '^/' "$api" api.err
socket=$(head -n 1 api.out)

mkfifo client.in
(
  cd "$(dirname "$socket")"
  exec timeout -k 10 300 fake-client "$(basename "$socket")"
) <client.in >client 2>client.err &
client=$!
started="$started $client"
exec 5>client.in

request() {
  printf '%s\n' "$2" >&5
  answering="^{\"jsonrpc\":\"2\\.0\",\"id\":$1,\"\\(result\\|error\\)\""
  await_line client "$answering" "$client" client.err api.err
  answer=$(grep "$answering" client)
}

ended_turn() {
  want="{\"jsonrpc\":\"2.0\",\"id\":$1,\"result\":{\"stopReason\":\"end_turn\"}}"
  if [ "$answer" != "$want" ]; then
    fail "turn $1 answer wasn't $want:" client client.err api.err
  fi
}

# Compares the `session/update` lines in `ap trace --json` (`$1`) against the
# `session/update` lines received by `fake-client` (`$2`), in exact order,
# after checking and removing `,"_meta":{"ap/time":"<rfc3339-utc>"}`.
updates_match_client() {
  trace_json=$1
  client_log=$2
  grep '"method":"session/update"' "$client_log" >client.updates || true
  if [ ! -s client.updates ]; then
    fail "fake-client received no session/update messages:" "$client_log"
  fi
  grep '"method":"session/update"' "$trace_json" >trace.updates.raw || true
  time_meta=',"_meta":[{]"ap/time":"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3}Z"[}]'
  sed -E "s|${time_meta}[}][}]\$|}}|" trace.updates.raw >trace.updates
  if cmp -s trace.updates.raw trace.updates; then
    fail "$trace_json session/update lines lacked ap/time metadata:" \
      trace.updates.raw
  fi
  if ! cmp -s client.updates trace.updates; then
    diff -u client.updates trace.updates >updates.diff || true
    fail "$trace_json updates didn't match client updates in order:" \
      updates.diff client.updates trace.updates.raw
  fi
}

request 1 '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}'
request 2 "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{\"cwd\":\"$work/project\",\"mcpServers\":[],\"_meta\":{\"ap/agent\":\"traced\"}}}"
session=$(printf '%s\n' "$answer" |
  sed -n 's/.*"sessionId":"\([0-9a-z]*\)".*/\1/p')
if [ -z "$session" ]; then
  fail "session/new started no session:" client client.err api.err
fi
runs="$runs $session"
seen="$seen $session"

request 3 '{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"{session}","prompt":[{"type":"text","text":"tool /home/agent/project/work.txt Read work.txt\ntext First session reply."}]}}'
ended_turn 3

# While the session is still active, `ap ps` lists it, `ap trace` prints turn 1,
# and `ap trace --json` matches the updates the client received in order.
list_runs
if ! grep -qE "^$session +traced " ps.out; then
  fail "active session $session isn't listed by ap ps:" ps.out
fi

trace_ok active1.trace "$session"
grep -v '^{"arguments":' active1.trace >active1.stripped
cat >active1.expected <<'EOF'
> tool /home/agent/project/work.txt Read work.txt
> text First session reply.
tool: Read work.txt (completed)
First session reply.
turn: - in, - out, - total, model fake-session-model
run: - in, - out, - total, cost -
EOF
if ! cmp -s active1.expected active1.stripped; then
  diff -u active1.expected active1.stripped >active1.diff || true
  fail "active ap trace $session didn't match expected turn 1 transcript:" \
    active1.diff active1.trace
fi

trace_ok active1.json --json "$session"
check_json_transcript active1.json "$session"
updates_match_client active1.json client
host_work="$work/project/work.txt"
if ! grep -F '"method":"session/update"' active1.json |
  grep -qF "\"path\":\"$host_work\""; then
  fail "active ap trace --json $session doesn't show host path $host_work:" \
    active1.json
fi

# Turn 2 on the same active session extends the transcript so far.
request 4 '{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"{session}","prompt":[{"type":"text","text":"tool /home/agent/project/work.txt Check work.txt\ntext Second session reply."}]}}'
ended_turn 4

trace_ok active2.trace "$session"
grep -v '^{"arguments":' active2.trace >active2.stripped
cat >active2.expected <<'EOF'
> tool /home/agent/project/work.txt Read work.txt
> text First session reply.
tool: Read work.txt (completed)
First session reply.
turn: - in, - out, - total, model fake-session-model
> tool /home/agent/project/work.txt Check work.txt
> text Second session reply.
tool: Check work.txt (completed)
Second session reply.
turn: - in, - out, - total, model fake-session-model
run: - in, - out, - total, cost -
EOF
if ! cmp -s active2.expected active2.stripped; then
  diff -u active2.expected active2.stripped >active2.diff || true
  fail "active ap trace $session after turn 2 didn't match expected transcript:" \
    active2.diff active2.trace
fi

request 5 '{"jsonrpc":"2.0","id":5,"method":"session/close","params":{"sessionId":"{session}"}}'
if [ "$answer" != '{"jsonrpc":"2.0","id":5,"result":{}}' ]; then
  fail "session/close didn't answer with an empty result:" client client.err
fi

exec 5>&-
reap "$client"
if [ "$status" -ne 0 ]; then
  fail "fake-client exited $status:" client client.err
fi
kill -TERM "$api" 2>/dev/null || true
reap "$api"
if [ "$status" -ne 143 ]; then
  fail "ap api exited $status, not as SIGTERM ends it:" api.out api.err
fi
runs=""

# Finished session keeps the same transcript and updates.
trace_ok finished.trace "$session"
if ! cmp -s active2.trace finished.trace; then
  diff -u active2.trace finished.trace >finished.diff || true
  fail "finished session trace differed from active trace after turn 2:" \
    finished.diff finished.trace
fi
trace_ok finished.json --json "$session"
check_json_transcript finished.json "$session"
updates_match_client finished.json client

# 4. Unknown run, `ap ps -a`, and transcript deletion on `ap rm <agent>`.
trace_missing unknown.out nosuchrn
trace_missing unknown.json.out --json nosuchrn

list_runs -a
for run_id in "$rich" "$plain" "$session"; do
  if ! grep -qE "^$run_id +traced +[^ ]+ +exited " ps.out; then
    fail "ap ps -a doesn't list finished run $run_id of traced:" ps.out
  fi
  if [ ! -f "$store/transcripts/$run_id" ]; then
    fail "transcript file for $run_id is missing before ap rm traced:"
  fi
done

if ! ap rm traced </dev/null >rm.out 2>rm.err; then
  fail "ap rm traced failed:" rm.out rm.err
fi
if [ -s rm.out ] || [ -s rm.err ]; then
  fail "ap rm traced produced unexpected output:" rm.out rm.err
fi

list_runs -a
for run_id in "$rich" "$plain" "$session"; do
  if grep -qE "^$run_id " ps.out; then
    fail "ap ps -a still lists $run_id after ap rm traced:" ps.out
  fi
  if [ -e "$store/transcripts/$run_id" ]; then
    fail "transcript file for $run_id still exists after ap rm traced:"
  fi
  trace_missing "deleted.$run_id.out" "$run_id"
  trace_missing "deleted.$run_id.json.out" --json "$run_id"
done
