#!/bin/sh
set -eu

# Runs real Claude Code headless on Haiku, signed in with `AUTH key`, on a
# copy-on-write share that is a repository's root. The prompt asks for one
# edit. Your files must stay as they were until `ap apply`, `ap diff` must
# show the edit, and `ap apply` must land it on the run's branch. The `git`
# on the host is the oracle for the branch.

# shellcheck source=harness/journey/paid.sh
. "$(dirname "$0")/paid.sh"

# `MODE edit` lets Claude Code edit files in its workspace without asking,
# which a headless run can't do.
mkdir -p repo/share
cat >repo/Agentfile <<'EOF'
AGENT claude
OS minimal
MODEL claude-haiku-5-5
MODE edit
AUTH key
NETWORK -
SHARE ./share
EOF
printf 'AGENT claude\nAUTH key\nNETWORK -\nPOLICY -\n' >grants
build

git -C repo/share init -q -b main
printf 'draft\n' >repo/share/notes.txt
git -C repo/share add .
git -C repo/share commit -qm Start

# One short turn. Claude Code's start alone took up to 132 seconds on a loaded
# machine, as step 8 says.
prompt 600 "In notes.txt, replace the line draft with the line final. Change \
nothing else, and don't run git."

diff_run
for line in '--- a/notes.txt' '+++ b/notes.txt' '-draft' '+final'; do
  if ! grep -qxF -- "$line" repo.diff; then
    fail "ap diff has no line \"$line\"" repo.diff
  fi
done

apply_run
if [ "$(git -C repo/share show "$branch:notes.txt")" != final ]; then
  git -C repo/share show "$branch:notes.txt" >repo.branch 2>&1 || true
  fail "notes.txt on $branch isn't the agent's edit" repo.branch
fi
holds_no_key
