---
title: ap rm
description: Remove an agent, its persisted state, and its runs' logs.
weight: 8
params:
  spec: [build, ap-rm, ap-logs, share, persist]
---

`ap rm` removes an agent from your store, with what it kept between runs.

## Synopsis

```
ap rm [--force] <agent>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<agent>` | The agent's name, as [`ap ls`](ls.md) lists it |

## Options

| Option | Meaning |
|---|---|
| `--force` | Remove the agent even while its runs have pending changes, and delete the pending changes of its finished runs |

## What it removes

- The agent's image. A layer is freed only when no other agent, no active
  run, and no repository an agent kept still needs it.
- The agent's persisted state: the sign-in that `AUTH login` keeps, and
  what `PERSIST` keeps.
- The logs of the agent's finished runs.
- With `--force`, the pending changes of the agent's finished runs.

Pending changes are the changes a run made in a copy-on-write share that
you haven't applied or discarded yet. Without `--force`, `ap rm` refuses
while the agent has any, and lists the runs that have them, newest first.
Apply or discard them, or pass `--force` to throw them away.

## Active runs

While a run of the agent is active, `ap rm` keeps what that run still
uses:

- the run's log
- the agent's persisted state, which a later `ap rm <agent>` removes
- with `--force`, the active run's pending changes

## Output

When it refuses, `ap rm` lists the runs with pending changes, newest
first. When `--force` makes it wait for an [`ap apply`](apply.md) or
[`ap discard`](discard.md) to finish, it says so on standard error.

## Exit status

| Status | When |
|---|---|
| 0 | It removed the agent |
| other than 0 | It refused, because the agent's runs have pending changes, or it failed |

## Examples

Remove an agent, after you dealt with its pending changes:

```sh
ap diff reviewer
ap apply reviewer
ap rm reviewer
```

Remove an agent, and throw away what its runs left pending:

```sh
ap rm --force reviewer
```

## See also

- [`ap reset`](reset.md) deletes an agent's persisted state, and keeps the
  agent.
- [`ap diff`](diff.md), [`ap apply`](apply.md), and
  [`ap discard`](discard.md) handle pending changes.
- [`ap rm` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-rm)
