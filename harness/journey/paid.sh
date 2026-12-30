# shellcheck shell=sh
# What the steps that give a real harness a prompt share. Each builds an agent
# in `repo` from the grants in `grants`, and its Agentfile shares the git
# repository in `repo/share`, whose one branch is `main`. The journey gives
# such a step the paid checks key as `ANTHROPIC_API_KEY`, and nothing that the
# step prints may hold it.

if [ -z "${ANTHROPIC_API_KEY:-}" ]; then
  echo "ANTHROPIC_API_KEY is empty, so the step can't sign Claude Code in" >&2
  exit 1
fi

# Prints the files `$@` to standard error, with the key, if one holds it,
# shown as `<key>`. `awk` reads the key from its environment, so it stays
# off every command line.
show() {
  awk '{
    key = ENVIRON["ANTHROPIC_API_KEY"]
    while ((at = index($0, key)) > 0)
      $0 = substr($0, 1, at - 1) "<key>" substr($0, at + length(key))
    print
  }' "$@" >&2
}

# Fails with what the files after `$1` hold, under the message `$1`.
fail() {
  echo "$1:" >&2
  shift
  show "$@"
  exit 1
}

# The host's `git`, away from any config but its own identity.
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=You GIT_AUTHOR_EMAIL=you@localhost
export GIT_COMMITTER_NAME=You GIT_COMMITTER_EMAIL=you@localhost

build() {
  if ! ap build --approve=grants repo </dev/null >/dev/null 2>repo.build; then
    fail "ap build repo failed" repo.build
  fi
}

# Fails with `$1` unless your repository is as it was at the commit `start`.
untouched() {
  if [ "$(git -C repo/share rev-parse HEAD)" != "$start" ] ||
    [ -n "$(git -C repo/share status --porcelain --ignored)" ]; then
    git -C repo/share status --ignored >repo.status 2>&1
    fail "$1" repo.status
  fi
}

# Runs the agent with the prompt `$2`, which changes nothing of yours. The
# timeout of `$1` seconds stops a run that hangs, and with it the VM that its
# `ap run` holds.
prompt() {
  start=$(git -C repo/share rev-parse HEAD)
  status=0
  timeout -k 10 "$1" ap run repo -p "$2" </dev/null >repo.out 2>repo.err ||
    status=$?
  if [ "$status" -ne 0 ]; then
    fail "ap run repo exited $status" repo.out repo.err
  fi
  untouched "the run changed your repository before ap apply"
  if [ "$(git -C repo/share for-each-ref --format='%(refname)')" != \
    refs/heads/main ]; then
    git -C repo/share for-each-ref >repo.refs 2>&1
    fail "the run added a ref to your repository before ap apply" repo.refs
  fi
}

# Runs `ap $1 repo` into `repo.$1`, and fails unless it exits 0.
ap_ok() {
  if ! timeout -k 5 60 ap "$1" repo </dev/null >"repo.$1" 2>"repo.$1.err"; then
    fail "ap $1 repo failed" "repo.$1" "repo.$1.err"
  fi
}

# Shows the run's changes in `repo.diff`, and names in `branch` the branch
# that `ap apply` would make.
diff_run() {
  ap_ok diff
  branch=$(sed -n \
    's|^branch \(ap/repo/[0-9a-z]*\) would carry [0-9]* commits*$|\1|p' \
    repo.diff)
  if [ -z "$branch" ]; then
    fail "ap diff doesn't name the run's branch" repo.diff
  fi
}

# Applies the run's changes, which makes `branch` on top of your `HEAD`, and
# leaves nothing to apply.
apply_run() {
  ap_ok apply
  untouched "ap apply touched your HEAD, index, or working tree"
  if ! git -C repo/share merge-base --is-ancestor "$start" "$branch" \
    2>repo.branch; then
    fail "$branch doesn't build on your HEAD" repo.branch
  fi
  # This `ap diff` writes to files of its own, so the first one's are still
  # there for `holds_no_key`.
  if ! timeout -k 5 60 ap diff repo </dev/null >repo.after 2>repo.after.err
  then
    fail "ap diff repo failed after ap apply" repo.after repo.after.err
  fi
  if [ -s repo.after ]; then
    fail "ap diff still shows changes after ap apply" repo.after
  fi
}

# Fails if a file that `ap` wrote for this step holds the key.
holds_no_key() {
  for file in repo.*; do
    if awk 'index($0, ENVIRON["ANTHROPIC_API_KEY"]) { found = 1 }
      END { exit !found }' "$file"; then
      echo "$file holds the key" >&2
      exit 1
    fi
  done
}
