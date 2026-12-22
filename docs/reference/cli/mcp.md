---
title: ap mcp
description: Let an app on your host drive a running agent's desktop.
weight: 20
params:
  spec: [ap-mcp, os]
---

`ap mcp` lets an app that speaks the
[Model Context Protocol](https://modelcontextprotocol.io) (MCP), such as
Claude Desktop, Cursor, VS Code, or Codex, see and use the desktop of an
active run. The app starts `ap mcp` as it starts any local MCP server.

## Synopsis

```
ap mcp <run>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<run>` | An active run's name, as [`ap ps`](ps.md) lists it. Its agent has `OS desktop` |

## What it does

`ap mcp` attaches to a run that is already going. It never starts or stops
a VM, so the run goes on when the app quits.

- The app gets the computer-use tools that the agent has: it can take a
  screenshot, click, type, and list, launch, and move windows.
  [`OS`](../agentfile/os.md#the-desktop) describes each one. It gets no tool
  that starts or messages another agent.
- The app, the agent, and any other app attached to the run share one
  desktop, so each sees what the others do there. Clicks, keys, and
  screenshots run one at a time for all of them.
- Starting `ap mcp` is your approval, so nothing asks you before the app
  connects.
- A click or a key press that the app cancels does nothing if its turn hasn't
  come. If it has started, it is finished, so no button or key stays pressed.
  A program that a cancelled `launch` started goes on.

What the guest shows reaches the app, in screenshots, window titles, and UI
trees, and through the app, its model. Connect an app whose other tools you
would trust with what the agent's desktop shows.

`ap mcp` speaks MCP's versions `2026-07-28`, `2025-11-25`, and `2025-06-18`.
It carries out at most 16 of the app's calls at once, and answers one past
that with an error, as it does a line longer than 4 MiB.

## Output

`ap mcp` writes only MCP's messages to standard output, one on each line.
Its own messages go to standard error, which most apps keep in a log.

## Exit status

| Status | When |
|---|---|
| 0 | Its standard input closed, and it has answered each call that the app didn't cancel |
| 125 | The run has finished or doesn't exist, or its agent has no desktop. `ap mcp` says so on standard error, before it reads a message |
| 125 | The run ended while the app was connected |
| 125 | `ap mcp` can't serve for any other reason. The message says why |

## Examples

Start an agent that has a desktop:

```sh
ap run browser
```

In another terminal, find the run's name:

```sh
ap ps
```

Claude Desktop reads its MCP servers from `claude_desktop_config.json`. In
its settings, under **Developer**, **Edit Config** opens the file. For a run
named `k3x9q2mf`, add:

```json
{
  "mcpServers": {
    "browser": {
      "command": "ap",
      "args": ["mcp", "k3x9q2mf"]
    }
  }
}
```

Quit Claude Desktop, start it again, and ask it to take a screenshot. An app
may not have your shell's `PATH`. If it can't find `ap`, give `command` the
full path that `command -v ap` prints. If you set `XDG_DATA_HOME`, set it for
the server too, in an `env` object beside `args`.

Each run has a new name, so change the name when you start another run.

## See also

- [`ap attach --gui`](attach.md) shows you the same desktop in a window.
- [`ap acp`](acp.md) lets an editor start an agent of its own.
- [`ap mcp` in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#ap-mcp)
