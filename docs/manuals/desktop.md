---
title: The desktop
description: The OS tiers, the agent's desktop, computer use, and --gui.
weight: 6
params:
  spec: [run, ap-attach, agent, os, agents-calling-agents, host-requirements]
---

[`OS`](../reference/agentfile/_index.md) picks the operating system image an
agent runs on. The `desktop` tier, which is the default, gives each run a
desktop of its own: one screen, a Wayland compositor, Chromium, and tools
that let the agent see and use the screen. You can watch the desktop, and
use it, in a window on your host.

## Choosing a tier

```
OS standard
```

| Tier | What it has |
|---|---|
| `minimal` | The harness, a shell, git, coreutils, and CA certificates |
| `standard` | `minimal`, plus toolchains |
| `desktop`, the default | `standard`, plus the compositor, Chromium, and the computer-use tools |

The `standard` toolchains are git, bash, coreutils, curl, ripgrep, a C build
toolchain, Rust, Go, Python, and Node.js. Rust, Python, and Node.js come
through their version managers, with a default version installed. A project
that asks for another version, as a `rust-toolchain.toml` or a
`.python-version` does, gets it downloaded at run time, where the network
allows. Those downloads aren't in the lockfile.

The images can't be customized, so every harness gets the same filesystem,
toolchains, and browser. They are versioned with `ap`'s releases, and an
agent gets a newer one when you update it, as
[Building agents](build.md#the-lockfile) explains.

Until the desktop starts, the `desktop` tier costs disk space, not memory.
So you can keep the default when you don't need a desktop, or pick
`standard` to save the disk space.

## When the desktop starts

The desktop starts when something first needs it: a program in the guest
that opens the display, the first computer-use call, or a window you open
with `--gui`. The VM's memory grows when it starts, and not before.

- `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` name the display's socket, for the
  harness and for each command that [`ap exec`](../reference/cli/_index.md)
  runs.
- XWayland starts with the compositor, for X11 apps, at the display that
  `DISPLAY` names. An X11 app finds no display until the desktop has
  started.
- X11-only tools, such as `xdotool`, can't see Wayland windows. The agent
  uses the tools below instead.
- When the compositor ends, the next program that opens the display starts
  it again.
- Each run has a machine ID of its own, so a program can start a D-Bus
  session bus.

## The screen

The desktop is one screen of 1280 by 800 pixels, at scale 1, which refreshes
60 times a second. The compositor draws no panel, no wallpaper, and no
window decorations. A new window opens at the screen's top left corner, at
the size it asks for, with no side longer than the screen's. A window's
menus and tooltips show over it, where its app puts them.

The tools count positions in screen pixels, from the top left corner.

## Computer use

In the `desktop` tier, the MCP server built into every guest, named `ap`,
gives the harness tools for its own desktop. It is the same server that lets
an agent call other agents, as
[Running agents](run.md#agents-calling-agents) explains. A page in the
guest's browser can't use it.

### Pixels and input

The basic tools work as a person at the screen would:

| Tool | What it does |
|---|---|
| `screenshot` | Returns the whole screen as a PNG |
| `pointer_move` | Moves the pointer to a point |
| `click` | Clicks at a point, with the left, middle, or right button, and can double-click |
| `drag` | Drags with the left button from one point to another |
| `scroll` | Turns the wheel at a point, in steps across and down |
| `key` | Presses keys together, such as `ctrl+l` or `Return` |
| `type` | Types text |

`ap`'s virtual machine monitor, on your host, carries these out. It takes
screenshots from the guest's framebuffer, and sends input through virtual
devices, so capture and input happen outside the guest. The tools run one at a
time, and a call that comes while another runs waits for it.

`key` and `type` use the desktop's keyboard layout. A key name is `ctrl`,
`alt`, `shift`, `super`, or an XKB keysym name, and a keysym that no key in
the layout gives is refused.

### Tools that know more than pixels

The compositor knows more than the pixels it draws, so it adds tools that
spare the agent the loop of screenshot, guess, click, and wait.

- **Settled results.** A tool that sends input or changes a window returns
  once the screen has stopped changing for 250 milliseconds, or after 3
  seconds, and then says it didn't settle, as with a video or a spinner. So
  the agent doesn't have to sleep and look again.
- **Windows as objects.** `windows` lists each window with its ID, title,
  app, place, size, and whether it has the keyboard. `launch` starts a
  program, and returns its first window's ID. `focus`, `move`, and `close`
  act on a window by its ID, and `capture` returns one window as a PNG,
  whole, even when another window covers it.
- **The UI tree.** `ui_tree` returns a window's elements, such as buttons
  and fields, with their names, places, and actions, from the app's
  accessibility data. `ui_act` performs one of an element's actions, such as
  pressing a button by its name, rather than clicking at a point. Apps have
  to expose that data, and how well they do varies.
- **Batches.** `batch` runs up to 32 steps, each a tool and its arguments,
  as one call. It stops at the first step that fails, and returns how many
  ran and the last one's result. A batch that focuses a browser window,
  presses `ctrl+l`, types a URL, and presses `Return` takes one model turn
  instead of four.

### Chromium

When `launch` starts Chromium, it listens for DevTools on `127.0.0.1:9222`
in the guest, so browser tools that run in the guest, such as an MCP server,
can drive it. Its pages' elements are in its UI tree, so `ui_tree` and
`ui_act` work on web pages too.

## Watching the desktop

`--gui` opens a run's desktop in a window on your host:

```sh
ap run reviewer --gui
ap attach k3x9q2mf --gui
```

- On Linux, the window needs a Wayland session. Without one, `--gui` fails
  with status 125 before the run starts. It fails the same way for an agent
  whose tier isn't `desktop`, and names the tier. `ap attach --gui` fails
  the same way.
- If the window can't open, `ap` says why, and the run goes on without it.
  `ap attach` stays attached.
- The window's title is the agent's name and the run's name, such as
  `reviewer k3x9q2mf`, and never text the guest chose.
- The window scales the screen to its own size. Your pointer and keys in it
  reach the desktop, which uses your keyboard layout.
- Closing the window leaves the run running, and the run's end closes the
  window.
- [`ap attach`](../reference/cli/_index.md) `--gui` opens a window on a run
  that is already going. The window of `ap run --gui` and the window of each
  `ap attach --gui` can be open at once, and each shows the same screen.
  Ending `ap attach` closes its window, and leaves the run running.
- Nothing is copied between your clipboard and the guest's.

## Planned

After v0.1.0:

- A `claude-desktop` harness will run Claude Desktop's Linux build in the
  agent's VM. It will need `OS desktop`, and it won't take a
  [`PROMPT`](../reference/agentfile/_index.md), because it has no headless
  mode.
- The Claude Code adapter will connect Claude in Chrome to the guest's
  Chromium. It will work only with a subscription sign-in.

## Related

- [`OS`](../reference/agentfile/_index.md) in the Agentfile reference
- [`ap run`](../reference/cli/_index.md) and
  [`ap attach`](../reference/cli/_index.md) in the command reference, for
  `--gui`
- [Install ap](../get-started/install.md), for what your host needs
