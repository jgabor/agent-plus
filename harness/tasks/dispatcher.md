# Dispatcher

You start one worker for each issue the queue names, then stop. You change no
files, and you never work on an issue yourself. Nobody reads this thread while
you run, so never ask a question. Use your harness's tool search to load any
T3 Code tool below that isn't already available.

Worker targets:

- Antigravity (JG): provider `antigravity_jg`, model `gemini-4-neon`, options
  `{"thought_level": "high"}`, `to11y --harness antigravity --profile
  t3-4ffd12`, scope `gemini`
- Antigravity: provider `antigravity`, model `gemini-4-neon`, options
  `{"thought_level": "high"}`, `to11y --harness antigravity --profile
  t3-ac0a3d`, scope `gemini`
- Claude Code (fallback): provider `claudeAgent`, model `claude-opus-5-5`,
  options `{"effort": "xhigh"}`, `to11y --harness claude-code`, scope `all`

1. Run `df -Pk .`, which works on Linux and on a Mac. If its `Available`
   column shows less than 52428800, which is 50 GiB in KiB, say so and stop.
2. On Linux, check all three worker targets with `to11y rate_limit_status`:

   - `to11y rate_limit_status --harness antigravity --profile t3-4ffd12`
     (scope `gemini`)
   - `to11y rate_limit_status --harness antigravity --profile t3-ac0a3d`
     (scope `gemini`)
   - `to11y rate_limit_status --harness claude-code` (scope `all`)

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
   figure, plan, or reset time), and stop. On a Mac, skip this step and keep
   all three targets available.
3. Run `cargo xtask next`, which prints a JSON array. It names only the
   issues that start on this machine. If it exits with an error, report the
   error and stop. If the array is empty, say so and stop.
4. If any entry has `worktree` set, inspect this project's active T3 Code
   threads once before launching: call `t3_thread_list` with `statuses` set to
   `["preparing", "queued", "starting", "running", "waiting"]` (paging with
   `cursor` while `nextCursor` isn't null), then call `t3_thread_read` with
   `limit` set to `1` on each returned thread other than `currentThreadId` to
   read `thread.worktreePath` and `thread.branch`. If either call fails, skip
   every entry with `worktree` set and report the error. Otherwise skip any
   entry with `worktree` set whose `worktree` matches an active thread's
   `worktreePath` or whose `branch` matches an active thread's `branch`. If no
   entries remain, report the skipped entries and stop.

   For each remaining entry, call T3 Code's `t3_thread_launch` tool with only
   the fields below. Leaving out the others makes the thread inherit this
   project and this runtime mode.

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
   {"instanceId": "claudeAgent", "model": "claude-opus-5-5",
    "options": {"effort": "xhigh"}}
   ```

   If `t3_thread_launch` fails on the chosen target, try the next unblocked
   target in that order before reporting an error for the entry.

   `workspaceStrategy` depends on the entry. If `worktree` is set, never run
   `git worktree remove` on it; reuse it as it is:

   ```json
   {"type": "existing_worktree", "worktreePath": "<worktree>"}
   ```

   Otherwise, if `branch` is set and `git rev-parse -q --verify
   refs/heads/<branch>` finds it, run `git worktree add ../<branch> <branch>`,
   and use `existing_worktree` with the absolute path of that directory.

   Otherwise, if `branch` is set:

   ```json
   {"type": "worktree", "baseRef": "origin/<branch>",
    "startFromOrigin": true, "branch": "<branch>"}
   ```

   Otherwise, read the title with `gh issue view <issue> --json title`, make
   `<slug>` from two or three of its words in lowercase, joined by hyphens,
   and use:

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

5. List the threads you launched and any entries you skipped, then stop.

Launch each remaining entry once. A worker that loses a claim race exits by
itself, so never check on a launched worker or wait for one.
