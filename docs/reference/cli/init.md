---
title: ap init
description: Write a new Agentfile that starts closed.
weight: 1
params:
  spec: [ap-init, auth, network, policy]
---

`ap init` writes a new Agentfile, as a starting point for an agent.

## Synopsis

```
ap init [dir]
```

## Arguments

| Argument | Meaning |
|---|---|
| `dir` | The directory to write the Agentfile into. The default is the current directory |

## Output

`ap init` writes `Agentfile` into `dir`, and makes `dir`, and each missing
directory above it, first. If `dir` already holds an `Agentfile`, even one
that is a symlink, `ap init` fails and leaves it as it is.

Like every Agentfile, the new one starts with an `AGENT` line. It also holds
these three lines:

```
AUTH login
NETWORK -
POLICY -
```

- `AUTH login` signs the harness in through its own login flow, and keeps
  the sign-in between runs.
- `NETWORK -` denies every destination that no rule allows. The hosts the
  harness needs for its model and sign-in stay allowed.
- `POLICY -` lets the agent call no other agent.

So an agent you start from `ap init` begins closed, and you open what it
needs. An Agentfile without `NETWORK` and `POLICY` lines is closed the same
way. The two lines are there so you see where to open it.

## Exit status

| Status | When |
|---|---|
| 0 | It wrote the Agentfile |
| 1 | It didn't, such as when `dir` already holds an Agentfile. It says why on standard error |

## Examples

Start an agent in a new directory, then build it:

```sh
ap init review
ap build ./review
```

## See also

- [Your first agent](../../get-started/first-agent.md) starts from
  `ap init`.
- The [Agentfile reference](../agentfile/_index.md) covers `AUTH`,
  `NETWORK`, and `POLICY`.
- [`ap init` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-init)
