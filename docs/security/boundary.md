---
title: The boundary
description: What keeps an agent apart from your host, and what crosses.
weight: 1
params:
  spec: [text-values, grants, build, run, mode, add, repo, env, secret, auth,
    share, persist, permissions, port, network, policy, guest-environment,
    harnesses]
---

Every agent runs in its own VM, and anything that reaches your host from
it goes through a grant that you approved. This page explains the VM, the
ways through it, and what the boundary doesn't do.

## Its own machine

Every run boots a new Linux microVM, with its own kernel, filesystem, and
network. In it, the harness runs as `agent`, a user without root, whose
home is `/home/agent`.

The process on your host that runs the VM is confined too. While the guest
runs, that process can't start a program, open a file, or use your host's
network itself, so breaking out of the VM isn't enough to reach them.

The VM starts from the agent's image. `ap build` puts into the image what
the build instructions name: the OS, the harness, the files that `ADD`
copies, the repositories that `REPO` clones, and the harness's
configuration, which the adapter writes from the Agentfile. A file of
yours, such as your own `~/.claude/CLAUDE.md`, goes in only when an
instruction names it, and a path outside the Agentfile's directory is a
grant.

What a run writes outside its shares and persisted state goes to scratch
space in the VM, and is gone when the run ends. A write to an `rw` share
changes your files at once, as [write access](write-access.md) explains.
Three things outlast a run:

- the state that the Agentfile keeps, with `AUTH login` and `PERSIST`
- the changes in a copy-on-write share that you haven't applied or
  discarded
- the run's log

## What crosses

The agent reaches your host only through `ap`. These ways through are
grants:

| Way through | What crosses | Grant |
|---|---|---|
| Files that the build copies | Your files, into the image | [Host paths](host-paths.md), for a path outside the Agentfile's directory |
| Shares | A live view of your files, while the agent runs | [Host paths](host-paths.md), for a path outside the Agentfile's directory, and [write access](write-access.md) for `rw` |
| `ENV` values | The value of a variable from your environment | [Host environment variables](environment-variables.md) |
| Secrets | A credential, or a placeholder that stands for it | [Secrets](secrets.md) |
| Private sources | Code that your git credentials fetch, while they stay on your host | [Git credentials](git-credentials.md) |
| The network | The agent's connections, through `ap`'s egress proxy | [Network policy](network.md) |
| Other agents | Prompts to the agents it may call, and their answers | [Agents it may call](agent-calls.md) |

[Approving grants](approval.md) explains when `ap` asks you about them.

A few ways through need no grant, because you decide each use, or because
they give the agent nothing of yours:

- **Options you type.** `ap run --share .` and `ap run --network=<rule>`
  are your decision already, and last for that one run.
- **Opening a page.** When the harness asks to open a URL, such as its
  sign-in page, `ap run` asks you first, each time, and no is the default.
  On yes, `ap` opens the page in your browser, and relays the page's
  sign-in callback into the VM, once. It relays the callback as your
  browser sends it, which can include cookies that your browser holds for
  other apps on `localhost`.
- **`PORT`.** It forwards a port from the VM to `127.0.0.1` on your host,
  so you can open a server that the agent started.
- **Bringing changes back.** A copy-on-write share's changes reach your
  files only when you run `ap apply`. It applies no file inside a `.git`
  directory, and leaves your hooks and config alone. When `ap` reads the
  git state that an agent wrote, it never runs that repository's hooks or
  uses its config.
- **Your terminal.** `ap run` filters what the VM prints. It removes
  escape sequences that read or write your clipboard, that make your
  terminal answer with text the VM chose, and that drive kitty's remote
  control.
- **The desktop window.** Nothing is copied between your clipboard and the
  VM's, and the window's title is the agent's name and the run's, never
  text the VM chose.

## Where it stops

A grant decides what the agent can reach. It doesn't decide which code in
the agent uses it. Any code in the VM, including a plugin's code and any
script the agent runs, can:

- read every `ENV` value and every `visible` secret
- read the harness's sign-in, with `AUTH login` or `AUTH token`, and send
  it anywhere the agent can reach
- use a hidden secret on its bound hosts, though it can't read it
- change what an `rw` share and the persisted state hold
- reach what the network policy allows, and call the agents that `POLICY`
  allows
- leave something in a persisted home, such as a shell startup file, that
  every later run starts with

`MODE` sets how much the harness's own tools do without asking. The
default, `auto`, keeps the harness's own reviewer on, and `full` turns it
off, so that the VM is the boundary. Where Antigravity refuses `auto` with
your `AUTH` method, the agent runs as with `edit`, which has no reviewer.
OpenCode has no reviewer and no sandbox, so with `auto`, it runs almost
everything without asking or checking, and the VM is the boundary. No mode
binds hooks, MCP servers, or other code that runs outside the harness's tools.
Narrow what any of them can reach with the grants, `SHARE` modes, and
`PERMISSIONS`.

The [network policy](network.md#what-it-lets-through) page lists what
`NETWORK` can't stop.

## Closed defaults

Two grants are closed when an Agentfile doesn't mention them:

- Without a `NETWORK` line, the agent reaches only the hosts its harness
  needs for its model and sign-in. OpenCode has such hosts only for
  [the providers `ap` knows](../reference/agentfile/auth.md#opencodes-providers).
  `NETWORK +` opens the network, including
  your local network, services on your host's network addresses, and cloud
  metadata endpoints when your host runs in a cloud.
- Without a `POLICY` line, the agent may call no other agent. `POLICY +`
  lets it call any agent in your store.

`ap build` lists both grants, defaults included, before you approve them.
Read the `NETWORK` and `POLICY` lines of any Agentfile you didn't write.

## See also

- [Concepts](../get-started/concepts.md) introduces the host and the
  guest, grants, and shares.
- [The guest environment in SPEC.md](https://github.com/jgabor/agent-plus/blob/main/SPEC.md#guest-environment)
