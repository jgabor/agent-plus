---
title: OS
description: Choose the operating system image the agent's VM runs.
weight: 5
params:
  spec: [build, run, os, agents-calling-agents]
---

```
OS minimal | standard | desktop
```

`OS` chooses one of three operating system images, called tiers, for the
agent's VM. Each tier holds everything in the tier before it.

| Phase | Repeatable |
|---|---|
| build | no |

## Example

```
OS standard
```

This gives the agent the common toolchains, without a desktop.

## Tiers

| Tier | What it has |
|---|---|
| `minimal` | The harness, a shell, git, and coreutils |
| `standard` | `minimal`, plus toolchains |
| `desktop` | `standard`, plus a Wayland compositor, Chromium, and computer-use tools |

`minimal` has Debian's CA certificates, in
`/etc/ssl/certs/ca-certificates.crt`, so programs in the guest can verify
HTTPS servers.

### The standard toolchains

`standard` has git, bash, coreutils, curl, ripgrep, a C build toolchain
(gcc, make, and pkg-config), Rust through rustup, Go, Python through uv,
and Node.js through Vite+ (`vp`).

- Each version manager has a default version installed. A project that
  asks for another version, such as through `rust-toolchain.toml` or
  `.python-version`, gets it downloaded at run time, where `NETWORK`
  allows. Those downloads aren't in the lockfile.
- In `standard` and `desktop`, each toolchain's directory comes first on
  the `PATH` of the harness, and of each command that `ap exec` runs.

### The desktop

`desktop` runs Agent+'s own Wayland compositor, with XWayland for X11
apps. The screen is 1280 by 800 pixels.

- The desktop starts when it is first needed: when a program in the guest
  opens the display, on the first computer-use call, or when a window
  opens with `--gui`. Until then, it costs disk space, not memory.
- `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` name the display's socket, and
  `DISPLAY` names XWayland's display, `:0`, for the harness and for each
  command that `ap exec` runs.
- The guest's built-in MCP server, `ap`, gives every harness computer-use
  tools for the agent's own desktop: screenshots, the pointer and the
  keyboard, windows, and the apps' accessibility trees. An action returns
  once the screen has stopped changing, or says that it didn't within 3
  seconds.
- `ap run --gui <agent>` opens the desktop in a window on your host. On
  Linux, it needs a Wayland session.

For the desktop and its tools in depth, see the
[Manuals](../../manuals/_index.md).

## How the images are made

- The userland is Debian 13 ("trixie"), from one snapshot.debian.org
  timestamp for each `ap` release, so arm64 and x86_64 get the same source
  package versions.
- The kernel and the init are Agent+'s own. There is no systemd, and no
  bootloader.
- You can't customize an image. Every harness gets the same filesystem,
  toolchains, and browser.
- The images are read-only, and versioned with `ap` releases. The
  lockfile pins the image, and `ap update` moves an agent to a newer one.
  A security fix, Chromium's included, reaches an agent when you update it
  to an image that has the fix.
- When `OS` changes, the build takes the image that `ap` pins for the new
  tier.

## Defaults

Without `OS`, the tier is `desktop`.

## Errors

- a second `OS` line
- a lockfile that records an OS image older than the oldest one `ap`
  builds with. `ap build` refuses it, and says to run `ap update`.
- `ap run --gui` with any tier but `desktop`, which fails with status 125
  before the run starts, and names the agent's tier. `ap attach --gui`
  fails with status 125 in the same case.

## Grant

`OS` asks for no grant.
