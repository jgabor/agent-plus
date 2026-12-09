---
title: Agents it may call
description: The other agents in your store that an agent may start and message.
weight: 9
params:
  spec: [grants, ap-inspect, policy, agents-calling-agents]
---

Inside every VM, a built-in MCP server named `ap` lets the agent list,
start, and message other agents in your store. `POLICY` decides which
ones. The agents it may call are a grant, and so is the default when an
Agentfile has no `POLICY` line.

## What asks for it

`POLICY` lines, or their absence:

| Agentfile | May call |
|---|---|
| no `POLICY` line | every agent in your store |
| `POLICY +` | every agent in your store |
| `POLICY -` | no agent |
| `POLICY +reviewer` | `reviewer` only |
| `POLICY -stranger` | every agent except `stranger` |

Without a bare `+` or `-`, any `+<agent>` rule makes the default `-`, so
naming the agents it may call means only those. A rule names an agent
exactly, and can name one you haven't built yet. Plugins can't add rules.

The [Agentfile reference](../reference/agentfile/_index.md) will have an
entry for `POLICY`.

## What it lets through

A called agent runs from its own image, with its own approved grants: its
shares, its secrets, and its network. So the calling agent can reach, by
asking, whatever an agent it may call can reach. `NETWORK -` doesn't stop
it from sending data anywhere that such an agent can reach.

A called agent can call the agents that its own `POLICY` allows, so a
chain can reach further than this agent's own list. Any code in the VM,
including a plugin's code, can use the server, and whatever `POLICY`
allows, it allows to all of that code.

The caller can send prompts and read the answers, within these limits:

- It can't change the called agent's configuration, or pass options such
  as `--share` or `--network`. A called run never rebuilds its agent.
- When a called run needs approval, `ap` asks you, never the caller.
- `ap` labels each prompt from a caller as coming from that agent, so the
  called agent doesn't take it as your instruction.
- `ap` decides each call from the `POLICY` you approved, never from what
  the VM sends.
- An agent can't call itself, or any agent in the chain that started it,
  so chains can't loop. A chain is at most 3 calls deep, with at most 8
  called runs open at once.
- The server refuses a request that comes from a web page, so a page in
  the VM's browser can't use it.

A called run reads its `$NAME` values and its secrets from the
environment of the `ap` process that started the first run of the chain.

## What `ap build` shows

The list names the agents it may call, even when that is every agent in
your store. A later build asks again when a `POLICY` change lets the agent
call an agent it couldn't before.

## Keeping it narrow

- Use `POLICY -`, as `ap init` writes, unless the agent needs help from
  another agent. With it, the server offers none of its tools for calling
  agents.
- Name the agents it may call, such as `POLICY +reviewer`, rather than
  allowing every agent.
- Before you allow an agent, check what it can reach, with
  `ap inspect <agent>`, and which agents it may call in turn.

## See also

- [`POLICY` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#policy)
- [Agents calling agents in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#agents-calling-agents)
