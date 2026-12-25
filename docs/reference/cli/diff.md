---
title: ap diff
description: Show the pending changes that a run made in its shares.
weight: 15
params:
  spec: [grants, ap-diff, share]
---

`ap diff` shows what a run changed in its copy-on-write shares, before you
apply or discard it. It works while the run goes on, and after it ends.

## Synopsis

```
ap diff <agent | run>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<agent>` | An agent's name. `ap diff` acts on its one run with pending changes |
| `<run>` | A run's name, as [`ap ps`](ps.md) lists it |

A name means an agent in your store if there is one, and a run otherwise.
`ap` never gives a run the name of an agent in your store.

Given an agent, `ap diff` acts on its one run with pending changes. When
several runs have them, it lists those runs, newest first, and exits 1, so
you can pass the run you mean. It never prompts.

## Output

`ap diff` prints each changed text file as a unified diff against your
file as it is now, in the form `git diff` prints.

- A binary file, a change to a file's permission bits, and a symlink each
  get one line instead of a diff.
- So does a file that [`ap apply`](apply.md) would skip, other than a
  git-ignored one, and the line says why.
- A directory gets no line of its own, as in `git diff`.
- A file of yours that is special, such as a FIFO or a socket, or that you
  can't read, gets one line that says so when the agent changed, removed,
  or replaced it, before all that the agent has there.
- Git-ignored files aren't shown. `ap diff` says how many it skipped, and
  why, counted across every share.
- Each path is relative to its share's root. When the run has more than one
  copy-on-write share, each share's changes start with a line that names
  its root.
- It uses no pager and no color, so you can pipe it.

When the share's root holds a `.git` directory, the first line says how
many commits the agent's branch would carry: the commits that the agent's
`HEAD` reaches and your repository doesn't have. If `ap` can't read the
agent's history, such as when it is larger than `ap` reads, that line says
why instead.

`ap diff` escapes the names that an agent chose, so a control character or
a bidirectional override in a file name shows as it is. It reads the
agent's git data with its own code, and never runs the repository's hooks
or uses its config.

## Exit status

| Status | When |
|---|---|
| 0 | It showed the changes, or there were none |
| 1 | You gave an agent, and several of its runs have pending changes |
| other than 0 | It couldn't show the changes |

## Examples

Review what an agent's run changed:

```sh
ap diff reviewer
```

Review one run, when an agent has several with pending changes:

```sh
ap diff k3x9q2mf
```

Read the diff in your pager, or save it:

```sh
ap diff k3x9q2mf | less
ap diff k3x9q2mf > review.diff
```

## See also

- [`ap apply`](apply.md) brings the changes back, and
  [`ap discard`](discard.md) throws them away.
- [Shares](../../get-started/concepts.md#shares) in Concepts.
- [`SHARE` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#share)
  specifies `ap diff`.
