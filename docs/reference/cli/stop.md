---
title: ap stop
description: Stop an active run.
weight: 14
params:
  spec: [ap-stop, share]
---

`ap stop` stops a run, and returns once its VM has stopped.

## Synopsis

```
ap stop <run>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<run>` | The run's name, as [`ap ps`](ps.md) lists it |

## What it does

`ap stop` sends the harness `SIGTERM`, so it can exit cleanly. If the
harness hasn't exited 10 seconds later, `ap stop` powers the VM off.

- If the VM hasn't booted yet, the harness gets `SIGTERM` once it has, and
  the 10 seconds count from then. If the VM hasn't booted 60 seconds after
  the stop, `ap stop` powers it off.
- If the run's `ap run` is suspended by job control, `ap stop` resumes it,
  so the run can stop. It resumes nothing else in that `ap run`'s job.
- Once `ap stop` has reached the run, its `ap run` no longer waits to be in
  the foreground of its terminal.
- An interactive run leaves your terminal's modes as they are when
  `ap stop` reaches it before its `ap run` has set them, or when it ends
  while its `ap run` is in the background of your terminal.
- The run's log is kept, and so are its pending changes.

The run's `ap run` then exits with the harness's status, if the harness
exited after `SIGTERM`, or with status 137, if `ap stop` powered the VM off.

## Output

On success, `ap stop` prints nothing. When the run doesn't exist, it says
so on standard error.

## Exit status

| Status | When |
|---|---|
| 0 | The run stopped, or had already finished |
| 1 | The run doesn't exist |

## Examples

```sh
ap ps
ap stop k3x9q2mf
```

## See also

- [`ap run`](run.md) ends its run when it exits, too.
- [`ap logs`](logs.md) shows what the stopped run did.
- [`ap stop` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-stop)
