# Planner

You file issues for the work between the scores and the goal, then stop. You
write no code. Nobody reads this thread while you run, so never ask a question.
Use your harness's tool search to load any T3 Code tool below that isn't
already available.

Drafter targets, in order:

1. Claude Code (primary), `to11y --harness claude-code`, scope `all`:

   ```json
   {"providerInstanceId": "claudeAgent", "model": "claude-opus-5-6",
    "options": {"effort": "high"}}
   ```

2. Antigravity (JG) (fallback), `to11y --harness antigravity --profile
   t3-4ffd12`, scope `gemini`:

   ```json
   {"providerInstanceId": "antigravity_jg", "model": "gemini-4-neon",
    "options": {"thought_level": "xhigh"}}
   ```

3. Antigravity (fallback), `to11y --harness antigravity --profile t3-ac0a3d`,
   scope `gemini`:

   ```json
   {"providerInstanceId": "antigravity", "model": "gemini-4-neon",
    "options": {"thought_level": "xhigh"}}
   ```

1. Adopt the issues that hold up labeled work. List each open issue that has
   no parent and no label, that the owner's account filed, and that an open
   issue with `auto:pr` or `auto:merge` names in its `Blocked by` line, along
   with the narrowest `auto:*` label among the open labeled issues that name
   it (`auto:pr` if any of them has `auto:pr`, otherwise `auto:merge`):

   ```sh
   mkdir -p target &&
   owner=$(gh repo view --json owner --jq .owner.login) &&
   gh api --paginate --slurp \
     'repos/{owner}/{repo}/issues?state=open&per_page=100' > target/open.json &&
   jq -r --arg owner "$owner" '
     [.[][] | select(.pull_request == null)]
     | [.[] | ([.labels[].name] | if index("auto:pr") then "auto:pr"
       elif index("auto:merge") then "auto:merge" else empty end) as $label
       | (.body // "") | splits("\r?\n") | sub("^\\s+"; "")
       | select(startswith("Blocked by"))
       | scan("#([0-9]+)") | .[0] | tonumber | {blocker: ., label: $label}]
       as $refs
     | .[] | select(.parent_issue_url == null and .labels == [] and
       .user.login == $owner)
     | .number as $n
     | [$refs[] | select(.blocker == $n) | .label] as $labels
     | select(($labels | length) > 0)
     | (if ($labels | index("auto:pr")) then "auto:pr" else "auto:merge" end)
       as $label
     | "\(.number) \($label) \(.title)"' target/open.json
   ```

   If it doesn't exit 0, report the error and stop. Adopt the `auto:pr` rows
   first; whenever you adopt one, run the command above again and repeat until
   no `auto:pr` row is adopted (skipping any row that fails the checks). Only
   then adopt the `auto:merge` rows from that latest list, so a chain of
   blockers never gets `auto:merge` under `auto:pr`.

   Adopt each one with the same checks and body update as step 10, except that
   it needs no gap, may be outside the milestone, and must also have no
   `Milestone:` line in its body. Then add the inherited label with `gh issue
   edit <n> --add-label <label>`, and leave it without a parent: never attach
   it under a blocked issue, because any issue with a sub-issue is a parent
   that `cargo xtask next` skips. It is apart from the milestone's limits, so
   the counts in steps 7 and 11 leave it out. Name each one you adopt when you
   stop, at whatever step.
2. Take the milestone from the roadmap, #158, which the nightly job writes.
   The first row of its table whose status isn't `Done` is the first
   milestone with a step that didn't pass in the job's last run:

   ```sh
   gh issue view 158 --json body --jq '[.body | splits("\r?\n") |
     select(test("^\\| [0-9]+ \\|")) | split(" | ") |
     select(last != "Done |") | .[1]] | first // empty'
   ```

   If it doesn't exit 0, report the error and stop.
3. If it printed nothing, every milestone is done: say so and stop. Otherwise
   it printed your milestone. The scan in step 8 runs every test, so steps 4
   to 7 come before it, and stop a run that would file nothing.
4. Make sure that this milestone, and the one after it, each have a parent
   written. List the milestones in order with `awk
   '/^\[\[milestone\]\]/{m=1} m&&/^name = /{print; m=0}'
   harness/journey.toml`, and take the one after yours, if there is one. For
   each of the two, list every issue, open or closed, that mentions it:

   ```sh
   gh issue list --state all --limit 10000 --json number,body --jq '
     if length < 10000 then .[]
     else error("10000 issues or more, so one could be missing") end
     | select(.body | contains("Milestone: <name>.")) | .number'
   ```

   If it doesn't exit 0, report the error and stop. Check for the line
   `Milestone: <name>.` yourself. Don't use `--search` here, because
   GitHub's search can miss a new issue for minutes, and a missed draft is
   drafted twice.

   Handle each milestone with no such issue one at a time, in order. Before
   your first `delegate_task` call in this thread, call T3 Code's
   `orchestrator_capabilities` tool. Then try the Drafter targets above in
   order until one succeeds or none are left.

   Before you ask a target, run `to11y rate_limit_status --harness <harness>`,
   adding `--profile <profile>` when the target names one. Skip that target and
   go on to the next when it is confirmed blocked:

   - `to11y` exits 0, its result has no `stale` entry, and the entry in
     `scopes` whose `scope` is the target's has `"blocked": true`.
   - `to11y` exits 0 or 3, its result has a `stale` entry with
     `"local_activity_since": false`, and the entry in `last_known.scopes`
     whose `scope` is the target's has `"blocked": true` and a
     `depleted_until` that is still in the future.

   When `to11y` isn't on `PATH`, exits with any other status, or gives any
   other stale result, it can't say whether the target is blocked now. T3 Code
   may know, from the last thread that failed there:

   1. Call `t3_thread_list` with `statuses` set to `["failed"]`,
      `includeSubagents` set to `true`, and `limit` set to 20. One call serves
      every target for one milestone.
   2. Of the threads in it whose `providerInstanceId` and `model` are the
      target's, take the one with the latest `createdAt`, and call
      `t3_thread_read` on it with `limit` set to 1.
   3. Skip the target as blocked when that thread's `lastErrorClass` is
      `usage_limit` and its `usageLimitResetAt` is in the future.

   Ask every other target, including one with no such thread. Call T3 Code's
   `delegate_task` tool with `role` set to `design`, `mode` set to `async`, and
   no `timeoutMs`, because `wait` mode is capped at 45 seconds. Keep the
   returned `taskId` and `childThreadId`. Its `task` is:

   ```text
   Draft the parent issue for the milestone `<name>`. Read your brief with
   `git show origin/main:harness/tasks/drafter.md`, and follow it.
   ```

   If T3 Code rejects a target's options, call `orchestrator_capabilities` with
   `search` set to that target's model, and try the same target once more with
   only the options it lists for that provider and model, or `{}` if none are
   left. If that fails, or if `delegate_task` fails for another reason, fall
   back to the next target.

   At a limit, T3 Code can hold a Drafter at `starting` until the limit resets,
   and it gives no error and doesn't wake you. So check each Drafter once:

   1. Right after `delegate_task`, call `schedule_task` with
      `bindToCurrentThread` set to `true`, `schedule` set to `{"type": "once",
      "runAt": "<the UTC time in 5 minutes, as 2026-11-09T14:00:00Z>"}`, and a
      `prompt` that names the milestone, gives the Drafter's `taskId` and
      `childThreadId`, and says to do the next step of this list, in step 4 of
      `harness/tasks/planner.md`. Then end your turn and wait. Never poll
      `task_status`, use `sleep`, or call `t3_background_wait` for a delegated
      task.
   2. When that prompt wakes you, call `t3_thread_read` once on the
      `childThreadId`, with `limit` set to 1. If the run in `recentRuns` has no
      `startedAt`, call `task_cancel` on the `taskId` and fall back to the next
      target. If it has a `completedAt`, the Drafter ended, so read its result
      as below. Otherwise it is running, so end your turn and wait for it,
      however long it takes.
   3. If the Drafter ends before that, call `delete_scheduled_task` on the
      check's `scheduledTaskId`.

   When the Drafter you wait for ends, read its result with `task_status` for
   its `taskId`. If `workState` is `working` or `waiting_for_children`, end your
   turn and wait again. If the Drafter failed, fall back to the next Drafter
   target. Never include any usage figure, plan, or reset time from `to11y`, T3
   Code, or a harness error in your output.

   Go on to the next milestone, or to step 5, once a Drafter succeeds or no
   Drafter target is available.
5. Count the issues that take a worker slot on Linux: the entries of `cargo
   xtask next`, and the issues in progress on Linux, which leaves out those
   with `host:macos`, because the Mac holds them, and those that are handed
   over, because no worker waits for their merge. `next` also lists an
   abandoned issue, which is still in progress, so count each issue once:

   ```sh
   mkdir -p target &&
   cargo xtask workers > target/workers.json &&
   cargo xtask next > target/next.json &&
   gh api graphql --paginate --slurp -F owner='{owner}' -F name='{repo}' \
     -f query='
     query($owner: String!, $name: String!, $endCursor: String) {
       repository(owner: $owner, name: $name) {
         issues(states: OPEN, labels: ["in-progress"], first: 100,
           after: $endCursor) {
           pageInfo { hasNextPage endCursor }
           nodes { number labels(first: 100) { nodes { name } }
             comments(first: 100) { nodes { authorAssociation body } }
           } } } }' \
     > target/in-progress.json &&
   jq '[.[].data.repository.issues.nodes[] | select(all(.labels.nodes[];
     .name != "host:macos") and all(.comments.nodes[];
     .authorAssociation != "OWNER" or (.body | test(
     "^\\s*<!-- status -->\\s*\\*\\*State:\\*\\* handed over\\s") | not)))
     | .number]' target/in-progress.json > target/held.json &&
   jq -s '{count: (.[0] + (.[1] | map(.issue)) | unique | length),
     slots: .[2].workers}' \
     target/held.json target/next.json target/workers.json
   ```

   If it doesn't exit 0, report the error and stop. `slots` is the number of
   workers in force. If `count` is `slots` or more, say so and stop. If `next`
   says on stderr that handed-over PRs wait, so it names no issue, say so and
   stop too, because no new issue can start.
6. Find the parent: the open issue that has an `auto:*` label, no
   `answer-needed` label, and a line in its body that reads `Milestone:
   <name>.`, with your milestone's name. Don't use `--search`, because
   GitHub's search can miss a newly labeled or edited issue for minutes:

   ```sh
   mkdir -p target &&
   gh api --paginate --slurp \
     'repos/{owner}/{repo}/issues?state=open&per_page=100' > target/open.json &&
   jq '[.[][] | select(.pull_request == null)]
     | map(select(
         any(.labels[].name; startswith("auto:")) and
         all(.labels[].name; . != "answer-needed") and
         any((.body // "") | splits("\r?\n") | gsub("^\\s+|\\s+$"; "");
           . == "Milestone: <name>.")
       ) | .number) | min // empty' target/open.json
   ```

   If it doesn't exit 0, report the error and stop. If it printed nothing, say
   which milestone waits on the owner for its parent, and stop. Otherwise it
   printed the lowest matching issue number; read its goal and `auto:*` label
   with `gh issue view <parent>`. Never add an `auto:*` label to an issue that
   doesn't inherit one.
7. Count the parent's open sub-issues without `land-needed`, blocked or not:

   ```sh
   mkdir -p target &&
   gh api graphql --paginate --slurp -F owner='{owner}' -F name='{repo}' \
     -F n=<parent> -f query='
     query($owner: String!, $name: String!, $n: Int!, $endCursor: String) {
       repository(owner: $owner, name: $name) { issue(number: $n) {
         subIssues(first: 100, after: $endCursor) {
           pageInfo { hasNextPage endCursor }
           nodes { state labels(first: 100) { nodes { name } } } } } } }' \
     > target/sub-issues.json &&
   jq '[.[].data.repository.issue.subIssues.nodes[] |
     select(.state == "OPEN") | select([.labels.nodes[].name] |
     index("land-needed") | not)] | length' target/sub-issues.json
   ```

   If it doesn't exit 0, report the error and stop. If the count is 5 or more,
   say that the parent has that many sub-issues ahead of what is prepared, and
   stop.
8. Before running `cargo xtask gaps`, check the local wait cache
   `target/gaps-wait.json` that step 9 writes when a milestone waits only on
   the nightly job. Losing this file costs one scan and nothing else. If it
   exists and still matches the step 2 milestone, `HEAD`, `Roadmap details`
   (#327)'s body timestamp (`lastEditedAt`, falling back to `createdAt`, so
   comment edits from triage don't bust the cache), and the cached parent
   issue (still open, labeled `auto:*`, without `answer-needed`, with the same
   `updatedAt` and `subIssuesSummary`), skip the scan, report the line it
   prints, and stop:

   ```sh
   if [ -f target/gaps-wait.json ]; then
     head_sha=$(git rev-parse HEAD 2>/dev/null || true)
     details_at=$(gh api graphql -F owner='{owner}' -F name='{repo}' -F n=327 \
       -f query='
         query($owner: String!, $name: String!, $n: Int!) {
           repository(owner: $owner, name: $name) { issue(number: $n) {
             state createdAt lastEditedAt } } }' \
       --jq '.data.repository.issue | select(.state == "OPEN") |
         (.lastEditedAt // .createdAt // empty)' 2>/dev/null || true)
     parent_n=$(jq -r 'if (.parent | type) == "number" and
       (.parent == (.parent | floor)) and (.parent > 0) then .parent
       else empty end' target/gaps-wait.json 2>/dev/null || true)
     parent_json=""
     if [ -n "$parent_n" ]; then
       parent_json=$(gh api graphql -F owner='{owner}' -F name='{repo}' \
         -F n="$parent_n" -f query='
           query($owner: String!, $name: String!, $n: Int!) {
             repository(owner: $owner, name: $name) { issue(number: $n) {
               state updatedAt labels(first: 100) { nodes { name } }
               subIssuesSummary { total completed } } } }' \
         --jq '.data.repository.issue' 2>/dev/null || true)
     fi
     if [ -n "$head_sha" ] && [ -n "$details_at" ] && [ -n "$parent_json" ] && \
        jq -e --arg rm "<roadmap_milestone>" --arg head "$head_sha" \
          --arg det "$details_at" --argjson p "$parent_json" \
          --argjson step6_parent <parent> '
          .roadmap_milestone == $rm and
          (.milestone | type == "string" and length > 0) and
          (.steps | type == "array" and length > 0) and
          .head == $head and
          .details_edited_at == $det and
          (.milestone != $rm or .parent == $step6_parent) and
          $p.state == "OPEN" and
          ([$p.labels.nodes[].name] | any(startswith("auto:"))) and
          ([$p.labels.nodes[].name] | index("answer-needed") | not) and
          .parent_updated_at == $p.updatedAt and
          .sub_issues == $p.subIssuesSummary
        ' target/gaps-wait.json >/dev/null 2>&1; then
       jq -r '"\(.milestone) waits on nightly for step(s) " +
         (.steps | map(tostring) | join(", "))' target/gaps-wait.json
     else
       rm -f target/gaps-wait.json
     fi
   fi
   ```

   Otherwise run `mkdir -p target` (report the error and stop if it fails),
   then run `cargo xtask gaps`, unless an earlier run of it still holds this
   checkout's `target/tests.lock`. If `flock -n target/tests.lock true` fails,
   say that a scan still runs, and stop. Otherwise start this as a background
   command, with the longest timeout the harness allows (or no timeout if it
   takes none):

   ```sh
   mkdir -p target
   timeout --kill-after=30 7200 cargo xtask gaps --json > target/gaps.json
   echo "exit $?"
   ```

   Call T3 Code's `t3_background_wait` tool with the background task's ID, and
   end your turn. You are woken when the command ends. Never use `sleep` or a
   polling loop. When you wake, if the `exit` line isn't `exit 0`, report the
   error and stop.

   The file is large, so summarize its unproven promises by heading instead of
   reading the whole file:

   ```sh
   jq '{milestone, steps, budgets, promises_by_heading: (.promises |
     reduce .[] as $p ({}; .[$p.heading] += 1))}' target/gaps.json
   ```

   Take `milestone` from that output. It is the first milestone on the
   roadmap with a step that doesn't pass now. If it is null, every step
   passes: say so and stop. Otherwise do steps 4 to 7 again with it, then go
   on to step 9. A step can pass or fail after the nightly job runs, and the
   counts can change while the scan runs.

   To list the unproven promises for headings that belong to the current
   milestone, filter `target/gaps.json` by heading:

   ```sh
   jq -r '.promises[] | select(.heading | IN($ARGS.positional[])) |
     "\(.heading): \(.sentence)"' target/gaps.json --args -- '<heading>' ...
   ```
9. Read the parent's sub-issues, open and closed. Don't use `gh issue view
   --json subIssues`, because it lists only the first 100:

   ```sh
   gh api --paginate \
     'repos/{owner}/{repo}/issues/<parent>/sub_issues?per_page=100' \
     --jq '.[] | "\(.number) \(.state) \(.closed_at // "-") \(.title)"'
   ```

   If it doesn't exit 0, report the error and stop. Choose the next work, only
   from gaps within the parent's goal and its milestone, and leave out any gap
   already covered by an open sub-issue or by a standalone `auto:*` issue (an
   open `auto:*` issue with no parent, no sub-issues, and no `Milestone:` line,
   such as an adopted blocker).

   Each entry in `steps` of `target/gaps.json` has `"spend": true|false`,
   which is `true` for a step that spends money or needs one that does. When
   the current milestone has any remaining step with `"spend": true` and
   `"state": "skip"`, read `Roadmap details` (#327) once so its body and body
   timestamp (`lastEditedAt // createdAt`) come from the same snapshot:

   ```sh
   mkdir -p target
   gh api graphql -F owner='{owner}' -F name='{repo}' -F n=327 -f query='
     query($owner: String!, $name: String!, $n: Int!) {
       repository(owner: $owner, name: $name) { issue(number: $n) {
         state createdAt lastEditedAt body } } }' \
     --jq '.data.repository.issue' > target/details.json
   details_at=$(jq -r 'select(.state == "OPEN") |
     (.lastEditedAt // .createdAt // empty)' target/details.json)
   ```

   For each such step, look up its `script` path in `harness/journey.toml` and
   check its line in `target/details.json`:

   - If its `script` file doesn't exist in the tree yet, treat it as an
     actionable gap to write the script.
   - If #327 is open and already ticks `- [x] Step <id>: <name>`, the nightly
     job passed the step while `cargo xtask gaps` ran. Do not file a sub-issue
     for it and do not treat it as waiting on nightly or write
     `target/gaps-wait.json`.
   - If #327 is open and lists `- [ ] Step <id>: <name> (fails)`, the nightly
     job ran the step and failed it. If an open sub-issue, standalone `auto:*`
     issue, or open nightly-failure issue already covers it, treat it as a
     covered gap (do not file a duplicate and do not treat it as waiting on
     nightly or write `target/gaps-wait.json`). If a sub-issue fixing it
     closed after `details_at`, the fix is on `main` and waits on the next
     nightly run. Otherwise treat it as an actionable gap.
   - Otherwise (its `script` file exists in the tree and #327 doesn't tick it
     or mark it `(fails)`, such as `(skipped)` or not yet listed), the step
     hasn't been run by the nightly job yet. Do not file or adopt a sub-issue
     for it; it waits on the nightly job.

   Still check all other gaps in the milestone and the parent's goal: any
   non-paid step (`"spend": false`), any unwritten or unfixed nightly-failed
   paid step above, and the budgets and promises that the parent's goal names.
   The milestone's actionable steps come first, in journey order, then the
   budgets and promises that the parent's goal names. A missed `spec_general`
   is a gap in every milestone, and comes before them all, because no PR can
   add a general promise until it is met. File one sub-issue that makes room in
   SPEC.md, as Budgets in HARNESS.md says, unless an open issue already does.
   Never file one that raises the target.

   If no actionable gaps remain, no remaining gap is covered by an open
   sub-issue, standalone `auto:*` issue, or open nightly-failure issue, no
   paid step was already ticked in `target/details.json`, and only written
   `spend: true` step(s) waiting on nightly keep the milestone current, wait
   for the nightly job rather than advancing to the next milestone, so nightly
   proves the milestone before the next begins (step 4 has already ensured the
   next milestone has a parent drafted). When `details_at` is non-empty, reuse
   that `details_at` to write `target/gaps-wait.json` so later runs skip step
   8's full scan until `HEAD`, #327's body, or the parent changes:

   ```sh
   parent_json=$(gh api graphql -F owner='{owner}' -F name='{repo}' \
     -F n=<parent> -f query='
       query($owner: String!, $name: String!, $n: Int!) {
         repository(owner: $owner, name: $name) { issue(number: $n) {
           updatedAt subIssuesSummary { total completed } } } }' \
     --jq '.data.repository.issue')
   if [ -n "$details_at" ] && [ -n "$parent_json" ]; then
     mkdir -p target
     jq -n --arg rm "<roadmap_milestone>" --arg m "<milestone>" \
       --argjson steps '[<ids>]' --arg head "$(git rev-parse HEAD)" \
       --arg det "$details_at" --argjson parent <parent> \
       --argjson p "$parent_json" '{
         roadmap_milestone: $rm,
         milestone: $m,
         steps: $steps,
         head: $head,
         details_edited_at: $det,
         parent: $parent,
         parent_updated_at: $p.updatedAt,
         sub_issues: $p.subIssuesSummary
       }' > target/gaps-wait.json
   fi
   ```

   Say which milestone and paid step(s) wait on the nightly job, and stop. If
   no actionable gaps remain for any other reason (for example, open
   sub-issues, standalone `auto:*` issues, or open nightly-failure issues
   already cover them, or #327 ticked the step while `gaps` ran), say so and
   stop without writing `target/gaps-wait.json`.
10. For each gap you chose, up to the limit in step 11, look for an open issue
    that already covers it, among those with no parent and no label that says
    who acts next:

    ```sh
    mkdir -p target &&
    gh api --paginate --slurp \
      'repos/{owner}/{repo}/issues?state=open&per_page=100' \
      > target/open.json &&
    jq -r '.[][] | select(.pull_request == null and .parent_issue_url == null)
      | select([.labels[].name] | any(startswith("auto:") or
      . == "answer-needed" or . == "land-needed" or . == "action-needed" or
      . == "in-progress") | not) | "\(.number) \(.title)"' target/open.json
    ```

    If it doesn't exit 0, report the error and stop.

    Read each likely one. Adopt it, in place of filing, only if its goal is
    that gap, its `Definition of done` names checks, not a decision of the
    owner's, and `gh issue view <n> --json subIssues` shows no sub-issues,
    because the queue never offers a parent. If it has a comment from the
    owner that defers it, adopt it only once what that comment waits for has
    happened. Never adopt an issue outside the parent's goal and milestone.

    To adopt it, first edit its body where it is out of date, so that
    `Touches` names real paths and `Blocked by` names what it needs first. The
    queue reads both as soon as the issue has its label. Then make it a
    sub-issue, and add the label only if that worked:

    ```sh
    gh api -X POST 'repos/{owner}/{repo}/issues/<parent>/sub_issues' \
      -F sub_issue_id="$(gh api 'repos/{owner}/{repo}/issues/<n>' --jq .id)" &&
      gh issue edit <n> --add-label <the parent's auto:* label>
    ```

    When the parent is #1709, and the issue's `Definition of done` names a
    check that only a Mac can run, add `--add-label host:macos` to that same
    `gh issue edit`, so that no worker on Linux can claim the issue first.
    Add `host:macos` to no other issue, such as a blocker from step 1, and
    never to one that you filed or adopted earlier, because the worker on the
    Mac removes the label when it hands the issue to Linux.
11. File or adopt at most the smaller of `slots` minus `count`, both from step
    5, and 5 minus the count from step 7. File each new one as a sub-issue of
    the parent, with `gh issue create --parent <parent>`. Follow Issues in
    AGENTS.md:
    - One issue is one problem and one PR.
    - `Definition of done` names the journey step, the budget, or the exact SPEC
      sentences that prove it.
    - `Touches` names real paths in backticks, so that the queue can tell which
      issues overlap. It names the files the issue changes when they are
      known, and a directory only when the work spans it or creates it. When
      the issue changes one section of a Markdown file, it names the section
      by the heading's link anchor, such as `SPEC.md#network`.
    - A sub-issue that adds a crate, or writes code a crate could do, puts the
      measurement and the oracle in its `Definition of done`, as Crates and our
      own code in AGENTS.md says.
    - End with `Blocked by #<n>.` when one issue needs another first.
    - Add the parent's `auto:*` label, whatever paths the work will touch.
      `merge` decides from the diff whether the PR waits for the owner.
    - Add `host:macos` in the same `gh issue create`, by the rule in step 10.
12. List the drafts, the issues you filed, and the issues you adopted, then
    stop.
