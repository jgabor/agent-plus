---
title: Run Claude Code, Codex, Antigravity, or OpenCode on a repository
description: Make one agent for your projects, and run it on any repository.
weight: 1
params:
  spec: [grants, build, run, ap-ps, ap-attach, ap-logs, ap-exec, ap-stop,
    agent, os, prompt, model, mode, repo, auth, share, persist, network,
    policy, harnesses]
---

This guide makes one agent that you can run on any of your repositories,
with Claude Code, Codex, Antigravity, or OpenCode. Each run shares the
repository with the agent, so it works on your code, and its changes wait for
you to review them.

You need:

- `ap`, on a host that
  [Host requirements](../reference/host-requirements.md) lists
- an account that Claude Code, Codex, Antigravity, or OpenCode can sign in
  with
- a repository to work on

[Your first agent](../get-started/first-agent.md) covers the basics that
this guide builds on.

## Write the agent

Make the agent's directory outside your repositories, so that one agent
serves all of them:

```sh
ap init ~/agents/coder
```

Then edit `~/agents/coder/Agentfile` so that it reads:

```
AGENT claude
OS standard
AUTH login
PERSIST sessions
NETWORK -
POLICY -
```

- `AGENT claude` runs Claude Code, at its latest version.
  [Use another harness instead](#use-another-harness-instead) shows what to
  change for Codex, Antigravity, or OpenCode.
- `OS standard` gives the agent the toolchains most projects build with:
  git, a C toolchain, Rust, Go, Python, and Node.js. The default tier,
  `desktop`, adds a desktop that this agent doesn't need.
- `AUTH login` signs the harness in through its own login flow, and keeps
  the sign-in between runs.
- `PERSIST sessions` keeps the harness's conversation history, so that you
  can [resume a session](#pick-up-where-you-left-off) later.
- `NETWORK -` and `POLICY -` came from `ap init`. The agent reaches only the
  hosts its harness needs for its model and sign-in, and calls no other
  agent.

## Build it

```sh
ap build ~/agents/coder
```

The agent is named `coder`, after its directory. The first build asks you
to approve its two grants: the network policy, and the agents it may
call. It also writes `Agentfile.lock`, which pins the harness's
version until you run `ap update`.

## Run it on a repository

Go to the repository, and share it with a run:

```sh
cd ~/code/my-project
ap run coder --share .
```

`--share .` shares your current directory with this one run, at
`~/my-project` in the guest, and the harness starts there. You typed it,
so it needs no approval. Sign in once, through the harness's own login
flow, as [Your first agent](../get-started/first-agent.md#run-it) shows.

The share is copy-on-write, so the agent's changes wait for you, and
[Review and apply an agent's changes](review-and-apply.md) takes them from
there.

Harnesses read a project's instructions and settings from their working
directory, so the harness sees the repository as it would on your machine.
That includes the repository's MCP servers, and its hooks, or for OpenCode,
its OpenCode plugins. They run inside the VM, with the agent's grants.

## Give it a task

To hand the agent one task, and get its output in your terminal, give it a
prompt:

```sh
ap run coder --share . -p "Run the tests, and fix the first one that fails."
```

The run is headless, as
[Your first agent](../get-started/first-agent.md#give-it-a-prompt)
explains, so sign in with an interactive run first. With `-i`, the run
stays interactive, and the prompt is its first message.

For a task you run again and again, make an agent whose Agentfile holds the
task in `PROMPT`. `-p` replaces that prompt for one run.

## Watch a run, and stop it

Every run has a name of eight characters, such as `k3x9q2mf`. From another
terminal, these commands take it:

```sh
ap ps
ap attach k3x9q2mf
ap logs k3x9q2mf
ap exec k3x9q2mf git status
ap stop k3x9q2mf
```

- `ap ps` lists the active runs, newest first, with each run's name, its
  agent, and when it started.
- `ap attach` connects your terminal to the run. For an interactive run,
  both terminals show the same screen. `Ctrl-]` ends `ap attach`, and the
  run goes on.
- `ap logs` prints the run's output from its start, then the run's network
  decisions.
- `ap exec` runs a command in the run, in the harness's working directory.
- `ap stop` sends the harness `SIGTERM`, and powers the VM off if the
  harness hasn't exited 10 seconds later.

A run also ends when its `ap run` exits, and after 24 hours. Its log is
kept after it ends.

## Pick up where you left off

`PERSIST sessions` keeps one history for each directory on your host, so
each repository has its own. To resume the latest session in this one:

```sh
ap run --resume coder --share .
```

It fails if the directory has no session yet, or if another run of the
agent is active in it. Add `-p` to send a prompt, which makes the resumed
run headless unless you also add `-i`.

OpenCode keeps one history for all of the agent's directories, and resumes
the latest session of the directory in the guest. So two repositories that
both appear as `~/my-project` share their sessions there.

## Choose how much it does without asking

`MODE` sets how much the harness does in the VM before it asks you. Add a
line such as `MODE edit` to the Agentfile, and build again.

| `MODE` | The harness |
|---|---|
| `read` | Reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing. In an interactive Antigravity run, approving a command outside its sandbox lets that command edit, and so does approving any command in OpenCode |
| `ask` | Reads, and asks before anything else. Antigravity doesn't ask before an edit under `/tmp` |
| `edit` | Also edits files in its workspace. Claude Code asks before most commands, OpenCode before every command, and Codex and Antigravity before they leave their sandbox |
| `auto` | The default. Runs without routine prompts, and the harness's own reviewer checks the rest. Where Antigravity refuses it with your `AUTH` method, the build warns, and the agent runs as with `edit`. OpenCode has no reviewer and no sandbox, so there, it is close to `full` |
| `full` | Skips permission prompts and the harness's own checks, except the few actions it never approves on its own. The VM is the boundary |

When the harness asks, it asks you, in the terminal of `ap run`. `MODE`
governs the harness's own tools, not hooks or MCP servers. Whatever the
mode, a copy-on-write share keeps the agent's changes apart until you
apply them.

## Use another harness instead

Change the `AGENT` line, and build again. For Codex:

```
AGENT codex
OS standard
AUTH login
PERSIST sessions
NETWORK -
POLICY -
```

For Antigravity, the line is `AGENT antigravity`. OpenCode works with many
providers, so give it a `MODEL` line too, which names the provider and the
model:

```
AGENT opencode
OS standard
MODEL anthropic/claude-haiku-5-5
AUTH login
PERSIST sessions
NETWORK -
POLICY -
```

The rest of the Agentfile stays as it is. The adapter maps `AUTH login`,
`PERSIST`, and `MODE` to the harness's own files and settings. A harness can
need other hosts for its model and sign-in, so under `NETWORK -`, the build
asks you again when the new harness adds hosts, and names them. To keep both
agents, give the new one a directory of its own.

Three things differ with Codex:

- The adapter marks every share as trusted, so Codex loads the
  repository's own configuration, hooks, and rules. A hook from its working
  directory runs without asking you to review it, outside Codex's sandbox,
  and inside the VM.
- Two Codex runs at once that share one `AUTH login` sign-in can race to
  refresh it, and the loser can be signed out. For parallel Codex runs, use
  `AUTH key`, as
  [Give an agent secrets, and sign its harness in](secrets-and-sign-in.md)
  shows.
- With `PERSIST sessions` and no `PERSIST home`, Codex's goals, memory
  state, and conversation index don't carry over to later runs. Only
  `PERSIST home` keeps them.

Three things differ with Antigravity:

- The repository's own hooks, in `.agents/hooks.json`, and MCP servers, in
  `.agents/mcp_config.json`, run without asking you to trust them, inside
  the VM.
- With `PERSIST sessions`, only one run of the agent can be active on a
  repository at a time, because its runs there share one history. A second
  run fails.
- In a headless run, a tool call that needs your approval is denied, and the
  run exits 0 with no answer. So pick a `MODE` that lets the agent do the
  task without asking.

Four things differ with OpenCode:

- Under `NETWORK -`, the hosts that stay allowed are those of the provider
  that `MODEL` names. Without a `MODEL`, or with a provider that `ap` doesn't
  [know](../reference/agentfile/auth.md#opencodes-providers), there are none,
  so OpenCode reaches a model only where a rule allows it.
- OpenCode keeps its sign-in and its conversation history in one database. So
  `AUTH login` keeps the history too, and `PERSIST` without `AUTH login` is a
  build error.
- With `AUTH login`, only one run of the agent can be active at a time, on
  any repository. A second run fails.
- OpenCode has no reviewer for `MODE auto`, and no sandbox. In the default
  mode, it asks only before it reads a `.env` file, so the VM is the boundary.

## Work on a clone instead

`REPO` clones a repository into the image at build time, at a pinned
commit, for an agent that works on one project and never sees your files:

```
AGENT claude
OS standard
AUTH login
REPO jgabor/agent-plus
NETWORK -
POLICY -
```

The clone is at `~/git/agent-plus`, and the harness starts there, because
it is the Agentfile's only directory. `REPO` keeps only the pinned commit,
unless you add `history`. What the agent changes in the clone is gone when
the run ends, unless it pushes the work, which needs a `NETWORK` rule and a
`SECRET`, or `PERSIST home` keeps it.

## Let it reach what the project needs

Under `NETWORK -`, a build or test that downloads packages fails, and so
does the download of a toolchain version that your project asks for, such
as in `rust-toolchain.toml`. Allow the hosts you trust, such as a package
registry, as [Write network rules](network-rules.md) shows:

```
NETWORK +registry.npmjs.org
```

## Next steps

- [Review and apply an agent's changes](review-and-apply.md) brings the
  agent's work back to your repository.
- The [Manuals](../manuals/_index.md) cover running agents and shares in
  depth.
- The [Agentfile reference](../reference/agentfile/_index.md) has an entry
  for each instruction this guide used, and the
  [`ap` commands](../reference/cli/_index.md) a page for each command.
