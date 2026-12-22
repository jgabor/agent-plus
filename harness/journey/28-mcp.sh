#!/bin/sh
set -eu

# Starts an agent with `OS desktop` on the fake harness, which holds the run,
# and drives its desktop from the host with `ap mcp`, as an app does. In each
# version of MCP that `ap mcp` speaks, it lists the tools, launches Chromium
# on a page from an `ADD`, clicks the page's button by position, takes a
# screenshot, and reads in the window's title that the click landed. Then it
# checks that `ap mcp` says why it can't serve a run that isn't there, and one
# whose agent has no desktop. `fake-client` stands in for the app. Nothing
# needs the internet in the guest, or a display on the host.

# The journey puts the fake harness next to `ap`. It reaches each agent as
# its Claude Code, as in step 7.
fake=$(command -v fake-harness)
if command -v sha256sum >/dev/null; then
  digest=$(sha256sum "$fake" | cut -d ' ' -f 1)
else
  digest=$(shasum -a 256 "$fake" | cut -d ' ' -f 1)
fi
mkdir -p "$XDG_CACHE_HOME/ap" shown plain
cp "$fake" "$XDG_CACHE_HOME/ap/$digest"
printf 'AGENT claude\nNETWORK -\nPOLICY -\n' >grants

# The page's button fills the window, so a click at (640, 300) of the screen
# finds it under Chromium's own bar. The title counts the presses. The script
# in the head listens before the button exists, so a press can't come too
# early.
cat >shown/page.html <<'EOP'
<!doctype html>
<meta charset="utf-8">
<title>pressed 0</title>
<style>
  html, body { margin: 0; height: 100%; }
  button { position: fixed; left: 0; top: 0; width: 100%; height: 100%; }
</style>
<script>
  let pressed = 0;
  document.addEventListener("click", (event) => {
    if (event.target.id === "press") {
      pressed += 1;
      document.title = `pressed ${pressed}`;
    }
  });
</script>
<button id="press">Press</button>
EOP
cat >shown/Agentfile <<'EOA'
AGENT claude:0.0.0
OS desktop
NETWORK -
ENV FAKE_HARNESS_SLEEP 600
ADD page.html /home/agent/page.html
EOA
cat >plain/Agentfile <<'EOA'
AGENT claude:0.0.0
OS minimal
NETWORK -
ENV FAKE_HARNESS_SLEEP 600
EOA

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

# Builds the agent `$1`, starts a run of it, and sets `run` to the run's name
# once its harness has reported.
start() {
  echo "HARNESS claude 0.0.0 $digest" >"$1/Agentfile.lock"
  if ! ap build --approve=grants "$1" </dev/null >/dev/null 2>"$1.build"; then
    echo "ap build $1 failed:" >&2
    cat "$1.build" >&2
    exit 1
  fi
  # The timeout stops a run that hangs, and with it the VM that its `ap run`
  # holds.
  timeout -k 10 540 ap run "$1" -p 'Hold on.' </dev/null >"$1.out" 2>"$1.err" &
  holder=$!
  holders="$holders $holder"
  tries=0
  until grep -q '^{"arguments":' "$1.out"; do
    if ! kill -0 "$holder" 2>/dev/null || [ "$tries" -ge 120 ]; then
      echo "the harness of $1 didn't report within 120 seconds:" >&2
      cat "$1.out" "$1.err" >&2
      exit 1
    fi
    sleep 1
    tries=$((tries + 1))
  done
  run=$(ap ps 2>/dev/null | awk -v agent="$1" '$2 == agent { print $1; exit }')
  if [ -z "$run" ]; then
    echo "ap ps doesn't list the run of $1:" >&2
    ap ps >&2 || true
    exit 1
  fi
  runs="$runs $run"
}

# Sends `ap mcp` the request `$1` with the members `$2` of its params, as the
# version `$version` has them, and writes the answer to the file `answer`.
# Each request has an `ap mcp` of its own, without `XDG_RUNTIME_DIR`, which
# many apps leave out of a server's environment.
ask() {
  meta=''
  if [ "$version" = 2026-07-28 ]; then
    : >script
    meta='"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}'
  else
    cat >script <<EOS
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"$version","capabilities":{},"clientInfo":{"name":"journey","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
EOS
  fi
  separator=''
  if [ -n "$meta" ] && [ -n "$2" ]; then
    separator=','
  fi
  printf '{"jsonrpc":"2.0","id":2,"method":"%s","params":{%s}}\n' \
    "$1" "$2$separator$meta" >>script
  status=0
  timeout -k 5 60 env -u XDG_RUNTIME_DIR fake-client -- ap mcp "$shown" \
    <script >answers 2>mcp.err || status=$?
  if [ "$status" -ne 0 ] || [ -s mcp.err ]; then
    echo "ap mcp exited $status for $1 $2 in $version:" >&2
    cat answers mcp.err >&2
    exit 1
  fi
  if [ "$version" != 2026-07-28 ] &&
    ! sed -n 1p answers | grep -qF "\"protocolVersion\":\"$version\""; then
    echo "ap mcp didn't take the version $version:" >&2
    cat answers >&2
    exit 1
  fi
  sed -n '$p' answers >answer
}

# Calls the tool `$1` with the arguments `$2`.
call() {
  ask tools/call "\"name\":\"$1\",\"arguments\":$2"
}

# Fails unless the answer has `$1`, because `$2`.
has() {
  if ! grep -qF -- "$1" answer; then
    echo "in $version, the answer should have $1, because $2:" >&2
    cat answer >&2
    exit 1
  fi
}

# Calls the tool `$1` with the arguments `$2` until the answer has `$3`, which
# says that `$4`.
until_it_has() {
  tries=0
  while call "$1" "$2" && ! grep -qF -- "$3" answer; do
    if [ "$tries" -ge 60 ]; then
      has "$3" "$4"
    fi
    sleep 1
    tries=$((tries + 1))
  done
}

start shown
shown=$run
settled='The screen settled.'
for version in 2026-07-28 2025-11-25 2025-06-18; do
  ask tools/list ''
  for tool in screenshot click windows launch ui_tree; do
    has "\"name\":\"$tool\"" "it is one of the desktop's tools"
  done
  if grep -qF '_agent"' answer; then
    echo "ap mcp lists a tool that calls agents:" >&2
    cat answer >&2
    exit 1
  fi

  # Each window has a profile of its own, so it needn't wait for the last
  # Chromium to exit.
  call launch "{\"command\":[\"chromium\",\"--app=file:///home/agent/page.html\",\"--window-size=1280,800\",\"--user-data-dir=/home/agent/$version\"]}"
  has "$settled" 'Chromium opens a window'
  window=$(sed -n 's/.*Opened window \([0-9][0-9]*\)\..*/\1/p' answer)
  if [ -z "$window" ]; then
    has 'Opened window' 'Chromium opens a window'
    exit 1
  fi
  # A click by position finds the button only once the page has loaded. The
  # tree is JSON inside a text, so its quotes are escaped.
  until_it_has ui_tree "{\"window\":$window}" '\"name\":\"Press\"' \
    'the page loads'
  call click '{"x":640,"y":300}'
  has "Done. $settled" 'the click settles'
  until_it_has windows '{}' "\\\"id\\\":$window,\\\"title\\\":\\\"pressed 1\\\"" \
    'the click pressed the button once'

  # The screenshot is a PNG of the whole screen, 1280 by 800 pixels, as its
  # header says.
  call screenshot '{}'
  has '"mimeType":"image/png"' 'a screenshot is a PNG'
  if ! sed -n 's/.*"data":"\([^"]*\)".*/\1/p' answer | base64 -d >screen.png
  then
    echo "the screenshot's data isn't base64:" >&2
    cat answer >&2
    exit 1
  fi
  size=$(od -An -tx1 -j16 -N8 screen.png | tr -d ' \n')
  if [ "$size" != 0000050000000320 ]; then
    echo "the screenshot isn't 1280 by 800 pixels, but $size as hex" >&2
    exit 1
  fi
  call close "{\"window\":$window}"
  has "Done. $settled" 'closing settles'
done

# Fails unless `ap mcp $1` exits 125, prints nothing, and says `$2`.
refuses() {
  status=0
  timeout -k 5 60 ap mcp "$1" </dev/null >refused.out 2>refused.err || status=$?
  if [ "$status" -ne 125 ] || [ -s refused.out ] ||
    [ "$(cat refused.err)" != "$2" ]; then
    echo "ap mcp $1 should exit 125 and say $2, but exited $status:" >&2
    cat refused.out refused.err >&2
    exit 1
  fi
}
refuses absent 'ap: no run is named absent'
start plain
# shellcheck disable=SC2016 # The backticks are the message's own.
refuses "$run" \
  'ap: `ap mcp` needs `OS desktop`, and agent plain has `OS minimal`'

# The apps have come and gone, and the run goes on.
if ! ap ps 2>/dev/null | awk '{ print $1 }' | grep -qxF "$shown"; then
  echo "the run of shown ended before it was stopped:" >&2
  cat shown.out shown.err >&2
  exit 1
fi
