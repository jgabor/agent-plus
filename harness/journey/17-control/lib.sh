# shellcheck shell=sh
# What step 17's scripts share. Each sources this file, and runs as a
# process of its own.

# The download cache that steps 7 and 8 share.
cache=$XDG_CACHE_HOME/ap

# Prints the SHA-256 of the file `$1`.
sha256() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$1" | cut -d ' ' -f 1
  else
    shasum -a 256 "$1" | cut -d ' ' -f 1
  fi
}

# Puts the fake harness, which the journey puts next to `ap`, in the
# download cache by its digest, and sets `digest` to that digest. An agent
# whose lockfile pins `claude 0.0.0` by it reaches it as its Claude Code, as
# in step 7, so its build fetches nothing.
put_fake() {
  fake=$(command -v fake-harness)
  digest=$(sha256 "$fake")
  mkdir -p "$cache"
  cp "$fake" "$cache/$digest"
}

# Fails with `$1`, and shows each file after it.
fail() {
  echo "$1" >&2
  shift
  for shown in "$@"; do
    echo "--- $shown" >&2
    cat "$shown" >&2 || true
  done
  exit 1
}

# The processes that the script started, and the runs it holds open, so
# that none outlasts it. Each `ap` here runs under a timeout too, which stops
# the VMs it holds.
started=""
runs=""
cleanup() {
  for held in $runs; do
    timeout -k 5 30 ap stop "$held" >/dev/null 2>&1 || true
  done
  for pid in $started; do
    kill "$pid" 2>/dev/null || true
  done
  for pid in $started; do
    wait "$pid" 2>/dev/null || true
  done
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# Waits for the process `$1` that the script started, sets `status` to how
# it exited, and forgets it, so that `cleanup` sends its ID no signal.
reap() {
  status=0
  wait "$1" || status=$?
  left=""
  for pid in $started; do
    if [ "$pid" != "$1" ]; then
      left="$left $pid"
    fi
  done
  started=$left
}

# Waits until `ap ps` lists a run of the agent `$1`, which the process `$2`
# that the script started holds, sets `run` to its name, and adds it to the
# runs that `cleanup` stops. It fails, and shows each file after `$2`, if
# that process exits first, or if 60 seconds pass.
await_run() {
  agent=$1
  holder=$2
  shift 2
  run=""
  tries=0
  while [ -z "$run" ]; do
    if ! kill -0 "$holder" 2>/dev/null; then
      reap "$holder"
      fail "ap run $agent exited $status before it showed up in ap ps:" "$@"
    fi
    if [ "$tries" -ge 60 ]; then
      ap ps >ps.out 2>&1 || true
      fail "ap run $agent didn't show up in ap ps within 60 seconds:" \
        "$@" ps.out
    fi
    sleep 1
    tries=$((tries + 1))
    run=$(ap ps 2>/dev/null |
      awk -v agent="$agent" '$2 == agent { print $1; exit }')
  done
  runs="$runs $run"
}

# Lists the active runs in `ps.out`, or with `-a`, the finished runs too,
# and fails if `ap ps` does.
# shellcheck disable=SC2120
list_runs() {
  if ! ap ps "$@" >ps.out 2>ps.err; then
    fail "ap ps $* failed:" ps.err
  fi
}

# Runs `$2...` in the run `$1`, with no input, and fails unless it exits 0.
in_run() {
  target=$1
  shift
  if ! timeout -k 10 60 ap exec "$target" "$@" </dev/null >exec.out \
    2>exec.err; then
    fail "ap exec $target $* failed:" exec.out exec.err
  fi
}
