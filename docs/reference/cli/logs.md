---
title: ap logs
description: Show a run's output and its network decisions.
weight: 12
params:
  spec: [grants, run, ap-logs, network]
---

`ap logs` prints what a run showed, and which network connections it
allowed and denied.

## Synopsis

```
ap logs <run>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<run>` | The run's name, as [`ap ps`](ps.md) or `ap ps -a` lists it |

## Output

`ap logs` prints the run's output from its start, and then exits. For an
active run, it prints the output up to that moment. To follow a run as it
goes, use [`ap attach`](attach.md).

What the log holds depends on the kind of run:

| Run | Its log |
|---|---|
| Headless | The harness's output. Standard output and standard error stay apart, and `ap logs` writes each to its own stream: what the harness wrote to standard output goes to standard output, and so on |
| Interactive | What the run showed in your terminal, filtered as `ap run` filters it |
| A session of the control API | Each turn's prompt, with `> ` before each of its lines, then the agent's text, and a line for each tool call. `ap logs` writes it to standard output |

A tool call's line in a session's log reads `tool: <title> (<status>)`,
with the call's last status in ACP's words, such as `completed`.

After the output, `ap logs` prints the run's network decisions on standard
error, one per line: the time, `allow` or `deny`, the destination, and the
rule that decided.

- The destination is the connection's name, or else its address, with its
  port. When the resolver refused a name, the destination is the name
  alone.
- The rule is the `NETWORK` line that decided, or else the default, the
  harness's hosts, or your host's loopback.
- The rule is cloud metadata where a host or URL rule, or a harness host,
  would allow a connection to a cloud metadata address that the default
  `-` denies.
- On a host with URL rules, the rule can also be the request path, or, for
  traffic that isn't HTTP, the host's URL rules.
- On a host whose traffic the proxy decrypts, and that has no URL rules,
  the rule for UDP that decryption denies, such as QUIC, is the host's
  decryption.
- Where your host's resolver gives a name no address, the connection is
  denied, and the rule says so.

`ap logs` escapes the names that an agent chose, such as a destination,
so a control character or a bidirectional override in one shows as it
is.

## How long a log is kept

A finished run's log is kept until [`ap rm`](rm.md) or
[`ap reset`](reset.md) deletes it, when you give either one the run's
agent.
[`ap stop`](stop.md) keeps the log of the run it stops.

## Exit status

| Status | When |
|---|---|
| 0 | It printed the log, or what reads its output went away, as `head` does once it has its lines |
| 1 | The run doesn't exist, its log was deleted, or `ap logs` can't write its output, as on a full disk. It says so on standard error |

## Examples

Read a finished run's output:

```sh
ap ps -a
ap logs k3x9q2mf
```

Page through a long log, with its network decisions:

```sh
ap logs k3x9q2mf 2>&1 | less
```

## See also

- [`ap inspect --network`](inspect.md) asks about a destination without a
  run.
- [`ap attach`](attach.md) follows a run's output as it goes.
- [`ap logs` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-logs)
