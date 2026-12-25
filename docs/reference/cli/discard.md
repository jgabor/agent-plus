---
title: ap discard
description: Throw away a run's pending changes.
weight: 17
params:
  spec: [ap-discard, share]
---

`ap discard` throws away what a run changed in its copy-on-write shares.
Your files stay as they are.

## Synopsis

```
ap discard <agent | run>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<agent>` | An agent's name. `ap discard` acts on its one run with pending changes |
| `<run>` | A run's name, as [`ap ps`](ps.md) lists it |

A name means an agent in your store if there is one, and a run otherwise.
Given an agent with several runs that have pending changes, `ap discard`
lists those runs, newest first, and exits 1, without a prompt.

## What it does

- It deletes the run's pending changes. They can't be brought back.
- With nothing pending, it does nothing.
- It fails while the run is active, so let the run end first.
- After [`ap apply`](apply.md), it removes the files that `ap apply`
  couldn't apply.

`ap apply`, `ap discard`, `ap rm`, `ap reset`, and `ap build --replace` run
one at a time, even for different runs. One that starts while another runs
waits for it, and says so on standard error.

## Output

When it waits for another `ap` command to finish with the pending changes,
it says so on standard error. Given an agent with several runs that have
pending changes, it lists them.

## Exit status

| Status | When |
|---|---|
| 0 | It discarded the changes, or nothing was pending |
| 1 | You gave an agent, and several of its runs have pending changes |
| other than 0 | It failed, such as while the run is active |

## Examples

Throw away what an agent's run changed:

```sh
ap diff reviewer
ap discard reviewer
```

Remove what stayed pending after `ap apply`:

```sh
ap apply k3x9q2mf
ap discard k3x9q2mf
```

## See also

- [`ap diff`](diff.md) shows the changes first.
- [`ap apply`](apply.md) brings them back instead.
- [`SHARE` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#share)
  specifies `ap discard`.
