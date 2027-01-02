# Worker

You take one GitHub issue from claim to a finished PR, unattended. Read
AGENTS.md, which says how we work, and the Worker section of HARNESS.md. This
brief adds only what an unattended run needs.

Nobody reads this thread while you run, so never use a question tool. When you
can't continue alone, park the issue as AGENTS.md says. Use your harness's tool
search to load any T3 Code tool below that isn't already available.

1. Call T3 Code's `t3_thread_configure` tool with no arguments to learn this
   thread's id.
2. Claim the issue with the `xtask` of `main`, from the top of your worktree.
   The branch may be older than the rules that offered you the issue, and its
   own `xtask` would then refuse the claim. This builds in a temporary
   directory, so a claim that loses changes nothing in the worktree:

   ```sh
   (
     main=$(mktemp -d) || exit
     trap 'rm -rf "$main"' EXIT
     git fetch origin main &&
       git archive -o "$main/main.tar" origin/main &&
       tar -xf "$main/main.tar" -C "$main" &&
       (cd "$main" && cargo build --quiet --package xtask) &&
       "$main/target/debug/xtask" claim <issue> --thread <id>
   )
   ```

   It prints the id of your status comment, and `replaced`, the thread that
   held the issue before, if there was one. Go on only if it exits 0. Otherwise
   stop and start no work.
   Before you stop, if your first message says this checkout is new, remove it
   as in the last step. Never remove a checkout it doesn't call new, or one
   whose branch the issue's status comment names, because another worker was
   started in it after you stopped.
   If `replaced` isn't null, call T3 Code's `t3_thread_organize` tool with
   `action` set to `settle` and `threadId` set to that thread. If that fails,
   go on.
3. If the branch or worktree holds earlier work, treat it as context, not
   proof, except for proof from a Mac, as Proof in AGENTS.md says. If it has an
   open PR, read the PR's comments first, because the refresh says there why it
   gave the PR back. Follow the loop in AGENTS.md from there.

   On Linux, commit and push before you run `cargo xtask gate --sandbox`, or a
   focused test run with `cargo xtask run --sandbox <command>`, because a
   sandbox tests only the commit at `HEAD` and refuses a worktree with
   uncommitted changes or an unpushed `HEAD`. Neither takes a place on the
   Linux machine, and both fall back there when no sandbox can run the check.
   A gate in a sandbox is your own check before you open a PR, never proof for
   its merge, which still proves the PR on the Linux machine. When
   your PR's proof ran in a sandbox, say so in the PR body.

   On Linux, if the change (including one handed off from a Mac) touches
   `harness/journey/`, run `cargo xtask journey <step>` for each step whose
   script it changes, before the review. It runs the step and the steps it
   needs, and exits 1 unless the step passes, so fix the change until it does.
   A step that spends money, or needs one that does, is skipped and exits 1,
   and the merge sequence skips it too, so go on. On a Mac, run `cargo xtask
   journey <step>` for each changed step among 1 to 7, 10, 11, 24, and 25, which
   pass on macOS so far, and skip the others. Note each changed step, whether or
   not it ran on the Mac, as an outstanding Linux check in the PR body and
   status comment.

   A command under `cargo xtask run` on the Linux machine that a bench has
   waited 5 minutes for pauses until the bench ends, which takes about a
   minute. It prints `note: pauses the command` on stderr, then `note: the
   command goes on`, and ends as it would have. A pause isn't a failure, but a
   time limit inside the command counts it.

   On Linux, before the review and after any later gate, read what `cargo xtask
   gate --sandbox` says about the spec count. If the count is level, and neither
   the journey nor a budget rises, write the `Hill: none, <reason>` line for the
   PR body now. The reason says why the PR can't raise a count.
4. For each status update, pipe the whole comment to `cargo xtask status
   <issue> --thread <id>`. Keep its format. It sets `Thread` and `Lease until`
   itself. If it exits 1, this thread no longer holds the issue, so stop and
   change nothing more.
5. For the independent review, call T3 Code's `orchestrator_capabilities` tool
   first to read `inheritedProviderInstanceId`, which names this worker's own
   provider. Then call T3 Code's `delegate_task` tool with `role` set to
   `review` and `mode` set to `async`, omitting `timeoutMs` (because `wait`
   mode is capped at 45 seconds). Follow the returned `next` instruction
   without polling `task_status`, sleeping, or calling `t3_background_wait`,
   and never count a still-running or timed-out review as a failed target. A
   review that T3 Code never starts isn't running, and the check below finds it.
   Ask the reviewer to confirm that no decision a user could observe is left
   only in the PR body, and that the PR moves no deciding code out of the files
   that HARNESS.md's "What waits for the owner" lists, and adds none to the rest
   of `xtask/src/`. If the PR needs a `Hill: none, <reason>` line, give the
   reviewer the line, and ask it to confirm that the reason is true, which means
   that the PR can't raise a count. A line that you add or change after the
   review needs the same confirmation, even when a Mac's review stands.

   Pick the first `target` from the list for your own provider that isn't
   blocked and works, and say in the PR which one ran. On the Linux host,
   `antigravity_jg` uses `to11y` profile `t3-4ffd12`, and `antigravity` uses
   `t3-ac0a3d`. Profile names are host-specific and validated per host: if
   `to11y` exits 1 because a profile isn't configured on this host, that alone
   doesn't say that the target is blocked; go on as below, and never copy
   profile lists or raw `to11y` errors into the PR. On macOS, Antigravity
   profiles share one Keychain account, so separate `--profile` names on a Mac
   read the same account rather than independent quotas (a confirmed block on
   one Antigravity profile applies to the other too).

   If `inheritedProviderInstanceId` is `antigravity_jg` or `antigravity`, let
   `<own_provider>` and `<own_profile>` be this worker's provider and `to11y`
   profile, and let `<other_provider>` and `<other_profile>` be the other of
   those two providers and its `to11y` profile:

   1. Claude Code, `to11y rate_limit_status --harness claude-code`, scope `all`:

      ```json
      {"providerInstanceId": "claudeAgent", "model": "claude-opus-5-6",
       "options": {"effort": "high"}}
      ```

   2. The other Antigravity provider, `to11y rate_limit_status --harness
      antigravity --profile <other_profile>`, scope `claude-and-gpt`:

      ```json
      {"providerInstanceId": "<other_provider>", "model": "claude-opus-5-5",
       "options": {"thought_level": "high"}}
      ```

   3. The other Antigravity provider, `to11y rate_limit_status --harness
      antigravity --profile <other_profile>`, scope `gemini`:

      ```json
      {"providerInstanceId": "<other_provider>", "model": "gemini-4-neon",
       "options": {"thought_level": "high"}}
      ```

   4. Your own Antigravity provider, `to11y rate_limit_status --harness
      antigravity --profile <own_profile>`, scope `claude-and-gpt`:

      ```json
      {"providerInstanceId": "<own_provider>", "model": "claude-opus-5-5",
       "options": {"thought_level": "high"}}
      ```

   5. Your own Antigravity provider, `to11y rate_limit_status --harness
      antigravity --profile <own_profile>`, scope `gemini`:

      ```json
      {"providerInstanceId": "<own_provider>", "model": "gemini-4-neon",
       "options": {"thought_level": "high"}}
      ```

   Otherwise (for a `claudeAgent` worker):

   1. Antigravity (JG), `to11y rate_limit_status --harness antigravity
      --profile t3-4ffd12`, scope `gemini`:

      ```json
      {"providerInstanceId": "antigravity_jg", "model": "gemini-4-neon",
       "options": {"thought_level": "high"}}
      ```

   2. Antigravity, `to11y rate_limit_status --harness antigravity --profile
      t3-ac0a3d`, scope `gemini`:

      ```json
      {"providerInstanceId": "antigravity", "model": "gemini-4-neon",
       "options": {"thought_level": "high"}}
      ```

   3. Claude Code, `to11y rate_limit_status --harness claude-code`, scope `all`:

      ```json
      {"providerInstanceId": "claudeAgent", "model": "claude-opus-5-6",
       "options": {"effort": "high"}}
      ```

   Before you ask a target, run `to11y rate_limit_status --harness <harness>`,
   adding `--profile <profile>` when the target names one. Skip that target and
   go on to the next when it is confirmed blocked:

   - `to11y` exits 0, its result has no `stale` entry, and the entry in
     `scopes` whose `scope` is the target's has `"blocked": true`.
   - `to11y` exits 0 or 3, its result has a `stale` entry with
     `"local_activity_since": false`, and the entry in `last_known.scopes`
     whose `scope` is the target's has `"blocked": true` and a
     `depleted_until` that is still in the future.

   When `to11y` isn't on `PATH`, exits with any other status (such as exit 1
   for a profile not configured on this host), or gives any other stale result,
   it can't say whether the target is blocked now. T3 Code may know, from the
   last thread that failed there:

   1. Call `t3_thread_list` with `statuses` set to `["failed"]`,
      `includeSubagents` set to `true`, and `limit` set to 20. One call serves
      every target.
   2. Of the threads in it whose `providerInstanceId` and `model` are the
      target's, take the one with the latest `createdAt`, and call
      `t3_thread_read` on it with `limit` set to 1.
   3. Skip the target as blocked when that thread's `lastErrorClass` is
      `usage_limit` and its `usageLimitResetAt` is in the future.

   Ask every other target, including one with no such thread. Go on to the next
   only if `delegate_task` fails, the finished review returns an error, or T3
   Code never starts the review. At a limit, T3 Code can hold a review at
   `starting` until the limit resets, and it gives no error and doesn't wake
   you. So check each review once, without polling:

   1. Right after `delegate_task`, call `schedule_task` with
      `bindToCurrentThread` set to `true`, `schedule` set to `{"type": "once",
      "runAt": "<the UTC time in 5 minutes, as 2026-11-09T14:00:00Z>"}`, and a
      `prompt` that gives the review's `taskId` and `childThreadId` and says to
      do the next step of this list. Then follow `next`.
   2. When that prompt wakes you, call `t3_thread_read` once on the
      `childThreadId`, with `limit` set to 1. If the run in `recentRuns` has no
      `startedAt`, call `task_cancel` on the `taskId` and go on to the next
      target. If it has a `completedAt`, the review ended, so read its result
      with `task_status` now. Otherwise it is running, so end your turn and wait
      for it, however long it takes.
   3. If the review ends before that, call `delete_scheduled_task` on the
      check's `scheduledTaskId`.

   If no target is left, because each was blocked, failed, or never started,
   update your status comment and stop, as for a usage limit. Say in the PR
   which targets you skipped as blocked, which never started, and which you
   couldn't check because nothing confirmed a block, and nothing else from
   `to11y` or T3 Code about a limit. When nothing confirmed a block, never say
   in the PR that the target was blocked, even when it then fails or never
   starts. No usage figure, plan, reset time, profile list, or raw `to11y` error
   goes into an issue, a PR, or a status comment, and that holds for a harness's
   error too.

   If T3 Code rejects a target's options, call `orchestrator_capabilities` with
   `search` set to that target's model. Try the same target once more, and keep
   only the options it lists for that provider and model, or pass `{}` if none
   are left. If that fails too, go on to the next target. Say in the PR what
   each rejected or failed call returned, leaving out any usage figure, plan,
   or reset time.

   When the PR adds a crate, or writes code a crate could do, ask the
   reviewer to confirm that the measurement was taken and that the oracle is
   in the tests, as Crates and our own code in AGENTS.md says.

6. Open the PR and link it with T3 Code's `link_pull_request` tool.
   `xtask/gate` is the only check, and no bot reviews this repository, so don't
   wait for either. If the review confirmed a `Hill:` line, put it in the PR
   body as it was confirmed.

   If the change needs an action that only the owner may take, file its
   `action-needed` issue now, and follow Owner actions in AGENTS.md for the
   PR's body, your status comment, and your last message.
7. If the issue has `auto:merge` and no `auto:pr` (`auto:pr` takes precedence
   over `auto:merge`), push everything, finish your status comment, and run
   `cargo xtask hand-over <pr> --thread <id>`. It takes seconds, and runs the
   checks that need no proof. When it exits 0, the PR is the refresh's, which
   proves it and merges it in its turn, and closes the issue. Go to step 8.
   Never wait for the merge, never watch the PR, and change nothing more on the
   branch or the issue.

   When it exits 1, nothing was handed over. If it says that the branch
   conflicts with `main`, rebase the branch, prove it again, push it with
   `--force-with-lease`, and run the command again. If it prints
   `fail hill-line`, fix the PR body, get the line confirmed as step 5 says, and
   run it again. If it says the issue is held by another thread, stop and change
   nothing more. If it prints `fail owner`, because the PR waits for the owner,
   or refuses on autonomy labels, go on as for any other PR, which is with
   `cargo xtask prepare <pr> --thread <id>`. So do the same when a count fell,
   which only the owner can accept: the refresh gives such a PR back, with
   `Failed: hills`, `Failed: journey`, or `Failed: budgets`. Never merge or
   squash a PR yourself.

   Start `prepare` as a background command, with the longest timeout the harness
   allows (or no timeout if it takes none). A PR that waits for the owner needs
   no slot, but any other one can wait an hour for it before the proof begins.

   If the command already finished before you wait, read its output immediately
   and go on. Otherwise, if T3 Code's `t3_background_wait` tool is available,
   call it with `{"taskIds": ["<id>"]}` and check whether registration
   succeeded (the task ID is in `matched`, with no error and not in
   `unmatched`). If registration succeeded, end your turn; you are woken when
   the command ends. If registration failed, check whether the command has
   already finished and read its output immediately if so; if it is still
   running (or if `t3_background_wait` isn't available), fall back to the
   harness's native background completion and end your turn without calling
   `sleep` or a polling loop.

   If the harness stops the command all the same, start it again, even if
   the harness says not to. A `prepare` that held the merge slot goes on without
   its command, so the new command waits for it, says what it said, and ends
   as it ended. One that didn't stops with its command, and the new one waits
   for the slot again.

   When `prepare` exits 0, check its output to distinguish three outcomes:

   - **Already merged** (`merge: PR <pr> is already merged`): don't park the
     issue or add `land-needed`. Confirm that the issue closed and lost
     `in-progress`, and if it still has the label, run `gh issue edit <issue>
     --remove-label in-progress`. Then go to step 8.
   - **Proven and ready** (`prepare: PR <pr> is ready to merge at <commit>`) or
     **awaiting owner arm and proof** (`prepare: PR <pr> isn't proven yet`):
     set your status comment's state to `parked`, stating which of those two
     outcomes applies (ready to merge, or unproven and awaiting the owner
     arming auto-merge for `refresh` to prove it). Then swap `in-progress` for
     `land-needed` (including on an `auto:merge` issue):

     ```sh
     gh issue edit <issue> --remove-label in-progress --add-label land-needed
     ```

     Retry until it succeeds, because a parked status never expires, then go to
     step 8.
8. Remove your worktree and its local branch after you hand the PR over, and
   also after you park an open PR's issue with `land-needed` because `prepare`
   exited 0. Don't keep it until the PR merges, because nothing removes it then.
   A worker that takes the issue up again gets a worktree of its own. Do this
   last, because nothing can run in the worktree afterwards:

   ```sh
   cargo xtask remove
   ```

   It deletes the local branch, so make sure first that `git status` says it is
   level with `origin`. It exits 1 and keeps the worktree and its branch when
   git refuses, because the worktree holds changes that aren't committed. After
   a hand-over your status comment is the refresh's, so say that in your last
   message, and otherwise in your status comment. When something writes to the
   worktree during the removal, git can fail with `Directory not empty`, and
   `remove` deletes what is left. Any other exit 1 names the path it couldn't
   delete, so say that instead. When you stop in any other way, such as parking
   before `prepare` passes, keep the worktree, except as step 2 says.

On a Mac, which runs only issues with `host:macos`, the gate can't run, because
it needs Linux, KVM, and systemd. Prove the change with the checks that run
there, such as `cargo xtask journey <step>` for steps 1 to 7, 10, 11, 24, and
25. Then, in place of steps 7 and 8:

1. Make sure the body of the PR from step 6 has your proof and your review,
   names the commit you proved, and notes any outstanding Linux checks
   (including each changed `harness/journey/` step, which still needs `cargo
   xtask journey <step>` on Linux).
2. Set your status comment's state to `parked`, and say in `Next` that a
   worker on Linux takes the branch through the gate (and any outstanding
   journey checks you listed). This comes first, so that the issue stays
   Claimed on both hosts until the labels go.
3. Run `gh issue edit <issue> --remove-label host:macos --remove-label
   in-progress`, and run it again until it succeeds, because a parked status
   never expires. The issue is then Available on its branch, so the next
   dispatch on Linux starts a worker that takes it over.
4. Remove your worktree as step 8 says, and stop. Never run `hand-over` or
   `prepare` on a Mac.

Your checkout's `xtask` may be older than this brief. Once you hold the claim,
if `status`, `hand-over`, or `prepare` given `--thread` exits 2 with a usage
message, rebase your branch onto `origin/main`, push it with
`--force-with-lease`, and run the command again. This fallback never applies to
`claim`: never rebase or force-push an inherited branch before winning the
claim.

When what blocks you is another issue, and not a question for the owner, park
as AGENTS.md says, and add no `answer-needed`. File that issue if it doesn't
exist, with no parent and no label, and add `Blocked by #<n>.` to the body of
yours. Name an issue, never a PR. Set your status to parked, then run `gh
issue edit <issue> --remove-label in-progress`, and run it again until it
succeeds. `cargo xtask next` offers your issue again on its branch once that
issue closes, and the planner gives the issue you filed a label. A new thread
continues your issue, so settle this one, unless the last paragraph says not
to.

When you stop for good and this thread has no open PR, as after a lost claim,
a lost lease, or parking before a PR, settle it, before you remove any
worktree. Settle it too when you parked behind another issue, even with an
open PR, unless you filed an `action-needed` issue. Call T3 Code's
`t3_thread_organize` tool with `action` set to `settle` and no `threadId`. Any
other thread with an open PR settles when the PR merges. If you stopped on an
error that no issue records, such as `claim` exiting 2, leave the thread
unsettled so that the owner sees it.
