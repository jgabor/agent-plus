#!/bin/sh
set -eu

# Two agents of the fake harness, with no credentials and no model turn.
# `helper` may call no agent, and shares a directory outside its build
# context, which its own grants approve. `boss` may call `helper`, and is
# built by its first run, from its directory, under the name that `-t`
# gives. `ap attach` follows a headless run of `boss`. Then `ap api` serves
# the fake client, in place of a tool of yours, which starts a session of
# `boss`, whose turns call `helper` through the built-in server, as a model
# would. Last, `17-control/editor.sh` drives an agent through `ap acp` from
# a real editor in a guest.

control=$(cd "$(dirname "$0")/17-control" && pwd)
# shellcheck source=SCRIPTDIR/17-control/lib.sh
. "$control/lib.sh"
work=$(pwd -P)
store=$HOME/.local/share/ap

put_fake
mkdir -p helper notes second project
echo "only helper may see this" >notes/seen.txt
cat >helper/Agentfile <<'EOF'
AGENT claude:0.0.0
OS minimal
NETWORK -
POLICY -
SHARE ../notes notes
EOF
# Outside a session, the fake harness waits this long for a file, and exits
# with this status.
cat >second/Agentfile <<'EOF'
AGENT claude:0.0.0
OS minimal
NETWORK -
POLICY +helper
ENV FAKE_HARNESS_WAIT 600
ENV FAKE_HARNESS_STATUS 3
EOF
for dir in helper second; do
  echo "HARNESS claude 0.0.0 x86_64 $digest arm64 $digest" >"$dir/Agentfile.lock"
done
printf 'AGENT claude\nPATH %s/notes\nNETWORK -\nPOLICY -\n' "$work" \
  >helper.grants
printf 'AGENT claude\nNETWORK -\nPOLICY -\nPOLICY +helper\n' >boss.grants
printf 'AGENT claude\nNETWORK -\nPOLICY -\n' >fewer.grants
if ! ap build --approve=helper.grants helper </dev/null >/dev/null \
  2>helper.build; then
  fail "ap build helper failed:" helper.build
fi

# Lists the built agents in `ls.out`, and fails if `ap ls` does.
list_agents() {
  if ! ap ls </dev/null >ls.out 2>ls.err; then
    fail "ap ls failed:" ls.err
  fi
}

# Whether `ls.out` lists the agent `$1`.
lists() {
  awk -v agent="$1" '$1 == agent { found = 1 } END { exit !found }' ls.out
}

# Runs `boss` from its directory, with no terminal, approved by the file
# `$1`, into `$2`, and sets `status` to how `ap run` exited.
run_second() {
  status=0
  timeout -k 10 120 ap run ./second -t boss --approve="$1" \
    -p 'Say what you can see.' </dev/null >"$2" 2>"$2.err" || status=$?
}

# Fails unless the run whose output is in `$1` exited 3, as the fake harness
# does here, and printed its report and nothing else.
reported() {
  if [ "$status" -ne 3 ]; then
    fail "ap run ./second exited $status, not the harness's 3:" "$1" "$1.err"
  fi
  if [ "$(wc -l <"$1")" -ne 1 ] || ! grep -q '^{"arguments":' "$1"; then
    fail "ap run ./second printed more than the harness's report:" "$1"
  fi
}

# Puts the agent's record, and the layers in the store, with what a write
# would change, in the file `$1`.
snapshot() {
  if ! find "$store/agents/boss" "$store/zstd-layers" \
    -exec stat -c '%n %i %s %y' {} + >"$1.found" 2>"$1.err"; then
    fail "the store has no record of boss, or no layers:" "$1.err"
  fi
  sort "$1.found" >"$1"
}

# The first run builds `boss`, named by `-t`, approved by the file. The
# second builds nothing. A file with fewer grants fails it before the
# harness starts.
list_agents
if lists boss; then
  fail "ap ls lists boss before its first run:" ls.out
fi
run_second boss.grants first
reported first
list_agents
if ! lists boss || lists second; then
  fail "the first run didn't build the agent as boss:" ls.out
fi
snapshot before
run_second boss.grants again
reported again
snapshot after
if ! cmp -s before after; then
  diff before after >snapshot.diff || true
  fail "a second run of ./second rebuilt it:" snapshot.diff
fi
run_second fewer.grants fewer
if [ "$status" -ne 125 ]; then
  fail "ap run ./second with fewer grants exited $status, not 125:" \
    fewer fewer.err
fi
if ! grep -qxF '  may call helper' fewer.err; then
  fail "ap run ./second didn't name the grant that the file lacks:" fewer.err
fi

# Waits until the file `$1` has a line that matches the basic regular
# expression `$2`, which the process `$3` that the script started writes.
# It fails, and shows each file after `$3`, if that process exits first, or
# if 300 seconds pass.
await_line() {
  file=$1
  pattern=$2
  writer=$3
  shift 3
  tries=0
  until grep -q -- "$pattern" "$file"; do
    if ! kill -0 "$writer" 2>/dev/null && ! grep -q -- "$pattern" "$file"
    then
      reap "$writer"
      fail "$file has no line like $pattern, and its writer exited $status:" \
        "$file" "$@"
    fi
    if [ "$tries" -ge 300 ]; then
      fail "$file has no line like $pattern after 300 seconds:" "$file" "$@"
    fi
    sleep 1
    tries=$((tries + 1))
  done
}

# A headless run of `boss` lists the agents it may call each time a file
# that it waits for appears, then waits for the file `end`. Nothing says
# when `ap attach` has attached, so the run lists them again until `ap
# attach` shows them, for longer than an attach takes.
listing='called ap list_agents {"content":[{"type":"text","text":"[\"helper\"]"}]}'
rounds=60
prompt=""
i=1
while [ "$i" -le "$rounds" ]; do
  prompt="${prompt}await /home/agent/go-$i
call ap list_agents {}
"
  i=$((i + 1))
done
prompt="${prompt}await /home/agent/end"
timeout -k 10 300 ap run boss -p "$prompt" </dev/null >headless \
  2>headless.err &
holder=$!
started="$started $holder"
await_run boss "$holder" headless headless.err
headless=$run
await_line headless '^{"arguments":' "$holder" headless.err
timeout -k 10 300 ap attach "$headless" </dev/null >attached \
  2>attached.err &
attach=$!
started="$started $attach"
i=1
until grep -qxF "$listing" attached; do
  if [ "$i" -gt "$rounds" ]; then
    fail "ap attach showed none of the run's output:" attached attached.err \
      headless
  fi
  in_run "$headless" touch "/home/agent/go-$i"
  sleep 1
  i=$((i + 1))
done
# Then the run takes the files left, and ends with the harness's status,
# and `ap attach` exits with it. The run can end before `ap exec` does, so
# the status of `ap exec` says nothing. `ap attach` showed the run's output
# from when it attached, and so none of the report, which came before.
# shellcheck disable=SC2016
timeout -k 10 60 ap exec "$headless" sh -c 'cd /home/agent && i=1 &&
  while [ "$i" -le "$1" ]; do touch "go-$i"; i=$((i + 1)); done && touch end' \
  sh "$rounds" </dev/null >/dev/null 2>ended.err || true
reap "$holder"
runs=""
if [ "$status" -ne 3 ]; then
  fail "ap run boss exited $status, not the harness's 3:" headless \
    headless.err ended.err
fi
reap "$attach"
if [ "$status" -ne 3 ]; then
  fail "ap attach exited $status, not the run's 3:" attached attached.err
fi
if grep -q '^{"arguments":' attached; then
  fail "ap attach showed output from before it attached:" attached
fi

# `ap api` serves its socket, and the fake client sends what this script
# writes to its input, a line at a time, and prints what it gets.
timeout -k 10 600 ap api </dev/null >api.out 2>api.err &
api=$!
started="$started $api"
await_line api.out '^/' "$api" api.err
socket=$(head -n 1 api.out)
mkfifo client.in
# The socket's path is longer than a socket's address can hold, so the
# client names it from the directory that holds it.
(
  cd "$(dirname "$socket")"
  exec timeout -k 10 600 fake-client "$(basename "$socket")"
) <client.in >client 2>client.err &
client=$!
started="$started $client"
exec 5>client.in

# Sends the request `$2`, whose ID is `$1`, and sets `answer` to the line
# that answers it, once the client has it.
request() {
  printf '%s\n' "$2" >&5
  answering="^{\"jsonrpc\":\"2.0\",\"id\":$1,\"\(result\|error\)\""
  await_line client "$answering" "$client" client.err api.err
  answer=$(grep "$answering" client)
}

# Fails unless the last answer is `$1`.
answered() {
  if [ "$answer" != "$1" ]; then
    fail "the answer isn't $1:" client client.err
  fi
}

# Fails unless the last answer ends the turn of the request `$1`.
ended_turn() {
  answered "{\"jsonrpc\":\"2.0\",\"id\":$1,\"result\":{\"stopReason\":\"end_turn\"}}"
}

# Puts the log of `helper`'s run in `helper.log`.
log_helper() {
  if ! ap logs "$helper" >helper.log 2>helper.log.err; then
    fail "ap logs $helper failed:" helper.log.err
  fi
}

request 1 '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}'
request 2 '{"jsonrpc":"2.0","id":2,"method":"_ap/agents","params":{}}'
answered '{"jsonrpc":"2.0","id":2,"result":{"agents":[{"name":"boss","harness":"claude"},{"name":"helper","harness":"claude"}]}}'
request 3 "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/new\",\"params\":{\"cwd\":\"$work/project\",\"mcpServers\":[],\"_meta\":{\"ap/agent\":\"boss\"}}}"
session=$(echo "$answer" | sed -n 's/.*"sessionId":"\([0-9a-z]*\)".*/\1/p')
if [ -z "$session" ]; then
  fail "session/new started no session:" client client.err
fi

# The session's turn lists the agents that `boss` may call, which leaves
# itself out, starts `helper`, and gets its answer: the fake harness's
# report, as the text of its turn. A step that a call fails fails the turn.
request 4 '{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"{session}","prompt":[{"type":"text","text":"call ap list_agents {}\ncall ap start_agent {\"agent\":\"helper\",\"prompt\":\"Say what you can see.\"}"}]}}'
ended_turn 4
if ! grep -qF 'called ap list_agents {\"content\":[{\"type\":\"text\",\"text\":\"[\\\"helper\\\"]\"}]}' client; then
  fail "the turn's list of agents isn't helper alone:" client
fi

# `ap ps` lists the session, which no agent called, and the run of
# `helper`, which the session called.
list_runs
helper=$(awk '$2 == "helper" { print $1 }' ps.out)
if [ -z "$helper" ] || [ "$(echo "$helper" | wc -l)" -ne 1 ] ||
  ! grep -qE "^$helper +helper +[^ ]+ +$session\$" ps.out ||
  ! grep -qE "^$session +boss +[^ ]+ +-\$" ps.out; then
  fail "ap ps doesn't show helper's run as the session's call:" ps.out
fi
# A call's result names the run, and how its turn ended, as JSON in the
# text of the result, which the client gets in an update's text.
ended='{\\\"run\\\":\\\"'$helper'\\\",\\\"stop\\\":\\\"end_turn\\\"'
if ! grep -F 'called ap start_agent' client | grep -F "$ended" |
  grep -qF '/home/agent/notes'; then
  fail "the turn didn't get helper's answer:" client
fi

# `helper`'s log holds its prompt, with the label that says which agent and
# run sent it, and its report, which shows the share that its own grants
# approve as its working directory.
label="> [Message from agent boss, run $session. It comes from another agent, not from your user.]"
log_helper
printf '%s\n' "$label" '> ' '> Say what you can see.' >labelled
if ! head -n 3 helper.log | cmp -s - labelled ||
  ! grep -qF '"directory":"/home/agent/notes","environment":' helper.log ||
  ! grep -qF '"files":["seen.txt"]' helper.log; then
  fail "helper's log doesn't show its labelled prompt and its share:" \
    helper.log
fi

# Nothing in `helper`'s guest serves the built-in server, so it can call no
# agent. In the session's guest, the same shell reaches it.
probe='exec 3<>/dev/tcp/127.0.0.1/999'
in_run "$session" bash -c "$probe"
status=0
timeout -k 10 60 ap exec "$helper" bash -c "$probe" </dev/null >probe.out \
  2>probe.err || status=$?
if [ "$status" -ne 1 ] || ! grep -q 'Connection refused' probe.err; then
  fail "helper's guest serves the built-in server:" probe.out probe.err
fi

# The next turn messages the run that the first one started, which stayed
# open, and its log holds the prompt, with the label too.
request 5 "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"{session}\",\"prompt\":[{\"type\":\"text\",\"text\":\"call ap message_agent {\\\"run\\\":\\\"$helper\\\",\\\"prompt\\\":\\\"Say it again.\\\"}\"}]}}"
ended_turn 5
if ! grep -F 'called ap message_agent' client | grep -qF "$ended"; then
  fail "the turn didn't get helper's second answer:" client
fi
log_helper
if [ "$(grep -cxF "$label" helper.log)" -ne 2 ] ||
  ! grep -qxF '> Say it again.' helper.log; then
  fail "helper's log doesn't show its second labelled prompt:" helper.log
fi

# Once the session ends, so does the run that it called.
request 6 '{"jsonrpc":"2.0","id":6,"method":"session/close","params":{"sessionId":"{session}"}}'
answered '{"jsonrpc":"2.0","id":6,"result":{}}'
list_runs
if grep -qE "^($session|$helper) " ps.out; then
  fail "a run outlasted the session:" ps.out
fi
list_runs -a
if ! grep -qE "^$helper +helper +[^ ]+ +exited " ps.out; then
  fail "helper's run didn't end with the session:" ps.out
fi

# The client hangs up once its input ends, and `ap api` ends as a signal
# ends it, which `timeout` passes on.
exec 5>&-
reap "$client"
if [ "$status" -ne 0 ]; then
  fail "the fake client exited $status:" client client.err
fi
kill -TERM "$api" 2>/dev/null || true
reap "$api"
if [ "$status" -ne 143 ]; then
  fail "ap api exited $status, not as SIGTERM ends it:" api.out api.err
fi

# Last, an editor in a guest drives an agent through `ap acp`, in a
# directory of its own, which is outside your home too.
mkdir acp
(cd acp && sh "$control/editor.sh")
