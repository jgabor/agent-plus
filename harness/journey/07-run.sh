#!/bin/sh
set -eu

# The journey puts the fake harness next to `ap`. It reaches the agent as its
# Claude Code: the lockfile pins it by version and digest, and the download
# cache already holds it by that digest, so the build fetches nothing.
fake=$(command -v fake-harness)
if command -v sha256sum >/dev/null; then
  digest=$(sha256sum "$fake" | cut -d ' ' -f 1)
else
  digest=$(shasum -a 256 "$fake" | cut -d ' ' -f 1)
fi
mkdir -p "$XDG_CACHE_HOME/ap" fake
cp "$fake" "$XDG_CACHE_HOME/ap/$digest"

cat >fake/Agentfile <<'EOF'
AGENT claude:0.0.0
OS minimal
NETWORK -
ENV FAKE_HARNESS_WRITE ran
ENV FAKE_HARNESS_STATUS 3
EOF
echo "HARNESS claude 0.0.0 x86_64 $digest arm64 $digest" >fake/Agentfile.lock
printf 'AGENT claude\nNETWORK -\nPOLICY -\n' >grants
ap build --approve=grants fake </dev/null >/dev/null

prompt="Say what you can see."

# Runs the agent headless into `$1`, and fails unless `ap run` exits with
# the fake harness's status. The watchdog kills an `ap run` that hangs, and
# its VM stops with it.
run() {
  status=0
  ap run fake -p "$prompt" </dev/null >"$1" 2>"$1.err" &
  run=$!
  (
    sleep 120 &
    # Now, so that it names this `sleep`.
    # shellcheck disable=SC2064
    trap "kill $!" TERM
    wait $! && kill -KILL "$run"
  ) &
  watchdog=$!
  wait "$run" || status=$?
  kill "$watchdog" 2>/dev/null || true
  if [ "$status" -ne 3 ]; then
    echo "ap run fake -p \"$prompt\" exited $status, not the harness's 3:" >&2
    cat "$1" "$1.err" >&2
    exit 1
  fi
  if [ "$(wc -l <"$1")" -ne 1 ] || ! grep -q '^{"arguments":' "$1"; then
    echo "ap run didn't stream the harness's one line of output:" >&2
    cat "$1" >&2
    exit 1
  fi
}

# Fails unless the report in `$1` has `$2`.
says() {
  if ! grep -qF -- "$2" "$1"; then
    echo "the harness didn't see $2:" >&2
    cat "$1" >&2
    exit 1
  fi
}

# The part of the report in `$1` that holds the array named `$2`.
array() {
  sed -n "s/.*\"$2\":\[\([^]]*\)\].*/\1/p" "$1"
}

run first
says first '"FAKE_HARNESS_WRITE":"ran"'
says first '"user":"agent"'
says first '"directory":"/home/agent"'
says first '"HOME":"/home/agent"'
case "$(array first arguments)" in
  *"\"$prompt\""*) ;;
  *)
    echo "the harness didn't get the prompt:" >&2
    cat first >&2
    exit 1
    ;;
esac
# Every run has a network, whose only resolver is ap.
case "$(array first interfaces)" in
  '"eth0","lo"') ;;
  *)
    echo "the harness doesn't see the run's network and loopback alone:" >&2
    cat first >&2
    exit 1
    ;;
esac
case "$(array first resolvers)" in
  '"10.0.2.2","fd61:7000::2"') ;;
  *)
    echo "the harness sees a resolver other than ap:" >&2
    cat first >&2
    exit 1
    ;;
esac

run second
case "$(array second files)" in
  *'"ran"'*)
    echo "a file the first run wrote outlasted it:" >&2
    cat second >&2
    exit 1
    ;;
esac
