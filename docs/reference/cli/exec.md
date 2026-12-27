---
title: ap exec
description: Run a command inside an active run.
weight: 13
params:
  spec: [ap-exec]
---

`ap exec` runs a command in the guest of a run that is going, beside the
harness.

## Synopsis

```
ap exec <run> <command> [<arg>...]
```

## Arguments

| Argument | Meaning |
|---|---|
| `<run>` | The run's name, as [`ap ps`](ps.md) lists it |
| `<command>` | The program to run in the guest |
| `<arg>` | Each argument to pass to it |

## What it does

- The command runs directly, not through a shell. To use a shell's
  features, such as a pipe, run the shell as the command.
- It runs as the harness does: with the harness's user, environment, and
  working directory.
- Its standard input, output, and error are those of `ap exec`. When both
  the standard input and the standard output of `ap exec` are terminals,
  the command gets a terminal too, so an interactive program works.
- If `ap exec` ends before a command that has a terminal, such as when you
  close its window, the command gets `SIGHUP`.

## Output

`ap exec` passes the command's output through. That output isn't part of
the run's log, so [`ap logs`](logs.md) doesn't show it.

In a pipeline, such as `ap exec <run> yes | head -1`, `ap exec` ends at the
command's next output once `head` has gone. If the command goes on writing,
it soon ends too.

## Exit status

| Status | When |
|---|---|
| the command's | The command ran, and exited |
| 125 | The run has finished or doesn't exist, or the run ended while the command ran |
| 126 | The command can't be run |
| 127 | The command isn't found |
| 141 | What reads the output of `ap exec` went away, as `head` does once it has its lines |

When the run has finished or doesn't exist, `ap exec` says so on standard
error.

## Examples

See what the agent changed in its working directory:

```sh
ap exec k3x9q2mf git status
```

Use a shell for a pipe:

```sh
ap exec k3x9q2mf sh -c 'ls ~ | wc -l'
```

Open a shell inside the run:

```sh
ap exec k3x9q2mf sh
```

## See also

- [`ap attach`](attach.md) connects your terminal to the harness itself.
- [`ap exec` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-exec)
