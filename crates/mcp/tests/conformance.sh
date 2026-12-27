#!/bin/sh
set -eu

# Runs MCP's official conformance suite against the built-in MCP server of an
# agent, in each version that `crates/mcp` speaks. It fails when a check that
# `conformance.yml` doesn't list fails, or when one that it lists passes. Run
# it from the root of the tree, by hand, because it needs npm's registry:
#
#   cargo xtask run sh crates/mcp/tests/conformance.sh
#
# The suite needs Node.js, and it tests a server by its URL. So it is
# installed and runs inside the agent, whose tier has Node.js, and nothing of
# it reaches your machine. The agent's harness is the fake one, so no model
# is called. The first run downloads the guest's files, and keeps them for
# the next.

suite=@modelcontextprotocol/conformance@0.2.0
# No dependency of the suite is newer than this.
before=2026-12-22
versions="2026-07-28 2025-11-25 2025-06-18"

root=$PWD
target=x86_64-unknown-linux-musl
for package in ap fake-harness; do
  CC=false CXX=false cargo build --release --locked --package "$package" \
    --target "$target" --target-dir "$root/target"
done
bin=$root/target/$target/release
PATH=$bin:$PATH

# A home of its own, which keeps the guest's files for the next run.
own=$root/target/conformance
export HOME="$own/home" XDG_CACHE_HOME="$own/cache"
unset XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME XDG_RUNTIME_DIR
rm -rf "$own/work"
mkdir -p "$HOME" "$XDG_CACHE_HOME/ap" "$own/work/mcp-suite"
cd "$own/work"

# The fake harness reaches the agent as its Claude Code, as in the journey,
# and sleeps after it reports, so the run lasts until it is stopped.
digest=$(sha256sum "$bin/fake-harness" | cut -d ' ' -f 1)
cp "$bin/fake-harness" "$XDG_CACHE_HOME/ap/$digest"
cp "$root/crates/mcp/tests/conformance.yml" mcp-suite/
cat >mcp-suite/Agentfile <<'END'
AGENT claude:0.0.0
OS desktop
NETWORK -
NETWORK +registry.npmjs.org
ENV FAKE_HARNESS_SLEEP 600
ADD conformance.yml /home/agent/conformance.yml
END
echo "HARNESS claude 0.0.0 x86_64 $digest arm64 $digest" >mcp-suite/Agentfile.lock
printf 'AGENT claude\nNETWORK -\nNETWORK +registry.npmjs.org\nPOLICY -\n' >grants
ap build --approve=grants mcp-suite </dev/null

run=
timeout -k 10 700 ap run mcp-suite -p "say hi" </dev/null >out 2>err &
held=$!
cleanup() {
  if [ -n "$run" ]; then
    timeout -k 5 30 ap stop "$run" >/dev/null 2>&1 || true
  fi
  kill "$held" 2>/dev/null || true
  wait "$held" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# The harness prints its report once the agent has booted.
tries=0
until [ -s out ]; do
  if [ "$tries" -ge 120 ] || ! kill -0 "$held" 2>/dev/null; then
    echo "the agent didn't start:" >&2
    cat out err >&2
    exit 1
  fi
  sleep 1
  tries=$((tries + 1))
done
run=$(ap ps 2>/dev/null | awk '$2 == "mcp-suite" { print $1; exit }')
if [ -z "$run" ]; then
  echo "ap ps doesn't list the run of mcp-suite" >&2
  exit 1
fi

timeout -k 5 180 ap exec "$run" npm install --ignore-scripts --no-audit \
  --no-fund --before "$before" "$suite" </dev/null

failed=
for version in $versions; do
  timeout -k 5 120 ap exec "$run" npx --no-install conformance server \
    --url http://127.0.0.1:999/mcp --suite all --spec-version "$version" \
    --expected-failures /home/agent/conformance.yml </dev/null ||
    failed="$failed $version"
done
if [ -n "$failed" ]; then
  echo "the suite didn't pass with conformance.yml in:$failed" >&2
  exit 1
fi
