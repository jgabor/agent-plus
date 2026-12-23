---
title: ap reset
description: Delete an agent's persisted state, and keep the agent.
weight: 7
params:
  spec: [grants, ap-logs, ap-reset, share, persist]
---

`ap reset` deletes the state that an agent keeps between runs, such as its
sign-in and its sessions, and keeps the agent itself. Its next run starts
fresh.

## Synopsis

```
ap reset [--force] <agent>
ap reset [--force] <digest>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<agent>` | The agent's name, as [`ap ls`](ls.md) lists it |
| `<digest>` | The digest of an image that wasn't built from a local Agentfile, such as an older version of one that [`ap build --exe`](build.md) exported |

## Options

| Option | Meaning |
|---|---|
| `--force` | Reset the agent even while its runs have pending changes, and delete those changes |

## What it deletes

`ap reset <agent>` deletes:

- the sign-in that `AUTH login` keeps
- what `PERSIST sessions` and `PERSIST home` keep
- the logs of the agent's finished runs
- with `--force`, the pending changes of the agent's runs

Pending changes are what a run changed in a copy-on-write share that you
haven't applied or discarded yet. Without `--force`, `ap reset` refuses
while the agent has any. Apply or discard them first, or pass `--force` to
throw them away.

While a run of the agent is active, `ap reset` refuses, even with
`--force`. Stop the run, or let it end, first.

An image that wasn't built from a local Agentfile, such as an exported one,
keeps its state under its digest, and a new version of it starts with
empty state. `ap reset <digest>` deletes the same things for one version,
under the same rules. Its approval stays, so its next run doesn't ask again.

## Output

On success, `ap reset` prints nothing, unless `--force` made it wait for an
[`ap apply`](apply.md) or [`ap discard`](discard.md) to finish, which it says
on standard error. When it refuses, it says why on standard error: it names
each active run, or lists the runs with pending changes, newest first.

## Exit status

| Status | When |
|---|---|
| 0 | It deleted the state |
| 1 | The store has no such agent or nothing under the digest, a run of it is active, or, without `--force`, it has pending changes |

## Examples

Start an agent over, so that its next run signs in again:

```sh
ap reset reviewer
ap run reviewer
```

Reset an agent, and throw away its runs' pending changes:

```sh
ap reset --force reviewer
```

## See also

- [`ap rm`](rm.md) removes the agent too.
- [`ap stop`](stop.md) stops an active run.
- [`ap reset` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-reset)
