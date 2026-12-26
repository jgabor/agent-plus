#!/bin/sh
set -eu

# Builds an agent with `OS desktop` on the fake harness, which calls the
# built-in MCP server's computer-use tools from lines of its prompt. Before
# and after the first call, and after the last, the harness serves a page
# and waits, so that `ap exec` can look for the compositor in the guest. The
# calls take a screenshot, launch Chromium on a page from an `ADD`, click
# its button by position, type into its field, and read the window's new
# title from the window list. Then they close that window, launch another,
# click and type in it as one batch, and press the button again by its name
# in the window's UI tree. Nothing needs the internet in the guest, or a
# display on the host.

# The journey puts the fake harness next to `ap`. It reaches the agent as its
# Claude Code, as in step 7.
fake=$(command -v fake-harness)
if command -v sha256sum >/dev/null; then
  digest=$(sha256sum "$fake" | cut -d ' ' -f 1)
else
  digest=$(shasum -a 256 "$fake" | cut -d ' ' -f 1)
fi
mkdir -p "$XDG_CACHE_HOME/ap" desk
cp "$fake" "$XDG_CACHE_HOME/ap/$digest"
printf 'AGENT claude\nNETWORK -\nPOLICY -\n' >grants

# The page's button fills most of the window, so a click at (640, 300) of
# the screen finds it under Chromium's own bar. Pressing it counts, and
# moves the keyboard to the field. The title says both. The script in the
# head listens before the button exists. Chromium drops a click that comes
# before the first frame with content, so the button says `Loading` in that
# frame, and `Press` in the next, which is the name the agent waits for.
cat >desk/page.html <<'EOF'
<!doctype html>
<meta charset="utf-8">
<title>pressed 0 typed </title>
<style>
  html, body { margin: 0; height: 100%; }
  button { position: fixed; left: 0; top: 0; width: 100%; height: 80%; }
  input { position: fixed; left: 0; bottom: 0; width: 100%; height: 20%; }
</style>
<script>
  let pressed = 0;
  const field = () => document.getElementById("field");
  const show = () => {
    document.title = `pressed ${pressed} typed ${field().value}`;
  };
  document.addEventListener("click", (event) => {
    if (event.target.id === "press") {
      pressed += 1;
      show();
      field().focus();
    }
  });
  document.addEventListener("input", show);
  addEventListener("load", () => {
    requestAnimationFrame(() => requestAnimationFrame(() => {
      document.getElementById("press").textContent = "Press";
    }));
  });
</script>
<button id="press">Loading</button>
<input id="field" aria-label="Field">
EOF
cat >desk/Agentfile <<'EOF'
AGENT claude:0.0.0
OS desktop
NETWORK -
PORT 8016
ADD page.html /home/agent/page.html
EOF
echo "HARNESS claude 0.0.0 x86_64 $digest arm64 $digest" >desk/Agentfile.lock
if ! ap build --approve=grants desk </dev/null >/dev/null 2>desk.build; then
  echo "ap build desk failed:" >&2
  cat desk.build >&2
  exit 1
fi

# Each launch asks for a window as large as the screen, and the second has a
# profile of its own, so it needn't wait for the first Chromium to exit.
chromium='"chromium","--app=file:///home/agent/page.html","--window-size=1280,800"'
second="$chromium,\"--user-data-dir=/home/agent/second\""
# A click by position finds the button only once the page has loaded, and an
# app sets its title after the input that changes it. So the agent calls a
# tool again until its result shows what the next step needs: the button in
# the window's UI tree, a new title, or a closed window gone. On a busy
# machine Chromium can open its window after `launch` stops waiting for one.
# The agent goes on from that error, and its wait for the button waits for
# the window too. Windows are numbered from 1 as they open, so it knows each
# window's ID.
button='"name":"Press"'
prompt="serve 8016 before
call ap screenshot {}
serve 8016 shown
try ap launch {\"command\":[$chromium]}
wait ap ui_tree {\"window\":1} holds $button
call ap click {\"x\":640,\"y\":300}
call ap type {\"text\":\"journey\"}
wait ap windows {} holds \"id\":1,\"title\":\"pressed 1 typed journey\"
call ap close {\"window\":1}
wait ap windows {} lacks \"id\":1,
try ap launch {\"command\":[$second]}
wait ap ui_tree {\"window\":2} holds $button
call ap batch {\"steps\":[{\"name\":\"click\",\"arguments\":{\"x\":640,\"y\":300}},{\"name\":\"type\",\"arguments\":{\"text\":\"journey\"}}]}
wait ap windows {} holds \"id\":2,\"title\":\"pressed 1 typed journey\"
act ap 2 Press press
wait ap windows {} holds \"id\":2,\"title\":\"pressed 2 typed journey\"
serve 8016 after"

# The run, and what holds it, so that neither outlasts the script.
run=""
held=""
cleanup() {
  if [ -n "$run" ]; then
    timeout -k 5 30 ap stop "$run" >/dev/null 2>&1 || true
  fi
  if [ -n "$held" ]; then
    kill "$held" 2>/dev/null || true
    wait "$held" 2>/dev/null || true
  fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# The timeout stops a run that hangs, and with it the VM that its `ap run`
# holds.
timeout -k 10 420 ap run desk -p "$prompt" </dev/null >desk.out 2>desk.err &
held=$!

# How many times the run has said it serves port 8016, which is 0 before
# it has printed anything.
served() {
  n=$(grep -c '^serving http://127.0.0.1:8016/$' desk.out 2>/dev/null) || true
  printf '%s\n' "${n:-0}"
}

# Fails unless the run prints its `$1`th line that starts with `serving`
# within `$2` seconds.
serving() {
  tries=0
  until [ "$(served)" -ge "$1" ]; do
    if ! kill -0 "$held" 2>/dev/null; then
      echo "ap run desk exited before it served port 8016 $1 times:" >&2
      cat desk.out desk.err >&2
      exit 1
    fi
    if [ "$tries" -ge "$2" ]; then
      echo "the agent didn't serve port 8016 $1 times within $2 seconds:" >&2
      cat desk.out desk.err >&2
      exit 1
    fi
    sleep 1
    tries=$((tries + 1))
  done
}

# Fails unless `$1` processes in the guest run the compositor, and says
# that `$2`. The pattern can't match its own `grep`.
compositors() {
  got=$(timeout -k 5 60 ap exec "$run" sh -c \
    "grep -ls '/usr/lib/ap/composito[r]' /proc/[0-9]*/cmdline | wc -l" \
    </dev/null) || {
    echo "ap exec $run, which counts the compositors, exited $?" >&2
    exit 1
  }
  if [ "$got" != "$1" ]; then
    echo "$got processes in the guest run the compositor, not $1, $2" >&2
    exit 1
  fi
}

# Answers the page that the agent serves, so that it goes on.
answer() {
  if ! curl -fsS --max-time 30 "$url" >/dev/null 2>answer.err; then
    echo "the host couldn't reach $url:" >&2
    cat answer.err desk.out desk.err >&2
    exit 1
  fi
}

# A desktop run boots a larger VM, so its first page can take longer.
serving 1 120
url=$(sed -n \
  's|^ap: forwarding \(http://127\.0\.0\.1:[0-9]*/\) to port 8016 in the guest$|\1|p' \
  desk.err)
if [ -z "$url" ]; then
  echo "ap run didn't print the URL of port 8016:" >&2
  cat desk.err >&2
  exit 1
fi
run=$(ap ps 2>/dev/null | awk '$2 == "desk" { print $1; exit }')
if [ -z "$run" ]; then
  echo "ap ps doesn't list the run of desk:" >&2
  ap ps >&2 || true
  exit 1
fi
compositors 0 'because nothing has used the desktop yet'
answer
serving 2 60
compositors 1 'because the screenshot started it'
answer
# Chromium starts twice, which takes the longest.
serving 3 200
compositors 1 'because the calls after the screenshot use the one it started'
answer
status=0
wait "$held" || status=$?
held=""
run=""
if [ "$status" -ne 0 ]; then
  echo "ap run desk exited $status, not 0:" >&2
  cat desk.out desk.err >&2
  exit 1
fi

# The result of the `$1`th call, which fails unless it called the tool `$2`.
result() {
  line=$(grep '^called ap ' desk.out | sed -n "$1p")
  case $line in
    "called ap $2 "*) printf '%s\n' "${line#"called ap $2 "}" ;;
    *)
      echo "call $1 isn't to $2:" >&2
      cat desk.out >&2
      exit 1
      ;;
  esac
}

# Fails unless the result of the `$1`th call, to `$2`, has `$3`, and says
# what it shows if it doesn't.
shows() {
  result "$1" "$2" >"call$1"
  if ! grep -qF -- "$3" "call$1"; then
    echo "call $1, to $2, should have $3, because $4:" >&2
    cat "call$1" >&2
    exit 1
  fi
}

# Fails if the result of the `$1`th call, to `$2`, has `$3`.
hides() {
  result "$1" "$2" >"call$1"
  if grep -qF -- "$3" "call$1"; then
    echo "call $1, to $2, has $3, and shouldn't, because $4:" >&2
    cat "call$1" >&2
    exit 1
  fi
}

# Fails unless the result of the `$1`th call, to `launch`, says that window
# `$2` opened, or that none did before `launch` stopped waiting. The calls
# after it show that the window opened.
launched() {
  result "$1" launch >"call$1"
  if ! grep -qF -e "\"Opened window $2. " \
    -e '"no window opened within 10 seconds"' "call$1"; then
    echo "call $1, to launch, neither opened window $2 nor stopped waiting:" >&2
    cat "call$1" >&2
    exit 1
  fi
}

if [ "$(grep -c '^called ap ' desk.out)" -ne 14 ]; then
  echo "the agent should have made 14 calls:" >&2
  cat desk.out desk.err >&2
  exit 1
fi

# The screenshot is a PNG of the whole screen, 1280 by 800 pixels, as its
# header says.
shows 1 screenshot '"mimeType":"image/png"' 'a screenshot is a PNG'
if ! sed -n 's/.*"data":"\([^"]*\)".*/\1/p' call1 | base64 -d >screen.png
then
  echo "the screenshot's data isn't base64:" >&2
  cat call1 >&2
  exit 1
fi
size=$(od -An -tx1 -j16 -N8 screen.png | tr -d ' \n')
if [ "$size" != 0000050000000320 ]; then
  echo "the screenshot isn't 1280 by 800 pixels, but $size as hex:" >&2
  exit 1
fi

# An action that is done says whether the screen settled, which it may not
# within the time limit on a busy machine.
launched 2 1
shows 3 ui_tree '\"name\":\"Press\"' 'the page has loaded'
shows 4 click '"Done. ' 'the click is done'
shows 5 type '"Done. ' 'the typing is done'
# The window list is JSON inside a text, so its quotes are escaped there.
shows 6 windows '\"id\":1,\"title\":\"pressed 1 typed journey\"' \
  'the click pressed the button once, and the typing went into the field'
shows 7 close '"Done. ' 'closing is done'
hides 8 windows '\"id\":1,' 'the first window closed'

launched 9 2
shows 10 ui_tree '\"name\":\"Press\"' 'the second page has loaded'
# The batch's result says how many steps ran, and then the typing's.
shows 11 batch "Ran 2 of 2 steps." 'every step of the batch ran'
shows 11 batch '"Done. ' 'the batch'\''s last step is done'
shows 12 windows '\"id\":2,\"title\":\"pressed 1 typed journey\"' \
  'the batch pressed the button of the second window, and typed in its field'

# `act` read the window's tree, and pressed the button it named there, which
# counts as the click did.
shows 13 ui_act '"Done. ' 'pressing by name is done'
shows 14 windows '\"id\":2,\"title\":\"pressed 2 typed journey\"' \
  'pressing the button by its name in the UI tree counts'
