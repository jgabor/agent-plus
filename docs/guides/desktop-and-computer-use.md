---
title: Watch an agent on its desktop, and let it use the computer
description: Give an agent a desktop of its own, and watch it work there.
weight: 5
params:
  spec: [run, ap-ps, ap-attach, os, port, agents-calling-agents,
    host-requirements]
---

An agent in the `desktop` tier has a desktop of its own, inside its VM,
with Chromium, and tools to see it and use it. It clicks and types on that
desktop, never on yours. This guide has an agent try a web app on its
desktop, while you watch it in a window.

You need:

- `ap`, on a host that
  [Host requirements](../reference/host-requirements.md) lists
- on Linux, a Wayland session, to show the agent's desktop in a window
- a web app to try, such as one that Vite serves

## Write the agent

```sh
ap init ~/agents/tester
```

Edit `~/agents/tester/Agentfile` so that it reads:

```
AGENT claude
OS desktop
AUTH login
PORT 5173
NETWORK -
NETWORK +registry.npmjs.org
POLICY -
```

- `OS desktop` is the default tier, and the line says that the agent needs
  it. The tier is `standard`, plus a Wayland compositor, Chromium, and
  tools for computer use.
- `PORT 5173` forwards the port Vite serves on in the guest to your host,
  so that you can open the app too.
- `NETWORK +registry.npmjs.org` lets the agent install the app's packages.

Build it:

```sh
ap build ~/agents/tester
```

Building the tier doesn't start a desktop. A run starts it at the first
thing that needs one: a program that opens the display, a computer-use
call, or a `--gui` window. A run that needs none takes no memory for it.

## What the agent can do there

The guest's built-in MCP server, named `ap`, gives the harness tools for
computer use. The adapter registers it, so the Agentfile needs nothing more.

| To | The agent uses |
|---|---|
| See the screen or one window | `screenshot`, `capture`, and `windows` |
| Point, click, and type | `pointer_move`, `click`, `drag`, `scroll`, `key`, and `type` |
| Handle windows | `launch`, `focus`, `move`, and `close` |
| Act on an app's controls by name | `ui_tree` and `ui_act` |
| Run several steps in one call | `batch` |

- An action that sends input or changes a window returns once the screen
  has stopped changing, or 3 seconds after its last input, so the agent
  doesn't have to wait and guess.
- The screen is 1280 by 800 pixels, and coordinates count from its top left
  corner.
- `ui_tree` reads an app's accessibility data, so the agent can press a
  button by its name. Apps expose that data to differing degrees. Chromium
  that `launch` starts puts its pages' elements in the tree.
- Chromium that `launch` starts also listens for DevTools on
  `127.0.0.1:9222` in the guest, for browser tools of an MCP server in the
  guest.

## Run it, and watch

Go to the web app's directory, and run the agent with `--gui`:

```sh
cd ~/code/my-web-app
ap run --gui tester --share .
```

`--gui` opens the agent's desktop in a window on yours:

- Its title is the agent's name and the run's name, such as
  `tester k3x9q2mf`.
- It scales the screen to the window's size. Your pointer and keys in the
  window reach the desktop, in your keyboard layout.
- Closing the window leaves the run running, and the run's end closes the
  window.
- Nothing is copied between your clipboard and the guest's.

Then ask the agent, in your terminal, to start the dev server, open the app
in Chromium, and try it. For example: "Start the dev server, open the app,
and check that the sign-up form rejects an email address without an `@`."

On Linux, `--gui` fails with status 125 before the run starts when your
session has no Wayland socket. With any tier but `desktop`, it fails the
same way, and names the agent's tier. If the window can't open for another
reason, `ap` says why, and the run goes on without it.

## Open the window later

A run started without `--gui` can still show its desktop. Find the run's
name, and attach to it:

```sh
ap ps
ap attach --gui k3x9q2mf
```

`ap attach --gui` connects your terminal to the run, and opens the window.
If the window can't open, `ap attach` says why, and stays attached.

- Closing the window leaves `ap attach` attached.
- `Ctrl-]` ends `ap attach`, and closes its window. The run goes on.
- The window of `ap run --gui` and the window of each `ap attach --gui`
  can be open at once. Each shows the same screen, and your pointer and
  keys in each reach the desktop.

## Open the app in your browser

`PORT 5173` forwards the guest's port 5173 to `127.0.0.1` on your host.
When that port is taken, `ap` uses the next free one, and prints the URL
either way. `ap ps` shows each run's forwarded ports.

The guest side connects to the guest's loopback interface, so a server that
listens only on `localhost`, as Vite does by default, works. `PORT` isn't a
grant, so it needs no approval.

## Keep in mind

- The VM's memory grows when the desktop starts, and not before.
- X11 apps run through XWayland, at display `:0`. X11-only tools, such as
  `xdotool`, can't see Wayland windows, so the agent uses the tools above.
- Everything on the desktop runs as the agent, under the Agentfile's
  `NETWORK` rules, Chromium included.

## Next steps

- The [Manuals](../manuals/_index.md) cover the desktop in depth.
- The [Agentfile reference](../reference/agentfile/_index.md) has the `OS`
  and `PORT` entries, and the [`ap` commands](../reference/cli/_index.md)
  have `ap run` and `ap attach`. The [Reference](../reference/_index.md)
  also lists what your host needs.
- SPEC.md's [`OS`](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#os)
  section lists each tool's arguments and limits.
