# Dispatcher

You start one worker for each issue the queue names, then stop. You never work
on an issue yourself, and you change no tracked repository files. You may
create a git worktree and fast-forward a behind local branch only when reusing
a returning local branch in step 4. Nobody reads this thread while you run, so
never ask a question. Use your harness's tool search to load any T3 Code tool
below that isn't already available.

Worker targets:

- Antigravity (JG): provider `antigravity_jg`, model `gemini-4-neon`, options
  `{"thought_level": "high"}`, `to11y --harness antigravity --profile
  t3-4ffd12`, scope `gemini`
- Antigravity: provider `antigravity`, model `gemini-4-neon`, options
  `{"thought_level": "high"}`, `to11y --harness antigravity --profile
  t3-ac0a3d`, scope `gemini`
- Claude Code (fallback): provider `claudeAgent`, model `claude-opus-5-6`,
  options `{"effort": "high"}`, `to11y --harness claude-code`, scope `all`

The Antigravity `--profile` names above are per-host T3 Code profile names and
must be validated on the host running this brief. On macOS, Antigravity
profiles share one macOS Keychain account rather than isolated credential
files as on Linux, so `antigravity_jg` and `antigravity` share that account's
quota there.

1. Run `df -Pk .`, which works on Linux and on a Mac. If its `Available`
   column shows less than 52428800, which is 50 GiB in KiB, say so and stop.
2. Check all three worker targets with `to11y rate_limit_status`:

   - `to11y rate_limit_status --harness antigravity --profile t3-4ffd12`
     (scope `gemini`)
   - `to11y rate_limit_status --harness antigravity --profile t3-ac0a3d`
     (scope `gemini`)
   - `to11y rate_limit_status --harness claude-code` (scope `all`)

   Validate each `--profile` on this host from its result: if `to11y` exits 1
   with an unknown-profile error, don't treat that target as blocked and don't
   guess another profile. Leave the target available and note the profile
   mismatch in step 5 (with no usage figure, plan, or reset time). On macOS,
   if a valid Antigravity check confirms the shared Keychain account's
   `gemini` scope is blocked, treat both `antigravity_jg` and `antigravity`
   as blocked, since falling back between them uses the same account.

   A target is confirmed blocked in two cases:

   - `to11y` exits 0, its result has no `stale` entry, and the entry in
     `scopes` whose `scope` is the target's has `"blocked": true`.
   - `to11y` exits 0 or 3, its result has a `stale` entry with
     `"local_activity_since": false`, and the entry in `last_known.scopes`
     whose `scope` is the target's has `"blocked": true` and a
     `depleted_until` that is still in the future.

   Otherwise, including when `to11y` isn't on `PATH`, exits with any other
   status, or gives any other stale result, don't treat that target as
   blocked. Any other stale result is an old reading whose `blocked` may have
   ended or changed, and a worker started against a limit stops at its first
   turn. Skip every confirmed-blocked target. If all three targets are
   confirmed blocked, say that every worker target is blocked (with no usage
   figure, plan, or reset time), and stop.
3. Run `cargo xtask next`, which prints a JSON array. It names only the
   issues that start on this machine. If it exits with an error, report the
   error and stop. If the array is empty, say so and stop.
4. Settle every entry before you launch any. An entry is ready once its
   `workspaceStrategy` is chosen as below, with every check there passed.

   The first time an array has an entry with `worktree` set, inspect this
   project's active T3 Code threads, once per run: call `t3_thread_list` with
   `statuses` set to `["preparing", "queued", "starting", "running",
   "waiting"]` (paging with `cursor` while `nextCursor` isn't null), then call
   `t3_thread_read` with `limit` set to `1` on each returned thread other than
   `currentThreadId` to read `thread.worktreePath` and `thread.branch`. If
   either call fails, skip every entry with `worktree` set and report the
   error. Otherwise skip any entry with `worktree` set whose `worktree` matches
   an active thread's `worktreePath` or whose `branch` matches an active
   thread's `branch`.

   Whenever you skip one or more entries, whatever the reason, here or while
   you choose a `workspaceStrategy`, add their issue numbers to an excluded
   list. Once you have gone through the array, re-run `cargo xtask next` with
   `--exclude <issue>` for every issue on that list, so that a skipped entry
   doesn't take a slot from an issue that can start. If a re-run exits with an
   error, report the error and stop. Go through the new array the same way,
   against the active threads you already read, but keep an entry that is
   already ready as it is. Repeat until you skip no entry of the newest array,
   or it is empty. If it is empty, report the skipped entries and stop.

   Then launch the entries of the newest array, and no others. For each, call
   T3 Code's `t3_thread_launch` tool with only the fields below. Leaving out
   the others makes the thread inherit this project and this runtime mode.

   `title` is `Issue <issue>`.

   `clientRequestId` is one unique string per entry. Reuse the same
   `clientRequestId` if you retry that entry on the next target, so a lost
   reply doesn't start a second thread.

   `modelSelection` balances workers across `antigravity_jg` and `antigravity`
   at a 5:1 ratio, with fallback to the other Antigravity provider and then
   `claudeAgent`. For `<issue>`:

   - When `<issue> % 6 == 0`, try `antigravity`, then `antigravity_jg`, then
     `claudeAgent`.
   - Otherwise, try `antigravity_jg`, then `antigravity`, then `claudeAgent`.

   Skip any target that step 2 confirmed blocked, and pick the first target
   left. Pass `options` as a JSON object matching `t3_thread_launch`'s schema:

   ```json
   {"instanceId": "antigravity_jg", "model": "gemini-4-neon",
    "options": {"thought_level": "high"}}
   ```

   ```json
   {"instanceId": "antigravity", "model": "gemini-4-neon",
    "options": {"thought_level": "high"}}
   ```

   ```json
   {"instanceId": "claudeAgent", "model": "claude-opus-5-6",
    "options": {"effort": "high"}}
   ```

   If `t3_thread_launch` fails on the chosen target, try the next unblocked
   target in that order before reporting an error for the entry.

   `workspaceStrategy` depends on the entry, and you choose it before the first
   launch. Never run `git worktree remove` or `git worktree prune`.

   Before binding `existing_worktree` to any path `<path>` for `<branch>`,
   verify all four checks:

   - `<path>` exists on disk and its canonical path (`cd <path> && pwd -P`)
     matches a non-prunable `worktree` entry in `git worktree list
     --porcelain`.
   - `git -C <path> rev-parse --path-format=absolute --show-toplevel` equals
     that canonical path.
   - `git -C <path> rev-parse --path-format=absolute --git-common-dir` equals
     this checkout's `git rev-parse --path-format=absolute --git-common-dir`.
   - `git -C <path> symbolic-ref --short HEAD` equals `<branch>`.

   Before reusing any returning local branch `refs/heads/<branch>`, sync it
   against `origin/<branch>`:

   - Run `git ls-remote --exit-code --heads origin refs/heads/<branch>`. If it
     exits 2, `origin/<branch>` doesn't exist, so preserve the local branch as
     it is. If it exits with any other non-zero status, report the error and
     skip the entry.
   - If it exits 0, fetch with `git fetch origin --
     +refs/heads/<branch>:refs/remotes/origin/<branch>`. If the fetch fails,
     report the error and skip the entry.
   - Compare tips with `git rev-list --left-right --count
     refs/heads/<branch>...refs/remotes/origin/<branch>`, which prints
     `<ahead> <behind>`:
     - If `<ahead>` is 0 and `<behind>` is 0, reuse the local branch as it is.
     - If `<ahead>` is 0 and `<behind>` is greater than 0, the local branch is
       strictly behind `origin/<branch>`. When reusing an existing worktree
       `<path>`, check `git -C <path> status --porcelain`: if clean,
       fast-forward with `git -C <path> merge --ff-only
       refs/remotes/origin/<branch>` (skip and report if it fails); if dirty,
       report that the worktree has uncommitted changes while behind
       `origin/<branch>` and skip the entry. When the branch has no worktree
       yet, fast-forward with `git branch -f <branch>
       refs/remotes/origin/<branch>` (skip and report if it fails).
     - If `<ahead>` is greater than 0 and `<behind>` is 0, preserve the
       unpublished local commits and reuse the local branch as it is.
     - If both `<ahead>` and `<behind>` are greater than 0, the local branch
       and `origin/<branch>` have diverged. Don't silently choose either tip;
       report the divergence (naming `<branch>` and the ahead/behind counts)
       and skip the entry.

   Choose `workspaceStrategy` in this order:

   - If `worktree` is set, verify the registration at `<worktree>` using the
     four checks above. If any check fails (for example, the directory is
     missing, prunable, belongs to another repository, or is on another
     branch), report the stale registration without deleting it and skip the
     entry. Otherwise sync `<branch>` against `origin/<branch>` as above, and
     use:

     ```json
     {"type": "existing_worktree", "worktreePath": "<canonical-worktree>"}
     ```

   - Otherwise, if `branch` is set and `git rev-parse -q --verify
     refs/heads/<branch>` finds it, first check `git worktree list
     --porcelain` for `branch refs/heads/<branch>`. If it is already
     registered (such as in the main checkout, or by a locked worktree whose
     directory is gone), report that registration without deleting it and
     skip the entry. `cargo xtask next` has already pruned any other
     worktree whose directory was deleted. Otherwise sync
     `<branch>` against `origin/<branch>` as above. Pick an unused path next
     to this checkout: start with `../<dir>` (where `<dir>` is `<branch>`
     with any `/` replaced by `-`), and append `-2`, `-3`, and so on until
     the path neither exists on disk nor appears in `git worktree list
     --porcelain`. Run `git worktree add <path> <branch>` and check that it
     exited 0. Then verify the new worktree with the four checks above before
     binding `existing_worktree` to its canonical path. If creation or
     verification fails, report the error without deleting anything and skip
     the entry.

   - Otherwise, if `branch` is set:

     ```json
     {"type": "worktree", "baseRef": "origin/<branch>",
      "startFromOrigin": true, "branch": "<branch>"}
     ```

   - Otherwise, read the title through REST with `gh api
     repos/{owner}/{repo}/issues/<issue> --jq .title` (if it fails, report
     the error and skip the entry), make `<slug>` from two or three of its
     words in lowercase, joined by hyphens, and use:

     ```json
     {"type": "worktree", "baseRef": "origin/main",
      "startFromOrigin": true, "branch": "<issue>-<slug>"}
     ```

   `message` is:

   ```text
   Your issue is #<issue>. Run `git fetch origin main`, read your brief with
   `git show origin/main:harness/tasks/worker.md`, and follow it.
   ```

   If you used the last `workspaceStrategy` above, add the sentence
   `This checkout is new.` to the message.

5. List the threads you launched, any entries you skipped, and any profile
   mismatch, stale registration, or branch divergence you found, then stop.

Launch each of those entries once. Don't replace one whose launch failed on
every target, because its thread may have started all the same. A worker that
loses a claim race exits by itself, so never check on a launched worker or wait
for one.
