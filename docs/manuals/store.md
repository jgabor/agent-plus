---
title: The store
description: Images, layers, and persisted state, and how to remove them.
weight: 7
params:
  spec: [grants, build, ap-ls, ap-inspect, ap-rm, ap-logs, ap-reset, ap-push,
    ap-pull, agent, repo, mcp, seal, auth, persist, harnesses]
---

`ap` keeps what it builds, and what agents keep between runs, in a local
store on your host. The store holds each agent's image and the layers it is
made of, and each agent's persisted state. This manual explains how layers
are shared, what persisted state holds, and how to list, inspect, and remove
what is there.

## Images and layers

An image is a stack of layers. The store keeps each layer once, by the
digest of its content, and every agent that needs it shares it. So the
kernel, the OS image, and a harness download once, however many agents use
them.

- When a download breaks off before it is complete, `ap` starts it over, up
  to 3 more times. When a server says that a download link expired, as
  GitHub does, `ap` asks for the download again, up to 3 more times.
- A run reads each layer from an uncompressed copy in the store. The first
  run that needs a layer makes the copy, after it checks the layer against
  its digest, and later runs use the copy as it is.

[Building agents](build.md#layers) explains how a build makes layers, and
which ones it builds again.

## Listing and inspecting

```sh
ap ls
ap inspect reviewer
```

- [`ap ls`](../reference/cli/_index.md) lists the agents you have built.
- [`ap inspect`](../reference/cli/_index.md) shows an agent's layers, and
  the grants you approved for it: its shares, host variables, secrets, git
  credentials, network policy, and the agents it may call.
- `ap inspect --grants` prints the approved grants in the form that
  `--approve` takes, for CI.
- `ap inspect --network` tells you whether the agent may reach a
  destination, as [The network](network.md) explains.

The store also remembers which directory each agent was built from, so
another directory can't take an agent's name by accident.

## Persisted state

Runs are disposable, so by default nothing an agent writes in its VM
outlasts the run. [`PERSIST`](../reference/agentfile/_index.md) names what
does:

```
AUTH login
PERSIST sessions
```

| Name | Keeps | Claude Code | Codex | Antigravity | OpenCode |
|---|---|---|---|---|---|
| `sessions` | The conversation history, so that runs can resume | `~/.claude/projects` | `~/.codex/sessions` | `~/.gemini/antigravity-cli/conversations` | `~/.local/share/opencode/opencode.db` |
| `home` | The agent's whole home directory, but not its shares | `/home/agent` | `/home/agent` | `/home/agent` | `/home/agent` |

[`AUTH`](../reference/agentfile/_index.md) `login` keeps the harness's
sign-in the same way, and for Claude Code, the record that you finished its
first-launch setup. `PERSIST home` keeps the history too, and everything
else the harness writes in the home, such as the prompts you typed. Only
`AUTH login` keeps a sign-in, so without it, `PERSIST home` leaves out the
harness's login files.

OpenCode keeps its sign-in and its history in one database. So under
OpenCode, `AUTH login` keeps the history too, and `PERSIST` without
`AUTH login` is a build error.

- Persisted state lives in the store, under the agent's name, and survives
  rebuilds. `ap reset` deletes it.
- The adapter maps each name to the harness's own files, so a `PERSIST` line
  keeps working when you change [`AGENT`](../reference/agentfile/_index.md),
  though with OpenCode, only beside `AUTH login`.
- The history is kept for each directory on your host. Two directories with
  the same name both appear as `~/<name>` in the guest, and `ap` puts the
  right history in place when the run starts. Under OpenCode, one database
  holds the history of every directory, so those two share it.
- Everything in the guest can read persisted state, except what a
  [`PERMISSIONS`](../reference/agentfile/permissions.md#persisted-state)
  `-read` rule denies.

With either name, [`ap run`](../reference/cli/_index.md) `--resume` takes up
the latest session, as [Running agents](run.md#what-a-run-keeps) explains.

### Several runs at once

Runs of one agent at the same time share its sign-in and its history. File
locks pass through to your host, so a harness's own locks work across runs.
Two runs can still race to refresh a sign-in, which can sign Codex out, so
run Codex in parallel with `AUTH key`, as [Secrets and sign-in](secrets.md)
explains.

With `PERSIST sessions` and no `PERSIST home`, each Codex run gets a
database of its own, because the database can't be shared between VMs. It is
thrown away when the run ends, so Codex's goals, memory state, and
conversation index don't carry over to later runs.

Antigravity keeps its history in databases that can't be shared between VMs
either. So under Antigravity, only one run of the agent can be active in a
history at a time, and a second run in the same one fails.

OpenCode's database can't be shared between VMs either, and it holds the
sign-in too. So under OpenCode with `AUTH login`, only one run of the agent
can be active at a time, whatever directory it works in. For runs in
parallel, use `AUTH key`, and no `PERSIST`.

### A persisted home

`PERSIST home` keeps the agent's whole home, which comes with rules of its
own.

- Only one run of the agent can be active at a time. A second run fails, and
  the error names the active one.
- The files the adapter manages, the harness and its generated
  configuration, come from the image again on every run. For any other file
  that both the agent and a rebuild changed, the agent's version wins.
- A share isn't part of the home. Its destination always shows the share.
- A home keeps whatever a run leaves in it, and later runs start with it,
  under the same grants. That includes shell startup files such as
  `.bashrc`, programs in `~/.local/bin`, and settings the adapter doesn't
  manage. So code that ran once can leave something behind for every later
  run.
- What a local MCP server writes in its data directory, under
  `~/.local/share/ap/mcp`, is kept too.

A repository from [`REPO`](../reference/agentfile/_index.md) in a persisted
home is kept or replaced whole. When a rebuild moves a `REPO` to a new
commit, the next run starts from that commit, unless the agent left work in
its copy, such as new commits, branches, stashes, or changed files. Then the
agent keeps its copy at the old commit, and `ap` moves the copy into the
persisted home, so it no longer depends on the old layer. To move it to the
new commit, have the agent pull, or reset the agent's state.

The home keeps the sign-in from `AUTH login`. So after you add
`PERSIST home`, you sign in again, and after you remove it, a run has the
sign-in from before. Removing `AUTH login` deletes the sign-in from the
home, and the rest of the home stays.

## Removing things

```sh
ap reset reviewer
ap rm reviewer
```

- [`ap reset`](../reference/cli/_index.md) `<agent>` deletes the agent's
  persisted state, its runs' logs, and its pending changes, and keeps the
  agent. It refuses while a run of the agent is active, even with `--force`.
- [`ap rm`](../reference/cli/_index.md) `<agent>` removes the agent, with
  its persisted state, its runs' logs, and its pending changes. It frees
  each layer that no other agent or active run needs, and that no repository
  an agent kept depends on.
- Both refuse while the agent has pending changes, and list the runs that
  have them, newest first. Apply or discard the changes, as
  [Shares and `ap apply`](shares.md) explains, or pass `--force` to delete
  them.
- While a run of the agent is active, `ap rm` keeps that run's log and
  pending changes, and the agent's persisted state. A later `ap rm` removes
  the state.

A rebuild frees a layer it no longer uses, under the same rule.

## Images from elsewhere

An image that wasn't built from an Agentfile on your host, such as one in an
executable that [`ap build`](../reference/cli/_index.md) `--exe` made, has
no build context.

- Its first run asks you to approve its grants, and `ap` keeps the approval
  with the image's digest.
- Every [`SHARE`](../reference/agentfile/_index.md) in it is a grant,
  approved by the path it resolves to. A relative one resolves against the
  directory you start the image from.
- Its persisted state is kept under its digest, never under a local agent's
  name, so it never sees a local agent's sign-in. A new version of the image
  starts with empty state, and `ap reset <digest>` deletes an old version's.

**Planned.** [`ap push`](../reference/cli/_index.md) will share an agent
through a registry, and [`ap pull`](../reference/cli/_index.md) will fetch
one. A push will replace proprietary layers, such as Claude Code's, with
references that the receiving machine downloads from the vendor, and will
leave out sealed secrets.

## Related

- [`ap ls`](../reference/cli/_index.md),
  [`ap inspect`](../reference/cli/_index.md),
  [`ap rm`](../reference/cli/_index.md), and
  [`ap reset`](../reference/cli/_index.md) in the command reference
- [`PERSIST`](../reference/agentfile/_index.md) in the Agentfile reference
