---
title: ap commands
description: A page for each ap command, with its options and exit status.
weight: 2
params:
  spec: [commands, ap-push, ap-pull, ap-mcp]
---

`ap` is one binary, and each thing it does is a command, such as
`ap build` or `ap run`. Each command has a page here, with its synopsis,
its arguments and options, what it prints, its exit status, and examples.

## Agentfiles and agents

| Command | What it does |
|---|---|
| [`ap init`](init.md) | Write a new Agentfile that starts closed |
| [`ap fmt`](fmt.md) | Rewrite an Agentfile in its standard layout |
| [`ap build`](build.md) | Build an agent's image from its Agentfile |
| [`ap update`](update.md) | Resolve an agent's versions and sources again, and rebuild it |
| [`ap ls`](ls.md) | List the agents in your store |
| [`ap inspect`](inspect.md) | Show an agent's layers and grants, and what its network allows |
| [`ap reset`](reset.md) | Delete an agent's persisted state, and keep the agent |
| [`ap rm`](rm.md) | Remove an agent, its persisted state, and its runs' logs |

## Runs

| Command | What it does |
|---|---|
| [`ap run`](run.md) | Start an agent in a new microVM |
| [`ap ps`](ps.md) | List the active runs, and with `-a` the finished ones too |
| [`ap attach`](attach.md) | Connect your terminal to an active run |
| [`ap logs`](logs.md) | Show a run's output and its network decisions |
| [`ap exec`](exec.md) | Run a command inside an active run |
| [`ap stop`](stop.md) | Stop an active run |

## Pending changes

| Command | What it does |
|---|---|
| [`ap diff`](diff.md) | Show the pending changes that a run made in its shares |
| [`ap apply`](apply.md) | Bring a run's pending changes back to your files |
| [`ap discard`](discard.md) | Throw away a run's pending changes |

## Secrets, editors, and programs

| Command | What it does |
|---|---|
| [`ap secret`](secret.md) | Keep the commands that print your secrets' values |
| [`ap acp`](acp.md) | Serve an agent to an editor over the Agent Client Protocol |
| [`ap api`](api.md) | Serve the control API for agents on a local socket |

## The machine and `ap` itself

| Command | What it does |
|---|---|
| [`ap boot`](boot.md) | Boot a bare machine with no agent |
| [`ap --version`](version.md) | Print the version of `ap` |

## Not in v0.1.0

- `ap push` and `ap pull` are planned. `ap push` will share an agent
  through a registry, and `ap pull` will fetch one from a registry.
- `ap mcp` is only proposed. It would let apps on your host drive an
  agent's desktop.

## Reading a synopsis

| Form | Means |
|---|---|
| `<name>` | A value you give, such as an agent's name |
| `[...]` | It is optional. A word alone in brackets, such as `[path]`, is a value you give |
| `[options]` | Any of the options the page lists |
| `a \| b` | One or the other |
| `...` after an argument | You can give more than one |

A run's name, which commands such as `ap logs` take, is the 8 characters
that [`ap ps`](ps.md) lists, such as `k3x9q2mf`.

[Commands in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#commands)
is the contract that these pages explain.
