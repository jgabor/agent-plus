#!/bin/sh
set -eu

# Runs the fake harness as Claude Code in three agents, each run a fresh VM.
# The first, with `AUTH login` and `PERSIST sessions`, signs in and speaks
# in a session, and the next run finds both, and `ap run --resume` resumes
# that session. The second, with `PERSIST home`, finds a file in its home
# from its first run. `ap reset` empties each, and refuses while a run has
# pending changes. The third serves a page in the guest, which the host
# reaches through `PORT`, with the host's `curl`. Nothing signs in to a real
# account, and nothing needs the internet.

# The journey puts the fake harness next to `ap`. It reaches each agent as
# its Claude Code, as in step 7.
fake=$(command -v fake-harness)
if command -v sha256sum >/dev/null; then
  digest=$(sha256sum "$fake" | cut -d ' ' -f 1)
else
  digest=$(shasum -a 256 "$fake" | cut -d ' ' -f 1)
fi
mkdir -p "$XDG_CACHE_HOME/ap"
cp "$fake" "$XDG_CACHE_HOME/ap/$digest"
printf 'AGENT claude\nNETWORK -\nPOLICY -\n' >grants

# Builds the agent `$1`, with the lines in `$2` after the ones every agent
# here has.
build() {
  mkdir -p "$1"
  printf 'AGENT claude:0.0.0\nOS minimal\nNETWORK -\n%s' "$2" >"$1/Agentfile"
  echo "HARNESS claude 0.0.0 x86_64 $digest arm64 $digest" >"$1/Agentfile.lock"
  if ! ap build --approve=grants "$1" </dev/null >/dev/null 2>"$1.build"; then
    echo "ap build $1 failed:" >&2
    cat "$1.build" >&2
    exit 1
  fi
}

# Runs `ap run` headless, with the arguments after `$1` and `$2`, into `$1`
# and `$1.err`, and fails unless it exits `$2`. The timeout stops a run that
# hangs, and with it the VM that its `ap run` holds.
run() {
  out=$1
  expected=$2
  shift 2
  status=0
  timeout -k 10 120 ap run "$@" </dev/null >"$out" 2>"$out.err" ||
    status=$?
  if [ "$status" -ne "$expected" ]; then
    echo "ap run $* exited $status, not $expected:" >&2
    cat "$out" "$out.err" >&2
    exit 1
  fi
}

# Fails unless the file `$1` has `$2`, and says that it should have.
says() {
  if ! grep -qF -- "$2" "$1"; then
    echo "$1 should have $2, and doesn't:" >&2
    cat "$1" >&2
    exit 1
  fi
}

# Fails if the file `$1` has `$2`, and says why it shouldn't.
lacks() {
  if grep -qF -- "$2" "$1"; then
    echo "$1 has $2, and shouldn't, because $3:" >&2
    cat "$1" >&2
    exit 1
  fi
}

# Runs `ap` with the arguments after `$1` into `$1` and `$1.err`, and fails
# unless it exits 0 and prints nothing.
quiet() {
  out=$1
  shift
  if ! timeout -k 5 60 ap "$@" </dev/null >"$out" 2>"$out.err" ||
    [ -s "$out" ] || [ -s "$out.err" ]; then
    echo "ap $* should print nothing and exit 0:" >&2
    cat "$out" "$out.err" >&2
    exit 1
  fi
}

# A sign-in and a session survive a restart.
build signed 'AUTH login
PERSIST sessions
'
run fresh 1 signed -p signed-in
says fresh.err 'not signed in'
run first 0 signed -p 'sign-in journey token
say remember the journey'
run second 0 signed -p signed-in
says second 'signed in as journey token'
says second 'remember the journey'
session=$(head -n 1 second |
  sed -n 's|.*"-home-agent/\([0-9a-f-]*\)\.jsonl".*|\1|p')
if [ -z "$session" ]; then
  echo "the second run has no session from the first:" >&2
  cat second >&2
  exit 1
fi
run resumed 0 --resume signed -p 'say again'
says resumed "\"--resume\",\"$session\""
quiet signed.reset reset signed
run reset 1 signed -p signed-in
says reset.err 'not signed in'
says reset '"sessions":{}'

# A home survives a restart, and `ap reset` keeps it while a run has pending
# changes.
build home 'PERSIST home
'
run home1 0 home -p 'put note.txt kept in the home'
lacks home1 '"note.txt"' 'the agent writes it after it reports'
run home2 0 home -p 'Say what you can see.'
says home2 '"note.txt"'
mkdir -p project
run pending 0 home --share project -p 'put draft.txt left pending'
# It exits 1, and lists the one run that has them.
status=0
timeout -k 5 60 ap reset home </dev/null >refused 2>refused.err || status=$?
if [ "$status" -ne 1 ] || [ -s refused ] || [ "$(wc -l <refused.err)" -ne 2 ] ||
  [ -z "$(sed -n 2p refused.err)" ]; then
  echo "ap reset home exited $status, and should refuse pending changes:" >&2
  cat refused refused.err >&2
  exit 1
fi
says refused.err 'has pending changes, so nothing is reset'
run home3 0 home -p 'Say what you can see.'
says home3 '"note.txt"'
quiet home.reset reset --force home
run home4 0 home -p 'Say what you can see.'
lacks home4 '"note.txt"' 'ap reset deleted the home'

# A page the agent serves reaches the host through `PORT`. When port 8015 is
# taken on the host, `ap` takes the next free one, so the URL is the one it
# prints.
build web 'PORT 8015
'
served=""
cleanup() {
  if [ -n "$served" ]; then
    kill "$served" 2>/dev/null || true
    wait "$served" 2>/dev/null || true
  fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
timeout -k 10 120 ap run web -p 'serve 8015 hello from the guest' \
  </dev/null >web.out 2>web.err &
served=$!
tries=0
until grep -qxF 'serving http://127.0.0.1:8015/' web.out; do
  if [ "$tries" -ge 60 ] || ! kill -0 "$served" 2>/dev/null; then
    echo "the agent didn't serve port 8015 within 60 seconds:" >&2
    cat web.out web.err >&2
    exit 1
  fi
  sleep 1
  tries=$((tries + 1))
done
url=$(sed -n \
  's|^ap: forwarding \(http://127\.0\.0\.1:[0-9]*/\) to port 8015 in the guest$|\1|p' \
  web.err)
if [ -z "$url" ]; then
  echo "ap run didn't print the URL of port 8015:" >&2
  cat web.err >&2
  exit 1
fi
if ! curl -fsS --max-time 30 "$url" >page 2>page.err; then
  echo "the host couldn't reach $url:" >&2
  cat page.err web.out web.err >&2
  exit 1
fi
if [ "$(cat page)" != 'hello from the guest' ]; then
  echo "$url didn't serve the agent's page:" >&2
  cat page >&2
  exit 1
fi
status=0
wait "$served" || status=$?
served=""
if [ "$status" -ne 0 ]; then
  echo "ap run web exited $status after it served its page:" >&2
  cat web.out web.err >&2
  exit 1
fi
