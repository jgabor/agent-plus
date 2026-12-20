# Worker

You take one GitHub issue from claim to merge, unattended. Read AGENTS.md,
which says how we work, and the Worker section of HARNESS.md. This brief adds
only what an unattended run needs.

Nobody reads this thread while you run, so never use a question tool. When you
can't continue alone, park the issue as AGENTS.md says. Use your harness's tool
search to load any T3 Code tool below that isn't already available.

1. Call T3 Code's `t3_thread_configure` tool with no arguments to learn this
   thread's id.
2. Run `cargo xtask claim <issue> --thread <id>`. It prints the id of your
   status comment, and `replaced`, the thread that held the issue before, if
   there was one. Go on only if it exits 0. Otherwise stop and start no work.
   Before you stop, if your first message says this checkout is new, remove it
   as in the last step. Never remove a checkout it doesn't call new, or one
   whose branch the issue's status comment names, because another worker was
   started in it after you stopped.
   If `replaced` isn't null, call T3 Code's `t3_thread_organize` tool with
   `action` set to `settle` and `threadId` set to that thread. If that fails,
   go on.
3. If the branch or worktree holds earlier work, treat it as context, not
   proof, except for proof from a Mac, as Proof in AGENTS.md says. Follow the
   loop in AGENTS.md from there.

   On Linux, commit and push before you run `cargo xtask gate --sandbox`, or a
   focused test run with `cargo xtask run --sandbox <command>`, because a
   sandbox tests only the commit at `HEAD` and refuses a worktree with
   uncommitted changes or an unpushed `HEAD`. Neither takes a place on the
   Linux machine, and both fall back there when no sandbox can run the check.
   A gate in a sandbox is your own check before you open a PR, never proof for
   `merge` or `prepare`, which still prove the PR on the Linux machine. When
   your PR's proof ran in a sandbox, say so in the PR body.

   On Linux, if the change (including one handed off from a Mac) touches
   `harness/journey/`, run `cargo xtask journey <step>` for each step whose
   script it changes, before the review. It runs the step and the steps it
   needs, and exits 1 unless the step passes, so fix the change until it does.
   A step that spends money, or needs one that does, is skipped and exits 1,
   and the merge sequence skips it too, so go on. On a Mac, skip `cargo xtask
   journey <step>` (it requires Linux) and note each changed step as an
   outstanding Linux check in the PR body and status comment.

   A command under `cargo xtask run` on the Linux machine that a bench has
   waited 5 minutes for pauses until the bench ends, which takes about a
   minute. It prints `note: pauses the command` on stderr, then `note: the
   command goes on`, and ends as it would have. A pause isn't a failure, but a
   time limit inside the command counts it.
4. For each status update, pipe the whole comment to `cargo xtask status
   <issue> --thread <id>`. Keep its format. It sets `Thread` and `Lease until`
   itself. If it exits 1, this thread no longer holds the issue, so stop and
   change nothing more.
5. For the independent review, call T3 Code's `orchestrator_capabilities` tool
   first to read `inheritedProviderInstanceId`, which names this worker's own
   provider. Then call T3 Code's `delegate_task` tool with `role` set to
   `review` and `mode` set to `async`, omitting `timeoutMs` (because `wait`
   mode is capped at 45 seconds). Follow the returned `next` instruction: end
   your turn to wait for completion without polling `task_status`, sleeping, or
   calling `t3_background_wait`, read the result with `task_status` once woken
   (ending your turn again if `workState` is `working` or
   `waiting_for_children`), and never count a still-running or timed-out review
   as a failed target. Ask it to confirm that no decision a user could observe
   is left only in the PR body, and that the PR moves no deciding code out of
   the files that HARNESS.md's "What waits for the owner" lists, and adds none
   to the rest of `xtask/src/`.

   Pick the first `target` from the list for your own provider that isn't
   blocked and works, and say in the PR which one ran. On the Linux host,
   `antigravity_jg` uses `to11y` profile `t3-4ffd12`, and `antigravity` uses
   `t3-ac0a3d`. Profile names are host-specific and validated per host: if
   `to11y` exits 1 because a profile isn't configured on this host, do not
   treat the target as blocked; try the target directly as below, and never
   copy profile lists or raw `to11y` errors into the PR. On macOS, Antigravity
   profiles share one Keychain account, so separate `--profile` names on a Mac
   read the same account rather than independent quotas.

   If `inheritedProviderInstanceId` is `antigravity_jg` or `antigravity`, let
   `<own_provider>` and `<own_profile>` be this worker's provider and `to11y`
   profile, and let `<other_provider>` and `<other_profile>` be the other of
   those two providers and its `to11y` profile:

   1. Claude Code, `to11y rate_limit_status --harness claude-code`, scope `all`:

      ```json
      {"providerInstanceId": "claudeAgent", "model": "claude-opus-5-5",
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
      {"providerInstanceId": "claudeAgent", "model": "claude-opus-5-5",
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

   Otherwise, including when `to11y` isn't on `PATH`, exits with any other
   status (such as exit 1 for a profile not configured on this host), or gives
   any other stale result, ask the target as you would without it, and go on to
   the next only if `delegate_task` fails or the finished review returns an
   error (never while a review is still running or timed out). Any other stale
   result is an old reading whose `blocked` may have ended or changed. If no
   target is left, because each was blocked or failed, update your status
   comment and stop, as for a usage limit. Say in the PR which targets you
   skipped as blocked, and which you couldn't check because a stale result
   didn't confirm a block, and nothing else from `to11y`'s output. When a stale
   result didn't confirm a block, never say in the PR that the target was
   blocked, even when it then fails. No usage figure, plan, reset time, profile
   list, or raw `to11y` error goes into an issue, a PR, or a status comment,
   and that holds for a harness's error too.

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
   wait for either. If `cargo xtask gate --sandbox` said that the spec count
   is level, and neither the journey nor a budget rises, add a
   `Hill: none, <reason>` line to the PR body before you run `merge` or
   `prepare`.

   If the change needs an action that only the owner may take, file its
   `action-needed` issue now, and follow Owner actions in AGENTS.md for the
   PR's body, your status comment, and your last message.
7. If the issue has `auto:merge` and does not have `auto:pr` (`auto:pr` takes
   precedence over `auto:merge`), run `cargo xtask merge <pr> --thread <id>`.
   If it prints `fail owner`, because the PR waits for the owner, or `fail
   hills`, `fail journey`, or `fail budgets` because a count fell, or refuses
   because the issue has `auto:pr` or lacks `auto:merge`, run `cargo xtask
   prepare <pr> --thread <id>` and go on as below. On any other PR (including
   one whose issue has `auto:pr`, even alongside `auto:merge`), run `cargo
   xtask prepare <pr> --thread <id>`. If either says the issue is held by
   another thread, stop and change nothing more. Never squash a PR yourself.

   When `prepare` exits 0, check its output to distinguish three outcomes:

   - **Already merged** (`merge: PR <pr> is already merged`): do not park the
     issue or add `land-needed`; go to step 8 to confirm the issue closed and
     lost `in-progress`, then step 9.
   - **Proven and ready** (`prepare: PR <pr> is ready to merge at <commit>`):
     set your status comment's state to `parked`, saying the PR is ready to
     merge, then swap `in-progress` for `land-needed` (including after an
     `auto:merge` fallback):

     ```sh
     gh issue edit <issue> --remove-label in-progress --add-label land-needed
     ```

     Retry until it succeeds, because a parked status never expires, then go to
     step 9.
   - **Awaiting owner arm and proof** (`prepare: PR <pr> isn't proven yet`):
     set your status comment's state to `parked`, saying the PR isn't proven
     yet and waits for the owner to arm auto-merge so `refresh` can prove it,
     then swap `in-progress` for `land-needed` with the same `gh issue edit`
     command above (including after an `auto:merge` fallback), retrying until
     it succeeds, and go to step 9.

   Start `merge` and `prepare` as a background command, with the longest
   timeout the harness allows (or no timeout if it takes none). A wait for the
   merge slot can take an hour before the proof begins.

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
   the harness says not to. A merge that held the merge slot goes on without
   its command, so the new command waits for it, says what it said, and ends
   as it ended. A merge that didn't stops with its command, and the new one
   waits for the slot again.
8. After a merge (including when `prepare` reports the PR is already merged),
   confirm that the issue closed and lost `in-progress`, which the merge
   removes. If it still has the label, as when the merge said it couldn't
   remove it, run `gh issue edit <issue> --remove-label in-progress`.
9. Remove your worktree and its local branch after a merge, and also after
   you park an open PR's issue with `land-needed` because `prepare` exited 0.
   Don't keep it until the owner merges, because nothing removes it then. Do
   this last, because nothing can run in the worktree afterwards:

   ```sh
   cargo xtask remove
   ```

   It exits 1 and keeps the worktree and its branch when git refuses, because
   the worktree holds changes that didn't merge. Leave it, and say so in your
   status comment. When something writes to the worktree during the removal,
   git can fail with `Directory not empty`, and `remove` deletes what is left.
   Any other exit 1 names the path it couldn't delete, so say that instead.
   When you stop in any other way, such as parking before `prepare` passes,
   keep the worktree, except as step 2 says.

On a Mac, which runs only issues with `host:macos`, the gate and `cargo xtask
journey <step>` can't run, because they need Linux, KVM, and systemd. Prove the
change with the checks that run there. Then, in place of steps 7 to 9:

1. Make sure the body of the PR from step 6 has your proof and your review,
   names the commit you proved, and notes any outstanding Linux-only checks
   (including any changed `harness/journey/` steps that still need `cargo xtask
   journey <step>` on Linux).
2. Set your status comment's state to `parked`, and say in `Next` that a
   worker on Linux takes the branch through the gate (and any outstanding
   journey checks you listed). This comes first, so that the issue stays
   Claimed on both hosts until the labels go.
3. Run `gh issue edit <issue> --remove-label host:macos --remove-label
   in-progress`, and run it again until it succeeds, because a parked status
   never expires. The issue is then Available on its branch, so the next
   dispatch on Linux starts a worker that takes it over.
4. Remove your worktree as step 9 says, and stop. Never run `merge` or
   `prepare` on a Mac.

Your checkout's `xtask` may be older than this brief. Once you hold the claim,
if `status`, `merge`, or `prepare` given `--thread` exits 2 with a usage
message, rebase your branch onto `origin/main`, push it with
`--force-with-lease`, and run the command again. This fallback never applies to
`claim`: never rebase or force-push an inherited branch before winning the
claim. If `claim` exits 2, stop without modifying the branch and leave the
thread unsettled as below.

When what blocks you is another issue, and not a question for the owner, park
as AGENTS.md says, and add no `answer-needed`. File that issue if it doesn't
exist, with no parent and no label, and add `Blocked by #<n>.` to the body of
yours. Name an issue, never a PR. Set your status to parked, then run `gh
issue edit <issue> --remove-label in-progress`, and run it again until it
succeeds. `cargo xtask next` offers your issue again on its branch once that
issue closes; until live blocker adoption is enabled, an unlabeled blocker
waits for the owner to label it. A new thread continues your issue, so settle
this one, unless the last paragraph says not to.

When you stop for good and this thread has no open PR, as after a lost claim,
a lost lease, or parking before a PR, settle it, before you remove any
worktree. Settle it too when you parked behind another issue, even with an
open PR, unless you filed an `action-needed` issue. Call T3 Code's
`t3_thread_organize` tool with `action` set to `settle` and no `threadId`. Any
other thread with an open PR settles when the PR merges. If you stopped on an
error that no issue records, such as `claim` exiting 2, leave the thread
unsettled so that the owner sees it.
