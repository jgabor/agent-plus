---
title: ap run
description: Start an agent in a new microVM.
weight: 9
params:
  spec: [grants, run, ap-run, ap-stop, os, auth, share, persist, network,
    harnesses]
---

`ap run` starts an agent in a new Linux microVM, and runs its harness
there. Each run gets its own VM, which stops when the run ends.

## Synopsis

```
ap run [options] <agent>
ap run [options] <path>
```

## Arguments

| Argument | Meaning |
|---|---|
| `<agent>` | The name of an agent in your store |
| `<path>` | A directory with an Agentfile. It starts with `./`, `../`, `/`, or `~/` |

With a path, `ap run` first builds the agent again if anything changed, as
[`ap build`](build.md) does, and then runs it. The build prints nothing on
standard output. Any other argument is an agent's name.

## Options

| Option | Meaning |
|---|---|
| `-p <prompt>`, `--prompt <prompt>` | Use this prompt in place of the Agentfile's `PROMPT`. A prompt that isn't empty makes the run headless |
| `-i` | Run interactive, even with a prompt, and send the prompt as the first message |
| `-t <name>` | With a path, name the image, as `ap build -t` does |
| `--share <directory>` | Share a directory with this run, copy-on-write, and start the harness in it |
| `--network=<rule>` | Add a network rule for this run. You can give it more than once |
| `--resume` | Resume the harness's latest session for the working directory |
| `--gui` | Open the agent's desktop in a window on yours |
| `--approve=<file>` | Approve exactly the grants listed in `<file>`, and ask nothing |

Of these, only `-p`, `--share`, and `--network` change what the Agentfile
says, and only for this run. Nothing else in an Agentfile can be changed
when you run it. What you type on the command line is your own choice, so
it needs no approval.

## Headless and interactive runs

A run is **headless** when it has a prompt that isn't empty, from `PROMPT`
in the Agentfile or from `-p`. It streams the harness's output, and exits
with the harness's status. A headless run reads none of your keys, so it
can't complete a login flow, and opens no URL.

A run without a prompt is **interactive**. It opens the harness's own
interface in your terminal. `-i` makes a run interactive, even with a
prompt, and sends the prompt as the first message. `-p ""` gives an empty
prompt, so an agent with a `PROMPT` runs interactive. That is how you sign
such an agent in.

## Run names

Each run has a name of 8 lowercase letters and digits, such as
`k3x9q2mf`. `ap` picks it at random. [`ap ps`](ps.md) lists the names, and
the commands that act on a run, such as [`ap logs`](logs.md) and
[`ap stop`](stop.md), take one.

## The working directory

The harness starts in the first of these that applies:

1. the directory from `--share`
2. the Agentfile's `WORKDIR`
3. the Agentfile's only directory `SHARE` or `REPO`
4. `/home/agent`

Harnesses read a project's instructions and settings from their working
directory. The Claude Code adapter marks the working directory as trusted,
so Claude Code doesn't ask whether to trust it. The Codex adapter marks
every share as trusted, so Codex loads a shared repository's own
configuration, hooks, and rules. Codex runs a hook from the share that is
its working directory without asking you to review it, outside Codex's own
sandbox. The Antigravity adapter marks the working directory as trusted, and
Antigravity runs the hooks in its `.agents/hooks.json`, and the MCP servers
in its `.agents/mcp_config.json`, without asking you to trust them. OpenCode
asks to trust no directory. It loads a project's configuration, agents,
commands, and skills from the working directory and every directory above it.

## `--share`

`--share <directory>` shares one directory with this run, copy-on-write:
the agent's changes are kept apart as the run's pending changes, and your
files stay as they are until you run [`ap apply`](apply.md).

- It can appear once, and takes no destination.
- The path resolves against your current directory, and appears in the
  guest as `~/<directory name>`.
- It becomes the working directory, ahead of any `WORKDIR`.
- The run fails if the path isn't a directory, if it has no name, as for
  `/`, or if its name isn't UTF-8, and when its destination overlaps
  another share's.

## `--network`

`--network=<rule>` takes a rule as a `NETWORK` line writes one, such as
`--network=+docs.rs`. Its rules join the Agentfile's for this run:

- A bare `+` or `-` replaces the Agentfile's default.
- Where a rule on the command line and one in the Agentfile are equally
  specific, the command line's wins.
- The checks that `ap build` runs on the rules run again on the merged
  rules, and a failure fails the run.

## `--resume`

`--resume` resumes the harness's latest session for the working directory,
by its session ID, so a headless session counts too. It needs `PERSIST
sessions` or `PERSIST home` in the Agentfile.

- It fails if the directory has no session, or if another run of the agent
  is active in it.
- With Antigravity, it takes the latest conversation in the directory's
  history, and with OpenCode, the session that OpenCode updated last there,
  as [`PERSIST`](../agentfile/persist.md#resuming) says.
- It doesn't send the Agentfile's `PROMPT` again.
- With a `-p` that isn't empty, it sends that prompt, and the run is
  headless, unless you add `-i`. Without one, the run is interactive.
- The session goes on with the agent's current image, even after a
  rebuild.

## `--gui`

`--gui` opens the agent's desktop in a native window. It needs `OS
desktop`, and on Linux, a Wayland session.

- With another tier, or with no Wayland socket, it fails with status 125
  before the run starts, and says why.
- If the window can't open, `ap` says why, and the run goes on without it.
- The window's title is the agent's name and the run's name, such as
  `try-context7 k3x9q2mf`.
- Your pointer and keys in the window reach the desktop, which uses your
  keyboard layout. Nothing is copied between your clipboard and the
  guest's.
- Closing the window leaves the run running, and the run's end closes the
  window.

## Grants at run time

A share's source resolves again at every run. When one resolves somewhere
you haven't approved, such as a directory that became a symlink, the run
asks you again, and adds your answer to the Agentfile's approval. Without a
terminal, a run that needs approval fails. In CI, pass `--approve=<file>`.

## What a run gets

- **A new machine.** The run starts from the agent's image, with an empty
  writable layer on top, which is thrown away when the run ends. Only
  persisted state, pending changes in shares, and the run's log outlast it.
- **A user.** The harness runs as `agent`, a user without root, whose home
  is `/home/agent`.
- **Memory.** The VM has 512 MiB of memory. Files the agent writes outside
  its shares and its persisted state, `/tmp` included, live in that memory,
  up to 256 MiB in all. A write past that fails with `No space left on
  device`. In the `desktop` tier, the memory grows when the desktop starts.
- **A fixed harness.** The harness's self-updates are off. Its version
  changes only through the Agentfile and the lockfile.
- **A time limit.** A run ends after 24 hours. Time that job control holds
  it suspended for more than two seconds doesn't count, and neither does
  time that a Mac sleeps.

## How a run ends

A run ends when its `ap run` exits, for any reason, such as a closed
terminal or a killed `ap run`, and its VM stops with it. While job control
suspends `ap run`, the whole run pauses: the harness, its VM, its shares,
and its network. It goes on when `ap run` resumes.

When a Mac sleeps, its runs pause, and they go on where they were when it
wakes. Within 5 seconds of when it wakes, the guest's clock agrees with the
Mac's again, to within a second. Time that `ap run` is suspended doesn't
count toward the 5 seconds. `ap` doesn't keep a Mac awake.
[Host requirements](../host-requirements.md#macos) says how to keep yours
from idling to sleep.

[`ap stop`](stop.md) stops a run from another terminal.

## Output

- A headless run streams the harness's output. An interactive run shows
  the harness in your terminal.
- `ap` filters what the guest writes before it reaches your terminal. It
  removes escape sequences that write or read your clipboard, that make
  your terminal answer with text the guest chose, and kitty's remote
  control commands. Queries that report only your terminal's own state,
  such as the cursor's position, pass.
- When the guest asks to open a URL, such as a sign-in page, `ap run`
  asks you first, on the bottom line of your terminal. The question is
  white on black, in colors that output from the guest can't change. No
  is the default, and the first key you type answers. It asks only for a
  URL that starts with `https://` and a host. On yes, it opens the URL
  with your host's opener. When the URL names a callback on `localhost`,
  as sign-in pages do, `ap` forwards that one connection into the guest.
  It binds that port on your host's `127.0.0.1`, and relays the
  connection without reading it, so the guest can see cookies your
  browser holds for other apps on `localhost`.
- When the run ends, it lists on standard error the hosts that `NETWORK`
  blocked, each with the rule that would allow it, up to 100 hosts. It
  never asks during the run, and never adds a rule itself.

## Exit status

| Status | When |
|---|---|
| the harness's | The harness exited, such as at the end of a headless run |
| 124 | The run had run for 24 hours, its time limit |
| 125 | `ap` failed before the harness started, such as on a missing secret, a refused approval, or `--gui` for an agent without the `desktop` tier |
| 137 | [`ap stop`](stop.md) powered the VM off, because the harness hadn't exited 10 seconds after `SIGTERM`, or the VM hadn't booted 60 seconds after the stop |

## Examples

Start an interactive run:

```sh
ap run reviewer
```

Run on your current project, and review its changes afterwards:

```sh
ap run reviewer --share .
ap diff reviewer
```

Run headless, with a prompt:

```sh
ap run reviewer --share . -p "Review the last commit."
```

Start interactive, with a first message:

```sh
ap run reviewer --share . -i -p "Start with the failing test."
```

Rebuild the agent if its Agentfile changed, then run it:

```sh
ap run ./agents/review
```

Allow one more host for this run only:

```sh
ap run reviewer --network=+docs.rs
```

Sign in an agent whose Agentfile has a `PROMPT`:

```sh
ap run nightly -p ""
```

## See also

- [Your first agent](../../get-started/first-agent.md) walks through a
  run.
- [`ap ps`](ps.md), [`ap attach`](attach.md), [`ap logs`](logs.md),
  [`ap exec`](exec.md), and [`ap stop`](stop.md) act on a run.
- [`ap diff`](diff.md), [`ap apply`](apply.md), and
  [`ap discard`](discard.md) act on its pending changes.
- [Run in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#run)
