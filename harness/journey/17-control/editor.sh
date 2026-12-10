#!/bin/sh
set -eu

# A real editor in a guest drives an agent through `ap acp` on the host.
# Neovim, with no display, and agentic.nvim, its ACP plugin, run in a run of
# their own on the fake harness. Each is fetched with the host's `curl` into
# the download cache that steps 7 and 8 share, checked against the pin file
# beside this script, and put in the image with `ADD`.
#
# The agent that the editor starts is a relay of a few lines of shell. It
# copies its input and output through two named pipes to a command that this
# script starts in the editor's run with `ap exec`, whose input and output
# are joined to those of `ap acp` on the host. So `ap` gains no code for
# this, and the editor's run needs no `NETWORK` rule.
#
# `editor.lua` has the editor open the project, start the agent, send a
# prompt, allow what the agent asks, send a second prompt, cancel its turn,
# and write its chat to a file. This script then checks the chat, `ap ps`,
# and `ap diff`. Step 17's script runs it after step 8, as a process of its
# own, in a working directory outside your home, while no other run of an
# agent named `coder` is open.

here=$(cd "$(dirname "$0")" && pwd)
pins=$here/editor.pin
cache=$XDG_CACHE_HOME/ap

# Prints the SHA-256 of the file `$1`.
sha256() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$1" | cut -d ' ' -f 1
  else
    shasum -a 256 "$1" | cut -d ' ' -f 1
  fi
}

# Puts what the pin `$1` names in the download cache, by its digest, unless
# the cache holds it already, and sets `file` to its path. It fails unless
# the file has the pinned digest.
fetch() {
  url=$(awk -v name="$1" '$1 == name { print $2 }' "$pins")
  pinned=$(awk -v name="$1" '$1 == name { print $3 }' "$pins")
  if [ -z "$url" ] || [ -z "$pinned" ]; then
    echo "$pins pins no $1" >&2
    exit 1
  fi
  file=$cache/$pinned
  if [ -f "$file" ] && [ "$(sha256 "$file")" = "$pinned" ]; then
    return
  fi
  # The time limit is a guard against a stalled download, far past the
  # second or so that each takes.
  curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 \
    --connect-timeout 30 --max-time 300 -o "$file.part" "$url"
  got=$(sha256 "$file.part")
  if [ "$got" != "$pinned" ]; then
    rm -f "$file.part"
    echo "$url has the SHA-256 $got, not $pinned, as $pins pins it" >&2
    exit 1
  fi
  mv "$file.part" "$file"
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

case $(uname -m) in
  x86_64) ;;
  *) fail "$pins pins Neovim only for x86_64, not $(uname -m)" ;;
esac

# The processes this script started, and the editor's run, so that none
# outlasts it. Each `ap` here runs under a timeout too, which stops the VMs
# it holds.
started=""
run=""
cleanup() {
  if [ -n "$run" ]; then
    timeout -k 5 30 ap stop "$run" >/dev/null 2>&1 || true
  fi
  for pid in $started; do
    kill "$pid" 2>/dev/null || true
  done
  for pid in $started; do
    wait "$pid" 2>/dev/null || true
  done
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# Waits for the process `$1` that this script started, sets `status` to how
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

mkdir -p "$cache" editor/nvim editor/agentic.nvim project
fetch neovim
tar -xzf "$file" -C editor/nvim --strip-components=1
fetch agentic.nvim
tar -xzf "$file" -C editor/agentic.nvim --strip-components=1
cp "$here/editor.lua" editor/

# The journey puts the fake harness next to `ap`. It reaches both agents as
# their Claude Code, as in step 7.
fake=$(command -v fake-harness)
digest=$(sha256 "$fake")
cp "$fake" "$cache/$digest"

# The project is outside your home, at an absolute path, which the editor's
# run shares at the same path. So the `cwd` that the editor sends names the
# same directory here, and `ap acp` shares it with the session, at
# `~/project`, as `ap run --share` would. The agent sees the file in it.
project=$(pwd -P)/project
echo kept >project/kept.txt

# The agent that `ap acp` serves, and the editor's run.
mkdir -p coder
printf 'AGENT claude:0.0.0\nOS minimal\nNETWORK -\n' >coder/Agentfile
cat >editor/Agentfile <<EOF
AGENT claude:0.0.0
OS minimal
NETWORK -
ADD ./nvim
ADD ./agentic.nvim
ADD ./relay
ADD ./editor.lua
SHARE $project
ENV FAKE_HARNESS_WAIT 600
EOF
cat >editor/relay <<'EOF'
#!/bin/sh
# The agent that the editor starts. It copies what the editor sends to the
# pipe `up`, and what comes down the pipe `down` to the editor. A command
# that the host started in this run with `ap exec` holds each pipe's other
# end, and its input and output are those of `ap acp` on the host.
cat </home/agent/down &
exec cat >/home/agent/up
EOF
chmod +x editor/relay
printf 'AGENT claude\nNETWORK -\nPOLICY -\n' >coder.grants
printf 'AGENT claude\nPATH %s\nNETWORK -\nPOLICY -\n' "$project" >editor.grants
for agent in coder editor; do
  echo "HARNESS claude 0.0.0 $digest" >"$agent/Agentfile.lock"
  if ! ap build --approve="$agent.grants" "$agent" </dev/null >/dev/null \
    2>"$agent.build"; then
    fail "ap build $agent failed:" "$agent.build"
  fi
done

# The editor's run waits for the file `end`, which keeps it open for
# `ap exec`.
timeout -k 10 900 ap run editor -p 'await /home/agent/end' </dev/null \
  >editor.run 2>editor.run.err &
holder=$!
started="$started $holder"
tries=0
while [ -z "$run" ]; do
  if ! kill -0 "$holder" 2>/dev/null; then
    reap "$holder"
    fail "ap run editor exited $status before it showed up in ap ps:" \
      editor.run editor.run.err
  fi
  if [ "$tries" -ge 60 ]; then
    ap ps >ps.out 2>&1 || true
    fail "ap run editor didn't show up in ap ps within 60 seconds:" \
      editor.run.err ps.out
  fi
  sleep 1
  tries=$((tries + 1))
  run=$(ap ps 2>/dev/null | awk '$2 == "editor" { print $1; exit }')
done

# Lists the active runs in `ps.out`, and fails if `ap ps` does.
list_runs() {
  if ! ap ps >ps.out 2>ps.err; then
    fail "ap ps failed:" ps.err
  fi
}

# Runs `$@` in the editor's run, with no input, and fails unless it exits 0.
in_editor() {
  if ! timeout -k 10 60 ap exec "$run" "$@" </dev/null >exec.out 2>exec.err
  then
    fail "ap exec $run $* failed:" exec.out exec.err
  fi
}

# The pipes between the relay and the command that `ap exec` starts, and
# between that `ap exec` and `ap acp` here. Each side opens them in the same
# order, so neither waits for the other forever.
in_editor mkfifo /home/agent/up /home/agent/down
mkfifo to-acp from-acp
# shellcheck disable=SC2016
timeout -k 10 600 ap exec "$run" sh -c \
  'exec 3<&0; cat <&3 >/home/agent/down & cat </home/agent/up; kill $!' \
  >to-acp <from-acp 2>bridge.err &
bridge=$!
started="$started $bridge"
timeout -k 10 600 ap acp coder <to-acp >from-acp 2>acp.err &
acp=$!
started="$started $acp"

timeout -k 10 600 ap exec "$run" /home/agent/nvim/bin/nvim \
  -l /home/agent/editor.lua /home/agent/agentic.nvim /home/agent/relay \
  "$project" /home/agent/chat.md /home/agent/quit \
  </dev/null >nvim.out 2>nvim.err &
editor=$!
started="$started $editor"

# The editor writes its chat once its turns end, and then waits to quit. Its
# own waits, and the timeout it runs under, bound this one.
until timeout -k 10 60 ap exec "$run" test -f /home/agent/chat.md \
  </dev/null 2>/dev/null; do
  if ! kill -0 "$editor" 2>/dev/null; then
    reap "$editor"
    fail "the editor exited $status before it wrote its chat:" nvim.out \
      nvim.err acp.err bridge.err
  fi
  sleep 1
done

# While the editor is open, `ap ps` shows its session as a run of the
# agent, and `ap diff` shows the file the agent wrote in the project.
list_runs
session=$(awk '$2 == "coder" { print $1 }' ps.out)
if [ -z "$session" ] || [ "$(echo "$session" | wc -l)" -ne 1 ]; then
  fail "ap ps didn't show the editor's one session:" ps.out
fi
in_editor cat /home/agent/chat.md
mv exec.out chat.md
if ! ap diff "$session" >session.diff 2>diff.err; then
  fail "ap diff $session failed:" diff.err
fi
for line in '+++ b/made.txt' '+by the editor'; do
  if ! grep -qxF -- "$line" session.diff; then
    fail "ap diff $session doesn't show the file the agent wrote:" \
      session.diff
  fi
done

# The chat holds the agent's text, which reports the project as its working
# directory, with the file in it. It holds the tool calls, as the plugin
# shows them, and the output that the answer to the question led to. The
# second turn ended as cancelled, which the plugin says only for that stop
# reason.
for text in '"directory":"/home/agent/project"' '"files":["kept.txt"]' \
  'execute(put made.txt by the editor)' 'execute(ask to go on)' \
  'allowed to go on' 'Generation stopped by the user request'; do
  if ! grep -qF -- "$text" chat.md; then
    fail "the editor's chat doesn't hold $text:" chat.md
  fi
done

# Once the editor quits, its relay ends, then the command that `ap exec`
# runs, and then the input of `ap acp`, which ends the session and exits 0.
in_editor touch /home/agent/quit
reap "$editor"
if [ "$status" -ne 0 ]; then
  fail "the editor exited $status:" nvim.out nvim.err
fi
# The bridge's status says only whether its second `cat` was still there to
# kill, which depends on an order that nothing here forces.
reap "$bridge"
reap "$acp"
if [ "$status" -ne 0 ]; then
  fail "ap acp exited $status once the editor quit:" acp.err bridge.err
fi
list_runs
if awk '$2 == "coder"' ps.out | grep -q .; then
  fail "the editor's session outlasted ap acp:" ps.out
fi

# The editor's run ends as its harness does.
in_editor touch /home/agent/end
reap "$holder"
run=""
if [ "$status" -ne 0 ]; then
  fail "ap run editor exited $status:" editor.run editor.run.err
fi
