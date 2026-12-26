#!/bin/sh
set -eu

# Proves model locking end to end with the fake harness and fake client, using
# Agentfiles with no `NETWORK` line and no `POLICY` line:
# 1. `ap build` of an agent with `MODEL fast` writes a lockfile with no `MODEL` line.
# 2. A headless `ap run` leaves the lockfile as it was.
# 3. A session through `ap api` adds `MODEL fast <model>`, changes no other line,
#    and says so on standard error.
# 4. `ap build` then builds nothing and keeps the line.
# 5. A second session changes nothing and says nothing about the model.
# 6. After the alias moves, a session through `ap acp` runs to `end_turn`,
#    standard error has one line naming the run, both models, and `ap update`,
#    and the lockfile still holds the first model.
# 7. `ap update` leaves no `MODEL` line, and the next session records the new model.
# 8. A build after `MODEL` changes in the Agentfile drops the line.
# 9. An agent with no `MODEL` line gets a line starting with `MODEL -`.
# 10. A report with a space or newline adds no line, and standard error says why.

control=$(cd "$(dirname "$0")/17-control" && pwd)
# shellcheck source=SCRIPTDIR/17-control/lib.sh
. "$control/lib.sh"
work=$(pwd -P)
store=$HOME/.local/share/ap

put_fake
mkdir -p aliased defaulted project

cat >aliased/Agentfile <<'EOF'
AGENT claude:0.0.0
OS minimal
MODEL fast
ENV FAKE_HARNESS_MODEL_FILE model.txt
EOF
echo "HARNESS claude 0.0.0 x86_64 $digest arm64 $digest" >aliased/Agentfile.lock
printf 'AGENT claude\nNETWORK -\nPOLICY -\n' >grants

# Puts the record of agent `$1` and the store's layers, with what a write would
# change, in `$2`.
snapshot() {
  if ! find "$store/agents/$1" "$store/zstd-layers" \
    -exec stat -c '%n %i %s %y' {} + >"$2.found" 2>"$2.err"; then
    fail "the store has no record of $1, or no layers:" "$2.err"
  fi
  sort "$2.found" >"$2"
}

# Waits until `ap api` prints its socket path on `$1`, failing if `$2` exits
# first or 60 seconds pass.
await_socket() {
  file=$1
  pid=$2
  err=$3
  tries=0
  until grep -q '^/' "$file"; do
    if ! kill -0 "$pid" 2>/dev/null && ! grep -q '^/' "$file"; then
      reap "$pid"
      fail "ap api exited $status before printing its socket:" "$file" "$err"
    fi
    if [ "$tries" -ge 60 ]; then
      fail "ap api didn't print its socket within 60 seconds:" "$file" "$err"
    fi
    sleep 1
    tries=$((tries + 1))
  done
}

# Checks that a fake-client transcript in `$1` opened a session, finished its
# prompt with `end_turn`, and closed cleanly. Shows each file after `$1` on
# failure. Sets `session` to its ID.
check_session() {
  out=$1
  shift
  session=$(grep '^{"jsonrpc":"2.0","id":2,"result":' "$out" |
    sed -n 's/.*"sessionId":"\([0-9a-z]*\)".*/\1/p')
  if [ -z "$session" ]; then
    fail "session/new started no session:" "$out" "$@"
  fi
  if ! grep -qxF '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}' \
    "$out"; then
    fail "session/prompt didn't end with end_turn:" "$out" "$@"
  fi
  if ! grep -qxF '{"jsonrpc":"2.0","id":4,"result":{}}' "$out"; then
    fail "session/close didn't answer with an empty result:" "$out" "$@"
  fi
}

# Runs one session of `$1` through `ap api`, saving stdout to `$2` and client
# stderr to `$2.err`.
api_session() {
  agent=$1
  out=$2
  if ! (
    cd "$(dirname "$socket")"
    exec timeout -k 10 120 fake-client "$(basename "$socket")"
  ) >"$out" 2>"$out.err" <<EOF
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"$work/project","mcpServers":[],"_meta":{"ap/agent":"$agent"}}}
{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"{session}","prompt":[{"type":"text","text":"Say hi."}]}}
{"jsonrpc":"2.0","id":4,"method":"session/close","params":{"sessionId":"{session}"}}
EOF
  then
    fail "fake-client against ap api for $agent failed:" "$out" "$out.err" api.err
  fi
  check_session "$out" "$out.err" api.err
}

# Runs one session of `$1` through `ap acp`, saving stdout to `$2` and
# `ap acp`'s stderr to `$2.err`.
acp_session() {
  agent=$1
  out=$2
  if ! timeout -k 10 120 fake-client -- ap acp "$agent" >"$out" 2>"$out.err" <<EOF
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"$work/project","mcpServers":[]}}
{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"{session}","prompt":[{"type":"text","text":"Say hi."}]}}
{"jsonrpc":"2.0","id":4,"method":"session/close","params":{"sessionId":"{session}"}}
EOF
  then
    fail "fake-client -- ap acp $agent failed:" "$out" "$out.err"
  fi
  check_session "$out" "$out.err"
}

# Fails unless the file `$1` holds exactly `$2` plus the line `$3`.
expect_lock_with_model() {
  actual=$1
  base=$2
  model_line=$3
  {
    cat "$base"
    printf '%s\n' "$model_line"
  } >expected.lock
  if ! cmp -s expected.lock "$actual"; then
    diff -u expected.lock "$actual" >lock.diff || true
    fail "$actual didn't match expected lockfile with $model_line:" \
      lock.diff "$actual"
  fi
}

# 1. `ap build` of an agent with `MODEL fast` writes a lockfile with no `MODEL` line.
if ! ap build --approve=grants aliased </dev/null >aliased.build \
  2>aliased.build.err; then
  fail "ap build aliased failed:" aliased.build aliased.build.err
fi
if grep -q '^MODEL ' aliased/Agentfile.lock; then
  fail "ap build wrote a MODEL line in aliased/Agentfile.lock:" \
    aliased/Agentfile.lock
fi
if ! grep -q '^HARNESS claude 0\.0\.0 ' aliased/Agentfile.lock ||
  ! grep -q '^OS minimal ' aliased/Agentfile.lock; then
  fail "ap build didn't write HARNESS and OS lines in aliased/Agentfile.lock:" \
    aliased/Agentfile.lock
fi
cp aliased/Agentfile.lock lock.before
before_ino=$(stat -c '%i' aliased/Agentfile.lock)

# 2. A headless `ap run` leaves the lockfile as it was.
if ! timeout -k 10 120 ap run aliased -p 'Say hi.' </dev/null >headless.out \
  2>headless.err; then
  fail "headless ap run aliased failed:" headless.out headless.err
fi
if [ "$(wc -l <headless.out)" -ne 1 ] ||
  ! grep -q '^{"arguments":' headless.out; then
  fail "headless ap run didn't print the fake harness's report:" headless.out
fi
if [ -s headless.err ]; then
  fail "headless ap run wrote unexpected standard error:" headless.err
fi
if ! cmp -s lock.before aliased/Agentfile.lock ||
  [ "$(stat -c '%i' aliased/Agentfile.lock)" != "$before_ino" ]; then
  fail "headless ap run changed aliased/Agentfile.lock:" aliased/Agentfile.lock
fi

# 3. A session through `ap api` adds `MODEL fast` and the model that the fake
# harness reported, changes no other line, and says so on standard error.
printf '%s\n' fake-model-1 >project/model.txt
timeout -k 10 300 ap api </dev/null >api.out 2>api.err &
api=$!
started="$started $api"
await_socket api.out "$api" api.err
socket=$(head -n 1 api.out)

api_session aliased api1
expect_lock_with_model aliased/Agentfile.lock lock.before \
  'MODEL fast fake-model-1'
if [ "$(wc -l <api.err)" -ne 1 ] ||
  ! grep -qF "$session" api.err ||
  ! grep -qF 'fake-model-1' api.err; then
  fail "ap api didn't report recording fake-model-1 in one line on stderr:" \
    api.err
fi
cp aliased/Agentfile.lock lock.recorded
cp api.err api.err.after1

# 4. `ap build` then builds nothing and keeps the line.
snapshot aliased before.store
if ! ap build aliased </dev/null >rebuild.out 2>rebuild.err; then
  fail "ap build aliased after recording model failed:" rebuild.out rebuild.err
fi
if grep -q '^built \|^fetched ' rebuild.out ||
  ! grep -q '^hit ' rebuild.out; then
  fail "ap build after recording model rebuilt layers:" rebuild.out
fi
snapshot aliased after.store
if ! cmp -s before.store after.store; then
  diff -u before.store after.store >store.diff || true
  fail "ap build after recording model touched the store:" store.diff
fi
if ! cmp -s lock.recorded aliased/Agentfile.lock; then
  diff -u lock.recorded aliased/Agentfile.lock >lock.diff || true
  fail "ap build didn't keep the recorded MODEL line:" lock.diff
fi

# 5. A second session changes nothing and says nothing about the model.
recorded_ino=$(stat -c '%i' aliased/Agentfile.lock)
api_session aliased api2
if ! cmp -s lock.recorded aliased/Agentfile.lock ||
  [ "$(stat -c '%i' aliased/Agentfile.lock)" != "$recorded_ino" ]; then
  fail "a second session with the same model changed aliased/Agentfile.lock:" \
    aliased/Agentfile.lock
fi
if ! cmp -s api.err.after1 api.err; then
  diff -u api.err.after1 api.err >api.err.diff || true
  fail "a second session with the same model wrote to stderr:" api.err.diff
fi

kill -TERM "$api" 2>/dev/null || true
reap "$api"
if [ "$status" -ne 143 ]; then
  fail "ap api exited $status, not as SIGTERM ends it:" api.out api.err
fi

# 6. After the alias moves, a session through `ap acp` runs to the end of its
# turn, standard error has one line naming the run, both models, and
# `ap update`, and the lockfile still holds the first model.
printf '%s\n' fake-model-2 >project/model.txt
acp_session aliased acp_diff
if [ "$(wc -l <acp_diff.err)" -ne 1 ] ||
  ! grep -qF "$session" acp_diff.err ||
  ! grep -qF 'fake-model-1' acp_diff.err ||
  ! grep -qF 'fake-model-2' acp_diff.err ||
  ! grep -qF 'ap update' acp_diff.err; then
  fail "ap acp stderr didn't name the run, both models, and ap update in one line:" \
    acp_diff.err
fi
if ! cmp -s lock.recorded aliased/Agentfile.lock ||
  [ "$(stat -c '%i' aliased/Agentfile.lock)" != "$recorded_ino" ]; then
  fail "a differing model report changed aliased/Agentfile.lock:" \
    aliased/Agentfile.lock
fi

# 7. `ap update` leaves no `MODEL` line, and the next session records the new model.
if ! ap update aliased </dev/null >update.out 2>update.err; then
  fail "ap update aliased failed:" update.out update.err
fi
if ! cmp -s lock.before aliased/Agentfile.lock; then
  diff -u lock.before aliased/Agentfile.lock >lock.diff || true
  fail "ap update didn't drop the MODEL line:" lock.diff aliased/Agentfile.lock
fi
acp_session aliased acp_updated
expect_lock_with_model aliased/Agentfile.lock lock.before \
  'MODEL fast fake-model-2'
if [ "$(wc -l <acp_updated.err)" -ne 1 ] ||
  ! grep -qF "$session" acp_updated.err ||
  ! grep -qF 'fake-model-2' acp_updated.err; then
  fail "session after ap update didn't report recording fake-model-2 in one line:" \
    acp_updated.err
fi

# 8. A build after `MODEL` changes in the Agentfile drops the line.
cat >aliased/Agentfile <<'EOF'
AGENT claude:0.0.0
OS minimal
MODEL deep
ENV FAKE_HARNESS_MODEL_FILE model.txt
EOF
if ! ap build aliased </dev/null >changed.out 2>changed.err; then
  fail "ap build aliased after MODEL change failed:" changed.out changed.err
fi
if ! cmp -s lock.before aliased/Agentfile.lock; then
  diff -u lock.before aliased/Agentfile.lock >lock.diff || true
  fail "ap build after MODEL change didn't drop the MODEL line:" \
    lock.diff aliased/Agentfile.lock
fi

# 9. An agent with no `MODEL` line gets a line starting with `MODEL -`.
cat >defaulted/Agentfile <<'EOF'
AGENT claude:0.0.0
OS minimal
ENV FAKE_HARNESS_MODEL_FILE model.txt
EOF
echo "HARNESS claude 0.0.0 x86_64 $digest arm64 $digest" >defaulted/Agentfile.lock
if ! ap build --approve=grants defaulted </dev/null >defaulted.build \
  2>defaulted.build.err; then
  fail "ap build defaulted failed:" defaulted.build defaulted.build.err
fi
if grep -q '^MODEL ' defaulted/Agentfile.lock; then
  fail "ap build wrote a MODEL line in defaulted/Agentfile.lock:" \
    defaulted/Agentfile.lock
fi
cp defaulted/Agentfile.lock default.lock.before
printf '%s\n' fake-default-1 >project/model.txt
acp_session defaulted acp_default
expect_lock_with_model defaulted/Agentfile.lock default.lock.before \
  'MODEL - fake-default-1'
if [ "$(wc -l <acp_default.err)" -ne 1 ] ||
  ! grep -qF "$session" acp_default.err ||
  ! grep -qF 'fake-default-1' acp_default.err; then
  fail "session of defaulted agent didn't report recording fake-default-1:" \
    acp_default.err
fi

# 10. A report with a space or newline adds no line, and standard error says why.
printf '%s\n' 'bad model' >project/model.txt
acp_session aliased acp_space
if ! cmp -s lock.before aliased/Agentfile.lock; then
  fail "a model report with a space changed aliased/Agentfile.lock:" \
    aliased/Agentfile.lock
fi
if [ "$(wc -l <acp_space.err)" -ne 1 ] ||
  ! grep -qF "$session" acp_space.err ||
  ! grep -qF 'invalid model' acp_space.err ||
  ! grep -qF 'bad model' acp_space.err; then
  fail "ap acp didn't say why a report with a space was ignored:" acp_space.err
fi

printf 'bad\nmodel\n' >project/model.txt
acp_session aliased acp_newline
if ! cmp -s lock.before aliased/Agentfile.lock; then
  fail "a model report with a newline changed aliased/Agentfile.lock:" \
    aliased/Agentfile.lock
fi
if [ "$(wc -l <acp_newline.err)" -ne 1 ] ||
  ! grep -qF "$session" acp_newline.err ||
  ! grep -qF 'invalid model' acp_newline.err ||
  ! grep -qF 'bad\u{a}model' acp_newline.err; then
  fail "ap acp didn't say why a report with a newline was ignored:" \
    acp_newline.err
fi
