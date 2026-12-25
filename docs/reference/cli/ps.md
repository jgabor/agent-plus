---
title: ap ps
description: List the active runs, and with -a the finished ones too.
weight: 10
params:
  spec: [ap-ps, ap-api, port, agents-calling-agents]
---

`ap ps` lists the runs that are active now.

## Synopsis

```
ap ps [-a]
```

## Options

| Option | Meaning |
|---|---|
| `-a` | Also list the finished runs whose logs are kept, with each run's status |

## Output

`ap ps` prints a header row, then a row for each run, newest first. A row
holds the run's name, its agent, and when the run started.

Two more columns appear only when a run in the list needs them:

- `CALLER` appears when another agent called a run in the list. It holds
  the name of the run that called it, or `-` for a run that no agent
  called.
- `PORTS` comes last, and appears when a run in the list forwards a port
  with `PORT`. It holds `127.0.0.1:<host port>-><guest port>` for each
  port the run forwards.

A session that a control API client started, through
[`ap api`](api.md) or [`ap acp`](acp.md), is listed as any run is.

With `-a`, `ap ps` also lists the finished runs whose logs are kept, and
adds each run's status: `running`, or `exited` and the run's exit status.
A run that has ended shows `exited ?` until its `ap run` records the exit
status.

## Exit status

| Status | When |
|---|---|
| 0 | It listed the runs, even when there are none |
| 1 | It couldn't list the runs, or write the list. It says so on standard error |

## Examples

List the active runs:

```sh
ap ps
```

List every run whose log is kept, to find one to read with `ap logs`:

```sh
ap ps -a
```

## See also

- [`ap ls`](ls.md) lists the agents.
- [`ap logs`](logs.md), [`ap attach`](attach.md), [`ap exec`](exec.md),
  and [`ap stop`](stop.md) take a run's name.
- [`ap ps` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-ps)
