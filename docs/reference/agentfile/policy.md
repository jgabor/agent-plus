---
title: POLICY
description: Choose which other agents this agent may call.
weight: 27
params:
  spec: [grants, ap-init, policy, agents-calling-agents]
---

```
POLICY + | -
POLICY +<agent> | -<agent>
```

`POLICY` decides which other agents this agent may list, start, and
message. `+` allows, and `-` denies.

| Phase | Repeatable |
|---|---|
| run | yes |

## Example

```
POLICY +reviewer
POLICY +tester
```

The agent may call `reviewer` and `tester`, and no other agent.

| Agentfile | May call |
|---|---|
| no `POLICY` line | every agent in your store |
| `POLICY +` | every agent in your store |
| `POLICY -` | no agent |
| `POLICY +reviewer` | `reviewer` only |
| `POLICY -stranger` | every agent but `stranger` |

## Rules

- A bare `+` or `-` sets the default, with the same spellings as
  [`NETWORK`](network.md#the-default): `true`, `yes`, and `1` mean `+`,
  and `false`, `no`, and `0` mean `-`.
- Without a bare rule, a `+<agent>` rule makes the default `-`, so naming
  the agents it may call means only those.
- `<agent>` is an agent's exact name, and can name an agent you haven't
  built yet. Two rules for one name with opposite signs resolve to deny.
- Plugins can't add rules.
- `ap` decides each call from the `POLICY` you approved for the calling
  agent's image, never from anything the guest sends.
- An agent it calls can call the agents its own `POLICY` allows, so a
  chain can reach further than this agent's own list.
- `ap init` writes `POLICY -` into the Agentfiles it creates, so they
  start closed.

## How an agent calls another

In every guest, `ap`'s own MCP server, named `ap`, has these tools:

| Tool | What it does |
|---|---|
| `list_agents` | Returns the names of the agents it may call |
| `start_agent` | Starts a run of an agent with a prompt, and returns when that turn ends |
| `message_agent` | Sends a prompt to a run that this agent started, and returns when that turn ends |
| `wait_agent` | Returns when the turn of a run that this agent started ends |
| `stop_agent` | Stops a run that this agent started |

- An agent it may not call doesn't appear in the list, and starting one is
  an error that doesn't say whether that agent exists. When `POLICY`
  allows no agent, the server offers none of these tools.
- A called agent runs from its stored image, with its own grants. It is
  never rebuilt, and gets a prompt only, never run options such as
  `--share` or `--network`.
- An agent can't call itself, or any agent already in the chain that
  started it. A chain holds at most 8 called runs open at once, each at
  most 3 calls below the first run.
- The called agent sees the caller's prompt under a first line that says
  it comes from another agent, not from you.
- Approvals for a called run, such as a request under `MODE ask`, go to
  you, never to the calling agent.

Any code in the agent, plugin code included, can use this server, so what
`POLICY` allows, it allows to all of that code. An agent it may call acts
with its own grants, its network included, so `NETWORK -` doesn't stop an
agent from sending data anywhere an agent it may call can reach.

## Defaults

Without `POLICY`, the agent may call every agent in your store.

## Errors

- two bare rules that disagree

When the agent calls, these are tool errors: an agent `POLICY` doesn't
allow, an agent in the chain, a call past the chain's limits, which the
error names, and a message to a run whose turn goes on, or that has
stopped.

## Grant

`POLICY` is a [grant](../../get-started/concepts.md#grants), and so is
its default. `ap build` lists who the agent may call, even when that is
every agent. A build asks again when a change lets the agent call an agent
it couldn't call before.
