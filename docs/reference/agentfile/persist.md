---
title: PERSIST
description: Name the state that survives between runs.
weight: 23
params:
  spec: [grants, run, repo, auth, persist, harnesses]
---

```
PERSIST sessions | home
```

Runs are disposable. `PERSIST` names the state that survives from one run
to the next.

| Phase | Repeatable |
|---|---|
| run | yes |

## Example

```
AUTH login
PERSIST sessions
```

The agent stays signed in, and keeps its conversations, so you can resume
the latest one for the working directory with `ap run --resume <agent>`.

## What each name keeps

| Name | Keeps | Claude Code | Codex | Antigravity | OpenCode |
|---|---|---|---|---|---|
| `sessions` | The conversation history, so runs can resume | `~/.claude/projects` | `~/.codex/sessions` | `~/.gemini/antigravity-cli/conversations` | `~/.local/share/opencode/opencode.db` |
| `home` | The agent's whole home directory, `sessions` included, but not its shares | `/home/agent` | `/home/agent` | `/home/agent` | `/home/agent` |

The adapter maps each name to that harness's own files, so a `PERSIST`
line still works after you change `AGENT`. With OpenCode, it also needs
`AUTH login` (see [With OpenCode](#with-opencode)).

Each harness keeps its sign-in, its first-launch state, and its
conversation history in files of its own:

| State | Kept by | Claude Code | Codex | Antigravity | OpenCode |
|---|---|---|---|---|---|
| Sign-in | `AUTH login` | `~/.claude/.credentials.json` | `~/.codex/auth.json`, and the locks `auth.lock` and `auth.json.lock` beside it | `~/.gemini/antigravity-cli/antigravity-oauth-token-unified`, `~/.gemini/antigravity-cli/antigravity-oauth-token-unified-session`, and `~/.config/antigravity/credential-user-scope` | `~/.local/share/opencode/opencode.db`, with its write-ahead log beside it |
| First-launch state | `AUTH login` and `PERSIST home` | `~/.claude.json` | None, because `~/.codex/config.toml` holds it, and comes from the image on every run | `~/.gemini/antigravity-cli/settings.json`, which only `PERSIST home` keeps. Each run marks the first launch as done there, and trusts its working directory | None, because OpenCode asks nothing at its first launch |
| Conversation history | `PERSIST sessions` and `PERSIST home` | Each session's files in `~/.claude/projects/<directory>/` | A file for each session in `~/.codex/sessions/<year>/<month>/<day>/` | A SQLite database for each conversation, `<id>.db`, in `~/.gemini/antigravity-cli/conversations/` | The same database as the sign-in, so `AUTH login` keeps it too |

- With `AUTH login`, Claude Code writes these files in the directory that
  `CLAUDE_CONFIG_DIR` names, in place of `~/.claude` and `~`. `PERSIST
  home` then keeps the rest of that directory too.
- Only `PERSIST home` keeps the rest of what a harness writes, such as the
  prompts you typed (`~/.claude/history.jsonl` and
  `~/.codex/history.jsonl`), and Claude Code's file snapshots for
  rewinding. With OpenCode, `AUTH login` also keeps the permission rules that
  you saved when you [answered a request](mode.md#how-the-adapter-sets-the-mode).

## Where the state lives

- In the store, under the agent's name, together with the sign-in from
  `AUTH login`. An image with no local Agentfile, such as one you pulled,
  keeps it under its digest instead.
- It survives rebuilds. `ap reset <agent>` deletes it.
- Both names keep one history for each directory on your host, except with
  OpenCode, which has [one for the agent](#with-opencode). Two directories
  with the same name both appear as `~/<name>` in the guest, and `ap` puts
  the right history in place when the run starts. A working directory inside
  a directory share uses that share's history. A run whose working directory
  isn't a share uses one history for the agent.
- Everything in the guest can read the persisted state, except what a
  `-read` rule in [`PERMISSIONS`](permissions.md#persisted-state) denies.

## Sign-in and PERSIST home

- Only `AUTH login` keeps a sign-in. Without it, `PERSIST home` leaves out
  the harness's login files: they are in the store while the run lasts,
  and `ap run` removes them when it ends.
- With `PERSIST home`, the sign-in is kept in the home. So after you add
  `PERSIST home`, you sign in again, and after you remove it, a run has
  the sign-in from before. Removing `AUTH login` deletes the sign-in from
  the home, and the rest of the home stays.

## With OpenCode

OpenCode keeps its sign-in and its conversation history in one database,
`~/.local/share/opencode/opencode.db`. So these differ:

- `AUTH login` keeps the history too, with or without `PERSIST`.
- `PERSIST sessions` or `PERSIST home` without `AUTH login` is a build error,
  because only `AUTH login` keeps a sign-in.
- The database holds the history of every directory. So two directories on
  your host that both appear as `~/<name>` in the guest share their history.
- With `AUTH login`, only one run of the agent can be active at a time,
  because VMs can't share the database. A second run fails, and the error
  names the active one. For parallel runs, use `AUTH key`, and no `PERSIST`.

## Concurrent runs

Except with OpenCode, runs of the same agent share the sign-in and the
sessions. File locks pass through to your host, so a harness's own locks
work across runs.

- Two runs can still race when they refresh a token. OpenAI says not to
  share one `auth.json` across concurrent jobs, and a lost race can sign
  Codex out until you sign in again. For parallel Codex runs, use
  `AUTH key`.
- With `PERSIST sessions` and no `PERSIST home`, each Codex run gets its
  own `CODEX_SQLITE_HOME`, which is discarded when the run ends. So Codex's
  goals, memory state, and conversation index don't carry over.
- With Antigravity, only one run of the agent can be active in a history at
  a time, because VMs can't share its databases. A second run in the same
  history fails.
- With `PERSIST home`, only one run of the agent can be active at a time.

## A persisted home

With `PERSIST home`, the home keeps what a run leaves in it, and later
runs execute with the same grants. That includes shell startup files such
as `.bashrc`, programs in `~/.local/bin`, harness settings the adapter
doesn't manage, and transcripts. So code that ran once can leave something
behind for every later run.

- The files the adapter manages, the harness and the configuration it
  generates, come from the image on every run. For any other file that
  both the agent and a rebuild changed, the agent's version wins. A
  repository from [`REPO`](repo.md#keeping-the-agents-work) counts as one
  file here.
- With Antigravity, the home leaves out `~/.gemini/antigravity-cli/mcp`,
  where Antigravity lists the tools of the MCP servers it started.
- A share isn't part of the home. Its destination always shows the share.

## Resuming

`ap run --resume <agent>` resumes the harness's latest session for the
working directory. With Claude Code and Codex, that is the one whose session
file changed last.

- It needs `PERSIST sessions` or `PERSIST home`.
- With Claude Code and Codex, a session from before you renamed the
  directory and ran `ap build --replace` counts too, and goes on at the new
  path.
- With Antigravity, the latest session is the latest in the history,
  whatever directory in it the conversation ran in.
- With OpenCode, the latest session is the one that OpenCode updated last in
  the run's working directory, as the guest names it. Archived sessions don't
  count. The session goes on with the agent's `MODEL`, `EFFORT`, and `MODE`,
  or with no `MODEL`, with the model it had.
- With OpenCode, a session from before you renamed the directory and ran
  `ap build --replace` counts too, and moves to the new path. One from a path
  at which a run started in another directory too doesn't.
- `PROMPT` isn't submitted again. A non-empty `-p` is, and the run is
  headless unless you add `-i`. Without `-p`, the run is interactive.
- The session continues on the agent's current image, even after a
  rebuild.

## Defaults

Without `PERSIST`, a run keeps no conversation history and no home. Three
things outlast every run: the sign-in from `AUTH login`, a share's changes
that you haven't applied, and the run's log. With OpenCode, `AUTH login`
keeps the history too.

## Errors

- with OpenCode, `PERSIST` without `AUTH login`, which fails the build
- with `PERSIST home`, or with OpenCode and `AUTH login`, a second run while
  one is active, which fails, and the error names the active run
- with `PERSIST home`, a home with a symlink on the way to a share's
  destination or to a file the adapter manages, or a file above one,
  which fails the run, and the error names the path
- with Antigravity, a second run in a history while one is active in it
- `ap run --resume` with no session for the directory, or while another
  run of the agent is active in it

## Grant

`PERSIST` asks for no grant.
