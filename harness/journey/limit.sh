# shellcheck shell=sh
# How a step limits what it runs with the tools that each host has, because not
# every host has a `timeout`.

# Ends process `$1` if it still runs after `$2` seconds: a guard against a
# hang, which also ends what the script left running if it dies without its
# trap. It asks with `SIGHUP`, so that `ap run` stops its VM, and sends
# `SIGKILL` 10 seconds later. So a run that it ended has the status 129 or 137,
# and never 143, which is what a run that `ap stop` ended has. It looks each
# second, so it ends soon after the process does.
guard() {
  (
    left=$2
    while [ "$left" -gt 0 ]; do
      kill -0 "$1" 2>/dev/null || exit 0
      sleep 1
      left=$((left - 1))
    done
    kill -HUP "$1" && sleep 10 && kill -KILL "$1"
  ) </dev/null >/dev/null 2>&1 &
}

# Runs the command that follows `$1` for at most `$1` seconds, as `guard`
# says, and returns its status.
limited() {
  seconds=$1
  shift
  "$@" &
  limited=$!
  guard "$limited" "$seconds"
  wait "$limited"
}
