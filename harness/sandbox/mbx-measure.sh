#!/bin/sh
# Measures a worker's builds with plain Cargo or with mbx, a shared build
# cache for Rust, in a fork of the warm sandbox, for issue #2832. It installs
# mbx only in that fork, and deletes the fork when it ends. Run it on the
# Linux machine, where `boat` is signed in, once for each run:
#
#     sh harness/sandbox/mbx-measure.sh plain|mbx <first> <next>
#
# <first> and <next> are two full commit SHAs of `main`, <next> the child of
# <first>. It prints one `case` line for each case it times, with the wall time
# in seconds and the growth of the disk's used space in KiB, and then the gate's
# results, the release `ap`'s digest, and the size of mbx's store. Each run
# has a fork of its own, so that each mbx run starts with an empty store.
#
# In the fork, the script runs itself with `inside` first.
set -eu

# The release of mbx, and the digest of its archive for x86_64 Linux.
mbx=2.2.0
digest=b3acce88bb46112ffe26f2a8610290a3a235b95ffe7f25b8e2e151e3071513a1
# How long the fork lives, in seconds, if this script can't delete it.
lifetime=21600
# The gate's two lint checks, as `xtask/src/gate.rs` runs them.
lint='clippy --workspace --all-targets --locked'
macos=aarch64-apple-darwin

usage() {
  echo "usage: $0 plain|mbx <first> <next>" >&2
  exit 2
}

# Runs `boat` with its automatic update off, as `xtask` does.
boat() {
  BOAT_NO_UPDATE=1 command boat "$@"
}

# On the Linux machine: forks the warm sandbox, runs this script there, and
# deletes the fork.
outside() {
  mode=$1 first=$2 next=$3
  listing=$(boat list --filter s --json)
  warm=$(printf '%s\n' "$listing" | jq -r '
    [.sandboxes[] | select(.name == "agent-plus-warm" and .state == "stopped")]
    | max_by(.createdAt) | .id // empty')
  [ -n "$warm" ] || { echo "no warm sandbox" >&2; exit 1; }
  # A fork that is made but never ready is deleted too.
  events=$(boat fork "$warm" --no-env --no-snapshots --ttl "$lifetime" \
    --wait --json --label "purpose=mbx-measure") || true
  fork=$(printf '%s\n' "$events" | jq -r 'select(.event == "created") | .id')
  [ -n "$fork" ] || { echo "no fork was made: $events" >&2; exit 1; }
  trap 'BOAT_NO_UPDATE=1 timeout 60 boat delete "$fork" --yes --json >/dev/null' EXIT
  trap 'exit 1' HUP INT TERM
  printf '%s\n' "$events" | jq -e 'select(.event == "ready")' >/dev/null ||
    { echo "the fork wasn't ready: $events" >&2; exit 1; }
  echo "fork $fork of $warm"
  boat files put "$fork" "$0" /home/user/mbx-measure.sh >/dev/null
  boat exec "$fork" --timeout 0 --stream -- \
    sh /home/user/mbx-measure.sh inside "$mode" "$first" "$next"
}

# Prints the seconds since the epoch, to the millisecond.
now() {
  date +%s.%3N
}

# Prints the disk's used space, in KiB.
used() {
  df --output=used -k "$HOME" | tail -n 1 | tr -d ' '
}

# Times `$@` as case `$name` in the directory `$1`, and prints its line. A
# command that fails still prints its line, with its status.
timed() {
  name=$1 dir=$2
  shift 2
  before=$(used) start=$(now)
  status=0
  (cd "$dir" && "$@") >"$logs/$name.out" 2>"$logs/$name.err" || status=$?
  end=$(now) after=$(used)
  seconds=$(awk "BEGIN { printf \"%.1f\", $end - $start }")
  echo "case $mode $name seconds=$seconds disk_kib=$((after - before)) status=$status"
  sed "s/^/out $name | /" "$logs/$name.out"
  # The counts that the gate's tests report, summed over its test programs,
  # and its counts of promises, so that two builds' gates can be compared.
  awk -v name="$name" '/^test result:/ {
      passed += $4; failed += $6; ignored += $8; programs++
    }
    / \.\.\. ok$/ { ok++ }
    END { if (programs) printf "count %s programs=%d passed=%d failed=%d ignored=%d ok=%d\n",
      name, programs, passed, failed, ignored, ok }' "$logs/$name.err"
  grep '^hills:' "$logs/$name.err" | sed "s/^/count $name | /" || true
  grep '^mbx\[cache\]' "$logs/$name.err" | sed "s/^/mbx $name | /" || true
  if [ "$status" -ne 0 ]; then
    tail -n 30 "$logs/$name.err" | sed "s/^/err $name | /"
  fi
}

# Adds a worktree of the clone at `$2`, in `$1`.
worktree() {
  git -C "$repo" worktree add --quiet --detach "$1" "$2"
}

# Prints the size in KiB of `$1`, or of what it links to, counting each file
# that several names share once.
size() {
  du -sk "$1/" 2>/dev/null | cut -f 1
}

# Prints what case `$1` left in worktree `$2`: the size of its target
# directory, where that is, the size of mbx's store, and the size of both,
# which counts once each file that the target and the store share.
report() {
  echo "target $1 kib=$(size "$2/target") link=$(readlink "$2/target" || echo none)"
  if [ "$mode" = mbx ]; then
    both=$(du -skc "$2/target/" "$MBX_CACHE_DIR/" 2>/dev/null | tail -n 1 | cut -f 1)
    echo "store $1 kib=$(size "$MBX_CACHE_DIR") both_kib=$both"
  fi
}

# Prints the digest of the release `ap` in worktree `$2`, as case `$1`.
digest() {
  sum=$(sha256sum <"$2/target/release/ap") || sum=none
  echo "digest $1 ${sum%% *}"
}

# In the fork: times each case, and checks what the issue asks.
inside() {
  mode=$1 first=$2 next=$3
  # Waits up to 5 minutes until the home directory is on the fork's disk, as
  # `xtask` does.
  waited=0
  while on=$(df --output=source "$HOME") || exit; do
    case $on in
    *ascii-lazyfs*)
      if [ "$waited" -ge 300 ]; then
        echo "the fork's disk didn't settle after 300s" >&2
        exit 1
      fi
      sleep 1
      waited=$((waited + 1))
      ;;
    *) break ;;
    esac
  done
  repo=$HOME/agent-plus
  logs=$HOME/logs
  mkdir -p "$logs"
  # The warm gate's target directory is no case's, and its disk is needed.
  rm -rf "$repo/target"
  git -C "$repo" fetch --quiet origin "$first" "$next"
  # Each new worktree builds as a worker's does on the Linux machine, where
  # Cargo's incremental cache is on.
  unset CARGO_INCREMENTAL
  echo "host $(nproc) cpus, $(free -g | awk '/^Mem:/ { print $2 }') GiB, $(df -h --output=avail "$HOME" | tail -n 1) free"
  if [ "$mode" = mbx ]; then
    curl --proto '=https' --fail --silent --show-error --location --retry 3 \
      --output "$HOME/mbx.tar.gz" \
      "https://github.com/jdx/mr-boxington/releases/download/v$mbx/mbx-x86_64-unknown-linux-gnu.tar.gz"
    echo "$digest  $HOME/mbx.tar.gz" | sha256sum --check --quiet
    mkdir -p "$HOME/mbx"
    tar -xzf "$HOME/mbx.tar.gz" -C "$HOME/mbx" mbx
    PATH=$HOME/mbx:$PATH
    mbx setup >/dev/null
    # The Cargo shim that `mbx setup` makes runs every `cargo` through mbx,
    # also the ones that `xtask` starts.
    PATH=$HOME/.local/share/mbx/bin:$PATH
    # The gate's tests, and `cargo xtask run`, give Cargo a scratch home in
    # the target directory, where mbx would find a second, empty store. So
    # the store is named, as an install on the Linux machine would name it.
    MBX_CACHE_DIR=$HOME/.cache/mbx
    # The budgets that mbx scales with the disk, as they would be on the
    # Linux machine's 932 GiB disk, so that no collection skews a case.
    MBX_GC_MAX_SIZE=46GiB
    MBX_GC_INCREMENTAL_MAX_SIZE=46GiB
    MBX_TARGET_MAX_SIZE=93GiB
    export PATH MBX_CACHE_DIR MBX_GC_MAX_SIZE MBX_GC_INCREMENTAL_MAX_SIZE \
      MBX_TARGET_MAX_SIZE
    echo "mbx $(mbx --version), cargo is $(command -v cargo)"
    mbx settings ls gc | sed 's/^/setting /'
    mbx settings ls target | sed 's/^/setting /'
  fi
  a=$HOME/wt/a b=$HOME/wt/b c=$HOME/wt/c

  # A new worktree's gate at `main`, and then its release `ap`.
  git -C "$repo" update-ref refs/remotes/origin/main "$first"
  worktree "$a" "$first"
  timed gate-new "$a" cargo xtask gate
  report gate-new "$a"
  timed release-first "$a" cargo build --release --locked --package ap
  report release-first "$a"
  digest release-first "$a"
  # A gate's target directory holds 23 to 28 GiB, and the fork's disk can't
  # hold two, so the worktree goes, as a worker's does after its merge.
  git -C "$repo" worktree remove --force "$a"

  # A second new worktree, at the next commit of `main`.
  git -C "$repo" update-ref refs/remotes/origin/main "$next"
  worktree "$b" "$next"
  timed gate-next "$b" cargo xtask gate
  report gate-next "$b"

  # A one-line change to `crates/ap` in the same worktree.
  echo '// A one-line change, to measure a build.' >>"$b/crates/ap/src/main.rs"
  git -C "$b" -c user.name=measure -c user.email=measure@localhost \
    commit --quiet --all --message 'Change one line'
  timed gate-change "$b" cargo xtask gate
  report gate-change "$b"
  git -C "$repo" worktree remove --force "$b"

  # The gate's lints for Linux and macOS, in a new worktree at `main`, and
  # then the release `ap`, which mbx can restore from what the first stored.
  worktree "$c" "$next"
  # shellcheck disable=SC2086 # $lint is the words of a command.
  timed clippy-linux "$c" cargo $lint -- -D warnings
  # shellcheck disable=SC2086
  timed clippy-macos "$c" cargo $lint --target "$macos" -- -D warnings
  report clippy "$c"
  timed release-last "$c" cargo build --release --locked --package ap
  report release-last "$c"
  digest release-last "$c"

  echo "disk $(used) KiB used at the end"
  if [ "$mode" = mbx ]; then
    echo "store kib=$(size "$MBX_CACHE_DIR")"
    mbx cache stats | sed 's/^/stats /'
    # A scratch home with no `MBX_CACHE_DIR`, as the gate's tests have when
    # nothing names the store.
    (cd "$c" && env -u MBX_CACHE_DIR cargo xtask run cargo build --locked \
      --package ap) >"$logs/scratch.out" 2>&1 || echo "scratch status=$?"
    grep '^mbx\[' "$logs/scratch.out" | sed 's/^/scratch /' || true
    echo "scratch link $(readlink "$c/target" || echo none)"
  fi
}

case ${1-} in
inside)
  [ $# -eq 4 ] || usage
  shift
  inside "$@"
  ;;
plain | mbx)
  [ $# -eq 3 ] || usage
  outside "$@"
  ;;
*) usage ;;
esac
