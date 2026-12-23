---
title: Running agents
description: How a run starts and ends, and how you watch, join, and stop it.
weight: 2
params:
  spec: [grants, run, ap-init, ap-ps, ap-attach, ap-logs, ap-exec, ap-stop,
    ap-acp, ap-api, sessions, questions, prompt, mode, workdir, persist,
    policy, guest-environment, agents-calling-agents, harnesses]
---

[`ap run`](../reference/cli/_index.md) starts an agent in a new Linux
microVM. Every run boots from the agent's image, with its own kernel,
filesystem, and network, and the VM stops when the run ends. This manual
explains how a run starts, what it can do, how it ends, and how you watch
it, join it, and drive it from another program.

## Starting a run

`ap run` takes an agent's name, or a path to the directory that holds its
Agentfile:

```sh
ap run reviewer
ap run ./reviewer
```

A name is an image in your [store](store.md). An argument that starts with
`./`, `../`, `/`, or `~/` is a path, and `ap` rebuilds the agent first when
anything in it changed. With a path, `ap run` takes `-t` to name the agent,
as [`ap build`](../reference/cli/_index.md) does.

Every run gets a name of its own: eight lowercase letters and digits, such
as `k3x9q2mf`. The commands that act on a run, such as
[`ap logs`](../reference/cli/_index.md) and
[`ap stop`](../reference/cli/_index.md), take that name.

As a run starts, `ap` binds the agent's run instructions: it reads secrets
and host variables, and resolves shares. When a share now resolves somewhere
you haven't approved, the run asks you again. Options that you type, such as
`--share .`, are already your choice, and need no approval. If `ap` fails
before the harness starts, as on a secret with no value or an approval you
refused, it exits with status 125.

## Interactive and headless runs

A run is headless when it has a non-empty prompt, and interactive when it
has none. The prompt comes from the Agentfile's
[`PROMPT`](../reference/agentfile/_index.md), or from `-p` on the command
line, which replaces it for that run.

| Command | The agent has a `PROMPT` | The run |
|---|---|---|
| `ap run reviewer` | no | Interactive: the harness opens in your terminal |
| `ap run reviewer` | yes | Headless: the harness gets the prompt |
| `ap run reviewer -p "Review only the tests."` | either | Headless, with this prompt |
| `ap run reviewer -p ""` | either | Interactive, with nothing submitted |
| `ap run reviewer -i -p "Start with the tests."` | either | Interactive, with this prompt as the first message |

A headless run streams the harness's output, and exits with the harness's
exit status, which suits scripts and scheduled jobs. It reads none of your
keys, so it can't finish a sign-in. Sign an agent in with an interactive run
first, as [Secrets and sign-in](secrets.md) explains.

## Where the harness starts

The harness starts in the first of these that applies:

1. the directory you share with `ap run --share`
2. the [`WORKDIR`](../reference/agentfile/_index.md) in the Agentfile
3. the Agentfile's only directory
   [`SHARE`](../reference/agentfile/_index.md) or
   [`REPO`](../reference/agentfile/_index.md)
4. `/home/agent`, the agent's home

Where it starts matters, because a harness reads the project's own
instructions, settings, and MCP servers from there. An Agentfile with two
directories starts in the home, unless `WORKDIR` picks one:

```
SHARE ./app
REPO torvalds/linux
WORKDIR ~/app/packages/web
```

The adapter tells the harness to trust the working directory, so it doesn't
ask you whether to. OpenCode needs no such setting, because it never asks. A
project you share can then configure the harness, and its hooks run, where the
harness has them. Under Codex, a hook from a share that is the working
directory runs without asking you to review it, and outside Codex's sandbox.
Under Antigravity, the hooks in a project's `.agents/hooks.json`, and the MCP
servers in its `.agents/mcp_config.json`, run without asking you to trust
them. OpenCode loads the project's configuration, agents, commands, and skills
from the working directory and every directory above it, and runs the OpenCode
plugins that its configuration names.

## Inside the VM

The harness runs as `agent`, a user without root, whose home is
`/home/agent`.
[The host and the guest](../get-started/concepts.md#the-host-and-the-guest)
lists where things are.

Each VM has 512 MiB of memory. What the agent writes outside its shares and
its persisted state, `/tmp` included, is kept in that memory, up to 256 MiB
in all. A write past that fails with `No space left on device`. In the
`desktop` tier, the memory grows when the desktop starts.

The harness can't update itself. Its version changes only through the
Agentfile and the lockfile, as [Building agents](build.md) explains.

### What the harness may do without asking

[`MODE`](../reference/agentfile/_index.md) sets how much the harness does
without asking, from `read`, which only reads and explores, to `full`, which
skips its permission prompts and most of its checks, so that the VM is the
boundary. The default is `auto`, which leaves actions beyond routine work to
the harness's own reviewer. OpenCode has no reviewer and no sandbox, so for
it, `auto` is close to `full`.

When the harness asks for approval, the question goes to whoever started the
run: your terminal for `ap run`, or the client of a
[session](#runs-that-a-program-drives). With no one to ask, the request is
denied.

`MODE` covers the harness's own tools. Hooks, MCP servers, and other code in the
agent aren't bound by it. Whatever the mode, the agent can change what its `rw`
shares and its persisted state hold, use its secrets on their bound hosts, and
reach what [`NETWORK`](../reference/agentfile/_index.md) allows. Narrow those
with share modes, [`PERMISSIONS`](../reference/agentfile/_index.md), and network
rules, which hold for every process in the guest.

## What a run keeps

Runs are disposable. Each starts from the image with empty scratch space on
top, and the scratch space is thrown away when the run ends. Three things
outlast a run:

- the state that [`AUTH`](../reference/agentfile/_index.md) `login` and
  [`PERSIST`](../reference/agentfile/_index.md) keep, which
  [The store](store.md) explains
- the pending changes in its copy-on-write shares, which
  [Shares and `ap apply`](shares.md) explains
- its log, which `ap logs` shows

With `PERSIST sessions` or `PERSIST home`, `ap run --resume` takes up the
harness's latest session for the working directory:

```sh
ap run --resume reviewer
ap run --resume reviewer -p "Now fix the first risk you found."
```

`PROMPT` isn't submitted again. A prompt you give with `-p` is, and makes
the run headless unless you add `-i`. The session goes on with the agent's
current image, even after a rebuild. `--resume` fails when the directory has
no session yet, or when another run of the agent is active in it. Under
OpenCode, `PERSIST` also needs `AUTH login`, as
[The store](store.md#persisted-state) explains.

## How a run ends

A run that `ap run` started ends when that `ap run` exits, for any reason.
Closing its terminal, or killing the `ap run` process, ends the run and
stops its VM. A headless run ends when the harness exits.

- **Suspending.** When job control suspends `ap run`, as `Ctrl-Z` does in
  most shells, the whole run pauses: the harness, its VM, its shares, and
  its network. When you resume `ap run`, the run goes on where it was.
- **The time limit.** A run ends once it has run for 24 hours. Time
  suspended doesn't count, when the suspension lasts more than two seconds.
- **A Mac's sleep.** When a Mac sleeps, its runs pause, and they go on where
  they were when it wakes. The time asleep doesn't count toward the 24
  hours. Unless `ap run` is suspended, the guest's clock agrees with your
  Mac's again within 5 seconds of when it wakes, to within a second. `ap`
  doesn't keep a Mac awake.
  [Host requirements](../reference/host-requirements.md#macos) says how to
  keep yours from idling to sleep.
- **Stopping.** `ap stop <run>` sends the harness `SIGTERM`, and powers the
  VM off if the harness hasn't exited 10 seconds later. It returns once the
  VM has stopped. The run's `ap run` then exits with the harness's status,
  or with 137 if the VM was powered off. A suspended run is resumed so that
  it can stop.

When a run ends, `ap` prints the hosts that `NETWORK` blocked during it, and
the rule that would allow each one, as [The network](network.md) explains.

## Watching and joining runs

These commands take a run's name:

```sh
ap ps
ap logs k3x9q2mf
ap attach k3x9q2mf
ap exec k3x9q2mf git status
```

- [`ap ps`](../reference/cli/_index.md) lists the active runs, newest first,
  with each run's name, its agent, and when it started. It shows the ports a
  run forwards, and the run that called it, when there are any. `ap ps -a`
  also lists the finished runs whose logs are kept, with their status.
- `ap logs` prints a run's output from its start, and then its network
  decisions on standard error: when, `allow` or `deny`, the destination, and
  the rule that decided. A finished run's log is kept until
  [`ap rm`](../reference/cli/_index.md) or
  [`ap reset`](../reference/cli/_index.md) deletes it.
- [`ap attach`](../reference/cli/_index.md) connects your terminal to an
  active run. For an interactive run, both terminals show the same screen,
  and keys from either reach the harness. `Ctrl-]` in `ap attach`'s terminal
  leaves the run running, and ends `ap attach`. For a headless run,
  `ap attach` streams the output from then on, and sends no input.
- [`ap exec`](../reference/cli/_index.md) runs one command inside an active
  run, as the harness's user, with its environment and working directory,
  and exits with the command's status. It runs the command directly, not
  through a shell. The command's output isn't part of the run's log.

Ending `ap attach` never ends the run.

## Your terminal

`ap` filters what the guest sends to your terminal. It removes escape
sequences that read or write your clipboard, that make your terminal reply
with text the guest chose, or that drive kitty's remote control, which can
run programs on your machine. Queries that only report your terminal's own
state, such as the cursor's position, pass through, because full-screen
programs wait for the answers.

`ap` also asks you some questions on the bottom line of your terminal, such
as whether to open a sign-in page that the guest asks for. The first key you
type answers, and no is the default. [Secrets and sign-in](secrets.md)
explains that question.

## Runs that a program drives

[`ap api`](../reference/cli/_index.md) serves a control API on a Unix socket
that only you can use. The API is the Agent Client Protocol (ACP), with a
few methods of `ap`'s own, such as one that lists your agents.
[`ap acp`](../reference/cli/_index.md) `<agent>` speaks the same protocol on
its standard input and output, so an editor that speaks ACP can start an
agent as it starts any ACP agent.

Each session that a client opens is a new run of an agent:

- The session's ID is the run's name, so `ap ps`, `ap logs`, `ap attach`,
  `ap stop`, and [`ap diff`](../reference/cli/_index.md) take it as they
  take any run.
- The harness starts in its own structured mode, and takes one prompt after
  another. A session never sends the agent's `PROMPT`.
- The directory that the client names as the session's working directory is
  shared with the run, as `ap run --share` would share it, and the harness
  starts there. If the Agentfile already shares that directory, its own
  share and mode stand. The client can ask for no share.
- Questions reach the client: a grant that needs approval as the run starts,
  a request the harness makes under `MODE`, and a sign-in page the guest
  asks to open.
- The session ends when its client's connection closes, so a client that
  dies leaves no VM running. It also ends when the client closes it, with
  `ap stop`, or after 24 hours.

The control API doesn't build agents or bring changes back. Use `ap build`
and [`ap apply`](../reference/cli/_index.md) for that.

## Agents calling agents

Inside every guest, a built-in MCP server named `ap` lets the agent list
other agents in your store, start a run of one with a prompt, message that
run, wait for its turn to end, and stop it.

[`POLICY`](../reference/agentfile/_index.md) decides which agents it may
call:

```
POLICY +reviewer
POLICY +tester
```

| Agentfile | May call |
|---|---|
| `POLICY +` | every agent in your store |
| no `POLICY` line, or `POLICY -` | no agent |
| `POLICY +reviewer` | `reviewer` only |
| `POLICY +` with `POLICY -stranger` | every agent but `stranger` |

The default is closed. Still, read the `POLICY` lines of an Agentfile you
didn't write. [`ap init`](../reference/cli/_index.md) writes `POLICY -` into
the Agentfiles it creates.

A called agent runs from its stored image, with its own approved grants, and
is never rebuilt. The caller passes a prompt, and nothing else: no shares
and no network rules. A called run is a session, so it stays open for more
messages until its caller stops it or ends. An agent can't call itself, or
an agent already in its chain, so chains can't loop.

A question from a called run, such as an approval, comes to you, never to
the agent that called it. When the chain started with an interactive
`ap run`, the question is asked on the bottom line of its terminal. When it
started with a headless one, the question is denied. When it started with a
session, the session's client gets it.

A called agent can reach what its own `NETWORK` allows. So an agent under
`NETWORK -` can still send data anywhere an agent it may call can reach.
Allow only the agents it needs.

## Related

- [`ap run`](../reference/cli/_index.md) in the command reference, for every
  option
- [Shares and `ap apply`](shares.md), for working on your files
- [The store](store.md), for persisted state and run logs
