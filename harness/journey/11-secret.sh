#!/bin/sh
set -eu

# Runs the fake harness with a hidden secret bound to your host, whose
# value a command kept with `ap secret set --command` prints, with the
# secret's variable unset, and tries it from inside the guest with
# `ap exec`. The
# journey puts the fake upstream next to `ap`, and its HTTPS listener
# answers on your host's loopback, which the guest reaches as
# `host.ap.internal`. The checks read what the guest holds, and what
# reached the upstream, and that the value reached no process's arguments
# and no file on your host. Then `ap secret rm` removes the command, and a
# run without the secret's value must fail before the harness starts.

# shellcheck source=harness/journey/limit.sh
. "$(dirname "$0")/limit.sh"

# The journey puts the fake harness next to `ap`. It reaches the agent as
# its Claude Code, as in step 7, and sleeps after it reports, so the run
# lasts until `ap stop` ends it.
fake=$(command -v fake-harness)
if command -v sha256sum >/dev/null; then
  digest=$(sha256sum "$fake" | cut -d ' ' -f 1)
else
  digest=$(shasum -a 256 "$fake" | cut -d ' ' -f 1)
fi
mkdir -p "$XDG_CACHE_HOME/ap"
cp "$fake" "$XDG_CACHE_HOME/ap/$digest"

# The upstream says where it listens on its first line, and keeps each
# HTTPS request whole in `upstream/requests`. When the script ends, its
# trap stops the upstream, and the run that a failed check left going.
mkdir upstream
mkfifo upstream.out
fake-upstream upstream >upstream.out &
upstream=$!
guard "$upstream" 900
running=
trap 'kill $upstream $running 2>/dev/null || true' EXIT
read -r _ _ _ tls _ <upstream.out || true
if [ -z "${tls:-}" ]; then
  echo "fake-upstream didn't say where it listens" >&2
  exit 1
fi

# The secret's value, new on each run, so another run of this step
# elsewhere on the machine can't hold it. A pattern that matches it, with
# one character in brackets, lets the guest look for it without being
# handed it.
random=$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')
value=journey-hidden-value-$random
pattern="j[o]urney-hidden-value-$random"

# The value is in a file of the step's own, outside `HOME`, and the command
# that prints it holds only the file's name. The command prints trailing
# newlines, which the value doesn't hold.
printf '%s\n\n' "$value" >secret.value
command="cat '$PWD/secret.value'"
if ! ap secret set SECRET --command "$command" </dev/null >secret.set 2>&1; then
  echo "ap secret set failed:" >&2
  cat secret.set >&2
  exit 1
fi
if [ "$(ap secret ls </dev/null)" != SECRET ]; then
  echo "ap secret ls didn't print only SECRET:" >&2
  ap secret ls </dev/null >&2
  exit 1
fi
if [ "$(ap secret show SECRET </dev/null)" != "$command" ]; then
  echo "ap secret show SECRET didn't print its command:" >&2
  ap secret show SECRET </dev/null >&2
  exit 1
fi

mkdir hidden
cat >hidden/Agentfile <<'EOF'
AGENT claude:0.0.0
OS minimal
NETWORK -
NETWORK +host.ap.internal
SECRET SECRET @host.ap.internal
ENV FAKE_HARNESS_SLEEP 300
EOF
echo "HARNESS claude 0.0.0 x86_64 $digest arm64 $digest" >hidden/Agentfile.lock
cat >hidden.grants <<'EOF'
AGENT claude
SECRET SECRET @host.ap.internal
NETWORK -
NETWORK +host.ap.internal
POLICY -
EOF
if ! ap build --approve=hidden.grants hidden </dev/null >/dev/null \
  2>hidden.build; then
  echo "ap build hidden failed:" >&2
  cat hidden.build >&2
  exit 1
fi

# Fails with what `$1` holds, under the message that follows it.
show() {
  file=$1
  shift
  echo "$*:" >&2
  cat "$file" >&2
  exit 1
}

# Runs the agent headless, with the secret's variable unset, so the run
# runs its command, and with the upstream's authority in `SSL_CERT_FILE`,
# so the proxy trusts it. The
# guest's script prints what its variable holds, then, for a pattern, how
# many processes' environments and arguments, and how many files, match.
# A file and a process's arguments hold the placeholder too, so the search
# for it shows that each search finds what it looks for. Then it sends one
# request over TLS to your host whose `Host` names it, and one whose `Host`
# names another host, each with the placeholder in the query, in
# `Authorization`, which the adapter allows, and in `X-Other`, which it
# doesn't. It waits for each answer's status line, however late it comes,
# and closes the connection then.
mkfifo hidden.out
env SSL_CERT_FILE="$PWD/upstream/ca.pem" \
  ap run hidden -p 'Use the secret.' </dev/null \
  >hidden.out 2>hidden.err &
running=$!
guard "$running" 240
exec 4<hidden.out
if ! read -r report <&4 || [ "${report#\{\"arguments\":}" = "$report" ]; then
  show hidden.err "ap run hidden didn't start the harness"
fi
name=$(ap ps </dev/null | sed -n '2s/ .*//p')

# No process on your host holds the value in its arguments. The pattern
# keeps `sed`'s own arguments from matching. The run's own arguments show that
# `ps` lists them. It prints only ids, because your other processes'
# arguments are yours.
holders() {
  ps -A -ww -o pid= -o args= | sed -n "/$1/s/^ *\([0-9]*\) .*/\1/p"
}
if [ -z "$(holders 'ap run hidden -p [U]se the secret')" ]; then
  echo "ps doesn't list the arguments of ap run" >&2
  exit 1
fi
if [ -n "$(holders "$pattern")" ]; then
  echo "these processes hold the value in their arguments:" \
    "$(holders "$pattern")" >&2
  exit 1
fi
try="
search() {
  environ=0
  cmdline=0
  for f in /proc/[0-9]*/environ; do
    grep -qaE -- \"\$2\" \"\$f\" 2>/dev/null && environ=\$((environ + 1))
  done
  for f in /proc/[0-9]*/cmdline /proc/cmdline; do
    grep -qaE -- \"\$2\" \"\$f\" 2>/dev/null && cmdline=\$((cmdline + 1))
  done
  files=\$(grep -rlsaE -D skip --exclude-dir=proc --exclude-dir=sys -- \"\$2\" / | wc -l)
  echo \"\$1 environ \$environ cmdline \$cmdline files \$files\"
}
send() {
  answer=
  coproc tls {
    timeout 60 openssl s_client -quiet -no_ign_eof -servername host.ap.internal \
      -connect host.ap.internal:$tls 2>/dev/null
  }
  pid=\$tls_PID
  printf 'GET /%s?key=%s HTTP/1.1\r\nHost: %s\r\nAuthorization: Bearer %s\r\nX-Other: %s\r\n\r\n' \
    \"\$1\" \"\$SECRET\" \"\$2\" \"\$SECRET\" \"\$SECRET\" >&\"\${tls[1]}\"
  IFS= read -r answer <&\"\${tls[0]}\"
  exec {tls[1]}>&-
  wait \"\$pid\"
  echo \"\$1 \${answer%\$'\r'}\"
}
echo \"held \$SECRET\"
printf '%s' \"\$SECRET\" >\"\$(mktemp)\"
bash -c 'sleep 60; true' holder \"\$SECRET\" &
holder=\$!
until grep -qa -- \"\$SECRET\" \"/proc/\$holder/cmdline\" 2>/dev/null; do sleep 0.1; done
search placeholder \"\$SECRET\"
search value '$pattern'
kill \"\$holder\"
send bound host.ap.internal:$tls
send other other.example
"
case "$try" in
  *"$value"*)
    echo "the guest's script holds the value" >&2
    exit 1
    ;;
esac
if ! limited 300 ap exec "$name" bash -c "$try" </dev/null \
  >hidden.tried 2>hidden.tried.err; then
  cat hidden.tried.err >>hidden.tried
  show hidden.tried "ap exec $name failed"
fi
if ! limited 60 ap stop "$name" </dev/null >/dev/null 2>hidden.stop; then
  show hidden.stop "ap stop $name failed"
fi
cat <&4 >/dev/null
exec 4<&-
status=0
wait "$running" || status=$?
running=
if [ "$status" -ne 143 ]; then
  show hidden.err "ap run hidden exited $status after ap stop, not 143"
fi

# The guest holds a placeholder, which isn't the value, in its variable,
# and finds it in environments, arguments, and a file. It finds the value
# nowhere, and both requests got the upstream's answer.
placeholder=$(sed -n 's/^held //p' hidden.tried)
if [ -z "$placeholder" ] || [ "$placeholder" = "$value" ]; then
  show hidden.tried "the guest's variable didn't hold a placeholder"
fi
case "$(sed -n 2p hidden.tried)" in
  'placeholder environ '[1-9]*' cmdline '[1-9]*' files '[1-9]*) ;;
  *) show hidden.tried "the guest didn't find its placeholder" ;;
esac
printf '%s\n' "held $placeholder" "$(sed -n 2p hidden.tried)" \
  'value environ 0 cmdline 0 files 0' \
  'bound HTTP/1.1 404 Not Found' 'other HTTP/1.1 404 Not Found' \
  >hidden.expected
if ! cmp -s hidden.tried hidden.expected; then
  echo "the guest should have printed:" >&2
  cat hidden.expected >&2
  show hidden.tried "but printed"
fi

# The bound host got the value in `Authorization` alone, and the
# placeholder in the query and `X-Other`. The request whose `Host` names
# another host got the placeholder unchanged in every place.
bound=$(grep -l '^GET /bound?' upstream/requests/* || true)
other=$(grep -l '^GET /other?' upstream/requests/* || true)
if [ -z "$bound" ] || [ -z "$other" ]; then
  echo "the upstream didn't get both requests:" >&2
  cat upstream/requests/* >&2
  exit 1
fi
cr=$(printf '\r')
printf '%s\r\n' "GET /bound?key=$placeholder HTTP/1.1" \
  "Host: host.ap.internal:$tls" "Authorization: Bearer $value" \
  "X-Other: $placeholder" '' >bound.expected
printf '%s\r\n' "GET /other?key=$placeholder HTTP/1.1" \
  'Host: other.example' "Authorization: Bearer $placeholder" \
  "X-Other: $placeholder" '' >other.expected
kept() {
  if ! cmp -s "$2" "$1.expected"; then
    echo "the $1 request should have reached the upstream as:" >&2
    sed "s/$cr\$//" "$1.expected" >&2
    echo "but reached it as:" >&2
    sed "s/$cr\$//" "$2" >&2
    exit 1
  fi
}
kept bound "$bound"
kept other "$other"

# No file under `HOME`, such as the run's log or a record in the store,
# holds the value.
if kept=$(grep -rlsaE -D skip -- "$pattern" "$HOME"); then
  echo "these files hold the value: $kept" >&2
  exit 1
fi

# Once `ap secret rm` removes the command, `ap secret ls` doesn't list it,
# and a run without the secret's value fails before the harness starts,
# and the error names the secret.
if ! ap secret rm SECRET </dev/null >secret.rm 2>&1; then
  echo "ap secret rm SECRET failed:" >&2
  cat secret.rm >&2
  exit 1
fi
if [ -n "$(ap secret ls </dev/null)" ]; then
  echo "ap secret ls still lists a secret:" >&2
  ap secret ls </dev/null >&2
  exit 1
fi
status=0
limited 120 ap run hidden -p 'Use the secret.' </dev/null \
  >unset.out 2>unset.err || status=$?
if [ "$status" -ne 125 ]; then
  show unset.err "ap run without the secret exited $status, not 125"
fi
if ! grep -q 'SECRET SECRET' unset.err; then
  show unset.err "ap run without the secret didn't name it"
fi
if [ -s unset.out ]; then
  show unset.out "ap run without the secret started the harness"
fi
